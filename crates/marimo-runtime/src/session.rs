//! Live incremental reactive [`NotebookSession`] coordinating the verified DAG, persistent
//! Python worker, native SQLite engine, and reactive UI widgets.
//!
//! Honors `proof/ReactiveDag.lean` Theorem 7 (`incremental_equiv_full_rerun`): editing a cell or
//! mutating a UI widget scrubs ONLY the affected closure's prior globals and re-executes ONLY the
//! affected downstream closure in deterministic topological order.

use std::collections::{BTreeMap, BTreeSet};

use marimo_core::{
    Cell, CellGraph, CellStatus, DagSnapshot, MarimoError, Notebook, RuntimeMode, UiValue,
    analyze_python_cell,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::python::PythonRunner;
use crate::sql::SqlEngine;

/// Runtime execution errors.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// Core DAG / parsing error.
    #[error(transparent)]
    Core(#[from] MarimoError),
    /// Native SQL execution error.
    #[error("SQL error: {0}")]
    Sql(String),
    /// Cell execution error.
    #[error("execution error: {0}")]
    Execution(String),
}

/// Structured tabular output produced by `mo.sql(...)` or `mo.ui.table(...)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableOutput {
    /// Column headers.
    pub columns: Vec<String>,
    /// Data rows.
    pub rows: Vec<Vec<Value>>,
    /// Total row count.
    pub row_count: usize,
    /// Execution time in milliseconds.
    pub elapsed_ms: f64,
}

/// Typed output payload emitted by executing a cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum OutputKind {
    /// No direct return value (pure side-effect or import cell).
    Empty,
    /// Rendered Markdown string (`mo.md`).
    Markdown(String),
    /// Raw HTML fragment (`mo.Html`).
    Html(String),
    /// Plain text value representation.
    Text(String),
    /// Structured table (`mo.sql` / `mo.ui.table`).
    Table(TableOutput),
    /// Interactive UI element descriptor.
    Ui(Value),
    /// Interactive 2D brushable embedding scatter descriptor.
    EmbeddingScatter(Value),
    /// Execution traceback / error string.
    Error(String),
}

/// Complete execution result for one cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellOutput {
    /// Cell ID.
    pub cell_id: usize,
    /// Primary rich output.
    pub kind: OutputKind,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
    /// UI controls defined in this cell.
    pub ui_elements: Vec<Value>,
    /// Execution duration in milliseconds.
    pub elapsed_ms: f64,
}

/// Full serializable session snapshot sent to the Web IDE / App UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Notebook document (metadata + cells + static analysis).
    pub notebook: Notebook,
    /// Verified reactive DAG snapshot (edges, topological order, persistent cell statuses, mode).
    pub dag: DagSnapshot,
    /// Latest execution output per cell.
    pub outputs: BTreeMap<usize, CellOutput>,
    /// Current reactive UI element values.
    pub ui_values: BTreeMap<String, UiValue>,
    /// Non-fatal DAG diagnostic if the current notebook has a cycle or duplicate definition.
    pub dag_error: Option<String>,
}

/// Stateful incremental reactive notebook session.
#[derive(Debug)]
pub struct NotebookSession {
    notebook: Notebook,
    dag: Option<CellGraph>,
    dag_error: Option<String>,
    sql: SqlEngine,
    python: PythonRunner,
    outputs: BTreeMap<usize, CellOutput>,
    statuses: BTreeMap<usize, CellStatus>,
    ui_values: BTreeMap<String, UiValue>,
    mode: RuntimeMode,
    has_initialized_worker: bool,
}

impl NotebookSession {
    /// Create a live reactive session for `notebook`.
    pub fn new(notebook: Notebook) -> Result<Self, RuntimeError> {
        let sql = SqlEngine::open_in_memory()?;
        let mut statuses = BTreeMap::new();
        for c in &notebook.cells {
            statuses.insert(
                c.id,
                if c.disabled {
                    CellStatus::Disabled
                } else {
                    CellStatus::Stale
                },
            );
        }
        let mut session = Self {
            notebook,
            dag: None,
            dag_error: None,
            sql,
            python: PythonRunner::new("python3"),
            outputs: BTreeMap::new(),
            statuses,
            ui_values: BTreeMap::new(),
            mode: RuntimeMode::Autorun,
            has_initialized_worker: false,
        };
        session.rebuild_dag();
        Ok(session)
    }

    /// Access the underlying notebook.
    pub fn notebook(&self) -> &Notebook {
        &self.notebook
    }

    /// Access the native SQLite engine.
    pub fn sql_engine(&self) -> &SqlEngine {
        &self.sql
    }

    /// Return current persisted execution status of `cell_id`.
    pub fn status_of(&self, cell_id: usize) -> Option<CellStatus> {
        self.statuses.get(&cell_id).copied()
    }

    /// Switch runtime execution mode (`Autorun` vs `Lazy`).
    pub fn set_mode(&mut self, mode: RuntimeMode) {
        self.mode = mode;
        if let Some(ref mut dag) = self.dag {
            dag.set_mode(mode);
        }
    }

    /// Interrupt and terminate the background Python worker cleanly (forces fresh init on next run).
    pub fn interrupt(&mut self) {
        self.python.kill_worker();
        self.has_initialized_worker = false;
        for c in &self.notebook.cells {
            if !c.disabled {
                self.statuses.insert(c.id, CellStatus::Stale);
            }
        }
    }

    fn rebuild_dag(&mut self) {
        match CellGraph::build(&self.notebook) {
            Ok(mut graph) => {
                graph.set_mode(self.mode);
                self.dag = Some(graph);
                self.dag_error = None;
            }
            Err(err) => {
                self.dag = None;
                self.dag_error = Some(err.to_string());
            }
        }
        // Keep statuses map aligned with current cell IDs without wiping existing Fresh/Stale/Error state.
        let valid_ids: BTreeSet<usize> = self.notebook.cells.iter().map(|c| c.id).collect();
        self.statuses.retain(|id, _| valid_ids.contains(id));
        for c in &self.notebook.cells {
            if c.disabled {
                self.statuses.insert(c.id, CellStatus::Disabled);
            } else {
                self.statuses.entry(c.id).or_insert(CellStatus::Stale);
            }
        }
    }

    fn parents_map(&self, ids: &[usize]) -> BTreeMap<usize, Vec<usize>> {
        let mut map = BTreeMap::new();
        if let Some(ref dag) = self.dag {
            for &id in ids {
                map.insert(id, dag.parents_of(id));
            }
        }
        map
    }

    fn apply_results(&mut self, results: BTreeMap<usize, CellOutput>) {
        for (cid, out) in results {
            let status = if matches!(out.kind, OutputKind::Error(_)) {
                CellStatus::Error
            } else {
                CellStatus::Fresh
            };
            self.statuses.insert(cid, status);
            self.outputs.insert(cid, out);
        }
    }

    fn execute_slice(
        &mut self,
        ordered_ids: &[usize],
        extra_scrub: &BTreeSet<String>,
    ) -> Result<Vec<usize>, RuntimeError> {
        if ordered_ids.is_empty() {
            return Ok(Vec::new());
        }
        if !self.has_initialized_worker {
            self.run_all()?;
            return Ok(ordered_ids.to_vec());
        }

        let mut scrub = extra_scrub.clone();
        if let Some(ref dag) = self.dag {
            for &id in ordered_ids {
                for name in dag.defs_of(id) {
                    scrub.insert(name);
                }
            }
        }
        self.python.scrub_globals(&scrub, ordered_ids)?;
        let parents = self.parents_map(ordered_ids);
        let results =
            self.python
                .execute_cells(&self.notebook, ordered_ids, &parents, &self.ui_values)?;
        self.apply_results(results);
        Ok(ordered_ids.to_vec())
    }

    /// Execute the entire notebook from scratch in deterministic topological order.
    pub fn run_all(&mut self) -> Result<&BTreeMap<usize, CellOutput>, RuntimeError> {
        let order: Vec<usize> = match &self.dag {
            Some(dag) => dag.topo_order().to_vec(),
            None => {
                return Err(RuntimeError::Execution(
                    self.dag_error
                        .clone()
                        .unwrap_or_else(|| "invalid DAG".to_owned()),
                ));
            }
        };
        self.python.reset_env()?;
        let parents = self.parents_map(&order);
        let results =
            self.python
                .execute_cells(&self.notebook, &order, &parents, &self.ui_values)?;
        self.outputs.clear();
        self.apply_results(results);
        self.has_initialized_worker = true;
        Ok(&self.outputs)
    }

    /// Execute all currently stale (or errored) cells and their downstream closure in topological order.
    pub fn run_stale(&mut self) -> Result<Vec<usize>, RuntimeError> {
        let stale_roots: Vec<usize> = self
            .statuses
            .iter()
            .filter_map(|(&id, &st)| {
                matches!(st, CellStatus::Stale | CellStatus::Error).then_some(id)
            })
            .collect();
        if stale_roots.is_empty() {
            return Ok(Vec::new());
        }
        let to_run = match &self.dag {
            Some(dag) => dag.reactive_closure(&stale_roots)?,
            None => {
                return Err(RuntimeError::Execution(
                    self.dag_error
                        .clone()
                        .unwrap_or_else(|| "invalid DAG".to_owned()),
                ));
            }
        };
        self.execute_slice(&to_run, &BTreeSet::new())
    }

    /// Update a cell's source code, re-analyze its AST dependencies, scrub stale globals &
    /// stale widget overrides, and reactively recompute ONLY the affected closure.
    pub fn update_cell(
        &mut self,
        cell_id: usize,
        new_code: String,
    ) -> Result<Vec<usize>, RuntimeError> {
        let prev_defs: BTreeSet<String> = self
            .notebook
            .cells
            .iter()
            .find(|c| c.id == cell_id)
            .ok_or(MarimoError::UnknownCell(cell_id))?
            .analysis
            .defs
            .clone();

        let cell = self
            .notebook
            .cells
            .iter_mut()
            .find(|c| c.id == cell_id)
            .ok_or(MarimoError::UnknownCell(cell_id))?;
        cell.code = new_code;
        cell.analysis = analyze_python_cell(&cell.code);
        let new_defs = cell.analysis.defs.clone();

        // Clear stale UI overrides for every symbol defined (formerly or newly) by this edited cell,
        // so redefining `mo.ui.slider(1, 5)` never inherits a stale `7.0` override.
        for sym in prev_defs.union(&new_defs) {
            self.ui_values.remove(sym);
        }

        self.rebuild_dag();

        let Some(ref dag) = self.dag else {
            self.statuses.insert(cell_id, CellStatus::Error);
            return Ok(Vec::new());
        };
        if self.cell(cell_id).is_some_and(|c| c.disabled) {
            return Ok(Vec::new());
        }

        let closure = dag.reactive_closure(&[cell_id])?;
        if self.mode == RuntimeMode::Lazy {
            for &id in &closure {
                self.statuses.insert(id, CellStatus::Stale);
            }
            return Ok(Vec::new());
        }

        self.execute_slice(&closure, &prev_defs)
    }

    /// Append a new cell to the notebook and incrementally execute only its reactive closure.
    pub fn add_cell(&mut self, code: String, hide_code: bool) -> Result<usize, RuntimeError> {
        let id = self.notebook.push_cell(code, hide_code);
        self.statuses.insert(id, CellStatus::Stale);
        self.rebuild_dag();
        if let Some(ref dag) = self.dag {
            let closure = dag.reactive_closure(&[id])?;
            if self.mode == RuntimeMode::Autorun {
                let _ = self.execute_slice(&closure, &BTreeSet::new());
            } else {
                for &cid in &closure {
                    self.statuses.insert(cid, CellStatus::Stale);
                }
            }
        }
        Ok(id)
    }

    /// Delete a cell, scrub its globals (`proof/ReactiveDag.lean` theorem `delete_scrubs_all_defs`),
    /// and incrementally re-run only its former downstream dependents so unrelated cells stay untouched.
    pub fn delete_cell(&mut self, cell_id: usize) -> Result<Vec<String>, RuntimeError> {
        let (scrubbed, downstream) = self
            .dag
            .as_ref()
            .and_then(|d| d.deletion_impact(cell_id).ok())
            .unwrap_or_default();

        let before = self.notebook.cells.len();
        self.notebook.cells.retain(|c| c.id != cell_id);
        if self.notebook.cells.len() == before {
            return Err(MarimoError::UnknownCell(cell_id).into());
        }
        self.outputs.remove(&cell_id);
        self.statuses.remove(&cell_id);
        for sym in &scrubbed {
            self.ui_values.remove(sym);
        }
        let scrub_set: BTreeSet<String> = scrubbed.iter().cloned().collect();
        let _ = self.python.scrub_globals(&scrub_set, &[cell_id]);

        self.rebuild_dag();
        if let Some(ref dag) = self.dag
            && !downstream.is_empty()
        {
            let valid_down: Vec<usize> = downstream
                .into_iter()
                .filter(|id| self.cell(*id).is_some_and(|c| !c.disabled))
                .collect();
            if !valid_down.is_empty() {
                let closure = dag.reactive_closure(&valid_down)?;
                if self.mode == RuntimeMode::Autorun {
                    let _ = self.execute_slice(&closure, &scrub_set);
                } else {
                    for &cid in &closure {
                        self.statuses.insert(cid, CellStatus::Stale);
                    }
                }
            }
        }
        Ok(scrubbed)
    }

    /// Update a reactive UI element's value and incrementally re-execute ONLY its strict
    /// downstream dependents (never re-running the widget's defining cell or unrelated cells).
    pub fn set_ui_value(
        &mut self,
        var_name: String,
        value: UiValue,
    ) -> Result<Vec<usize>, RuntimeError> {
        let triggered = self
            .dag
            .as_ref()
            .map_or_else(Vec::new, |d| d.ui_triggered_cells(&var_name));
        self.ui_values.insert(var_name, value);

        if self.dag.is_some() && !triggered.is_empty() {
            if self.mode == RuntimeMode::Autorun {
                self.execute_slice(&triggered, &BTreeSet::new())?;
            } else {
                for &cid in &triggered {
                    self.statuses.insert(cid, CellStatus::Stale);
                }
            }
        }
        Ok(triggered)
    }

    /// Return a full serializable [`SessionSnapshot`] preserving real cell statuses.
    pub fn snapshot(&self) -> SessionSnapshot {
        let mut dag = self.dag.as_ref().map_or_else(
            || DagSnapshot {
                topo_order: self.notebook.cells.iter().map(|c| c.id).collect(),
                edges: Vec::new(),
                def_owners: BTreeMap::new(),
                statuses: BTreeMap::new(),
                mode: self.mode,
            },
            CellGraph::snapshot,
        );
        dag.statuses.clone_from(&self.statuses);
        SessionSnapshot {
            notebook: self.notebook.clone(),
            dag,
            outputs: self.outputs.clone(),
            ui_values: self.ui_values.clone(),
            dag_error: self.dag_error.clone(),
        }
    }

    /// Convenience helper to access a cell by ID.
    pub fn cell(&self, id: usize) -> Option<&Cell> {
        self.notebook.cells.iter().find(|c| c.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use marimo_core::parse_marimo_py;

    #[test]
    fn incremental_slider_coerces_int_and_skips_unrelated_cells() {
        let src = r#"
import marimo
app = marimo.App(app_title="Incremental Test")

@app.cell
def _():
    import marimo as mo
    return (mo,)

@app.cell
def _():
    side_runs = []
    side_runs.append("ran")
    unrelated_count = len(side_runs)
    return (side_runs, unrelated_count)

@app.cell
def _(mo):
    n = mo.ui.slider(1, 10, value=3, label="Count")
    return (n,)

@app.cell
def _(mo, n):
    # Integer slider stays `int` so `range(n.value)` works without `int(...)`!
    total = sum(range(n.value + 1))
    mo.md(f"Sum 0..{n.value} = {total}")
    return (total,)
"#;
        let nb = parse_marimo_py(src).expect("parse");
        let mut session = NotebookSession::new(nb).expect("session");
        session.run_all().expect("run_all");
        assert_eq!(
            session.outputs.get(&3).map(|o| &o.kind),
            Some(&OutputKind::Markdown("Sum 0..3 = 6".to_owned()))
        );

        // Add a counter probe using a temp file to prove cell 1 is NEVER re-executed on slider move!
        let tmp = std::env::temp_dir().join(format!("marimo_rs_inc_{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let probe_code = format!(
            "with open({:?}, 'a') as _f:\n    _f.write('x')\nprobe_ok = True",
            tmp.to_string_lossy()
        );
        let probe_id = session.add_cell(probe_code, false).expect("add probe");
        assert_eq!(std::fs::read_to_string(&tmp).expect("read").len(), 1);

        // Moving slider `n` must re-run ONLY cell 3 — NEVER the probe cell!
        let triggered = session
            .set_ui_value("n".to_owned(), UiValue::Number(5.0))
            .expect("update ui");
        assert_eq!(triggered, vec![3]);
        assert!(!triggered.contains(&probe_id));
        assert_eq!(
            session.outputs.get(&3).map(|o| &o.kind),
            Some(&OutputKind::Markdown("Sum 0..5 = 15".to_owned()))
        );
        assert_eq!(
            std::fs::read_to_string(&tmp).expect("read").len(),
            1,
            "unrelated cell must NOT re-run when slider changes"
        );
        let _ = std::fs::remove_file(&tmp);

        // Redefining widget `n` clears stale override `5.0` cleanly!
        session
            .update_cell(
                2,
                "n = mo.ui.slider(1, 4, value=2, label=\"Shrunk\")".to_owned(),
            )
            .expect("redefine slider");
        assert_eq!(
            session.outputs.get(&3).map(|o| &o.kind),
            Some(&OutputKind::Markdown("Sum 0..2 = 3".to_owned()))
        );
    }

    #[test]
    fn sys_exit_and_upstream_failure_do_not_crash_worker_or_cascade_nameerror() {
        let mut nb = Notebook::new("err");
        let c0 = nb.push_cell("import sys\nsys.exit(1)\nx = 42", false);
        let c1 = nb.push_cell("y = x + 1", false);
        let c2 = nb.push_cell("z = 99\nz", false);
        let mut session = NotebookSession::new(nb).expect("session");
        session.run_all().expect("worker stays alive");
        assert_eq!(session.status_of(c0), Some(CellStatus::Error));
        assert_eq!(session.status_of(c1), Some(CellStatus::Error));
        assert_eq!(session.status_of(c2), Some(CellStatus::Fresh));
        if let Some(CellOutput {
            kind: OutputKind::Error(msg),
            ..
        }) = session.outputs.get(&c1)
        {
            assert!(
                msg.contains("Skipped: upstream"),
                "expected skip message, got: {msg}"
            );
        } else {
            panic!("expected downstream skip error on cell {c1}");
        }
    }

    #[test]
    fn lazy_mode_marks_stale_and_run_stale_executes() {
        let mut nb = Notebook::new("lazy");
        let c0 = nb.push_cell("a = 10", false);
        let c1 = nb.push_cell("b = a * 3\nb", false);
        let mut session = NotebookSession::new(nb).expect("session");
        session.run_all().expect("run_all");
        assert_eq!(
            session.outputs.get(&c1).map(|o| &o.kind),
            Some(&OutputKind::Text("30".to_owned()))
        );

        session.set_mode(RuntimeMode::Lazy);
        let ran = session
            .update_cell(c0, "a = 20".to_owned())
            .expect("lazy edit");
        assert_eq!(ran, Vec::<usize>::new());
        assert_eq!(session.status_of(c0), Some(CellStatus::Stale));
        assert_eq!(session.status_of(c1), Some(CellStatus::Stale));
        // Still holds old output until explicit run_stale
        assert_eq!(
            session.outputs.get(&c1).map(|o| &o.kind),
            Some(&OutputKind::Text("30".to_owned()))
        );

        let executed = session.run_stale().expect("run_stale");
        assert_eq!(executed, vec![c0, c1]);
        assert_eq!(session.status_of(c1), Some(CellStatus::Fresh));
        assert_eq!(
            session.outputs.get(&c1).map(|o| &o.kind),
            Some(&OutputKind::Text("60".to_owned()))
        );
    }
}
