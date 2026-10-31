use std::collections::{HashMap, HashSet};
use std::env;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use mongodb::{Client, bson::doc};
use regex::Regex;
use serde_json::{Map, Value, json};
use warp::Filter;
use warp::reply::Reply;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Config {
    ollama_url: String,
    upstream_api_key: String,
    testing: bool,
    responses_path_re: Regex,
    web_search_mode: String,
    fill_tool_strict: bool,
    compat_log: bool,
}

#[derive(Debug, Clone)]
struct Alias {
    namespace: String,
    name: String,
}

#[derive(Debug, Default)]
struct CompatLog {
    flattened: Vec<String>,
    stubbed: Vec<String>,
    restored: usize,
    dropped: Vec<String>,
}

#[derive(Debug)]
struct CompatResult {
    body: Value,
    alias: HashMap<String, Alias>,
    log: CompatLog,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn is_obj(v: &Value) -> bool {
    v.is_object()
}

fn join_tool_name(ns: &str, name: &str) -> String {
    if ns.is_empty() {
        return name.to_string();
    }
    let trimmed_ns = ns.trim_end_matches('_');
    let trimmed_name = name.trim_start_matches('_');
    format!("{}__{}", trimmed_ns, trimmed_name)
}

fn remove_trailing_slash(s: &str) -> String {
    s.strip_suffix('/').unwrap_or(s).to_string()
}

// ---------------------------------------------------------------------------
// Compat: request rewrite
// ---------------------------------------------------------------------------

fn web_search_stub() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), json!("web_search"));
    m.insert("description".into(), json!("Search the web"));
    m.insert("strict".into(), json!(true));
    m.insert(
        "parameters".into(),
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query" }
            },
            "required": ["query"]
        }),
    );
    m
}

struct FlattenCtx<'a> {
    out: Vec<Value>,
    seen: HashSet<String>,
    alias: &'a mut HashMap<String, Alias>,
    log: &'a mut CompatLog,
    strip: HashSet<&'static str>,
}

fn flatten_tools(
    tools: &[Value],
    alias: &mut HashMap<String, Alias>,
    log: &mut CompatLog,
    config: &Config,
) -> Vec<Value> {
    let mut ctx = FlattenCtx {
        out: Vec::new(),
        seen: HashSet::new(),
        alias,
        log,
        strip: HashSet::from(["type", "tools", "namespace", "defer_loading", "function"]),
    };

    fn emit(ctx: &mut FlattenCtx, wire: &str, fn_obj: &Map<String, Value>, why: &str) {
        if ctx.seen.contains(wire) {
            ctx.log
                .dropped
                .push(format!("{} \"{}\" (name collision)", why, wire));
            return;
        }
        ctx.seen.insert(wire.to_string());
        let mut entry = fn_obj.clone();
        entry.insert("type".into(), json!("function"));
        ctx.out.push(Value::Object(entry));
    }

    fn walk(tool: &Value, ns: Option<&str>, depth: usize, ctx: &mut FlattenCtx, config: &Config) {
        if !is_obj(tool) || depth > 8 {
            return;
        }

        let obj = tool.as_object().unwrap();
        let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        // 1. namespace envelope -> recurse children
        if tool_type == "namespace" {
            let ns_name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(ns.unwrap_or(""))
                .to_string();
            let children: Vec<&Value> = obj
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            for child in &children {
                walk(child, Some(&ns_name), depth + 1, ctx, config);
            }
            ctx.log.flattened.push(format!(
                "namespace \"{}\" -> {} child tool(s)",
                ns_name,
                children.len()
            ));
            return;
        }

        // 2. web_search -> synthesize stub
        if tool_type == "web_search" {
            if config.web_search_mode == "drop" {
                ctx.log.dropped.push("web_search (drop)".into());
                return;
            }
            if !ctx.seen.contains("web_search") {
                let stub = web_search_stub();
                emit(ctx, "web_search", &stub, "web_search");
                ctx.log.stubbed.push("web_search".into());
            }
            return;
        }

        // 3. plain function tool
        let has_name = obj.get("name").and_then(|v| v.as_str()).is_some();
        let has_params = obj.contains_key("parameters");
        let has_fn = obj.get("function").is_some_and(is_obj);

        if tool_type == "function" || (has_name && (has_params || has_fn)) || has_fn {
            let inner = obj.get("function").filter(|v| is_obj(v));
            let inner = inner.and_then(|v| v.as_object());

            // Drill down double-nesting
            let inner = if let Some(i) = inner {
                if i.get("function").is_some_and(is_obj) {
                    i.get("function").and_then(|v| v.as_object())
                } else {
                    Some(i)
                }
            } else {
                None
            };

            let mut fn_obj: Map<String, Value> = inner.cloned().unwrap_or_default();

            // Copy non-stripped keys from the outer tool
            for (k, v) in obj {
                if !ctx.strip.contains(k.as_str()) {
                    fn_obj.insert(k.clone(), v.clone());
                }
            }

            // Hard guarantee against double-nesting
            fn_obj.remove("function");
            fn_obj.remove("type");

            let raw = fn_obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if raw.is_empty() {
                ctx.log.dropped.push("function tool with no name".into());
                return;
            }

            let wire = match ns {
                Some(prefix) if !prefix.is_empty() => join_tool_name(prefix, &raw),
                _ => raw.clone(),
            };

            fn_obj.insert("name".into(), json!(wire));

            if config.fill_tool_strict && !fn_obj.contains_key("strict") {
                fn_obj.insert("strict".into(), json!(true));
            }

            emit(ctx, &wire, &fn_obj, "function");

            if let Some(prefix) = ns.filter(|p| !p.is_empty()) {
                ctx.alias.insert(
                    wire.clone(),
                    Alias {
                        namespace: prefix.to_string(),
                        name: raw,
                    },
                );
            }
            return;
        }

        // 4. everything else
        if !tool_type.is_empty() {
            ctx.log.dropped.push(format!("type \"{}\"", tool_type));
        }
    }

    for tool in tools {
        walk(tool, None, 0, &mut ctx, config);
    }
    ctx.out
}

fn reverse_index(
    alias: &HashMap<String, Alias>,
) -> (HashMap<String, String>, HashMap<String, Option<String>>) {
    let mut by_ns_name: HashMap<String, String> = HashMap::new();
    let mut by_name: HashMap<String, Option<String>> = HashMap::new();

    for (wire, entry) in alias {
        let key = format!("{}\x00{}", entry.namespace, entry.name);
        by_ns_name.insert(key, wire.clone());

        let existing = by_name.get(&entry.name);
        match existing {
            None => {
                by_name.insert(entry.name.clone(), Some(wire.clone()));
            }
            Some(Some(_)) => {
                by_name.insert(entry.name.clone(), None); // collision -> ambiguous
            }
            Some(None) => {}
        }
    }
    (by_ns_name, by_name)
}

fn rewrite_input(node: &mut Value, alias: &HashMap<String, Alias>, depth: usize) {
    if depth > 12 || alias.is_empty() {
        return;
    }

    if let Some(arr) = node.as_array_mut() {
        for item in arr.iter_mut() {
            rewrite_input(item, alias, depth + 1);
        }
        return;
    }

    if !is_obj(node) {
        return;
    }

    let obj = node.as_object_mut().unwrap();

    let type_str = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

    if type_str == "function_call"
        && let Some(name) = obj.get("name").and_then(|v| v.as_str())
    {
        let name = name.to_string();
        let (by_ns_name, by_name) = reverse_index(alias);

        let ns_raw = obj.get("namespace").and_then(|v| v.as_str());
        let ns = ns_raw.filter(|s| !s.is_empty() && *s != "functions");

        let joined = if let Some(prefix) = ns {
            join_tool_name(prefix, &name)
        } else {
            name.clone()
        };

        let wire: Option<String> = if let Some(prefix) = ns {
            let key = format!("{}\x00{}", prefix, name);
            by_ns_name.get(&key).cloned().or_else(|| {
                if alias.contains_key(&joined) {
                    Some(joined.clone())
                } else {
                    None
                }
            })
        } else {
            by_name.get(&name).cloned().flatten().or_else(|| {
                if alias.contains_key(&name) {
                    Some(name.clone())
                } else {
                    None
                }
            })
        };

        if let Some(w) = wire {
            obj.insert("name".into(), json!(w));
            obj.remove("namespace");
        }
        return;
    }

    // Recurse into all values
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            rewrite_input(v, alias, depth + 1);
        }
    }
}

fn remap_tool_choice(
    choice: &Value,
    alias: &HashMap<String, Alias>,
    _log: &mut CompatLog,
) -> Value {
    if alias.is_empty() || choice.is_null() {
        return choice.clone();
    }

    // String choice
    if let Some(s) = choice.as_str() {
        if s == "auto" || s == "none" || s == "required" {
            return choice.clone();
        }
        let (_, by_name) = reverse_index(alias);
        let wire = by_name.get(s).cloned().flatten().or_else(|| {
            if alias.contains_key(s) {
                Some(s.to_string())
            } else {
                None
            }
        });

        if let Some(w) = wire {
            return json!(w);
        }
        return choice.clone();
    }

    if !is_obj(choice) {
        return choice.clone();
    }

    let obj = choice.as_object().unwrap();
    let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let inner = obj
        .get("function")
        .filter(|v| is_obj(v))
        .and_then(|v| v.as_object());
    let raw = obj
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| inner.and_then(|i| i.get("name")).and_then(|v| v.as_str()))
        .unwrap_or("");

    if tool_type == "function" && !raw.is_empty() {
        let (by_ns_name, by_name) = reverse_index(alias);
        let ns = obj.get("namespace").and_then(|v| v.as_str());

        let wire: Option<String> = ns
            .and_then(|prefix| {
                let key = format!("{}\x00{}", prefix, raw);
                by_ns_name.get(&key).cloned()
            })
            .or_else(|| {
                if alias.contains_key(raw) {
                    Some(raw.to_string())
                } else {
                    None
                }
            })
            .or_else(|| by_name.get(raw).cloned().flatten());

        if let Some(w) = wire {
            let mut out = obj.clone();
            out.insert("type".into(), json!("function"));
            out.insert("name".into(), json!(&w));
            out.remove("namespace");
            if let Some(inner_obj) = inner {
                let mut fi = inner_obj.clone();
                fi.insert("name".into(), json!(&w));
                out.insert("function".into(), Value::Object(fi));
            }
            return Value::Object(out);
        }
        return choice.clone();
    }

    choice.clone()
}

fn hoist_system_messages(body: &mut Value) {
    let target_key = if body.get("input").and_then(|v| v.as_array()).is_some() {
        "input"
    } else if body.get("messages").and_then(|v| v.as_array()).is_some() {
        "messages"
    } else {
        return;
    };

    let target = body
        .as_object_mut()
        .and_then(|o| o.get_mut(target_key))
        .and_then(|v| v.as_array_mut());

    let target = match target {
        Some(t) => t,
        None => return,
    };

    let mut system_msgs = Vec::new();
    let mut other_msgs = Vec::new();

    for msg in target.iter() {
        let role = msg.get("role").and_then(|v| v.as_str());
        if role == Some("system") || role == Some("developer") {
            system_msgs.push(msg.clone());
        } else {
            other_msgs.push(msg.clone());
        }
    }

    if !system_msgs.is_empty() {
        target.clear();
        target.extend(system_msgs);
        target.extend(other_msgs);
    }
}

fn compat_request(body: &Value, config: &Config) -> CompatResult {
    let mut alias = HashMap::new();
    let mut log = CompatLog::default();
    let mut out = body.as_object().cloned().unwrap_or_default();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array())
        && !tools.is_empty()
    {
        let flat = flatten_tools(tools, &mut alias, &mut log, config);
        if flat.is_empty() {
            out.remove("tools");
        } else {
            out.insert("tools".into(), Value::Array(flat));
        }
    }

    if !alias.is_empty()
        && let Some(input) = out.get_mut("input")
    {
        rewrite_input(input, &alias, 0);
    }

    if out.contains_key("tool_choice") {
        let tc = out["tool_choice"].clone();
        let remapped = remap_tool_choice(&tc, &alias, &mut log);
        out.insert("tool_choice".into(), remapped);
    }

    // Hoist system messages
    let mut out_val = Value::Object(out);
    hoist_system_messages(&mut out_val);

    CompatResult {
        body: out_val,
        alias,
        log,
    }
}

// ---------------------------------------------------------------------------
// Compat: response restore
// ---------------------------------------------------------------------------

fn restore_function_call_names(
    node: &mut Value,
    alias: &HashMap<String, Alias>,
    depth: usize,
) -> usize {
    if alias.is_empty() || depth > 12 {
        return 0;
    }

    if let Some(arr) = node.as_array_mut() {
        let mut n = 0;
        for item in arr.iter_mut() {
            n += restore_function_call_names(item, alias, depth + 1);
        }
        return n;
    }

    if !is_obj(node) {
        return 0;
    }

    let obj = node.as_object_mut().unwrap();
    let mut n = 0;

    let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let call_like = tool_type == "function_call"
        || tool_type.starts_with("response.function_call")
        || obj.contains_key("arguments")
        || obj.contains_key("call_id")
        || obj.contains_key("item_id");

    let mut restored_name: Option<String> = None;

    if call_like
        && let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(String::from)
        && let Some(hit) = alias.get(&name)
    {
        obj.insert("name".into(), json!(hit.name.clone()));
        obj.insert("namespace".into(), json!(hit.namespace.clone()));
        restored_name = Some(hit.name.clone());
        n += 1;
    }

    if let Some(fn_obj) = obj.get("function").filter(|v| is_obj(v)).cloned()
        && let Some(fn_name) = fn_obj.get("name").and_then(|v| v.as_str())
        && let Some(hit) = alias.get(fn_name)
        && restored_name.as_deref() != Some(hit.name.as_str())
    {
        let mut new_fn = fn_obj.as_object().unwrap().clone();
        new_fn.insert("name".into(), json!(hit.name));
        obj.insert("function".into(), Value::Object(new_fn));
        obj.insert("namespace".into(), json!(hit.namespace));
        n += 1;
    }

    // Recurse into all values
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            n += restore_function_call_names(v, alias, depth + 1);
        }
    }
    n
}

fn patch_usage_deep(node: &mut Value, depth: usize) {
    if depth > 12 {
        return;
    }

    if let Some(arr) = node.as_array_mut() {
        for item in arr.iter_mut() {
            patch_usage_deep(item, depth + 1);
        }
        return;
    }

    if !is_obj(node) {
        return;
    }

    let obj = node.as_object_mut().unwrap();

    let looks_like_usage = (obj.contains_key("input_tokens") || obj.contains_key("prompt_tokens"))
        && (obj.contains_key("output_tokens") || obj.contains_key("completion_tokens"));

    if looks_like_usage
        && obj
            .get("output_tokens_details")
            .map(|v| v.is_null())
            .unwrap_or(true)
    {
        let legacy = obj.get("output_token_details").filter(|v| is_obj(v));
        let r = legacy
            .and_then(|v| v.get("reasoning_tokens"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        obj.insert(
            "output_tokens_details".into(),
            json!({ "reasoning_tokens": r }),
        );
    }

    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            patch_usage_deep(v, depth + 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming SSE transform
// ---------------------------------------------------------------------------

fn transform_sse_line(
    line: &str,
    alias: &HashMap<String, Alias>,
    log: &mut CompatLog,
) -> Option<String> {
    let is_data = line.starts_with("data:") && !line.starts_with("data: [DONE]");
    if !is_data {
        return Some(format!("{}\n", line));
    }

    let payload = line
        .strip_prefix("data: ")
        .or_else(|| line.strip_prefix("data:"))
        .expect("is_data guarantees a data: prefix");

    match serde_json::from_str::<Value>(payload) {
        Ok(mut data) => {
            patch_usage_deep(&mut data, 0);
            log.restored += restore_function_call_names(&mut data, alias, 0);
            Some(format!("data: {}\n", serde_json::to_string(&data).unwrap()))
        }
        Err(_) => Some(format!("{}\n", line)),
    }
}

// ---------------------------------------------------------------------------
// Proxy handler
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Auth filter
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Unauthorized;

impl warp::reject::Reject for Unauthorized {}

#[derive(Debug)]
struct DatabaseError;

impl warp::reject::Reject for DatabaseError {}

#[derive(Debug)]
struct PayloadTooLarge;

impl warp::reject::Reject for PayloadTooLarge {}

// warp renders custom rejections as a bare 500 "Unhandled rejection" unless a
// recover filter turns them into the intended status/body.
fn json_error(status: warp::http::StatusCode, message: &str) -> warp::reply::Response {
    warp::reply::with_status(
        warp::reply::json(&json!({ "error": { "message": message } })),
        status,
    )
    .into_response()
}

async fn handle_rejection(
    err: warp::Rejection,
) -> Result<warp::reply::Response, std::convert::Infallible> {
    if err.find::<Unauthorized>().is_some() {
        return Ok(json_error(
            warp::http::StatusCode::UNAUTHORIZED,
            "Unauthorized",
        ));
    }
    if err.find::<PayloadTooLarge>().is_some() {
        return Ok(json_error(
            warp::http::StatusCode::PAYLOAD_TOO_LARGE,
            "Payload Too Large",
        ));
    }
    if err.find::<DatabaseError>().is_some() {
        return Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
        ));
    }
    if err.is_not_found() {
        return Ok(json_error(warp::http::StatusCode::NOT_FOUND, "Not Found"));
    }
    tracing::error!("unhandled rejection: {:?}", err);
    Ok(json_error(
        warp::http::StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
    ))
}

async fn verify_token(
    token: &str,
    db: &mongodb::Database,
    config: &Config,
) -> Result<bool, mongodb::error::Error> {
    if config.testing && token == "testing" {
        return Ok(true);
    }
    let collection = db.collection::<mongodb::bson::Document>("tokens");
    match collection.find_one(doc! { "token": token }).await {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(e) => {
            tracing::error!("MongoDB error verifying token: {}", e);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Config
    let mongo_uri = env::var("MONGODB_URI").expect("MONGODB_URI not set");
    let ollama_url = remove_trailing_slash(&env::var("OLLAMA_URL").expect("OLLAMA_URL not set"));
    let upstream_api_key = env::var("UPSTREAM_API_KEY").unwrap_or_default();
    // TESTING=0/false/empty disables the bypass; any other value enables it.
    let testing = env::var("TESTING")
        .map(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    let responses_path_re = Regex::new(
        &env::var("RESPONSES_PATH_RE").unwrap_or_else(|_| "/v1/responses/?$".to_string()),
    )
    .unwrap();
    let web_search_mode = env::var("CODEX_WEB_SEARCH")
        .unwrap_or_else(|_| "stub".to_string())
        .to_lowercase();
    let fill_tool_strict =
        env::var("TOOL_STRICT").unwrap_or_else(|_| "fill".to_string()) != "leave";
    let compat_log = env::var("TOOL_COMPAT_LOG").unwrap_or_else(|_| "1".to_string()) != "0";

    let config = Arc::new(Config {
        ollama_url,
        upstream_api_key,
        testing,
        responses_path_re,
        web_search_mode,
        fill_tool_strict,
        compat_log,
    });

    // MongoDB
    let client = Client::with_uri_str(&mongo_uri)
        .await
        .expect("Failed to connect to MongoDB");
    let db = client.database("ollama");

    // HTTP client: connect timeout only, no total timeout (SSE may be long-lived)
    let http_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("Failed to build HTTP client");

    // Auth filter: extract bearer token, verify against MongoDB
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
                return Err(warp::reject::custom(PayloadTooLarge));
            }
            Ok::<(), warp::Rejection>(())
        })
        .and(warp::body::bytes())
        .and_then(move |_: (), body: Bytes| async move {
            if (body.len() as u64) > limit {
                tracing::debug!("body of {} bytes over limit", body.len());
                return Err(warp::reject::custom(PayloadTooLarge));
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            ollama_url: "http://localhost:11434".into(),
            upstream_api_key: String::new(),
            testing: false,
            responses_path_re: Regex::new("/v1/responses/?$").unwrap(),
            web_search_mode: "stub".into(),
            fill_tool_strict: true,
            compat_log: true,
        }
    }

    fn alias_a_x() -> HashMap<String, Alias> {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias
    }

    fn flatten_json(
        tools: &Value,
        config: &Config,
    ) -> (Vec<Value>, HashMap<String, Alias>, CompatLog) {
        let mut alias = HashMap::new();
        let mut log = CompatLog::default();
        let out = flatten_tools(tools.as_array().unwrap(), &mut alias, &mut log, config);
        (out, alias, log)
    }

    // -- helpers --------------------------------------------------------------

    #[test]
    fn join_tool_name_prefixes_and_trims_underscores() {
        assert_eq!(join_tool_name("web", "search"), "web__search");
        assert_eq!(join_tool_name("", "search"), "search");
        assert_eq!(join_tool_name("web_", "_search"), "web__search");
    }

    #[test]
    fn remove_trailing_slash_only_at_end() {
        assert_eq!(remove_trailing_slash("http://x/"), "http://x");
        assert_eq!(remove_trailing_slash("http://x"), "http://x");
        assert_eq!(remove_trailing_slash("http://x/y/"), "http://x/y");
    }

    #[test]
    fn default_responses_path_regex_shape() {
        let re = Regex::new("/v1/responses/?$").unwrap();
        assert!(re.is_match("/v1/responses"));
        assert!(re.is_match("/v1/responses/"));
        assert!(!re.is_match("/v1/chat/completions"));
        assert!(!re.is_match("/v1/responses/stream"));
    }

    // -- flatten_tools --------------------------------------------------------

    #[test]
    fn flatten_namespace_prefixes_children_and_records_alias() {
        let tools = json!([
            {
                "type": "namespace",
                "name": "web",
                "tools": [
                    { "type": "function", "name": "search",
                      "parameters": { "type": "object", "properties": {} } }
                ]
            }
        ]);
        let (out, alias, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("web__search"));
        assert_eq!(out[0]["type"], json!("function"));
        assert_eq!(out[0]["strict"], json!(true));
        let a = alias.get("web__search").unwrap();
        assert_eq!(a.namespace, "web");
        assert_eq!(a.name, "search");
        assert_eq!(
            log.flattened.join("; "),
            "namespace \"web\" -> 1 child tool(s)"
        );
    }

    #[test]
    fn flatten_chat_style_and_double_nested_function_are_unwrapped() {
        let tools = json!([
            { "type": "function", "function": { "name": "a", "parameters": {} } },
            { "type": "function", "function": { "function": { "name": "b", "parameters": {} } } }
        ]);
        let (out, alias, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], json!("a"));
        assert!(out[0].get("function").is_none());
        assert_eq!(out[1]["name"], json!("b"));
        assert!(out[1].get("function").is_none());
        assert_eq!(out[0]["strict"], json!(true));
        assert!(alias.is_empty());
    }

    #[test]
    fn flatten_typeless_tool_strips_defer_loading() {
        let tools = json!([{ "name": "x", "parameters": {}, "defer_loading": true }]);
        let (out, _, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("x"));
        assert!(out[0].get("defer_loading").is_none());
    }

    #[test]
    fn web_search_is_stubbed_once() {
        let tools = json!([{ "type": "web_search" }, { "type": "web_search" }]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("web_search"));
        assert_eq!(out[0]["type"], json!("function"));
        assert_eq!(out[0]["strict"], json!(true));
        assert_eq!(
            out[0]["parameters"]["properties"]["query"]["type"],
            json!("string")
        );
        assert_eq!(log.stubbed.join(","), "web_search");
        assert!(log.dropped.is_empty());
    }

    #[test]
    fn web_search_dropped_in_drop_mode() {
        let mut config = cfg();
        config.web_search_mode = "drop".into();
        let tools = json!([{ "type": "web_search" }]);
        let (out, _, log) = flatten_json(&tools, &config);
        assert!(out.is_empty());
        assert_eq!(log.dropped.join(","), "web_search (drop)");
    }

    #[test]
    fn duplicate_wire_name_drops_second_tool() {
        let tools = json!([
            { "name": "dup", "parameters": {} },
            { "name": "dup", "parameters": {} }
        ]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(log.dropped.len(), 1);
        assert!(log.dropped[0].contains("name collision"));
    }

    #[test]
    fn nameless_function_and_unknown_type_are_dropped() {
        let tools = json!([
            { "type": "function", "parameters": {} },
            { "type": "custom_tool", "name": "x" }
        ]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert!(out.is_empty());
        assert_eq!(
            log.dropped.join("; "),
            "function tool with no name; type \"custom_tool\""
        );
    }

    #[test]
    fn strict_is_filled_only_when_enabled_and_absent() {
        let tools = json!([
            { "name": "x", "parameters": {} },
            { "name": "y", "parameters": {}, "strict": false }
        ]);

        let (out, _, _) = flatten_json(&tools, &cfg());
        assert_eq!(out[0]["strict"], json!(true));
        assert_eq!(out[1]["strict"], json!(false));

        let mut config = cfg();
        config.fill_tool_strict = false;
        let (out, _, _) = flatten_json(&tools, &config);
        assert!(out[0].get("strict").is_none());
        assert_eq!(out[1]["strict"], json!(false));
    }

    #[test]
    fn nested_namespace_prefixes_with_innermost_name() {
        let tools = json!([
            { "type": "namespace", "name": "a", "tools": [
                { "type": "namespace", "name": "b", "tools": [
                    { "name": "x", "parameters": {} }
                ]}
            ]}
        ]);
        let (out, alias, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("b__x"));
        let a = alias.get("b__x").unwrap();
        assert_eq!(a.namespace, "b");
        assert_eq!(a.name, "x");
        assert_eq!(log.flattened.len(), 2);
    }

    #[test]
    fn unnamed_namespace_leaves_child_names_unprefixed() {
        let tools = json!([{ "type": "namespace", "tools": [{ "name": "x", "parameters": {} }] }]);
        let (out, alias, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("x"));
        assert!(alias.is_empty());
    }

    // -- reverse_index --------------------------------------------------------

    #[test]
    fn reverse_index_flags_ambiguous_bare_names() {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "b__x".into(),
            Alias {
                namespace: "b".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "a__y".into(),
            Alias {
                namespace: "a".into(),
                name: "y".into(),
            },
        );
        let (by_ns_name, by_name) = reverse_index(&alias);
        assert_eq!(by_ns_name.get("a\x00x").unwrap(), "a__x");
        assert_eq!(by_name.get("x"), Some(&None));
        assert_eq!(by_name.get("y").and_then(|v| v.as_deref()), Some("a__y"));
    }

    // -- rewrite_input --------------------------------------------------------

    #[test]
    fn rewrite_input_joins_matching_namespace() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "function_call", "name": "x", "namespace": "a", "arguments": "{}" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("a__x"));
        assert!(input[0].get("namespace").is_none());
        assert_eq!(input[0]["arguments"], json!("{}"));
    }

    #[test]
    fn rewrite_input_resolves_bare_name_and_functions_namespace() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "function_call", "name": "x" },
            { "type": "function_call", "name": "x", "namespace": "functions" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("a__x"));
        assert_eq!(input[1]["name"], json!("a__x"));
        assert!(input[1].get("namespace").is_none());
    }

    #[test]
    fn rewrite_input_leaves_ambiguous_or_unknown_names_alone() {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "b__x".into(),
            Alias {
                namespace: "b".into(),
                name: "x".into(),
            },
        );
        let mut input = json!([
            { "type": "function_call", "name": "x" },
            { "type": "function_call", "name": "x", "namespace": "zzz" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("x"));
        assert!(input[0].get("namespace").is_none());
        assert_eq!(input[1]["name"], json!("x"));
        assert_eq!(input[1]["namespace"], json!("zzz"));
    }

    #[test]
    fn rewrite_input_recurses_into_nested_content() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "message", "role": "user",
              "content": [{ "type": "input_text", "text": "hi" }] },
            { "type": "function_call", "name": "x", "namespace": "a" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["content"][0]["text"], json!("hi"));
        assert_eq!(input[1]["name"], json!("a__x"));
    }

    #[test]
    fn rewrite_input_is_noop_without_alias() {
        let mut input = json!([{ "type": "function_call", "name": "x", "namespace": "a" }]);
        rewrite_input(&mut input, &HashMap::new(), 0);
        assert_eq!(input[0]["name"], json!("x"));
        assert_eq!(input[0]["namespace"], json!("a"));
    }

    // -- remap_tool_choice ----------------------------------------------------

    #[test]
    fn remap_tool_choice_string_forms() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        assert_eq!(
            remap_tool_choice(&json!("auto"), &alias, &mut log),
            json!("auto")
        );
        assert_eq!(
            remap_tool_choice(&json!("x"), &alias, &mut log),
            json!("a__x")
        );
        assert_eq!(
            remap_tool_choice(&json!("nope"), &alias, &mut log),
            json!("nope")
        );
        assert_eq!(
            remap_tool_choice(&json!("x"), &HashMap::new(), &mut log),
            json!("x")
        );
    }

    #[test]
    fn remap_tool_choice_object_with_namespace() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "name": "x", "namespace": "a" });
        let out = remap_tool_choice(&choice, &alias, &mut log);
        assert_eq!(out["name"], json!("a__x"));
        assert_eq!(out["type"], json!("function"));
        assert!(out.get("namespace").is_none());
    }

    #[test]
    fn remap_tool_choice_object_with_function_member() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "function": { "name": "x" } });
        let out = remap_tool_choice(&choice, &alias, &mut log);
        assert_eq!(out["name"], json!("a__x"));
        assert_eq!(out["function"]["name"], json!("a__x"));
    }

    #[test]
    fn remap_tool_choice_passthrough_when_unmatched() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "name": "nope" });
        assert_eq!(remap_tool_choice(&choice, &alias, &mut log), choice);
    }

    // -- hoist_system_messages --------------------------------------------------

    #[test]
    fn hoist_moves_system_and_developer_to_front() {
        let mut body = json!({
            "input": [
                { "role": "user", "content": "hi" },
                { "role": "system", "content": "s1" },
                { "role": "assistant", "content": "yo" },
                { "role": "developer", "content": "s2" }
            ]
        });
        hoist_system_messages(&mut body);
        let roles: Vec<&str> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "developer", "user", "assistant"]);
    }

    #[test]
    fn hoist_prefers_input_and_leaves_messages_untouched() {
        let mut body = json!({
            "input": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ],
            "messages": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ]
        });
        hoist_system_messages(&mut body);
        assert_eq!(body["input"][0]["role"], json!("system"));
        assert_eq!(body["messages"][0]["role"], json!("user"));
    }

    #[test]
    fn hoist_applies_to_messages_when_no_input() {
        let mut body = json!({
            "messages": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ]
        });
        hoist_system_messages(&mut body);
        assert_eq!(body["messages"][0]["role"], json!("system"));
    }

    #[test]
    fn hoist_noop_without_target_or_system_role() {
        let mut body = json!({ "model": "m" });
        hoist_system_messages(&mut body);
        assert_eq!(body["model"], json!("m"));

        let mut body = json!({ "input": [{ "role": "user", "content": "a" }] });
        hoist_system_messages(&mut body);
        assert_eq!(body["input"][0]["role"], json!("user"));
    }

    // -- compat_request ---------------------------------------------------------

    #[test]
    fn compat_request_end_to_end() {
        let body = json!({
            "model": "m",
            "input": [
                { "type": "message", "role": "user", "content": "hi" },
                { "type": "function_call", "name": "search", "namespace": "web", "arguments": "{}" },
                { "role": "system", "content": "instructions" }
            ],
            "tool_choice": "search",
            "tools": [
                { "type": "namespace", "name": "web", "tools": [
                    { "name": "search",
                      "parameters": { "type": "object", "properties": { "q": { "type": "string" } } } }
                ]}
            ]
        });
        let r = compat_request(&body, &cfg());
        let tools = r.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], json!("web__search"));
        assert_eq!(r.body["input"][0]["role"], json!("system"));
        assert_eq!(r.body["input"][1]["type"], json!("message"));
        assert_eq!(r.body["input"][2]["name"], json!("web__search"));
        assert!(r.body["input"][2].get("namespace").is_none());
        assert_eq!(r.body["tool_choice"], json!("web__search"));
        assert!(r.alias.contains_key("web__search"));
    }

    #[test]
    fn compat_request_removes_tools_key_when_everything_dropped() {
        let body = json!({ "input": [], "tools": [{ "type": "custom_tool" }] });
        let r = compat_request(&body, &cfg());
        assert!(r.body.get("tools").is_none());
        assert_eq!(r.log.dropped.join(","), "type \"custom_tool\"");
    }

    // -- restore_function_call_names ---------------------------------------------

    #[test]
    fn restore_function_call_name_and_namespace() {
        let alias = alias_a_x();
        let mut node = json!({ "type": "function_call", "name": "a__x", "arguments": "{}" });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["name"], json!("x"));
        assert_eq!(node["namespace"], json!("a"));
    }

    #[test]
    fn restore_nested_output_items() {
        let alias = alias_a_x();
        let mut node = json!({
            "output": [
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "hi" }] },
                { "type": "response.function_call_arguments.done", "item_id": "fc1", "name": "a__x" }
            ]
        });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["output"][1]["name"], json!("x"));
        assert_eq!(node["output"][1]["namespace"], json!("a"));
    }

    #[test]
    fn restore_skips_function_member_when_outer_already_restored() {
        let alias = alias_a_x();
        let mut node =
            json!({ "type": "function_call", "name": "a__x", "function": { "name": "a__x" } });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["name"], json!("x"));
        assert_eq!(node["function"]["name"], json!("a__x"));
    }

    #[test]
    fn restore_function_member_when_outer_is_not_call_like() {
        let alias = alias_a_x();
        let mut node = json!({ "id": "call1", "function": { "name": "a__x" } });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["function"]["name"], json!("x"));
        assert_eq!(node["namespace"], json!("a"));
    }

    #[test]
    fn restore_is_noop_without_alias() {
        let mut node = json!({ "type": "function_call", "name": "a__x" });
        assert_eq!(
            restore_function_call_names(&mut node, &HashMap::new(), 0),
            0
        );
        assert_eq!(node["name"], json!("a__x"));
    }

    // -- patch_usage_deep ---------------------------------------------------------

    #[test]
    fn patch_usage_adds_default_reasoning_details() {
        let mut u = json!({ "input_tokens": 5, "output_tokens": 2 });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(0));
    }

    #[test]
    fn patch_usage_maps_legacy_token_details() {
        let mut u = json!({
            "prompt_tokens": 5,
            "completion_tokens": 2,
            "output_token_details": { "reasoning_tokens": 7 }
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(7));
    }

    #[test]
    fn patch_usage_keeps_existing_and_replaces_null_details() {
        let mut u = json!({
            "input_tokens": 5,
            "output_tokens": 2,
            "output_tokens_details": { "reasoning_tokens": 3 }
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(3));

        let mut u = json!({
            "input_tokens": 5,
            "output_tokens": 2,
            "output_token_details": { "reasoning_tokens": 4 },
            "output_tokens_details": null
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(4));
    }

    #[test]
    fn patch_usage_skips_non_usage_objects() {
        let mut u = json!({ "input_tokens": 5, "foo": 1 });
        patch_usage_deep(&mut u, 0);
        assert!(u.get("output_tokens_details").is_none());
    }

    #[test]
    fn patch_usage_recurses_into_nested_objects() {
        let mut v = json!({ "response": { "usage": { "input_tokens": 1, "output_tokens": 1 } } });
        patch_usage_deep(&mut v, 0);
        assert_eq!(
            v["response"]["usage"]["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
    }

    // -- transform_sse_line --------------------------------------------------------

    #[test]
    fn sse_non_data_lines_pass_through() {
        let alias = HashMap::new();
        let mut log = CompatLog::default();
        assert_eq!(
            transform_sse_line("event: response.created", &alias, &mut log).as_deref(),
            Some("event: response.created\n")
        );
        assert_eq!(
            transform_sse_line("", &alias, &mut log).as_deref(),
            Some("\n")
        );
        assert_eq!(
            transform_sse_line("data: [DONE]", &alias, &mut log).as_deref(),
            Some("data: [DONE]\n")
        );
        assert_eq!(
            transform_sse_line("data: not-json", &alias, &mut log).as_deref(),
            Some("data: not-json\n")
        );
    }

    #[test]
    fn sse_data_line_is_patched_and_restored() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let line = "data: {\"type\":\"response.output_item.added\",\
                    \"item\":{\"type\":\"function_call\",\"name\":\"a__x\"},\
                    \"usage\":{\"input_tokens\":1,\"output_tokens\":1}}";
        let out = transform_sse_line(line, &alias, &mut log).unwrap();
        assert!(out.starts_with("data: "));
        let parsed: Value = serde_json::from_str(&out[6..]).unwrap();
        assert_eq!(parsed["item"]["name"], json!("x"));
        assert_eq!(parsed["item"]["namespace"], json!("a"));
        assert_eq!(
            parsed["usage"]["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
        assert_eq!(log.restored, 1);
    }

    #[test]
    fn sse_data_without_space_after_colon_is_parsed() {
        let mut log = CompatLog::default();
        let out = transform_sse_line(
            "data:{\"input_tokens\":1,\"output_tokens\":1}",
            &HashMap::new(),
            &mut log,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out[6..]).unwrap();
        assert_eq!(
            parsed["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
    }

    // -- rejection mapping -----------------------------------------------------------

    async fn rejection_outcome(err: warp::Rejection) -> (u16, Value) {
        let resp = handle_rejection(err).await.unwrap();
        let status = resp.status().as_u16();
        use http_body_util::BodyExt;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn rejections_map_to_intended_status_and_body() {
        let (status, body) = rejection_outcome(warp::reject::custom(Unauthorized)).await;
        assert_eq!(status, 401);
        assert_eq!(body["error"]["message"], json!("Unauthorized"));

        let (status, body) = rejection_outcome(warp::reject::custom(PayloadTooLarge)).await;
        assert_eq!(status, 413);
        assert_eq!(body["error"]["message"], json!("Payload Too Large"));

        let (status, body) = rejection_outcome(warp::reject::custom(DatabaseError)).await;
        assert_eq!(status, 500);
        assert_eq!(body["error"]["message"], json!("Internal Server Error"));

        let (status, _) = rejection_outcome(warp::reject::not_found()).await;
        assert_eq!(status, 404);
    }

    // -- body_limited -----------------------------------------------------------------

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
        assert!(err.find::<PayloadTooLarge>().is_some());
    }

    // -- verify_token testing bypass ----------------------------------------------------

    #[tokio::test]
    async fn verify_token_bypasses_db_for_testing_token() {
        // URI parsing is offline (driver connects lazily); the testing branch must
        // return before any collection access, so this passes without a MongoDB.
        let client = mongodb::Client::with_uri_str("mongodb://127.0.0.1:9")
            .await
            .unwrap();
        let db = client.database("test");
        let mut config = cfg();
        config.testing = true;
        assert!(verify_token("testing", &db, &config).await.unwrap());
    }
}
