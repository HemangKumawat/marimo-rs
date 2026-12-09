//! Canonical serializer for `marimo`-compatible `.py` reactive notebooks.

use std::fmt::Write as _;

use crate::dag::CellGraph;
use crate::error::{MarimoError, Result};
use crate::parser::Notebook;

/// Render a [`Notebook`] back into canonical, git-friendly `marimo` Python source.
///
/// Use [`to_marimo_py_checked`] when saving back to disk so notebooks containing unmodeled
/// top-level statements (`with app.setup:`, `@app.function`, etc.) are never silently overwritten.
pub fn to_marimo_py(notebook: &Notebook) -> String {
    let mut out = String::new();
    if !notebook.script_metadata.is_empty() {
        for line in &notebook.script_metadata {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str("import marimo\n\n");
    let _ = writeln!(out, "__generated_with = \"{}\"", notebook.generated_with);
    if !notebook.app_args.is_empty() {
        let _ = writeln!(out, "app = marimo.App({})", notebook.app_args);
    } else if notebook.title.is_empty() {
        out.push_str("app = marimo.App()\n");
    } else {
        let _ = writeln!(out, "app = marimo.App(app_title={:?})", notebook.title);
    }

    // Build cell defs set so cell function signatures only list parameters actually owned by
    // another cell (never emitting Python builtins like `range` or `len` as marimo cell args!).
    let all_defs: std::collections::BTreeSet<&str> = notebook
        .cells
        .iter()
        .filter(|c| !c.disabled)
        .flat_map(|c| c.analysis.defs.iter().map(String::as_str))
        .collect();

    for cell in &notebook.cells {
        out.push_str("\n\n");
        let mut args = Vec::new();
        if cell.hide_code {
            args.push("hide_code=True");
        }
        if cell.disabled {
            args.push("disabled=True");
        }
        if args.is_empty() {
            out.push_str("@app.cell\n");
        } else {
            let _ = writeln!(out, "@app.cell({})", args.join(", "));
        }

        let params: Vec<&str> = cell
            .analysis
            .refs
            .iter()
            .map(String::as_str)
            .filter(|r| all_defs.contains(r) && !cell.analysis.defs.contains(*r))
            .collect();
        let fn_name = if cell.name.is_empty() {
            "_"
        } else {
            &cell.name
        };
        let _ = writeln!(out, "def {fn_name}({}):", params.join(", "));

        if cell.code.trim().is_empty() {
            out.push_str("    pass\n");
        } else {
            for line in cell.code.lines() {
                if line.is_empty() {
                    out.push('\n');
                } else {
                    out.push_str("    ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }

        let defs: Vec<&str> = cell.analysis.defs.iter().map(String::as_str).collect();
        if defs.is_empty() {
            out.push_str("    return\n");
        } else if defs.len() == 1 {
            let _ = writeln!(out, "    return ({},)", defs[0]);
        } else {
            let _ = writeln!(out, "    return ({})", defs.join(", "));
        }
    }

    out.push_str("\n\nif __name__ == \"__main__\":\n    app.run()\n");
    out
}

/// Checked serializer that refuses lossy overwrites when a parsed notebook contained unmodeled
/// top-level statements (`with app.setup:`, `@app.function`, helper defs, etc.).
pub fn to_marimo_py_checked(notebook: &Notebook) -> Result<String> {
    if notebook.has_unmodeled_chunks() {
        return Err(MarimoError::LossySave {
            count: notebook.unmodeled_chunks.len(),
        });
    }
    Ok(to_marimo_py(notebook))
}

/// Export a notebook as a plain topologically ordered Python script (no marimo runtime needed).
pub fn to_topological_script(notebook: &Notebook) -> Result<String> {
    let dag = CellGraph::build(notebook)?;
    let mut out = String::from(
        "#!/usr/bin/env python3\n# Exported in deterministic topological order by marimo-rs\n\n",
    );
    for &id in dag.topo_order() {
        if let Some(cell) = notebook.cells.iter().find(|c| c.id == id) {
            let _ = writeln!(out, "# --- cell {id} ---");
            out.push_str(&cell.code);
            out.push_str("\n\n");
        }
    }
    Ok(out)
}
