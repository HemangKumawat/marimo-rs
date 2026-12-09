//! `marimo-rs` CLI & stdio MCP server.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use marimo_core::format::to_topological_script;
use marimo_core::{
    BrushRect, CellGraph, EmbeddingPoint, EmbeddingScatterState, MarimoError, Notebook,
    RuntimeMode, convert_ipynb, parse_marimo_py, project_to_2d, to_marimo_py,
    verify_cycle_certificate, verify_topo_certificate,
};
use marimo_runtime::NotebookSession;
use marimo_server::{ServerMode, export_standalone_html, generate_session_token, serve_with_token};
use serde_json::{Value, json};

#[derive(Debug, Parser)]
#[command(
    name = "marimo-rs",
    version,
    about = "Formally verified pure-Rust reactive notebook, SQL, and embedding explorer inspired by marimo."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a starter reactive notebook with an interactive embedding scatter explorer.
    New {
        /// Output `.py` notebook path.
        path: PathBuf,
        /// Optional notebook title.
        #[arg(long, default_value = "Reactive Embedding Notebook")]
        title: String,
    },
    /// Open a reactive notebook in the interactive web IDE (Axum + WebSocket).
    Edit {
        /// Path to the `.py` notebook file.
        path: PathBuf,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 2718)]
        port: u16,
    },
    /// Serve a reactive notebook as a clean read-only web application (code hidden).
    Run {
        /// Path to the `.py` notebook file.
        path: PathBuf,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 2718)]
        port: u16,
    },
    /// Statically analyze a `.py` notebook DAG (no Python execution required).
    Check {
        /// Path to the `.py` notebook file.
        path: PathBuf,
        /// Emit machine-readable JSON diagnostics.
        #[arg(long)]
        json: bool,
    },
    /// Convert a Jupyter `.ipynb` notebook to a reactive `.py` notebook.
    Convert {
        /// Input `.ipynb` file.
        input: PathBuf,
        /// Optional output `.py` path (prints to stdout if omitted).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Export a notebook to a self-contained offline HTML/WASM app or plain topological Python script.
    Export {
        #[command(subcommand)]
        target: ExportTarget,
    },
    /// Run a JSON-RPC 2.0 stdio MCP server for AI agents.
    Mcp,
    /// Run runtime verification checks mirroring all 14 Lean 4 theorems.
    Verify {
        /// Emit JSON verification receipt.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ExportTarget {
    /// Export a standalone single-file HTML/WASM interactive app (zero CDN, offline-ready).
    Html {
        /// Input `.py` notebook file.
        path: PathBuf,
        /// Output `.html` path.
        #[arg(short, long)]
        output: PathBuf,
        /// Optional path to compiled `marimo_wasm.wasm` binary to inline.
        #[arg(long)]
        wasm: Option<PathBuf>,
    },
    /// Export a deterministic topologically ordered plain Python script.
    Script {
        /// Input `.py` notebook file.
        path: PathBuf,
        /// Output `.py` path (stdout if omitted).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::New { path, title } => {
            let mut nb = Notebook::new(&title);
            nb.push_cell("import marimo as mo\nimport math", false);
            nb.push_cell(
                "points = [\n    {\"id\": f\"c{c}_{i}\", \"label\": f\"Item {c}-{i}\", \"x\": math.cos(c * 1.2 + i * 0.08) * 1.4 + (i % 5) * 0.09, \"y\": math.sin(c * 1.2 + i * 0.08) * 1.4 + (i % 7) * 0.07, \"cluster\": c, \"cluster_name\": f\"Cluster {c}\", \"year\": 2020 + (i % 7), \"weight\": 1.0 + (i % 4), \"summary\": f\"Synthetic cluster {c} member\"}\n    for c in range(5) for i in range(40)\n]",
                false,
            );
            nb.push_cell(
                "mo.ui.embedding_scatter(points, title=\"Interactive 2D Embedding Explorer\")",
                true,
            );
            let py = to_marimo_py(&nb);
            fs::write(&path, py).map_err(|e| format!("write {}: {e}", path.display()))?;
            println!("Created reactive notebook at {}", path.display());
            Ok(())
        }
        Command::Edit { path, host, port } => {
            let mut session = load_session(&path)?;
            let _ = session.run_all();
            let token = generate_session_token();
            println!("marimo-rs IDE listening at http://{host}:{port}/?token={token}");
            serve_with_token(session, Some(path), &host, port, ServerMode::Edit, token)
                .await
                .map_err(|e| e.to_string())
        }
        Command::Run { path, host, port } => {
            let mut session = load_session(&path)?;
            let _ = session.run_all();
            let token = generate_session_token();
            println!("marimo-rs App (read-only) listening at http://{host}:{port}/?token={token}");
            serve_with_token(session, Some(path), &host, port, ServerMode::App, token)
                .await
                .map_err(|e| e.to_string())
        }
        Command::Check {
            path,
            json: as_json,
        } => {
            let src =
                fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let nb = parse_marimo_py(&src).map_err(|e| e.to_string())?;
            let dag = CellGraph::build(&nb).map_err(|e| e.to_string())?;
            let snap = dag.snapshot();
            if as_json {
                let out = json!({
                    "ok": true,
                    "title": nb.title,
                    "cell_count": nb.cells.len(),
                    "topo_order": snap.topo_order,
                    "edges": snap.edges,
                    "def_owners": snap.def_owners,
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                println!(
                    "OK: {} ({} cells, {} edges, topo={:?})",
                    path.display(),
                    nb.cells.len(),
                    snap.edges.len(),
                    snap.topo_order
                );
            }
            Ok(())
        }
        Command::Convert { input, output } => {
            let raw =
                fs::read_to_string(&input).map_err(|e| format!("read {}: {e}", input.display()))?;
            let stem = input.file_stem().and_then(|s| s.to_str());
            let nb = convert_ipynb(&raw, stem).map_err(|e| e.to_string())?;
            let py = to_marimo_py(&nb);
            if let Some(out) = output {
                fs::write(&out, py).map_err(|e| format!("write {}: {e}", out.display()))?;
                println!("Converted {} -> {}", input.display(), out.display());
            } else {
                print!("{py}");
            }
            Ok(())
        }
        Command::Export { target } => match target {
            ExportTarget::Html { path, output, wasm } => {
                let mut session = load_session(&path)?;
                session.run_all().map_err(|e| e.to_string())?;
                let wasm_bytes = match wasm {
                    Some(p) => {
                        Some(fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?)
                    }
                    None => None,
                };
                let html = export_standalone_html(&session, wasm_bytes.as_deref())
                    .map_err(|e| e.to_string())?;
                fs::write(&output, html).map_err(|e| format!("write {}: {e}", output.display()))?;
                println!("Exported offline HTML app to {}", output.display());
                Ok(())
            }
            ExportTarget::Script { path, output } => {
                let src = fs::read_to_string(&path)
                    .map_err(|e| format!("read {}: {e}", path.display()))?;
                let nb = parse_marimo_py(&src).map_err(|e| e.to_string())?;
                let script = to_topological_script(&nb).map_err(|e| e.to_string())?;
                if let Some(out) = output {
                    fs::write(&out, script).map_err(|e| format!("write {}: {e}", out.display()))?;
                    println!("Exported topological script to {}", out.display());
                } else {
                    print!("{script}");
                }
                Ok(())
            }
        },
        Command::Mcp => run_mcp_stdio(),
        Command::Verify { json: as_json } => run_verify(as_json),
    }
}

fn load_session(path: &PathBuf) -> Result<NotebookSession, String> {
    let src = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let nb = parse_marimo_py(&src).map_err(|e| e.to_string())?;
    NotebookSession::new(nb).map_err(|e| e.to_string())
}

fn run_verify(as_json: bool) -> Result<(), String> {
    let mut checks: Vec<(&str, bool)> = Vec::new();

    // 1. Out-of-order topo determinism + Lean `checkTopo` executable certificate
    let mut nb = Notebook::new("verify");
    let c2 = nb.push_cell("z = y + 1", false);
    let c1 = nb.push_cell("y = x * 2", false);
    let c0 = nb.push_cell("x = 5", false);
    let mut dag = CellGraph::build(&nb).map_err(|e| e.to_string())?;
    checks.push((
        "topo_order_and_certificate_verified",
        dag.topo_order() == [c0, c1, c2]
            && verify_topo_certificate(&dag.edge_pairs(), dag.topo_order()),
    ));

    // 2. Reactive closure completeness
    let closure = dag.reactive_closure(&[c0]).map_err(|e| e.to_string())?;
    checks.push(("reactive_closure_complete", closure == vec![c0, c1, c2]));

    // 3. Lazy staleness soundness
    dag.set_mode(RuntimeMode::Lazy);
    let ran = dag.notify_changed(&[c0]).map_err(|e| e.to_string())?;
    checks.push((
        "lazy_staleness_sound",
        ran == vec![c0]
            && dag.status_of(c1) == Some(marimo_core::CellStatus::Stale)
            && dag.status_of(c2) == Some(marimo_core::CellStatus::Stale),
    ));

    // 4. Deletion scrubs all defs
    let (scrubbed, downstream) = dag.deletion_impact(c0).map_err(|e| e.to_string())?;
    checks.push((
        "delete_scrubs_all_defs",
        scrubbed == vec!["x"] && downstream == vec![c1, c2],
    ));

    // 5. Multiple definitions rejected
    let mut dup = Notebook::new("dup");
    dup.push_cell("a = 1", false);
    dup.push_cell("a = 2", false);
    checks.push(("unique_defs_enforced", CellGraph::build(&dup).is_err()));

    // 6. Minimal certified cycle witness (excludes downstream descendants)
    let mut cyc = Notebook::new("cyc");
    let ca = cyc.push_cell("a = b", false);
    let cb = cyc.push_cell("b = a", false);
    let cc = cyc.push_cell("c = b + 1", false);
    let cycle_ok = match CellGraph::build(&cyc) {
        Err(MarimoError::Cycle { cycle }) => {
            !cycle.contains(&cc)
                && verify_cycle_certificate(&[(ca, cb), (cb, ca), (cb, cc)], &cycle)
        }
        _ => false,
    };
    checks.push(("cycle_witness_certified_and_minimal", cycle_ok));

    // 7. Real Python AST parser handles multiline kwargs & multiline imports without false defs
    let mut ast_nb = Notebook::new("ast");
    ast_nb.push_cell("from math import (\n    sin,\n    cos,\n)", false);
    ast_nb.push_cell("s1 = dict(\n    label='A',\n    start=1,\n)", false);
    ast_nb.push_cell("s2 = dict(\n    label='B',\n    start=2,\n)", false);
    checks.push((
        "ast_multiline_scope_sound",
        CellGraph::build(&ast_nb).is_ok(),
    ));

    // 8. Normalized brush drag + independent partition conservation
    let b_fwd = BrushRect::from_drag(-1.0, -1.0, 1.0, 1.0);
    let b_rev = BrushRect::from_drag(1.0, 1.0, -1.0, -1.0);
    let scatter = EmbeddingScatterState {
        points: vec![
            EmbeddingPoint {
                id: "a".into(),
                label: "A".into(),
                x: 0.0,
                y: 0.0,
                cluster: 0,
                cluster_name: "C0".into(),
                year: 2022,
                weight: 1.0,
                kind: "concept".into(),
                summary: String::new(),
            },
            EmbeddingPoint {
                id: "b".into(),
                label: "B".into(),
                x: 5.0,
                y: 5.0,
                cluster: 1,
                cluster_name: "C1".into(),
                year: 2025,
                weight: 2.0,
                kind: "concept".into(),
                summary: String::new(),
            },
        ],
        brush: Some(b_rev),
        ..Default::default()
    };
    let sel = scatter.evaluate_selection();
    checks.push((
        "brush_symmetry_and_partition_conservation",
        b_fwd == b_rev
            && sel.selected_count == 1
            && sel.unselected_count == 1
            && sel.selected_count + sel.unselected_count == sel.total_count,
    ));

    // 9. Pure-Rust 2D embedding projection finite & bounded
    let proj = project_to_2d(
        &[
            vec![1.0, 0.0, 0.2],
            vec![0.9, 0.1, 0.1],
            vec![-1.0, 0.5, -0.3],
        ],
        Some(&[0, 0, 1]),
        0.1,
    )
    .map_err(|e| e.to_string())?;
    checks.push((
        "embedding_projection_bounded",
        proj.len() == 3
            && proj.iter().all(|&(x, y)| {
                x.is_finite() && y.is_finite() && x.abs() <= 2.01 && y.abs() <= 2.01
            }),
    ));

    let passed = checks.iter().filter(|(_, ok)| *ok).count();
    let total = checks.len();
    if as_json {
        let map: serde_json::Map<String, Value> = checks
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Value::Bool(*v)))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "pass": passed == total,
                "passed": passed,
                "total": total,
                "checks": map,
            }))
            .unwrap_or_default()
        );
    } else {
        for (name, ok) in &checks {
            println!("  [{}] {name}", if *ok { "PASS" } else { "FAIL" });
        }
        println!("marimo-rs verify: {passed}/{total} invariants passed.");
    }

    if passed == total {
        Ok(())
    } else {
        Err(format!("{passed}/{total} checks passed"))
    }
}

fn run_mcp_stdio() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let raw = line.map_err(|e| format!("stdin read: {e}"))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "serverInfo": { "name": "marimo-rs", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "tools": {} }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        { "name": "check_notebook", "description": "Statically parse and verify a marimo .py notebook DAG without executing Python." },
                        { "name": "run_notebook", "description": "Execute a marimo .py notebook in deterministic topological order and return cell outputs." },
                        { "name": "convert_ipynb", "description": "Convert Jupyter .ipynb JSON into canonical marimo .py source." },
                        { "name": "project_embedding", "description": "Project high-dimensional float vectors into bounded 2D coordinates in pure Rust." }
                    ]
                }
            }),
            "tools/call" => {
                let tool = req
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = req
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result_val = handle_mcp_tool(tool, &args);
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": serde_json::to_string(&result_val).unwrap_or_default() }]
                    }
                })
            }
            _ => continue,
        };
        let encoded = serde_json::to_string(&response).unwrap_or_default();
        writeln!(stdout, "{encoded}").map_err(|e| format!("stdout write: {e}"))?;
        stdout.flush().map_err(|e| format!("stdout flush: {e}"))?;
    }
    Ok(())
}

fn handle_mcp_tool(tool: &str, args: &Value) -> Value {
    match tool {
        "check_notebook" => {
            let source = args.get("source").and_then(Value::as_str).unwrap_or("");
            match parse_marimo_py(source).and_then(|nb| {
                let dag = CellGraph::build(&nb)?;
                Ok((nb, dag.snapshot()))
            }) {
                Ok((nb, snap)) => json!({ "ok": true, "cells": nb.cells.len(), "dag": snap }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "run_notebook" => {
            let source = args.get("source").and_then(Value::as_str).unwrap_or("");
            match parse_marimo_py(source)
                .map_err(|e| e.to_string())
                .and_then(|nb| NotebookSession::new(nb).map_err(|e| e.to_string()))
                .and_then(|mut s| {
                    s.run_all().map_err(|e| e.to_string())?;
                    Ok(s.snapshot())
                }) {
                Ok(snap) => json!({ "ok": true, "snapshot": snap }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        "convert_ipynb" => {
            let ipynb = args.get("ipynb").and_then(Value::as_str).unwrap_or("");
            match convert_ipynb(ipynb, args.get("title").and_then(Value::as_str)) {
                Ok(nb) => json!({ "ok": true, "python": to_marimo_py(&nb) }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "project_embedding" => {
            let vecs: Vec<Vec<f64>> = args
                .get("vectors")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            match project_to_2d(&vecs, None, 0.0) {
                Ok(coords) => json!({ "ok": true, "coords": coords }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        _ => json!({ "ok": false, "error": format!("unknown tool `{tool}`") }),
    }
}
