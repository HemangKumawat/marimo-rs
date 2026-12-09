//! Long-lived Python execution worker honoring the Rust DAG's exact incremental schedule.
//!
//! At startup the worker duplicates FD 1 into a private protocol channel and redirects FD 1 -> FD 2
//! (`os.dup2(2, 1)`), so user `print()` or C-level stdout writes can NEVER corrupt the line-delimited
//! JSON protocol. Supports incremental `run`, global `scrub`, full `reset`, `BaseException`
//! isolation (`sys.exit()` never kills the kernel), typed widget coercion (`int` sliders stay `int`),
//! and parameterized `mo.sql(query, params=...)`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use marimo_core::{Notebook, UiValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::{CellOutput, OutputKind, RuntimeError, TableOutput};

/// Payload returned by the Python worker for each executed cell.
#[derive(Debug, Deserialize)]
struct PyCellResult {
    cell_id: usize,
    stdout: String,
    stderr: String,
    kind: String,
    value: Value,
    #[serde(default)]
    ui_elements: Vec<Value>,
    elapsed_ms: f64,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PyWorkerReply {
    ok: bool,
    #[serde(default)]
    results: Vec<PyCellResult>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct PyExecCell<'a> {
    id: usize,
    code: &'a str,
    parents: Vec<usize>,
}

/// Embedded persistent pure-Python marimo compatibility worker.
const PY_WORKER: &str = r####"
import ast, contextlib, io, json, os, sqlite3, sys, time, traceback, types

# Isolate JSON protocol on a private duplicated FD so user/C stdout never corrupts frames.
_proto_fd = os.dup(1)
os.dup2(2, 1)
_proto = os.fdopen(_proto_fd, "w", encoding="utf-8", buffering=1)

ui_overrides = {}

def _coerce_value(template, raw):
    if raw is None or template is None:
        return raw
    if isinstance(template, bool):
        if isinstance(raw, bool):
            return raw
        if isinstance(raw, str):
            return raw.strip().lower() in ("1", "true", "yes", "on")
        return bool(raw)
    if isinstance(template, int):
        try:
            return int(round(float(raw)))
        except Exception:
            return template
    if isinstance(template, float):
        try:
            return float(raw)
        except Exception:
            return template
    if isinstance(template, str):
        return str(raw)
    return raw

class _UiElement:
    def __init__(self, kind, **props):
        self.kind = kind
        self.props = props
        self.id = props.get("id", "")
        self._value = props.get("value")

    @property
    def value(self):
        if self.id and self.id in ui_overrides:
            return _coerce_value(self._value, ui_overrides[self.id])
        return self._value

    def __str__(self):
        return f"[{self.kind}: {self.value}]"

    def to_json(self):
        return {"kind": self.kind, **self.props, "value": self.value}

class _HtmlObj:
    def __init__(self, kind, content):
        self.kind = kind
        self.content = content
    def callout(self, kind="info", title=""):
        return _HtmlObj("markdown", f"> **{title or kind.upper()}**\n>\n> {self.content}")
    def __str__(self):
        return str(self.content)

class _UiNamespace:
    def slider(self, start, stop, step=1, value=None, label="", **kw):
        v = start if value is None else value
        all_int = all(isinstance(x, int) and not isinstance(x, bool) for x in (start, stop, step, v))
        if all_int:
            return _UiElement("slider", min=int(start), max=int(stop), step=int(step), value=int(v), label=label)
        return _UiElement("slider", min=float(start), max=float(stop), step=float(step), value=float(v), label=label)
    def number(self, start=0, stop=100, step=1, value=None, label="", **kw):
        return self.slider(start, stop, step=step, value=value, label=label, **kw)
    def text(self, value="", placeholder="", label="", **kw):
        return _UiElement("text", value=str(value), placeholder=str(placeholder), label=label)
    def dropdown(self, options, value=None, label="", **kw):
        opts = list(options.keys()) if isinstance(options, dict) else [str(o) for o in options]
        v = opts[0] if (value is None and opts) else ("" if value is None else str(value))
        return _UiElement("dropdown", options=opts, value=v, label=label)
    def checkbox(self, value=False, label="", **kw):
        return _UiElement("checkbox", value=bool(value), label=label)
    def switch(self, value=False, label="", **kw):
        return _UiElement("checkbox", value=bool(value), label=label)
    def table(self, data, label="", **kw):
        return _HtmlObj("table", data)
    def embedding_scatter(self, points, edges=None, title="Embedding Space", **kw):
        return _UiElement("embedding_scatter", title=title, points=points, edges=edges or [], value=None)
    def altair_chart(self, chart, **kw):
        if isinstance(chart, dict) and "points" in chart:
            return _UiElement("embedding_scatter", title=chart.get("title", "Embedding"), points=chart["points"], edges=chart.get("edges", []), value=None)
        return _HtmlObj("text", repr(chart))

class _MarimoShim(types.ModuleType):
    def __init__(self):
        super().__init__("marimo")
        self.ui = _UiNamespace()
        self._db = sqlite3.connect(":memory:")
    def reset_db(self):
        try:
            self._db.close()
        except Exception:
            pass
        self._db = sqlite3.connect(":memory:")
    def md(self, text):
        return _HtmlObj("markdown", str(text))
    def Html(self, text):
        return _HtmlObj("html", str(text))
    def hstack(self, items, **kw):
        return _HtmlObj("markdown", " · ".join(str(i) for i in items))
    def vstack(self, items, **kw):
        return _HtmlObj("markdown", "\n\n".join(str(i) for i in items))
    def accordion(self, items):
        return _HtmlObj("markdown", "\n\n".join(f"### {k}\n{v}" for k, v in items.items()))
    def sql(self, query, params=None, output=True):
        cur = self._db.cursor()
        if params is None:
            cur.execute(query)
        else:
            cur.execute(query, params)
        cols = [d[0] for d in (cur.description or [])]
        rows = [list(r) for r in cur.fetchall()] if cols else []
        self._db.commit()
        return _HtmlObj("table", {"columns": cols, "rows": rows, "row_count": len(rows)})
    class App:
        def __init__(self, **kw): pass
        def cell(self, fn=None, **kw):
            return fn if fn else (lambda f: f)
        def run(self): pass

mo_shim = _MarimoShim()
sys.modules["marimo"] = mo_shim

env = {"__builtins__": __builtins__}
failed_cells = set()

def _send(obj):
    _proto.write(json.dumps(obj, default=str) + "\n")
    _proto.flush()

for raw_line in sys.stdin:
    raw_line = raw_line.strip()
    if not raw_line:
        continue
    try:
        req = json.loads(raw_line)
    except Exception as exc:
        _send({"ok": False, "error": f"bad json request: {exc}"})
        continue

    op = req.get("op", "run")
    if op == "reset":
        env.clear()
        env["__builtins__"] = __builtins__
        failed_cells.clear()
        mo_shim.reset_db()
        _send({"ok": True, "results": []})
        continue

    if op == "scrub":
        for name in req.get("names", []):
            env.pop(name, None)
        for cid in req.get("clear_failed", []):
            failed_cells.discard(cid)
        _send({"ok": True, "results": []})
        continue

    if op == "run":
        ui_overrides = req.get("ui_values", {})
        results = []
        for cell in req.get("cells", []):
            cid = cell["id"]
            code = cell["code"]
            parents = cell.get("parents", [])
            t0 = time.perf_counter()
            out_buf, err_buf = io.StringIO(), io.StringIO()
            kind, val, err_msg = "empty", None, None
            cell_uis = []

            bad_parents = [p for p in parents if p in failed_cells]
            if bad_parents:
                failed_cells.add(cid)
                err_msg = f"Skipped: upstream cell(s) {bad_parents} raised an error."
                kind = "error"
                val = err_msg
                results.append({
                    "cell_id": cid, "stdout": "", "stderr": "",
                    "kind": kind, "value": val, "ui_elements": [],
                    "elapsed_ms": (time.perf_counter() - t0) * 1000.0,
                    "error": err_msg,
                })
                continue

            failed_cells.discard(cid)
            before_keys = set(env.keys())
            try:
                tree = ast.parse(code, mode="exec")
                last_expr = None
                if tree.body and isinstance(tree.body[-1], ast.Expr):
                    last_expr = ast.Expression(tree.body.pop().value)
                with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                    exec(compile(tree, f"<cell-{cid}>", "exec"), env, env)
                    expr_val = eval(compile(last_expr, f"<cell-{cid}>", "eval"), env, env) if last_expr else None

                # Bind variable names to UI elements defined in this cell
                for k in list(env.keys()):
                    if k.startswith("_") and k != "__builtins__":
                        continue
                    obj = env[k]
                    if isinstance(obj, _UiElement) and (k not in before_keys or not obj.id):
                        obj.id = k
                        obj.props["id"] = k
                        cell_uis.append(obj.to_json())

                if isinstance(expr_val, _UiElement):
                    if not expr_val.id:
                        expr_val.id = f"ui_{cid}"
                        expr_val.props["id"] = expr_val.id
                    if not any(u.get("id") == expr_val.id for u in cell_uis):
                        cell_uis.append(expr_val.to_json())
                    kind = "embedding_scatter" if expr_val.kind == "embedding_scatter" else "ui"
                    val = expr_val.to_json()
                elif isinstance(expr_val, _HtmlObj):
                    kind = expr_val.kind
                    val = expr_val.content
                elif expr_val is not None:
                    kind = "text"
                    val = repr(expr_val)
            except BaseException as exc:
                if isinstance(exc, KeyboardInterrupt):
                    err_msg = "Interrupted by user (SIGINT)."
                else:
                    err_msg = traceback.format_exc()
                failed_cells.add(cid)
                kind = "error"
                val = err_msg
            finally:
                # Scrub `_`-prefixed cell-local variables so they never leak to other cells.
                for k in list(env.keys()):
                    if k.startswith("_") and k != "__builtins__":
                        env.pop(k, None)

            results.append({
                "cell_id": cid,
                "stdout": out_buf.getvalue(),
                "stderr": err_buf.getvalue(),
                "kind": kind,
                "value": val,
                "ui_elements": cell_uis,
                "elapsed_ms": (time.perf_counter() - t0) * 1000.0,
                "error": err_msg,
            })

        _send({"ok": True, "results": results})
        continue

    _send({"ok": False, "error": f"unknown op: {op}"})
"####;

struct WorkerProcess {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl std::fmt::Debug for WorkerProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerProcess")
            .field("pid", &self.child.id())
            .finish_non_exhaustive()
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Persistent Python kernel bridge executing incremental DAG slices in topological order.
#[derive(Debug, Default)]
pub struct PythonRunner {
    python_bin: String,
    worker: Option<WorkerProcess>,
}

impl PythonRunner {
    /// Create a runner using the given Python executable (defaults to `python3`).
    pub fn new(python_bin: impl Into<String>) -> Self {
        Self {
            python_bin: python_bin.into(),
            worker: None,
        }
    }

    fn ensure_worker(&mut self) -> Result<&mut WorkerProcess, RuntimeError> {
        let alive = self
            .worker
            .as_mut()
            .is_some_and(|w| matches!(w.child.try_wait(), Ok(None)));
        if !alive {
            self.worker = None;
            let bin = if self.python_bin.is_empty() {
                "python3"
            } else {
                &self.python_bin
            };
            let mut child = Command::new(bin)
                .arg("-u")
                .arg("-c")
                .arg(PY_WORKER)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| RuntimeError::Execution(format!("failed to spawn `{bin}`: {e}")))?;

            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| RuntimeError::Execution("missing python worker stdin".to_owned()))?;
            let stdout = child.stdout.take().ok_or_else(|| {
                RuntimeError::Execution("missing python worker stdout".to_owned())
            })?;
            self.worker = Some(WorkerProcess {
                child,
                stdin: BufWriter::new(stdin),
                stdout: BufReader::new(stdout),
            });
        }
        self.worker
            .as_mut()
            .ok_or_else(|| RuntimeError::Execution("worker init failed".to_owned()))
    }

    fn roundtrip(&mut self, req: &Value) -> Result<PyWorkerReply, RuntimeError> {
        let line = serde_json::to_string(req)
            .map_err(|e| RuntimeError::Execution(format!("serialize worker request: {e}")))?;
        let worker = self.ensure_worker()?;
        if let Err(e) = writeln!(worker.stdin, "{line}").and_then(|()| worker.stdin.flush()) {
            self.worker = None;
            return Err(RuntimeError::Execution(format!("write worker stdin: {e}")));
        }
        let mut resp_line = String::new();
        let n = match worker.stdout.read_line(&mut resp_line) {
            Ok(n) => n,
            Err(e) => {
                self.worker = None;
                return Err(RuntimeError::Execution(format!("read worker stdout: {e}")));
            }
        };
        if n == 0 {
            self.worker = None;
            return Err(RuntimeError::Execution(
                "python worker exited unexpectedly".to_owned(),
            ));
        }
        serde_json::from_str(&resp_line).map_err(|e| {
            self.worker = None;
            RuntimeError::Execution(format!("invalid worker JSON: {e}"))
        })
    }

    /// Clear all globals and SQLite state in the persistent worker (used before `run_all`).
    pub fn reset_env(&mut self) -> Result<(), RuntimeError> {
        if self.worker.is_none() {
            return Ok(());
        }
        let reply = self.roundtrip(&serde_json::json!({ "op": "reset" }))?;
        if !reply.ok {
            return Err(RuntimeError::Execution(
                reply.error.unwrap_or_else(|| "reset failed".to_owned()),
            ));
        }
        Ok(())
    }

    /// Kill the persistent worker immediately (e.g., to interrupt a stuck cell).
    pub fn kill_worker(&mut self) {
        self.worker = None;
    }

    /// Scrub specific global variable names from the persistent worker so deleted or
    /// re-executed cells leave zero hidden state behind.
    pub fn scrub_globals(
        &mut self,
        names: &BTreeSet<String>,
        clear_failed: &[usize],
    ) -> Result<(), RuntimeError> {
        if self.worker.is_none() || (names.is_empty() && clear_failed.is_empty()) {
            return Ok(());
        }
        let name_vec: Vec<&str> = names.iter().map(String::as_str).collect();
        let reply = self.roundtrip(&serde_json::json!({
            "op": "scrub",
            "names": name_vec,
            "clear_failed": clear_failed,
        }))?;
        if !reply.ok {
            return Err(RuntimeError::Execution(
                reply.error.unwrap_or_else(|| "scrub failed".to_owned()),
            ));
        }
        Ok(())
    }

    /// Execute only `ordered_ids` in topological order inside the persistent worker.
    pub fn execute_cells(
        &mut self,
        notebook: &Notebook,
        ordered_ids: &[usize],
        parents_map: &BTreeMap<usize, Vec<usize>>,
        ui_values: &BTreeMap<String, UiValue>,
    ) -> Result<BTreeMap<usize, CellOutput>, RuntimeError> {
        if ordered_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let cells: Vec<PyExecCell<'_>> = ordered_ids
            .iter()
            .filter_map(|&id| notebook.cells.iter().find(|c| c.id == id))
            .map(|c| PyExecCell {
                id: c.id,
                code: &c.code,
                parents: parents_map.get(&c.id).cloned().unwrap_or_default(),
            })
            .collect();

        let req = serde_json::json!({
            "op": "run",
            "cells": cells,
            "ui_values": ui_values,
        });
        let reply = self.roundtrip(&req)?;
        if !reply.ok {
            return Err(RuntimeError::Execution(
                reply
                    .error
                    .unwrap_or_else(|| "python worker execution failed".to_owned()),
            ));
        }

        let mut map = BTreeMap::new();
        for item in reply.results {
            let output_kind = match item.kind.as_str() {
                "markdown" => {
                    OutputKind::Markdown(item.value.as_str().unwrap_or_default().to_owned())
                }
                "html" => OutputKind::Html(item.value.as_str().unwrap_or_default().to_owned()),
                "table" => OutputKind::Table(parse_table_value(&item.value, item.elapsed_ms)),
                "embedding_scatter" => OutputKind::EmbeddingScatter(item.value),
                "ui" => OutputKind::Ui(item.value),
                "error" => {
                    OutputKind::Error(item.error.clone().unwrap_or_else(|| item.value.to_string()))
                }
                "text" => OutputKind::Text(
                    item.value
                        .as_str()
                        .map_or_else(|| item.value.to_string(), ToOwned::to_owned),
                ),
                _ => OutputKind::Empty,
            };

            map.insert(
                item.cell_id,
                CellOutput {
                    cell_id: item.cell_id,
                    kind: output_kind,
                    stdout: item.stdout,
                    stderr: item.stderr,
                    ui_elements: item.ui_elements,
                    elapsed_ms: item.elapsed_ms,
                },
            );
        }

        Ok(map)
    }
}

fn parse_table_value(val: &Value, elapsed_ms: f64) -> TableOutput {
    if let Some(obj) = val.as_object()
        && let Some(cols) = obj.get("columns").and_then(Value::as_array)
        && let Some(rows) = obj.get("rows").and_then(Value::as_array)
    {
        let columns: Vec<String> = cols
            .iter()
            .map(|c| c.as_str().unwrap_or("").to_owned())
            .collect();
        let parsed_rows: Vec<Vec<Value>> =
            rows.iter().filter_map(|r| r.as_array().cloned()).collect();
        let row_count = parsed_rows.len();
        return TableOutput {
            columns,
            rows: parsed_rows,
            row_count,
            elapsed_ms,
        };
    }
    if let Some(arr) = val.as_array()
        && let Some(first) = arr.first().and_then(Value::as_object)
    {
        let columns: Vec<String> = first.keys().cloned().collect();
        let parsed_rows: Vec<Vec<Value>> = arr
            .iter()
            .filter_map(|r| {
                let obj = r.as_object()?;
                Some(
                    columns
                        .iter()
                        .map(|c| obj.get(c).cloned().unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .collect();
        let row_count = parsed_rows.len();
        return TableOutput {
            columns,
            rows: parsed_rows,
            row_count,
            elapsed_ms,
        };
    }
    TableOutput {
        columns: vec!["value".to_owned()],
        rows: vec![vec![val.clone()]],
        row_count: 1,
        elapsed_ms,
    }
}
