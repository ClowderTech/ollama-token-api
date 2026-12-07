use serde_json::json;
use warp::reject::Reject;
use warp::reply::Reply;

use crate::Config;

#[derive(Debug)]
pub struct Unauthorized;

impl Reject for Unauthorized {}

#[derive(Debug)]
pub struct DatabaseError;

impl Reject for DatabaseError {}

#[derive(Debug)]
pub struct PayloadTooLarge;

impl Reject for PayloadTooLarge {}

// warp renders custom rejections as a bare 500 "Unhandled rejection" unless a
// recover filter turns them into the intended status/body.
fn json_error(status: warp::http::StatusCode, message: &str) -> warp::reply::Response {
    warp::reply::with_status(
        warp::reply::json(&json!({ "error": { "message": message } })),
        status,
    )
    .into_response()
}

pub async fn handle_rejection(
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

pub async fn verify_token(
    token: &str,
    db: &mongodb::Database,
    config: &Config,
) -> Result<bool, mongodb::error::Error> {
    if config.testing && token == "testing" {
        return Ok(true);
    }
    let collection = db.collection::<mongodb::bson::Document>("tokens");
    match collection
        .find_one(mongodb::bson::doc! { "token": token })
        .await
    {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(e) => {
            tracing::error!("MongoDB error verifying token: {}", e);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    use serde_json::Value;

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
