mod auth;
mod cli;
mod compat;
mod config;
mod db;
mod proxy;
mod sse;

use std::sync::Arc;

use config::Config;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let token_mode = args.first().map(String::as_str) == Some("token");

    if token_mode {
        // Keep stdout clean for command output; diagnostics go to stderr.
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_max_level(tracing::Level::WARN)
            .init();
    } else {
        tracing_subscriber::fmt::init();
    }

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL not set");

    if token_mode {
        let db = db::connect(&database_url)
            .await
            .expect("Failed to connect to Postgres");

        db::sync_schema(&db)
            .await
            .expect("Failed to sync database schema");

        if let Err(e) = cli::token_command(&args[1..], &db).await {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let config = Arc::new(Config::from_env());

    let db = db::connect(&database_url)
        .await
        .expect("Failed to connect to Postgres");

    db::sync_schema(&db)
        .await
        .expect("Failed to sync database schema");

    // HTTP client: connect timeout only, no total timeout (SSE may be long-lived)
    let http_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("Failed to build HTTP client");

    proxy::run(config, db, http_client).await;
}
