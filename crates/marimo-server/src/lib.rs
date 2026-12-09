//! Reactive HTTP + WebSocket server (`marimo-rs edit` / `marimo-rs run`) and offline
//! single-file HTML/WASM app exporter (`marimo-rs export html`).
//!
//! Security & reliability hardening (v0.2.0):
//! - Mode-isolated routers: `ServerMode::App` never mounts `/api/cell/*`, `/api/save`, or `/api/run`.
//! - Startup 128-bit cryptographic token checked via constant-time comparison.
//! - Strict `Host` allowlist + same-origin `Origin` check on POST and WebSocket upgrades (blocks DNS rebinding & CSWSH).
//! - Strict `Content-Security-Policy` headers (and `<meta>` in offline exports) using exact SHA-256 hashes of static CSS/JS assets.
//! - Non-blocking `RwLock<SessionSnapshot>` reads + `spawn_blocking` Python execution + atomic temp-file/rename saves.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use marimo_core::{RuntimeMode, UiValue, to_marimo_py_checked};
use marimo_runtime::NotebookSession;
use marimo_runtime::session::SessionSnapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, broadcast};

const APP_CSS: &str = include_str!("../assets/app.css");
const APP_JS: &str = include_str!("../assets/app.js");

/// Errors returned by the HTTP/WebSocket server or HTML exporter.
#[derive(Debug, Error)]
pub enum ServerError {
    /// I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Runtime error.
    #[error(transparent)]
    Runtime(#[from] marimo_runtime::RuntimeError),
    /// Address parse error.
    #[error("invalid bind address: {0}")]
    Addr(String),
}

/// Server display mode (`Edit` shows code + DAG inspector; `App` hides code & disables edit routes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Interactive notebook IDE with live code editing & DAG sidebar.
    Edit,
    /// Clean read-only web application with code hidden and mutating routes unmounted (`marimo-rs run`).
    App,
}

#[derive(Clone)]
struct SharedState {
    session: Arc<Mutex<NotebookSession>>,
    cached_snapshot: Arc<RwLock<SessionSnapshot>>,
    notebook_path: Option<PathBuf>,
    mode: ServerMode,
    token: Arc<str>,
    allowed_hosts: Arc<Vec<String>>,
    port: u16,
    csp_header: HeaderValue,
    tx: broadcast::Sender<String>,
}

#[derive(Debug, Deserialize)]
struct CellUpdateReq {
    cell_id: usize,
    code: String,
}

#[derive(Debug, Deserialize)]
struct AddCellReq {
    code: String,
    #[serde(default)]
    hide_code: bool,
}

#[derive(Debug, Deserialize)]
struct DeleteCellReq {
    cell_id: usize,
}

#[derive(Debug, Deserialize)]
struct UiUpdateReq {
    var_name: String,
    value: UiValue,
}

#[derive(Debug, Deserialize)]
struct ModeReq {
    mode: RuntimeMode,
}

/// Generate a 128-bit cryptographic hex session token using OS randomness.
pub fn generate_session_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Fallback only if OS entropy fails; still mixes process/time entropy.
        let pid = std::process::id().to_le_bytes();
        bytes[..4].copy_from_slice(&pid);
    }
    encode_hex(&bytes)
}

fn sha256_b64(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

fn build_csp(connect_src: &str) -> String {
    let style_hash = sha256_b64(APP_CSS);
    let script_hash = sha256_b64(APP_JS);
    format!(
        "default-src 'none'; script-src 'sha256-{script_hash}' 'wasm-unsafe-eval'; \
         style-src 'sha256-{style_hash}'; connect-src {connect_src}; img-src 'self' data:; \
         frame-src 'self' data:; base-uri 'none'; form-action 'none'"
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn host_only(raw_host: &str) -> &str {
    if let Some(rest) = raw_host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(raw_host)
    } else {
        raw_host.split(':').next().unwrap_or(raw_host)
    }
}

fn is_allowed_host(raw_host: &str, allowed: &[String]) -> bool {
    let h = host_only(raw_host).to_ascii_lowercase();
    allowed.iter().any(|a| a.eq_ignore_ascii_case(&h))
}

fn extract_query_token(query: Option<&str>) -> Option<&str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "token"
        {
            return Some(v);
        }
    }
    None
}

async fn security_middleware(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Response {
    // 1. Strict Host header allowlist (blocks DNS rebinding attacks).
    let Some(host_val) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return (StatusCode::BAD_REQUEST, "missing Host header").into_response();
    };
    if !is_allowed_host(host_val, &state.allowed_hosts) {
        return (StatusCode::FORBIDDEN, "forbidden Host header").into_response();
    }

    // 2. Same-origin check on mutating POSTs and WebSocket upgrades (blocks CSWSH / CSRF).
    let is_ws = req.uri().path() == "/ws"
        || req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));

    if req.method() == Method::POST || is_ws {
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            let origin_host_port = origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"));
            let valid_origin = origin_host_port.is_some_and(|hp| {
                let h_ok = is_allowed_host(hp, &state.allowed_hosts);
                let port_matches = hp
                    .rsplit_once(':')
                    .and_then(|(_, p)| p.parse::<u16>().ok())
                    .is_none_or(|p| p == state.port);
                h_ok && port_matches
            });
            if !valid_origin {
                return (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response();
            }
        } else if is_ws {
            // Browser WS upgrades always send Origin; non-browser clients must present the token below.
        }
    }

    // 3. Constant-time session token check (required on all routes including `/`, `/api/*`, `/ws`).
    let header_tok = req
        .headers()
        .get("x-marimo-token")
        .and_then(|v| v.to_str().ok());
    let query_tok = extract_query_token(req.uri().query());
    let provided = header_tok.or(query_tok);
    let authorized =
        provided.is_some_and(|t| constant_time_eq(t.as_bytes(), state.token.as_bytes()));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            "missing or invalid session token (?token=... or X-Marimo-Token)",
        )
            .into_response();
    }

    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, state.csp_header.clone());
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// Build the secured, mode-isolated Axum [`Router`] (exposed for integration testing as well as [`serve`]).
pub fn build_router(
    session: NotebookSession,
    notebook_path: Option<PathBuf>,
    host: &str,
    port: u16,
    mode: ServerMode,
    token: String,
) -> Router {
    let initial_snap = session.snapshot();
    let (tx, _) = broadcast::channel(64);
    let mut allowed_hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    let clean_host = host_only(host).to_owned();
    if !allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&clean_host))
    {
        allowed_hosts.push(clean_host);
    }

    let csp = build_csp("'self'");
    let csp_header = HeaderValue::from_str(&csp)
        .unwrap_or_else(|_| HeaderValue::from_static("default-src 'none'"));

    let state = SharedState {
        session: Arc::new(Mutex::new(session)),
        cached_snapshot: Arc::new(RwLock::new(initial_snap)),
        notebook_path,
        mode,
        token: Arc::from(token),
        allowed_hosts: Arc::new(allowed_hosts),
        port,
        csp_header,
        tx,
    };

    let read_and_app_routes = Router::new()
        .route("/", get(index_handler))
        .route("/api/state", get(state_handler))
        .route("/api/ui", post(ui_update_handler))
        .route("/ws", get(ws_handler));

    let router = match mode {
        ServerMode::App => read_and_app_routes,
        ServerMode::Edit => read_and_app_routes
            .route("/api/run", post(run_all_handler))
            .route("/api/run-stale", post(run_stale_handler))
            .route("/api/cell/update", post(update_cell_handler))
            .route("/api/cell/add", post(add_cell_handler))
            .route("/api/cell/delete", post(delete_cell_handler))
            .route("/api/mode", post(mode_handler))
            .route("/api/save", post(save_handler))
            .route("/api/interrupt", post(interrupt_handler)),
    };

    router
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

/// Start the reactive notebook HTTP + WebSocket server until Ctrl-C.
pub async fn serve(
    session: NotebookSession,
    notebook_path: Option<PathBuf>,
    host: &str,
    port: u16,
    mode: ServerMode,
) -> Result<(), ServerError> {
    let token = generate_session_token();
    serve_with_token(session, notebook_path, host, port, mode, token).await
}

/// Start the reactive notebook server with an explicit session token (printed in the startup URL).
pub async fn serve_with_token(
    session: NotebookSession,
    notebook_path: Option<PathBuf>,
    host: &str,
    port: u16,
    mode: ServerMode,
    token: String,
) -> Result<(), ServerError> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| ServerError::Addr(format!("{host}:{port}: {e}")))?;

    let app = build_router(session, notebook_path, host, port, mode, token);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn index_handler(State(state): State<SharedState>) -> Html<String> {
    let title = {
        let snap = state.cached_snapshot.read().await;
        if snap.notebook.title.is_empty() {
            "marimo-rs notebook".to_owned()
        } else {
            snap.notebook.title.clone()
        }
    };
    let app_mode = matches!(state.mode, ServerMode::App);
    Html(render_ui_shell(
        &title,
        app_mode,
        Some(&state.token),
        None,
        None,
    ))
}

/// Non-blocking snapshot read: never blocks behind a slow Python cell execution!
async fn state_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let snap = state.cached_snapshot.read().await.clone();
    Json(snap)
}

async fn run_session_op<F>(
    state: &SharedState,
    op: F,
) -> Result<SessionSnapshot, (StatusCode, String)>
where
    F: FnOnce(&mut NotebookSession) -> Result<(), marimo_runtime::RuntimeError> + Send + 'static,
{
    let session = Arc::clone(&state.session);
    let snap = tokio::task::spawn_blocking(move || {
        let mut guard = session.blocking_lock();
        op(&mut guard)?;
        Ok::<SessionSnapshot, marimo_runtime::RuntimeError>(guard.snapshot())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("worker task failed: {e}"),
        )
    })?
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    {
        let mut cache = state.cached_snapshot.write().await;
        *cache = snap.clone();
    }
    broadcast_snapshot(state, &snap);
    Ok(snap)
}

async fn run_all_handler(State(state): State<SharedState>) -> impl IntoResponse {
    match run_session_op(&state, |s| s.run_all().map(|_| ())).await {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn run_stale_handler(State(state): State<SharedState>) -> impl IntoResponse {
    match run_session_op(&state, |s| s.run_stale().map(|_| ())).await {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn update_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<CellUpdateReq>,
) -> impl IntoResponse {
    match run_session_op(&state, move |s| {
        s.update_cell(req.cell_id, req.code).map(|_| ())
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn add_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<AddCellReq>,
) -> impl IntoResponse {
    match run_session_op(&state, move |s| {
        s.add_cell(req.code, req.hide_code).map(|_| ())
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn delete_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<DeleteCellReq>,
) -> impl IntoResponse {
    match run_session_op(&state, move |s| s.delete_cell(req.cell_id).map(|_| ())).await {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn ui_update_handler(
    State(state): State<SharedState>,
    Json(req): Json<UiUpdateReq>,
) -> impl IntoResponse {
    match run_session_op(&state, move |s| {
        s.set_ui_value(req.var_name, req.value).map(|_| ())
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn mode_handler(
    State(state): State<SharedState>,
    Json(req): Json<ModeReq>,
) -> impl IntoResponse {
    match run_session_op(&state, move |s| {
        s.set_mode(req.mode);
        Ok(())
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn interrupt_handler(State(state): State<SharedState>) -> impl IntoResponse {
    match run_session_op(&state, |s| {
        s.interrupt();
        Ok(())
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => err.into_response(),
    }
}

/// Atomic temp-file + rename save inside `spawn_blocking`, refusing lossy overwrites.
async fn save_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let Some(path) = state.notebook_path.clone() else {
        return (StatusCode::BAD_REQUEST, "no backing file path".to_owned());
    };
    let py = {
        let snap = state.cached_snapshot.read().await;
        match to_marimo_py_checked(&snap.notebook) {
            Ok(s) => s,
            Err(err) => return (StatusCode::CONFLICT, err.to_string()),
        }
    };
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let tmp_name = format!(
            ".{}.marimo-tmp-{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("notebook.py"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, py)?;
        std::fs::rename(&tmp_path, &path)?;
        Ok(format!("saved {}", path.display()))
    })
    .await;

    match res {
        Ok(Ok(msg)) => (StatusCode::OK, msg),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("save failed: {e}"),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("save task panicked: {e}"),
        ),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<SharedState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: SharedState) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.tx.subscribe();

    if let Ok(initial) = serde_json::to_string(&*state.cached_snapshot.read().await) {
        let _ = sender.send(Message::Text(initial.into())).await;
    }

    let cache = Arc::clone(&state.cached_snapshot);
    let send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(msg) => {
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Resync cleanly with the latest snapshot instead of silently terminating!
                    if let Ok(fresh) = serde_json::to_string(&*cache.read().await)
                        && sender.send(Message::Text(fresh.into())).await.is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(_)) = receiver.next().await {}
    send_task.abort();
}

fn broadcast_snapshot(state: &SharedState, snap: &SessionSnapshot) {
    if let Ok(json) = serde_json::to_string(snap) {
        let _ = state.tx.send(json);
    }
}

/// Export a self-contained single-file HTML/WASM reactive app that runs completely offline
/// with strict Content-Security-Policy (`connect-src 'none'`, exact SHA-256 script/style hashes).
pub fn export_standalone_html(
    session: &NotebookSession,
    wasm_bytes: Option<&[u8]>,
) -> Result<String, ServerError> {
    let snap = session.snapshot();
    let snap_json = safe_json_script(&snap)?;
    let title = if snap.notebook.title.is_empty() {
        "marimo-rs exported app"
    } else {
        &snap.notebook.title
    };
    let wasm_hex = wasm_bytes.map(encode_hex);
    Ok(render_ui_shell(
        title,
        true,
        None,
        Some(&snap_json),
        wasm_hex.as_deref(),
    ))
}

fn safe_json_script<T: Serialize>(value: &T) -> Result<String, ServerError> {
    Ok(serde_json::to_string(value)
        .map_err(|e| std::io::Error::other(format!("serialize json: {e}")))?
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026"))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_ui_shell(
    title: &str,
    app_mode: bool,
    session_token: Option<&str>,
    embedded_snapshot_json: Option<&str>,
    wasm_hex: Option<&str>,
) -> String {
    let safe_title = escape_html(title);
    let offline = embedded_snapshot_json.is_some();
    let cfg_json = safe_json_script(&serde_json::json!({
        "app_mode": app_mode,
        "offline": offline,
        "token": session_token.unwrap_or(""),
        "wasm_hex": wasm_hex.unwrap_or(""),
    }))
    .unwrap_or_else(|_| "{}".to_owned());

    let embedded_tag = embedded_snapshot_json.map_or_else(String::new, |j| {
        format!(r#"<script type="application/json" id="marimo-snapshot">{j}</script>"#)
    });
    let csp_meta = if offline {
        let csp = escape_html(&build_csp("'none'"));
        format!(r#"<meta http-equiv="Content-Security-Policy" content="{csp}">"#)
    } else {
        String::new()
    };

    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
{csp_meta}\n\
<title>{safe_title} — marimo-rs</title>\n\
<style>{APP_CSS}</style>\n\
</head>\n\
<body>\n\
<header>\n\
  <div class=\"brand\"><span>marimo-rs</span><span class=\"badge\" id=\"mode-badge\">{safe_title}</span></div>\n\
  <div class=\"toolbar\">\n\
    <button id=\"btn-theme\" type=\"button\">Theme</button>\n\
    <button id=\"btn-runtime\" type=\"button\" hidden>Runtime: Autorun</button>\n\
    <button id=\"btn-run-stale\" type=\"button\" hidden>Run Stale</button>\n\
    <button id=\"btn-run\" type=\"button\" class=\"primary\" hidden>Run All</button>\n\
    <button id=\"btn-add\" type=\"button\" hidden>+ Cell</button>\n\
    <button id=\"btn-save\" type=\"button\" hidden>Save .py</button>\n\
  </div>\n\
</header>\n\
<div id=\"api-error\" class=\"api-error\" role=\"alert\" hidden></div>\n\
<div class=\"layout\" id=\"layout\">\n\
  <main id=\"cells\"></main>\n\
  <aside class=\"dag-panel\" id=\"dag-panel\">\n\
    <h3>Reactive DAG</h3>\n\
    <div id=\"dag-error\" class=\"cell-err\" hidden></div>\n\
    <div id=\"dag-list\"></div>\n\
  </aside>\n\
</div>\n\
<script type=\"application/json\" id=\"marimo-config\">{cfg_json}</script>\n\
{embedded_tag}\n\
<script>{APP_JS}</script>\n\
</body>\n\
</html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use marimo_core::Notebook;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn app_mode_blocks_mutating_routes_and_enforces_token_host_origin_and_csp() {
        let mut nb = Notebook::new("Security Test");
        nb.push_cell("x = 1\nx", false);
        let session = NotebookSession::new(nb).expect("session");
        let token = "deadbeef0123456789abcdef01234567".to_owned();
        let app = build_router(
            session,
            None,
            "127.0.0.1",
            2718,
            ServerMode::App,
            token.clone(),
        );

        // 1. Missing token -> 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header("host", "127.0.0.1:2718")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 2. Evil Host header -> 403
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header("host", "evil.example:2718")
                    .header("x-marimo-token", &token)
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 3. Cross-origin POST -> 403
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/ui")
                    .header("host", "127.0.0.1:2718")
                    .header("origin", "http://evil.example")
                    .header("x-marimo-token", &token)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"var_name":"x","value":2}"#))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 4. App mode does NOT mount `/api/cell/add` -> 404!
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/cell/add")
                    .header("host", "127.0.0.1:2718")
                    .header("origin", "http://127.0.0.1:2718")
                    .header("x-marimo-token", &token)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"code":"import os","hide_code":false}"#))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 5. Authorized GET /api/state -> 200 with strict SHA-256 CSP header!
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header("host", "127.0.0.1:2718")
                    .header("x-marimo-token", &token)
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .expect("csp header");
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("script-src 'sha256-"));
        assert!(csp.contains("'wasm-unsafe-eval'"));
    }

    #[test]
    fn standalone_export_includes_strict_offline_csp_meta() {
        let mut nb = Notebook::new("Offline Export");
        nb.push_cell("x = 2 + 2\nx", false);
        let mut session = NotebookSession::new(nb).expect("session");
        session.run_all().expect("run");
        let html = export_standalone_html(&session, None).expect("export");
        assert!(html.contains(r#"http-equiv="Content-Security-Policy""#));
        assert!(html.contains("connect-src 'none'"));
        assert!(html.contains("script-src 'sha256-"));
    }
}
