//! Jupyter `.ipynb` (nbformat 4) to `marimo` reactive `.py` notebook converter.

use serde_json::Value;

use crate::error::{MarimoError, Result};
use crate::parser::Notebook;

/// Convert a Jupyter `.ipynb` JSON document into a [`Notebook`].
pub fn convert_ipynb(ipynb_json: &str, title: Option<&str>) -> Result<Notebook> {
    let root: Value = serde_json::from_str(ipynb_json)
        .map_err(|e| MarimoError::InvalidIpynb(format!("JSON parse failed: {e}")))?;

    let raw_cells = root
        .get("cells")
        .and_then(Value::as_array)
        .ok_or_else(|| MarimoError::InvalidIpynb("missing top-level `cells` array".to_owned()))?;

    let mut nb = Notebook::new(title.unwrap_or("Converted Notebook"));
    let mut needs_mo = false;

    for raw in raw_cells {
        let cell_type = raw
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("code");
        let source = join_source(raw.get("source"));
        if source.trim().is_empty() {
            continue;
        }
        match cell_type {
            "markdown" => {
                needs_mo = true;
                let escaped = source.replace("\"\"\"", "\\\"\\\"\\\"");
                nb.push_cell(format!("mo.md(r\"\"\"\n{escaped}\n\"\"\")"), true);
            }
            "code" => {
                let sanitized = sanitize_jupyter_magics(&source);
                nb.push_cell(sanitized, false);
            }
            _ => {}
        }
    }

    if needs_mo && !nb.cells.iter().any(|c| c.analysis.defs.contains("mo")) {
        let mut with_mo = Notebook::new(nb.title.clone());
        with_mo.push_cell("import marimo as mo", false);
        for c in nb.cells {
            with_mo.push_cell(c.code, c.hide_code);
        }
        return Ok(with_mo);
    }

    Ok(nb)
}

fn join_source(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn sanitize_jupyter_magics(src: &str) -> String {
    src.lines()
        .map(|line| {
            let t = line.trim_start();
            if t.starts_with('%') || t.starts_with('!') {
                format!("# [jupyter magic] {line}")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ipynb_with_markdown_and_code() {
        let ipynb = r##"{
            "nbformat": 4,
            "cells": [
                {"cell_type": "markdown", "source": ["# Hello\n", "World"]},
                {"cell_type": "code", "source": ["%matplotlib inline\n", "x = 42\n"]},
                {"cell_type": "code", "source": ["y = x * 2"]}
            ]
        }"##;
        let nb = convert_ipynb(ipynb, Some("Demo")).expect("convert ok");
        assert_eq!(nb.cells.len(), 4); // injected `import marimo as mo` + md + 2 code cells
        assert!(nb.cells[0].analysis.defs.contains("mo"));
        assert!(
            nb.cells[2]
                .code
                .contains("# [jupyter magic] %matplotlib inline")
        );
    }
}
