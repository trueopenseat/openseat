use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::response::Response;
use axum::{Router, http::HeaderMap, routing::get};
use tokio::net::UnixListener;

/// What the program answers, and says of itself in each echo, so that a
/// test can tell which version a connection is held by.
const GREETING: &str = "hello";

async fn root() -> &'static str {
    GREETING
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

/// Answers each text message with `echo`, the text and the greeting: a connection that
/// stays open for as long as the client wants.
async fn echo(upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|mut socket| async move {
        while let Some(Ok(message)) = socket.recv().await {
            if let Message::Text(text) = message
                && socket
                    .send(Message::Text(format!("echo {text} from {GREETING}").into()))
                    .await
                    .is_err()
            {
                break;
            }
        }
    })
}

/// When SIGTERM came, so that the end of the program can say how long it took.
static TERMINATED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

async fn stop() {
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        term.recv().await;
        let _ = TERMINATED.set(std::time::Instant::now());
        println!("rust-axum: SIGTERM, shutting down");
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
        .route("/prefix", get(prefix))
        .route("/ws", get(echo));
    axum::serve(listener, app)
        .with_graceful_shutdown(stop())
        .await
        .expect("serve failed");
    if let Some(at) = TERMINATED.get() {
        println!("rust-axum: ended after {} ms", at.elapsed().as_millis());
    }
}
