//! Live reactive [`NotebookSession`] coordinating the verified DAG, SQL engine, Python bridge,
//! and reactive UI widgets.

use std::collections::BTreeMap;

use marimo_core::{
    Cell, CellGraph, DagSnapshot, MarimoError, Notebook, RuntimeMode, UiValue, analyze_python_cell,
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
    /// Verified reactive DAG snapshot (edges, topological order, cell statuses, mode).
    pub dag: DagSnapshot,
    /// Latest execution output per cell.
    pub outputs: BTreeMap<usize, CellOutput>,
    /// Current reactive UI element values.
    pub ui_values: BTreeMap<String, UiValue>,
    /// Non-fatal DAG diagnostic if the current notebook has a cycle or duplicate definition.
    pub dag_error: Option<String>,
}

/// Stateful reactive notebook session.
#[derive(Debug)]
pub struct NotebookSession {
    notebook: Notebook,
    dag: Option<CellGraph>,
    dag_error: Option<String>,
    sql: SqlEngine,
    python: PythonRunner,
    outputs: BTreeMap<usize, CellOutput>,
    ui_values: BTreeMap<String, UiValue>,
    mode: RuntimeMode,
}

impl NotebookSession {
    /// Create a live reactive session for `notebook`.
    pub fn new(notebook: Notebook) -> Result<Self, RuntimeError> {
        let sql = SqlEngine::open_in_memory()?;
        let mut session = Self {
            notebook,
            dag: None,
            dag_error: None,
            sql,
            python: PythonRunner::new("python3"),
            outputs: BTreeMap::new(),
            ui_values: BTreeMap::new(),
            mode: RuntimeMode::Autorun,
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

    /// Switch runtime execution mode (`Autorun` vs `Lazy`).
    pub fn set_mode(&mut self, mode: RuntimeMode) {
        self.mode = mode;
        if let Some(ref mut dag) = self.dag {
            dag.set_mode(mode);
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
    }

    /// Execute the entire notebook in deterministic topological order.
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
        let results = self
            .python
            .execute_cells(&self.notebook, &order, &self.ui_values)?;
        self.outputs = results;
        Ok(&self.outputs)
    }

    /// Update a cell's source code, re-analyze its static dependencies, and reactively recompute.
    pub fn update_cell(
        &mut self,
        cell_id: usize,
        new_code: String,
    ) -> Result<Vec<usize>, RuntimeError> {
        let cell = self
            .notebook
            .cells
            .iter_mut()
            .find(|c| c.id == cell_id)
            .ok_or(MarimoError::UnknownCell(cell_id))?;
        cell.code = new_code;
        cell.analysis = analyze_python_cell(&cell.code);
        self.rebuild_dag();

        let to_run = match &mut self.dag {
            Some(dag) => dag.notify_changed(&[cell_id])?,
            None => return Ok(Vec::new()),
        };

        if self.mode == RuntimeMode::Autorun {
            let full_order = self
                .dag
                .as_ref()
                .map_or_else(Vec::new, |d| d.topo_order().to_vec());
            let results =
                self.python
                    .execute_cells(&self.notebook, &full_order, &self.ui_values)?;
            self.outputs = results;
        }
        Ok(to_run)
    }

    /// Append a new cell to the notebook and reactively execute it.
    pub fn add_cell(&mut self, code: String, hide_code: bool) -> Result<usize, RuntimeError> {
        let id = self.notebook.push_cell(code, hide_code);
        self.rebuild_dag();
        if self.dag.is_some() && self.mode == RuntimeMode::Autorun {
            let _ = self.run_all();
        }
        Ok(id)
    }

    /// Delete a cell, scrub its globals (`proof/ReactiveDag.lean` theorem `delete_scrubs_all_defs`),
    /// and re-run remaining cells so no hidden state survives.
    pub fn delete_cell(&mut self, cell_id: usize) -> Result<Vec<String>, RuntimeError> {
        let scrubbed = self
            .dag
            .as_ref()
            .and_then(|d| d.deletion_impact(cell_id).ok())
            .map(|(s, _)| s)
            .unwrap_or_default();

        let before = self.notebook.cells.len();
        self.notebook.cells.retain(|c| c.id != cell_id);
        if self.notebook.cells.len() == before {
            return Err(MarimoError::UnknownCell(cell_id).into());
        }
        self.outputs.remove(&cell_id);
        for sym in &scrubbed {
            self.ui_values.remove(sym);
        }
        self.rebuild_dag();
        if self.dag.is_some() && self.mode == RuntimeMode::Autorun {
            let _ = self.run_all();
        }
        Ok(scrubbed)
    }

    /// Update a reactive UI element's value and re-execute all dependent cells.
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
        if self.dag.is_some() && self.mode == RuntimeMode::Autorun {
            let _ = self.run_all()?;
        } else if let Some(ref mut dag) = self.dag
            && !triggered.is_empty()
        {
            let _ = dag.notify_changed(&triggered);
        }
        Ok(triggered)
    }

    /// Return a full serializable [`SessionSnapshot`].
    pub fn snapshot(&self) -> SessionSnapshot {
        let dag = self.dag.as_ref().map_or_else(
            || DagSnapshot {
                topo_order: self.notebook.cells.iter().map(|c| c.id).collect(),
                edges: Vec::new(),
                def_owners: BTreeMap::new(),
                statuses: BTreeMap::new(),
                mode: self.mode,
            },
            CellGraph::snapshot,
        );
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
    fn reactive_slider_propagates_through_python_runtime() {
        let src = r#"
import marimo
app = marimo.App(app_title="Reactive Test")

@app.cell
def _():
    import marimo as mo
    return (mo,)

@app.cell
def _(mo):
    n = mo.ui.slider(1, 10, value=3, label="Count")
    return (n,)

@app.cell
def _(mo, n):
    mo.md(f"Square is {int(n.value) ** 2}")
    return
"#;
        let nb = parse_marimo_py(src).expect("parse");
        let mut session = NotebookSession::new(nb).expect("session");
        session.run_all().expect("run_all");
        assert_eq!(
            session.outputs.get(&2).map(|o| &o.kind),
            Some(&OutputKind::Markdown("Square is 9".to_owned()))
        );

        let triggered = session
            .set_ui_value("n".to_owned(), UiValue::Number(7.0))
            .expect("update ui");
        assert_eq!(triggered, vec![2]);
        assert_eq!(
            session.outputs.get(&2).map(|o| &o.kind),
            Some(&OutputKind::Markdown("Square is 49".to_owned()))
        );
    }
}
