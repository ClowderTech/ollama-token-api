mod auth;
mod compat;
mod config;
mod proxy;
mod sse;

use std::sync::Arc;

use config::Config;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let mongo_uri = std::env::var("MONGODB_URI").expect("MONGODB_URI not set");
    let config = Arc::new(Config::from_env());

    // MongoDB
    let client = mongodb::Client::with_uri_str(&mongo_uri)
        .await
        .expect("Failed to connect to MongoDB");
    let db = client.database("ollama");

    // HTTP client: connect timeout only, no total timeout (SSE may be long-lived)
    let http_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("Failed to build HTTP client");

    proxy::run(config, db, http_client).await;
}
