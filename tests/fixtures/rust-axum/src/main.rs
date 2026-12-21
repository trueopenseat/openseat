use axum::{Router, http::HeaderMap, routing::get};
use tokio::net::UnixListener;

async fn root() -> &'static str {
    "hello"
}

async fn healthz() -> &'static str {
    "ok"
}

async fn me(headers: HeaderMap) -> String {
    headers
        .get("x-openseat-user")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("anonymous")
        .to_owned()
}

async fn prefix(uri: axum::http::Uri) -> String {
    format!(
        "{}|{}",
        std::env::var("OPENSEAT_BASE_PATH").unwrap_or_default(),
        uri.path()
    )
}

async fn stop() {
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        term.recv().await;
    }
}

#[tokio::main]
async fn main() {
    let socket = std::env::var("OPENSEAT_SOCKET").expect("OPENSEAT_SOCKET is not set");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("cannot listen");
    let app = Router::new()
        .route("/", get(root))
        .route("/healthz", get(healthz))
        .route("/me", get(me))
        .route("/prefix", get(prefix));
    axum::serve(listener, app)
        .with_graceful_shutdown(stop())
        .await
        .expect("serve failed");
}
