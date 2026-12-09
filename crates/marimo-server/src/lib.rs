//! Reactive HTTP + WebSocket server (`marimo-rs edit` / `marimo-rs run`) and offline
//! single-file HTML/WASM app exporter (`marimo-rs export html`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use marimo_core::{RuntimeMode, UiValue, to_marimo_py};
use marimo_runtime::NotebookSession;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex, broadcast};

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

/// Server display mode (`Edit` shows code + DAG inspector; `App` hides code cleanly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Interactive notebook IDE with live code editing & DAG sidebar.
    Edit,
    /// Clean read-only web application with code hidden (`marimo-rs run`).
    App,
}

#[derive(Clone)]
struct SharedState {
    session: Arc<Mutex<NotebookSession>>,
    notebook_path: Option<PathBuf>,
    mode: ServerMode,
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

/// Start the reactive notebook HTTP + WebSocket server until Ctrl-C.
pub async fn serve(
    session: NotebookSession,
    notebook_path: Option<PathBuf>,
    host: &str,
    port: u16,
    mode: ServerMode,
) -> Result<(), ServerError> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| ServerError::Addr(format!("{host}:{port}: {e}")))?;

    let (tx, _) = broadcast::channel(32);
    let state = SharedState {
        session: Arc::new(Mutex::new(session)),
        notebook_path,
        mode,
        tx,
    };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/state", get(state_handler))
        .route("/api/run", post(run_all_handler))
        .route("/api/cell/update", post(update_cell_handler))
        .route("/api/cell/add", post(add_cell_handler))
        .route("/api/cell/delete", post(delete_cell_handler))
        .route("/api/ui", post(ui_update_handler))
        .route("/api/mode", post(mode_handler))
        .route("/api/save", post(save_handler))
        .route("/ws", get(ws_handler))
        .with_state(state);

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
        let s = state.session.lock().await;
        let t = s.notebook().title.clone();
        if t.is_empty() {
            "marimo-rs notebook".to_owned()
        } else {
            t
        }
    };
    let app_mode = matches!(state.mode, ServerMode::App);
    Html(render_ui_shell(&title, app_mode, None, None))
}

async fn state_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let snap = state.session.lock().await.snapshot();
    Json(snap)
}

async fn run_all_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        let _ = s.run_all();
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap)
}

async fn update_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<CellUpdateReq>,
) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        if let Err(err) = s.update_cell(req.cell_id, req.code) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap).into_response()
}

async fn add_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<AddCellReq>,
) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        if let Err(err) = s.add_cell(req.code, req.hide_code) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap).into_response()
}

async fn delete_cell_handler(
    State(state): State<SharedState>,
    Json(req): Json<DeleteCellReq>,
) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        if let Err(err) = s.delete_cell(req.cell_id) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap).into_response()
}

async fn ui_update_handler(
    State(state): State<SharedState>,
    Json(req): Json<UiUpdateReq>,
) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        if let Err(err) = s.set_ui_value(req.var_name, req.value) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap).into_response()
}

async fn mode_handler(
    State(state): State<SharedState>,
    Json(req): Json<ModeReq>,
) -> impl IntoResponse {
    let snap = {
        let mut s = state.session.lock().await;
        s.set_mode(req.mode);
        s.snapshot()
    };
    broadcast_snapshot(&state, &snap);
    Json(snap)
}

async fn save_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let Some(ref path) = state.notebook_path else {
        return (StatusCode::BAD_REQUEST, "no backing file path".to_owned());
    };
    let py = {
        let s = state.session.lock().await;
        to_marimo_py(s.notebook())
    };
    match std::fs::write(path, py) {
        Ok(()) => (StatusCode::OK, format!("saved {}", path.display())),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("save failed: {e}"),
        ),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<SharedState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: SharedState) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.tx.subscribe();

    if let Ok(initial) = serde_json::to_string(&state.session.lock().await.snapshot()) {
        let _ = sender.send(Message::Text(initial.into())).await;
    }

    let send_task = tokio::spawn(async move {
        while let Ok(msg) = rx.recv().await {
            if sender.send(Message::Text(msg.into())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(_)) = receiver.next().await {}
    send_task.abort();
}

fn broadcast_snapshot(state: &SharedState, snap: &marimo_runtime::session::SessionSnapshot) {
    if let Ok(json) = serde_json::to_string(snap) {
        let _ = state.tx.send(json);
    }
}

/// Export a self-contained single-file HTML/WASM reactive app that runs completely offline
/// with zero CDN requests.
pub fn export_standalone_html(
    session: &NotebookSession,
    wasm_bytes: Option<&[u8]>,
) -> Result<String, ServerError> {
    let snap = session.snapshot();
    let snap_json = serde_json::to_string(&snap)
        .map_err(|e| std::io::Error::other(format!("serialize snapshot: {e}")))?
        .replace('<', "\\u003c")
        .replace('&', "\\u0026");
    let title = if snap.notebook.title.is_empty() {
        "marimo-rs exported app"
    } else {
        &snap.notebook.title
    };
    let wasm_hex = wasm_bytes.map(encode_hex);
    Ok(render_ui_shell(
        title,
        true,
        Some(&snap_json),
        wasm_hex.as_deref(),
    ))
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
    embedded_snapshot_json: Option<&str>,
    wasm_hex: Option<&str>,
) -> String {
    let safe_title = escape_html(title);
    let embedded_tag = embedded_snapshot_json.map_or_else(String::new, |j| {
        format!(r#"<script type="application/json" id="marimo-snapshot">{j}</script>"#)
    });
    let wasm_str = wasm_hex.unwrap_or("");
    let mode_flag = if app_mode { "true" } else { "false" };

    format!(
        r####"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{safe_title} — marimo-rs</title>
<style>
:root{{--bg:#fbfaf7;--panel:#ffffff;--ink:#1d1b18;--muted:#68635a;--line:#e4dfd5;--accent:#2e6f5e;--accent-soft:#2e6f5e18;--err:#b42318;--mono:ui-monospace,SFMono-Regular,Menlo,monospace;--sans:system-ui,-apple-system,"Segoe UI",sans-serif}}
@media(prefers-color-scheme:dark){{:root:not([data-theme=light]){{--bg:#11141c;--panel:#181c27;--ink:#eceae4;--muted:#9ea4b3;--line:#282e3d;--accent:#56c2a5;--accent-soft:#56c2a522;--err:#f97066}}}}
:root[data-theme=dark]{{--bg:#11141c;--panel:#181c27;--ink:#eceae4;--muted:#9ea4b3;--line:#282e3d;--accent:#56c2a5;--accent-soft:#56c2a522;--err:#f97066}}
*{{box-sizing:border-box}}
body{{margin:0;background:var(--bg);color:var(--ink);font:15px/1.55 var(--sans)}}
header{{position:sticky;top:0;z-index:20;display:flex;align-items:center;justify-content:space-between;gap:12px;padding:12px 24px;background:var(--panel);border-bottom:1px solid var(--line)}}
.brand{{display:flex;align-items:center;gap:10px;font-weight:700;letter-spacing:-.01em}}
.badge{{font:600 11px/1 var(--mono);padding:4px 8px;border-radius:999px;border:1px solid var(--line);color:var(--accent);background:var(--accent-soft)}}
.toolbar{{display:flex;align-items:center;gap:8px;flex-wrap:wrap}}
button,select,input{{font:inherit;color:inherit}}
button{{padding:6px 12px;border:1px solid var(--line);border-radius:6px;background:var(--panel);cursor:pointer;font-size:13px}}
button:hover{{border-color:var(--accent);background:var(--accent-soft)}}
button.primary{{background:var(--accent);color:#fff;border-color:var(--accent)}}
.layout{{max-width:1280px;margin:0 auto;padding:24px;display:grid;grid-template-columns:minmax(0,1fr) 280px;gap:24px;align-items:start}}
.layout.app-mode{{grid-template-columns:minmax(0,1fr);max-width:1040px}}
@media(max-width:960px){{.layout{{grid-template-columns:minmax(0,1fr)}}}}
.cell{{background:var(--panel);border:1px solid var(--line);border-radius:10px;margin-bottom:16px;overflow:hidden}}
.cell.stale{{border-color:#d97706}}
.cell-head{{display:flex;align-items:center;justify-content:space-between;padding:8px 14px;border-bottom:1px solid var(--line);font:12px var(--mono);color:var(--muted);background:var(--bg)}}
.cell-code{{width:100%;min-height:84px;padding:12px 14px;border:0;background:transparent;font:13px/1.5 var(--mono);resize:vertical;outline:none}}
.cell-out{{padding:14px 16px}}
.cell-out h1,.cell-out h2,.cell-out h3{{margin:0 0 8px;line-height:1.25}}
.cell-err{{color:var(--err);font:12px/1.45 var(--mono);white-space:pre-wrap;background:#b4231810;padding:10px;border-radius:6px}}
.dag-panel{{background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:14px;position:sticky;top:68px}}
.dag-panel h3{{margin:0 0 10px;font-size:13px;letter-spacing:.08em;text-transform:uppercase;color:var(--muted)}}
.dag-item{{padding:8px 10px;border:1px solid var(--line);border-radius:6px;margin-bottom:8px;font:12px var(--mono)}}
.dag-vars{{color:var(--accent);font-size:11px;margin-top:3px}}
.scatter-wrap{{display:grid;grid-template-columns:minmax(0,1fr) 170px;gap:14px;align-items:start}}
@media(max-width:720px){{.scatter-wrap{{grid-template-columns:minmax(0,1fr)}}}}
.scatter-box{{position:relative;border:1px solid var(--line);border-radius:8px;background:var(--panel);overflow:hidden}}
.scatter-canvas{{width:100%;height:460px;display:block;cursor:crosshair}}
.scatter-legend{{display:flex;flex-direction:column;gap:4px;font-size:12px}}
.legend-btn{{display:flex;align-items:center;gap:8px;padding:5px 8px;border:1px solid transparent;border-radius:6px;background:transparent;text-align:left;width:100%;font-size:12px}}
.legend-btn.active{{border-color:var(--line);background:var(--bg)}}
.legend-btn.off{{opacity:.38}}
.legend-dot{{width:10px;height:10px;border-radius:50%;flex:none}}
.scatter-bar{{display:flex;align-items:center;justify-content:space-between;gap:10px;margin-bottom:10px;flex-wrap:wrap;font-size:13px;color:var(--muted)}}
.data-table{{width:100%;border-collapse:collapse;font-size:13px;margin-top:12px}}
.data-table th,.data-table td{{padding:7px 10px;border-bottom:1px solid var(--line);text-align:left}}
.data-table th{{font:600 11px var(--mono);text-transform:uppercase;letter-spacing:.06em;color:var(--muted)}}
.ui-row{{display:flex;align-items:center;gap:12px;flex-wrap:wrap}}
</style>
</head>
<body>
<header>
  <div class="brand"><span>marimo-rs</span><span class="badge" id="mode-badge">{safe_title}</span></div>
  <div class="toolbar">
    <button id="btn-theme" type="button">Theme</button>
    <button id="btn-runtime" type="button" hidden>Runtime: Autorun</button>
    <button id="btn-run" type="button" class="primary" hidden>Run All</button>
    <button id="btn-add" type="button" hidden>+ Cell</button>
    <button id="btn-save" type="button" hidden>Save .py</button>
  </div>
</header>
<div class="layout" id="layout">
  <main id="cells"></main>
  <aside class="dag-panel" id="dag-panel">
    <h3>Reactive DAG</h3>
    <div id="dag-error" class="cell-err" hidden></div>
    <div id="dag-list"></div>
  </aside>
</div>
{embedded_tag}
<script>
"use strict";
(() => {{
  const APP_MODE = {mode_flag};
  const WASM_HEX = "{wasm_str}";
  const PALETTE = ["#3b6ea5","#e07a22","#d14949","#5aa7a0","#4d924b","#d9b232","#9a6394","#e08ca2","#8b614b","#9c938c"];
  const cellsEl = document.getElementById("cells");
  const dagList = document.getElementById("dag-list");
  const dagErr = document.getElementById("dag-error");
  const layoutEl = document.getElementById("layout");
  const dagPanel = document.getElementById("dag-panel");

  if (APP_MODE) {{
    layoutEl.classList.add("app-mode");
    dagPanel.hidden = true;
  }} else {{
    ["btn-runtime","btn-run","btn-add","btn-save"].forEach(id => document.getElementById(id).hidden = false);
  }}

  let snap = null;
  let wasm = null;

  async function initWasm() {{
    if (!WASM_HEX) return;
    const bytes = new Uint8Array(WASM_HEX.length >> 1);
    for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(WASM_HEX.slice(i*2, i*2+2), 16);
    try {{
      const res = await WebAssembly.instantiate(bytes, {{}});
      wasm = res.instance.exports;
    }} catch (_) {{}}
  }}

  function esc(s) {{
    return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;");
  }}

  function renderMarkdown(md) {{
    const div = document.createElement("div");
    for (const block of String(md).split(/\n\n+/)) {{
      const t = block.trim();
      if (!t) continue;
      let el;
      if (t.startsWith("### ")) {{ el = document.createElement("h3"); el.textContent = t.slice(4); }}
      else if (t.startsWith("## ")) {{ el = document.createElement("h2"); el.textContent = t.slice(3); }}
      else if (t.startsWith("# ")) {{ el = document.createElement("h1"); el.textContent = t.slice(2); }}
      else {{ el = document.createElement("p"); el.textContent = t; }}
      div.appendChild(el);
    }}
    return div;
  }}

  function renderTable(tbl) {{
    const table = document.createElement("table");
    table.className = "data-table";
    const thead = document.createElement("thead");
    const hr = document.createElement("tr");
    for (const c of tbl.columns || []) {{
      const th = document.createElement("th"); th.textContent = c; hr.appendChild(th);
    }}
    thead.appendChild(hr); table.appendChild(thead);
    const tbody = document.createElement("tbody");
    for (const r of (tbl.rows || []).slice(0, 120)) {{
      const tr = document.createElement("tr");
      for (const cell of r) {{
        const td = document.createElement("td"); td.textContent = cell === null ? "" : String(cell); tr.appendChild(td);
      }}
      tbody.appendChild(tr);
    }}
    table.appendChild(tbody);
    return table;
  }}

  function renderEmbeddingScatter(spec) {{
    const pts = spec.points || [];
    const wrap = document.createElement("div");
    const bar = document.createElement("div"); bar.className = "scatter-bar";
    const status = document.createElement("span");
    const clearBtn = document.createElement("button"); clearBtn.type = "button"; clearBtn.textContent = "Clear brush"; clearBtn.hidden = true;
    bar.append(status, clearBtn);
    wrap.appendChild(bar);

    const grid = document.createElement("div"); grid.className = "scatter-wrap";
    const box = document.createElement("div"); box.className = "scatter-box";
    const canvas = document.createElement("canvas"); canvas.className = "scatter-canvas";
    box.appendChild(canvas);
    const legend = document.createElement("div"); legend.className = "scatter-legend";
    grid.append(box, legend);
    wrap.appendChild(grid);

    const tblWrap = document.createElement("div");
    wrap.appendChild(tblWrap);

    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
    const clusters = new Map();
    for (const p of pts) {{
      minX = Math.min(minX, p.x); maxX = Math.max(maxX, p.x);
      minY = Math.min(minY, p.y); maxY = Math.max(maxY, p.y);
      const cid = p.cluster ?? 0;
      if (!clusters.has(cid)) clusters.set(cid, {{ name: p.cluster_name || String(cid), count: 0 }});
      clusters.get(cid).count++;
    }}
    if (!isFinite(minX)) {{ minX = -2.5; maxX = 2.5; minY = -2.5; maxY = 2.5; }}
    const padX = Math.max(0.25, (maxX - minX) * 0.08);
    const padY = Math.max(0.25, (maxY - minY) * 0.08);
    minX -= padX; maxX += padX; minY -= padY; maxY += padY;

    let activeCluster = null;
    let brush = null;
    let dragStart = null;

    if (wasm && pts.length > 0) {{
      wasm.marimo_reset(pts.length, 0);
      pts.forEach((p, i) => wasm.marimo_set_point(i, p.x, p.y, p.cluster ?? 0, 0, p.year ?? 2025, 0.5, p.weight ?? 1.0));
      wasm.marimo_finalize();
    }}

    const PAD = {{ l: 48, r: 18, t: 18, b: 36 }};
    function toScreen(x, y, w, h) {{
      const sx = PAD.l + ((x - minX) / (maxX - minX)) * (w - PAD.l - PAD.r);
      const sy = h - PAD.b - ((y - minY) / (maxY - minY)) * (h - PAD.t - PAD.b);
      return [sx, sy];
    }}
    function toWorld(sx, sy, w, h) {{
      const x = minX + ((sx - PAD.l) / (w - PAD.l - PAD.r)) * (maxX - minX);
      const y = minY + ((h - PAD.b - sy) / (h - PAD.t - PAD.b)) * (maxY - minY);
      return [x, y];
    }}

    function draw() {{
      const rect = canvas.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const w = Math.max(300, rect.width || 680);
      const h = 460;
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {{
        canvas.width = Math.round(w * dpr); canvas.height = Math.round(h * dpr);
      }}
      const ctx = canvas.getContext("2d");
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      const cs = getComputedStyle(document.documentElement);
      ctx.fillStyle = cs.getPropertyValue("--panel").trim();
      ctx.fillRect(0, 0, w, h);

      // Clean Cartesian gridlines & axes
      ctx.strokeStyle = cs.getPropertyValue("--line").trim();
      ctx.lineWidth = 1;
      ctx.font = "11px ui-monospace,monospace";
      ctx.fillStyle = cs.getPropertyValue("--muted").trim();
      for (let t = 0; t <= 4; t++) {{
        const wx = minX + (maxX - minX) * (t / 4);
        const [sx] = toScreen(wx, minY, w, h);
        ctx.beginPath(); ctx.moveTo(sx, PAD.t); ctx.lineTo(sx, h - PAD.b); ctx.stroke();
        ctx.textAlign = "center"; ctx.fillText(wx.toFixed(1), sx, h - 14);
        const wy = minY + (maxY - minY) * (t / 4);
        const [, sy] = toScreen(minX, wy, w, h);
        ctx.beginPath(); ctx.moveTo(PAD.l, sy); ctx.lineTo(w - PAD.r, sy); ctx.stroke();
        ctx.textAlign = "right"; ctx.fillText(wy.toFixed(1), PAD.l - 8, sy + 4);
      }}

      const selected = [];
      for (const p of pts) {{
        const cid = p.cluster ?? 0;
        const cOk = activeCluster === null || cid === activeCluster;
        const bOk = !brush || (p.x >= brush.minX && p.x <= brush.maxX && p.y >= brush.minY && p.y <= brush.maxY);
        const isSel = cOk && bOk;
        if (isSel) selected.push(p);
        const [sx, sy] = toScreen(p.x, p.y, w, h);
        ctx.fillStyle = PALETTE[cid % PALETTE.length];
        ctx.globalAlpha = isSel ? 0.85 : 0.14;
        ctx.beginPath();
        ctx.arc(sx, sy, isSel ? 3.2 : 2.1, 0, Math.PI * 2);
        ctx.fill();
      }}
      ctx.globalAlpha = 1;

      if (brush) {{
        const [x0, y0] = toScreen(brush.minX, brush.maxY, w, h);
        const [x1, y1] = toScreen(brush.maxX, brush.minY, w, h);
        ctx.fillStyle = "rgba(46,111,94,0.12)";
        ctx.strokeStyle = cs.getPropertyValue("--accent").trim();
        ctx.lineWidth = 1.5;
        ctx.fillRect(x0, y0, x1 - x0, y1 - y0);
        ctx.strokeRect(x0, y0, x1 - x0, y1 - y0);
      }}

      clearBtn.hidden = !brush;
      status.textContent = (spec.title || "Embedding") + " · " + selected.length + " of " + pts.length + " selected" + (brush ? " (brushed)" : " · drag on plot to brush-select");

      tblWrap.replaceChildren(renderTable({{
        columns: ["Label", "Cluster", "X", "Y", "Summary"],
        rows: selected.slice(0, 30).map(p => [p.label, p.cluster_name || String(p.cluster), p.x.toFixed(2), p.y.toFixed(2), p.summary || ""])
      }}));
    }}

    for (const [cid, info] of clusters.entries()) {{
      const btn = document.createElement("button");
      btn.type = "button"; btn.className = "legend-btn";
      const dot = document.createElement("span"); dot.className = "legend-dot"; dot.style.background = PALETTE[cid % PALETTE.length];
      const lbl = document.createElement("span"); lbl.textContent = info.name + " (" + info.count + ")";
      btn.append(dot, lbl);
      btn.addEventListener("click", () => {{
        activeCluster = activeCluster === cid ? null : cid;
        [...legend.children].forEach((b, idx) => {{
          const k = [...clusters.keys()][idx];
          b.classList.toggle("active", activeCluster === k);
          b.classList.toggle("off", activeCluster !== null && activeCluster !== k);
        }});
        draw();
      }});
      legend.appendChild(btn);
    }}

    canvas.addEventListener("pointerdown", ev => {{
      const r = canvas.getBoundingClientRect();
      dragStart = toWorld(ev.clientX - r.left, ev.clientY - r.top, r.width, 460);
      canvas.setPointerCapture(ev.pointerId);
    }});
    canvas.addEventListener("pointermove", ev => {{
      if (!dragStart) return;
      const r = canvas.getBoundingClientRect();
      const cur = toWorld(ev.clientX - r.left, ev.clientY - r.top, r.width, 460);
      brush = {{ minX: Math.min(dragStart[0], cur[0]), maxX: Math.max(dragStart[0], cur[0]), minY: Math.min(dragStart[1], cur[1]), maxY: Math.max(dragStart[1], cur[1]) }};
      draw();
    }});
    canvas.addEventListener("pointerup", () => {{ dragStart = null; }});
    clearBtn.addEventListener("click", () => {{ brush = null; draw(); }});
    requestAnimationFrame(draw);
    window.addEventListener("resize", draw);
    return wrap;
  }}

  async function postJson(url, body) {{
    const res = await fetch(url, {{ method: "POST", headers: {{ "Content-Type": "application/json" }}, body: JSON.stringify(body) }});
    if (res.ok) {{ snap = await res.json(); render(); }}
  }}

  function render() {{
    if (!snap) return;
    document.getElementById("btn-runtime").textContent = "Runtime: " + (snap.dag.mode === "lazy" ? "Lazy" : "Autorun");
    cellsEl.replaceChildren();
    for (const cell of snap.notebook.cells) {{
      if (APP_MODE && cell.hide_code && !snap.outputs[cell.id]) continue;
      const card = document.createElement("section");
      card.className = "cell" + (snap.dag.statuses[cell.id] === "stale" ? " stale" : "");
      if (!APP_MODE) {{
        const head = document.createElement("div"); head.className = "cell-head";
        const meta = document.createElement("span");
        meta.textContent = "cell " + cell.id + " · defs:[" + cell.analysis.defs.join(",") + "] · refs:[" + cell.analysis.refs.join(",") + "]";
        const actions = document.createElement("span");
        const runBtn = document.createElement("button"); runBtn.type = "button"; runBtn.textContent = "Run";
        const delBtn = document.createElement("button"); delBtn.type = "button"; delBtn.textContent = "Delete";
        const ta = document.createElement("textarea"); ta.className = "cell-code"; ta.value = cell.code;
        runBtn.addEventListener("click", () => postJson("/api/cell/update", {{ cell_id: cell.id, code: ta.value }}));
        delBtn.addEventListener("click", () => postJson("/api/cell/delete", {{ cell_id: cell.id }}));
        actions.append(runBtn, " ", delBtn);
        head.append(meta, actions);
        card.append(head, ta);
      }}
      const out = snap.outputs[cell.id];
      if (out) {{
        const outEl = document.createElement("div"); outEl.className = "cell-out";
        if (out.kind.type === "markdown") outEl.appendChild(renderMarkdown(out.kind.data));
        else if (out.kind.type === "table") outEl.appendChild(renderTable(out.kind.data));
        else if (out.kind.type === "embedding_scatter") outEl.appendChild(renderEmbeddingScatter(out.kind.data));
        else if (out.kind.type === "ui") {{
          const u = out.kind.data;
          const row = document.createElement("div"); row.className = "ui-row";
          const lbl = document.createElement("label"); lbl.textContent = u.label || u.id;
          if (u.kind === "slider") {{
            const inp = document.createElement("input"); inp.type = "range"; inp.min = u.min; inp.max = u.max; inp.step = u.step || 1; inp.value = u.value;
            const val = document.createElement("span"); val.textContent = String(u.value);
            inp.addEventListener("input", () => {{ val.textContent = inp.value; }});
            inp.addEventListener("change", () => !document.getElementById("marimo-snapshot") && postJson("/api/ui", {{ var_name: u.id, value: Number(inp.value) }}));
            row.append(lbl, inp, val);
          }} else if (u.kind === "dropdown") {{
            const sel = document.createElement("select");
            for (const opt of u.options || []) {{ const o = document.createElement("option"); o.value = opt; o.textContent = opt; o.selected = opt === u.value; sel.appendChild(o); }}
            sel.addEventListener("change", () => !document.getElementById("marimo-snapshot") && postJson("/api/ui", {{ var_name: u.id, value: sel.value }}));
            row.append(lbl, sel);
          }} else {{
            const inp = document.createElement("input"); inp.type = "text"; inp.value = u.value ?? "";
            inp.addEventListener("change", () => !document.getElementById("marimo-snapshot") && postJson("/api/ui", {{ var_name: u.id, value: inp.value }}));
            row.append(lbl, inp);
          }}
          outEl.appendChild(row);
        }} else if (out.kind.type === "error") {{
          const pre = document.createElement("div"); pre.className = "cell-err"; pre.textContent = out.kind.data; outEl.appendChild(pre);
        }} else if (out.kind.type === "text") {{
          const pre = document.createElement("pre"); pre.textContent = out.kind.data; outEl.appendChild(pre);
        }}
        if (out.stdout) {{
          const pre = document.createElement("pre"); pre.textContent = out.stdout; outEl.appendChild(pre);
        }}
        if (outEl.childNodes.length > 0) card.appendChild(outEl);
      }}
      cellsEl.appendChild(card);
    }}

    if (!APP_MODE) {{
      dagErr.hidden = !snap.dag_error;
      dagErr.textContent = snap.dag_error || "";
      dagList.replaceChildren();
      for (const cid of snap.dag.topo_order) {{
        const item = document.createElement("div"); item.className = "dag-item";
        const edges = snap.dag.edges.filter(e => e.from === cid);
        item.innerHTML = "<strong>Cell " + cid + "</strong> (" + esc(snap.dag.statuses[cid] || "fresh") + ")";
        if (edges.length) {{
          const sub = document.createElement("div"); sub.className = "dag-vars";
          sub.textContent = "-> " + edges.map(e => "cell " + e.to + " (" + e.variables.join(",") + ")").join("; ");
          item.appendChild(sub);
        }}
        dagList.appendChild(item);
      }}
    }}
  }}

  document.getElementById("btn-theme").addEventListener("click", () => {{
    const cur = document.documentElement.getAttribute("data-theme");
    document.documentElement.setAttribute("data-theme", cur === "dark" ? "light" : "dark");
  }});
  document.getElementById("btn-run").addEventListener("click", () => postJson("/api/run", {{}}));
  document.getElementById("btn-add").addEventListener("click", () => postJson("/api/cell/add", {{ code: "# new reactive cell\n", hide_code: false }}));
  document.getElementById("btn-runtime").addEventListener("click", () => {{
    const next = snap && snap.dag.mode === "lazy" ? "autorun" : "lazy";
    postJson("/api/mode", {{ mode: next }});
  }});
  document.getElementById("btn-save").addEventListener("click", async () => {{
    const r = await fetch("/api/save", {{ method: "POST" }});
    document.getElementById("btn-save").textContent = r.ok ? "Saved" : "Error";
    setTimeout(() => {{ document.getElementById("btn-save").textContent = "Save .py"; }}, 1500);
  }});

  (async () => {{
    await initWasm();
    const embedded = document.getElementById("marimo-snapshot");
    if (embedded) {{
      snap = JSON.parse(embedded.textContent);
      render();
    }} else {{
      const res = await fetch("/api/state");
      snap = await res.json();
      render();
      try {{
        const proto = location.protocol === "https:" ? "wss:" : "ws:";
        const ws = new WebSocket(proto + "//" + location.host + "/ws");
        ws.onmessage = ev => {{ snap = JSON.parse(ev.data); render(); }};
      }} catch (_) {{}}
    }}
  }})();
}})();
</script>
</body>
</html>"####
    )
}
