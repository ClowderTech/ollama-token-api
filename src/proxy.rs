use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use warp::Filter;
use warp::reply::Reply;

use crate::Config;
use crate::auth::{DatabaseError, Unauthorized, handle_rejection, verify_token};
use crate::compat::{CompatLog, compat_request, patch_usage_deep, restore_function_call_names};
use crate::sse::transform_sse_line;

// Connection-specific fields must not be forwarded to the client; hyper also
// warns on them. Body framing headers are recomputed by warp itself.
fn clean_response_headers(headers: &mut warp::http::HeaderMap) {
    for name in [
        warp::http::header::CONNECTION.as_str(),
        "keep-alive",
        warp::http::header::UPGRADE.as_str(),
        warp::http::header::TE.as_str(),
        warp::http::header::TRAILER.as_str(),
        warp::http::header::CONTENT_LENGTH.as_str(),
        warp::http::header::CONTENT_ENCODING.as_str(),
        warp::http::header::TRANSFER_ENCODING.as_str(),
    ] {
        headers.remove(name);
    }
}

async fn proxy_handler(
    method: warp::hyper::Method,
    path: String,
    query: String,
    headers: warp::http::HeaderMap,
    body: Vec<u8>,
    config: Arc<Config>,
    client: reqwest::Client,
) -> Result<warp::reply::Response, warp::Rejection> {
    let is_get_like = method == warp::hyper::Method::GET || method == warp::hyper::Method::HEAD;

    // 1. Body compat rewrite
    let upstream_body: Option<Vec<u8>>;
    let mut alias = HashMap::new();
    let mut log: Option<CompatLog> = None;

    if is_get_like {
        upstream_body = None;
    } else if config.responses_path_re.is_match(&path) && !body.is_empty() {
        match serde_json::from_slice::<Value>(&body) {
            Ok(parsed) if parsed.is_object() => {
                let compat = compat_request(&parsed, &config);
                alias = compat.alias;
                log = Some(compat.log);

                if config.compat_log {
                    let l = log.as_ref().unwrap();
                    if !l.flattened.is_empty() || !l.stubbed.is_empty() || !l.dropped.is_empty() {
                        tracing::info!(
                            "[tool-compat] flattened=[{}] stubbed=[{}] dropped=[{}]",
                            l.flattened.join("; "),
                            l.stubbed.join(","),
                            l.dropped.join(", ")
                        );
                    }
                }

                upstream_body = Some(serde_json::to_vec(&compat.body).unwrap());
            }
            _ => {
                upstream_body = Some(body.clone());
            }
        }
    } else {
        upstream_body = Some(body.clone());
    }

    // 2. Rebuild request headers
    let hop_by_hop: HashSet<&str> = [
        "host",
        "content-length",
        "content-encoding",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "upgrade",
        "te",
        "trailer",
        "proxy-authorization",
        "accept-encoding",
    ]
    .iter()
    .cloned()
    .collect();

    let mut req_headers = warp::http::HeaderMap::new();
    for (k, v) in &headers {
        let key_lower = k.as_str().to_lowercase();
        if !hop_by_hop.contains(key_lower.as_str()) {
            req_headers.insert(k.clone(), v.clone());
        }
    }

    if !config.upstream_api_key.is_empty() {
        let value =
            warp::http::HeaderValue::from_str(&format!("Bearer {}", config.upstream_api_key))
                .unwrap_or_else(|_| {
                    warp::http::HeaderValue::from_static("Bearer invalid-header-value")
                });
        req_headers.insert(warp::http::header::AUTHORIZATION, value);
    }
    req_headers.insert(
        warp::http::header::ACCEPT_ENCODING,
        warp::http::HeaderValue::from_static("identity"),
    );

    // Forward request
    let url = format!(
        "{}{}{}",
        config.ollama_url,
        path,
        if query.is_empty() { "" } else { &query }
    );

    tracing::debug!("upstream url: {}", url);

    let mut req = client
        .request(
            warp::hyper::Method::from_bytes(method.as_str().as_bytes()).unwrap(),
            &url,
        )
        .headers(req_headers);

    if let Some(b) = upstream_body {
        req = req.body(b);
    }

    let upstream_resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Error forwarding request: {}", e);
            let resp = warp::reply::with_status(
                warp::reply::json(&json!({ "message": "Internal Server Error" })),
                warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            );
            return Ok(resp.into_response());
        }
    };

    // Strip hop-by-hop from response headers
    let resp_headers = upstream_resp.headers().clone();
    let status = upstream_resp.status();

    // 3A. Streaming SSE
    let content_type = resp_headers
        .get(warp::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if content_type.contains("text/event-stream") {
        let alias_owned = alias;
        let log_owned = log.unwrap_or_default();
        let compat_log = config.compat_log;

        // Use a fold to process SSE lines with buffer state
        let byte_stream = upstream_resp.bytes_stream();

        let sse_stream = async_stream::stream! {
            let mut buffer: Vec<u8> = Vec::new();
            let alias = alias_owned;
            let mut log = log_owned;

            futures_util::pin_mut!(byte_stream);
            while let Some(chunk_result) = byte_stream.next().await {
                match chunk_result {
                    Ok(bytes) => {
                        // Keep raw bytes so multibyte UTF-8 chars split across
                        // TCP chunks are not corrupted.
                        buffer.extend_from_slice(&bytes);
                        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buffer.drain(..=pos).collect();
                            let line = match std::str::from_utf8(&line) {
                                Ok(s) => s.trim_end_matches(['\r', '\n']).to_string(),
                                Err(_) => String::from_utf8_lossy(&line)
                                    .trim_end()
                                    .to_string(),
                            };

                            if let Some(transformed) = transform_sse_line(&line, &alias, &mut log) {
                                yield Ok::<_, std::io::Error>(Bytes::from(transformed));
                            }
                        }
                    }
                    Err(e) => {
                        yield Err(std::io::Error::other(e));
                        break;
                    }
                }
            }
            // Flush a trailing line that arrived without a final newline so it
            // gets the same compat transform as complete lines; otherwise the
            // last event is rewritten only depending on where TCP chunks split.
            if !buffer.is_empty() {
                let tail = match std::str::from_utf8(&buffer) {
                    Ok(s) => s.trim_end_matches(['\r', '\n']).to_string(),
                    Err(_) => String::from_utf8_lossy(&buffer).trim_end().to_string(),
                };
                if let Some(transformed) = transform_sse_line(&tail, &alias, &mut log) {
                    yield Ok(Bytes::from(transformed));
                }
            }
            if compat_log && log.restored > 0 {
                tracing::info!(
                    "[tool-compat] restored {} function_call name(s) (streaming)",
                    log.restored
                );
            }
        };

        let mut resp_headers_clean = resp_headers.clone();
        clean_response_headers(&mut resp_headers_clean);

        // Build response manually to set status + headers
        let mut response = warp::reply::stream(sse_stream).into_response();
        *response.status_mut() = status;
        response.headers_mut().extend(resp_headers_clean);
        response.headers_mut().insert(
            "x-proxy",
            warp::http::HeaderValue::from_static("ollama-token-api"),
        );

        return Ok(response);
    }

    // 3B. Buffered JSON
    if content_type.contains("application/json") {
        let bytes = match upstream_resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                tracing::error!("Error reading upstream response body: {}", e);
                let resp = warp::reply::with_status(
                    warp::reply::json(&json!({ "message": "Bad Gateway" })),
                    warp::http::StatusCode::BAD_GATEWAY,
                );
                return Ok(resp.into_response());
            }
        };
        let mut data: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));

        patch_usage_deep(&mut data, 0);
        if let Some(mut l) = log.take() {
            l.restored += restore_function_call_names(&mut data, &alias, 0);
            if l.restored > 0 && config.compat_log {
                tracing::info!(
                    "[tool-compat] restored {} function_call name(s)",
                    l.restored
                );
            }
        } else {
            restore_function_call_names(&mut data, &alias, 0);
        }

        let mut resp_headers_clean = resp_headers.clone();
        clean_response_headers(&mut resp_headers_clean);
        resp_headers_clean.insert(
            warp::http::header::CONTENT_TYPE,
            warp::http::HeaderValue::from_static("application/json; charset=utf-8"),
        );

        let body_bytes = serde_json::to_vec(&data).unwrap();
        let mut response = warp::reply::Response::new(body_bytes.into());
        *response.status_mut() = status;
        *response.headers_mut() = resp_headers_clean;
        return Ok(response);
    }

    // 3C. Everything else (streamed pass-through)
    let byte_stream = upstream_resp.bytes_stream();
    let passthrough = byte_stream.map(|item| item.map_err(std::io::Error::other));

    let mut resp_headers_clean = resp_headers;
    clean_response_headers(&mut resp_headers_clean);

    let mut response = warp::reply::stream(passthrough).into_response();
    *response.status_mut() = status;
    *response.headers_mut() = resp_headers_clean;
    Ok(response)
}

// Body filter that never rejects with 411: warp's built-in
// `content_length_limit` requires a `content-length` header, so GET/HEAD and
// chunked requests fail before the route runs. The limit is enforced on the
// bytes actually read, with the header used only as an early-out.
fn body_limited(limit: u64) -> impl Filter<Extract = (Bytes,), Error = warp::Rejection> + Clone {
    warp::header::optional::<u64>(warp::http::header::CONTENT_LENGTH.as_str())
        .and_then(move |declared: Option<u64>| async move {
            if declared.unwrap_or(0) > limit {
                tracing::debug!(
                    "declared content-length {} over limit",
                    declared.unwrap_or(0)
                );
                return Err(warp::reject::custom(crate::auth::PayloadTooLarge));
            }
            Ok::<(), warp::Rejection>(())
        })
        .and(warp::body::bytes())
        .and_then(move |_: (), body: Bytes| async move {
            if (body.len() as u64) > limit {
                tracing::debug!("body of {} bytes over limit", body.len());
                return Err(warp::reject::custom(crate::auth::PayloadTooLarge));
            }
            Ok::<Bytes, warp::Rejection>(body)
        })
}

fn with_config(
    config: Arc<Config>,
) -> impl Filter<Extract = (Arc<Config>,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || config.clone())
}

fn with_http_client(
    client: reqwest::Client,
) -> impl Filter<Extract = (reqwest::Client,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || client.clone())
}

pub async fn run(
    config: Arc<Config>,
    db: sea_orm::DatabaseConnection,
    http_client: reqwest::Client,
) {
    // Auth filter: extract bearer token, verify against Postgres
    let db_for_filter = db.clone();
    let config_for_filter = config.clone();

    let auth_filter = warp::any()
        .and(warp::header::optional::<String>("authorization"))
        .and_then(move |auth_header: Option<String>| {
            let db = db_for_filter.clone();
            let config = config_for_filter.clone();
            async move {
                let Some(auth_header) = auth_header else {
                    return Err(warp::reject::custom(Unauthorized));
                };
                let token = auth_header.strip_prefix("Bearer ").unwrap_or(&auth_header);
                match verify_token(token, &db, &config).await {
                    Ok(true) => Ok::<(), warp::Rejection>(()),
                    Ok(false) => Err(warp::reject::custom(Unauthorized)),
                    Err(_) => Err(warp::reject::custom(DatabaseError)),
                }
            }
        });

    // Catch-all proxy route
    let config_for_route = config.clone();
    let http_client_for_route = http_client.clone();

    let proxy_route = warp::path::full()
        // warp::query::raw() rejects with InvalidQuery when there is no query
        // string at all, so fall back to empty.
        .and(warp::query::raw().or(warp::any().map(String::new)).unify())
        .and(warp::method())
        .and(warp::header::headers_cloned())
        .and(body_limited(32 * 1024 * 1024))
        .and(with_config(config_for_route))
        .and(with_http_client(http_client_for_route))
        .and_then(
            move |full_path: warp::path::FullPath,
                  raw_query: String,
                  method: warp::hyper::Method,
                  headers: warp::http::HeaderMap,
                  body: Bytes,
                  config: Arc<Config>,
                  http_client: reqwest::Client| async move {
                // FullPath is only the path portion; the query string has to
                // come from warp::query::raw or it is dropped.
                let path = full_path.as_str().to_string();
                let query = if raw_query.is_empty() {
                    String::new()
                } else {
                    format!("?{}", raw_query)
                };

                proxy_handler(
                    method,
                    path,
                    query,
                    headers,
                    body.to_vec(),
                    config,
                    http_client,
                )
                .await
            },
        );

    // Combine: auth + proxy
    let app = warp::any()
        .and(auth_filter)
        .and(proxy_route)
        .map(|_auth: (), resp: warp::reply::Response| resp)
        .recover(handle_rejection);

    // Logging middleware
    let app = app.with(warp::log::custom(|info| {
        tracing::info!(
            "{} {} {:?} status={} duration={:?}",
            info.method(),
            info.path(),
            info.version(),
            info.status().as_u16(),
            info.elapsed()
        );
    }));

    tracing::info!("Listening on 0.0.0.0:8000");
    warp::serve(app).run(([0, 0, 0, 0], 8000)).await;
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn body_limited_accepts_under_limit_without_content_length() {
        let filter = body_limited(10);
        let bytes = warp::test::request().filter(&filter).await.unwrap();
        assert_eq!(bytes.len(), 0);

        let bytes = warp::test::request()
            .body("12345")
            .filter(&filter)
            .await
            .unwrap();
        assert_eq!(bytes.len(), 5);
    }

    #[tokio::test]
    async fn body_limited_rejects_over_limit() {
        let filter = body_limited(10);
        let err = warp::test::request()
            .body("0123456789012345")
            .filter(&filter)
            .await
            .unwrap_err();
        assert!(err.find::<crate::auth::PayloadTooLarge>().is_some());
    }
}
