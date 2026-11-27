use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

pub struct NewDownload {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone)]
struct AppState {
    token: String,
    tx: UnboundedSender<NewDownload>,
}

#[derive(Deserialize)]
struct AddReq {
    url: String,
    referer: Option<String>,
    cookies: Option<String>,
    user_agent: Option<String>,
}

#[derive(Serialize)]
struct PairResp {
    token: String,
}

/// Reject requests whose Host is not 127.0.0.1/localhost (protects against DNS rebinding).
fn host_ok(h: &HeaderMap) -> bool {
    let port = crate::PORT;
    h.get("host")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == format!("127.0.0.1:{port}") || v == format!("localhost:{port}"))
        .unwrap_or(false)
}

/// The Origin header cannot be forged by a web page, so only browser extensions get through.
fn from_extension(h: &HeaderMap) -> bool {
    h.get("origin")
        .and_then(|v| v.to_str().ok())
        .map(|o| o.starts_with("moz-extension://") || o.starts_with("chrome-extension://"))
        .unwrap_or(false)
}

/// The extension asks for the token once and stores it (so the extension does not need to
/// contain a token, and one signed extension package can be used by anyone).
async fn pair(State(s): State<AppState>, headers: HeaderMap) -> Result<Json<PairResp>, StatusCode> {
    if !host_ok(&headers) || !from_extension(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Json(PairResp { token: s.token }))
}

async fn add(State(s): State<AppState>, headers: HeaderMap, Json(b): Json<AddReq>) -> StatusCode {
    if !host_ok(&headers) {
        return StatusCode::FORBIDDEN;
    }
    let ok = headers
        .get("x-rustdm-token")
        .and_then(|v| v.to_str().ok())
        .map(|t| t == s.token)
        .unwrap_or(false);
    if !ok {
        return StatusCode::UNAUTHORIZED;
    }
    if !(b.url.starts_with("http://") || b.url.starts_with("https://")) {
        return StatusCode::BAD_REQUEST;
    }

    let mut h = vec![];
    if let Some(v) = b.referer.filter(|v| !v.is_empty()) { h.push(("Referer".to_string(), v)); }
    if let Some(v) = b.cookies.filter(|v| !v.is_empty()) { h.push(("Cookie".to_string(), v)); }
    if let Some(v) = b.user_agent.filter(|v| !v.is_empty()) { h.push(("User-Agent".to_string(), v)); }

    let _ = s.tx.send(NewDownload { url: b.url, headers: h });
    StatusCode::OK
}

pub async fn run(token: String, tx: UnboundedSender<NewDownload>) {
    let app = Router::new()
        .route("/pair", post(pair))
        .route("/add", post(add))
        .with_state(AppState { token, tx });

    // 127.0.0.1 only, not reachable from another network.
    match tokio::net::TcpListener::bind(("127.0.0.1", crate::PORT)).await {
        Ok(l) => { let _ = axum::serve(l, app).await; }
        Err(e) => eprintln!("Failed to start the local server: {e}"),
    }
}
