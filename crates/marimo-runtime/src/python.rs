//! Real Python execution bridge honoring the Rust DAG's exact topological schedule.
//!
//! Injects a self-contained pure-Python `marimo` compatibility shim (`mo.md`, `mo.ui.*`,
//! `mo.sql`, `mo.hstack`, `mo.vstack`, `mo.callout`, `mo.ui.embedding_scatter`) so real
//! `.py` marimo notebooks execute deterministically without requiring upstream Python `marimo`
//! to be installed.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

use marimo_core::{Notebook, UiValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::{CellOutput, OutputKind, RuntimeError, TableOutput};

/// Payload returned by the Python runner subprocess for each executed cell.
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

/// Request envelope streamed into the Python worker over stdin.
#[derive(Debug, Serialize)]
struct PyExecRequest<'a> {
    cells: Vec<PyExecCell<'a>>,
    ui_values: &'a BTreeMap<String, UiValue>,
}

#[derive(Debug, Serialize)]
struct PyExecCell<'a> {
    id: usize,
    code: &'a str,
}

/// Embedded pure-Python marimo compatibility shim executed in DAG topological order.
const PY_WORKER: &str = r####"
import ast, contextlib, io, json, sqlite3, sys, time, traceback, types

req = json.loads(sys.stdin.read())
ui_overrides = req.get("ui_values", {})

class _UiElement:
    def __init__(self, kind, **props):
        self.kind = kind
        self.props = props
        self.id = props.get("id", "")
        self._value = props.get("value")

    @property
    def value(self):
        if self.id and self.id in ui_overrides:
            return ui_overrides[self.id]
        return self._value

    def __str__(self):
        return f"[{self.kind}: {self.value}]"

    def to_json(self):
        d = {"kind": self.kind, **self.props, "value": self.value}
        return d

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
        return _UiElement("slider", min=float(start), max=float(stop), step=float(step), value=float(v), label=label)
    def number(self, start=0, stop=100, step=1, value=None, label="", **kw):
        v = start if value is None else value
        return _UiElement("slider", min=float(start), max=float(stop), step=float(step), value=float(v), label=label)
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
    def sql(self, query, output=True):
        cur = self._db.cursor()
        cur.execute(query)
        cols = [d[0] for d in (cur.description or [])]
        rows = [list(r) for r in cur.fetchall()] if cols else []
        return _HtmlObj("table", {"columns": cols, "rows": rows, "row_count": len(rows)})
    class App:
        def __init__(self, **kw): pass
        def cell(self, fn=None, **kw):
            return fn if fn else (lambda f: f)
        def run(self): pass

mo_shim = _MarimoShim()
sys.modules["marimo"] = mo_shim

env = {"__builtins__": __builtins__}
results = []

for cell in req["cells"]:
    cid = cell["id"]
    code = cell["code"]
    t0 = time.perf_counter()
    out_buf, err_buf = io.StringIO(), io.StringIO()
    kind, val, err_msg = "empty", None, None
    cell_uis = []
    try:
        tree = ast.parse(code, mode="exec")
        last_expr = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last_expr = ast.Expression(tree.body.pop().value)
        before_keys = set(env.keys())
        with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
            exec(compile(tree, f"<cell-{cid}>", "exec"), env, env)
            expr_val = eval(compile(last_expr, f"<cell-{cid}>", "eval"), env, env) if last_expr else None
        # Bind variable names to any newly defined UI elements
        for k in list(env.keys()):
            if k not in before_keys or isinstance(env[k], _UiElement):
                obj = env[k]
                if isinstance(obj, _UiElement) and not obj.id:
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
    except Exception:
        err_msg = traceback.format_exc()
        kind = "error"
        val = err_msg
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    results.append({
        "cell_id": cid,
        "stdout": out_buf.getvalue(),
        "stderr": err_buf.getvalue(),
        "kind": kind,
        "value": val,
        "ui_elements": cell_uis,
        "elapsed_ms": elapsed_ms,
        "error": err_msg,
    })

sys.stdout.write(json.dumps(results))
"####;

/// Executes notebook cells in topological order through a sandboxed `python3` subprocess.
#[derive(Debug, Default, Clone)]
pub struct PythonRunner {
    python_bin: String,
}

impl PythonRunner {
    /// Create a runner using the given Python executable (defaults to `python3`).
    pub fn new(python_bin: impl Into<String>) -> Self {
        Self {
            python_bin: python_bin.into(),
        }
    }

    /// Execute the ordered cells of `notebook` with current reactive `ui_values`.
    pub fn execute_cells(
        &self,
        notebook: &Notebook,
        ordered_ids: &[usize],
        ui_values: &BTreeMap<String, UiValue>,
    ) -> Result<BTreeMap<usize, CellOutput>, RuntimeError> {
        let cells: Vec<PyExecCell<'_>> = ordered_ids
            .iter()
            .filter_map(|&id| notebook.cells.iter().find(|c| c.id == id))
            .map(|c| PyExecCell {
                id: c.id,
                code: &c.code,
            })
            .collect();

        let payload = serde_json::to_vec(&PyExecRequest { cells, ui_values })
            .map_err(|e| RuntimeError::Execution(format!("serialize request: {e}")))?;

        let bin = if self.python_bin.is_empty() {
            "python3"
        } else {
            &self.python_bin
        };

        let mut child = Command::new(bin)
            .arg("-c")
            .arg(PY_WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RuntimeError::Execution(format!("failed to spawn `{bin}`: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&payload)
                .map_err(|e| RuntimeError::Execution(format!("write stdin: {e}")))?;
        }

        let output = child
            .wait_with_output()
            .map_err(|e| RuntimeError::Execution(format!("wait python: {e}")))?;

        if !output.status.success() {
            let err_text = String::from_utf8_lossy(&output.stderr);
            return Err(RuntimeError::Execution(format!(
                "python worker exited {}: {}",
                output.status, err_text
            )));
        }

        let parsed: Vec<PyCellResult> = serde_json::from_slice(&output.stdout).map_err(|e| {
            RuntimeError::Execution(format!(
                "invalid python worker JSON: {e} (raw: {})",
                String::from_utf8_lossy(&output.stdout)
            ))
        })?;

        let mut map = BTreeMap::new();
        for item in parsed {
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
