//! Pure-Rust parser and static lexical scope analyzer for `marimo`-compatible `.py` notebooks.

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::{MarimoError, Result};

/// A single reactive cell inside a notebook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    /// Stable cell identifier (0-based by default).
    pub id: usize,
    /// Optional explicit cell function name (defaults to `_`).
    pub name: String,
    /// Raw dedented Python (or SQL/markdown) body without signature or trailing `return`.
    pub code: String,
    /// Whether code is hidden in app/presentation mode (`@app.cell(hide_code=True)`).
    pub hide_code: bool,
    /// Whether the cell is disabled (`@app.cell(disabled=True)`).
    pub disabled: bool,
    /// Static analysis results (global defs, refs, imports, UI widgets, SQL usage).
    pub analysis: CellAnalysis,
}

/// Static dataflow analysis extracted from a cell's source code without executing Python.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellAnalysis {
    /// Global variables defined by this cell (excluding `_`-prefixed cell-local variables).
    pub defs: BTreeSet<String>,
    /// Free global variables referenced by this cell.
    pub refs: BTreeSet<String>,
    /// Top-level imported module/symbol names.
    pub imports: BTreeSet<String>,
    /// Detected `mo.ui.*` reactive widget declarations.
    pub ui_decls: Vec<UiDecl>,
    /// Whether the cell contains a `mo.sql(...)` query.
    pub has_sql: bool,
    /// Whether the cell contains a `mo.md(...)` markdown output.
    pub has_markdown: bool,
}

/// A statically detected `mo.ui.<kind>(...)` declaration bound to a global variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiDecl {
    /// Variable name receiving the UI element.
    pub var_name: String,
    /// Widget kind (`slider`, `dropdown`, `table`, `altair_chart`, `embedding_scatter`, etc.).
    pub kind: String,
    /// Raw argument snippet inside `mo.ui.<kind>(...)`.
    pub raw_args: String,
}

/// A parsed reactive notebook document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notebook {
    /// Optional notebook title / app width configuration.
    pub title: String,
    /// Optional PEP 723 script metadata header lines (`# /// script ... # ///`).
    pub script_metadata: Vec<String>,
    /// Generator version string (`__generated_with`).
    pub generated_with: String,
    /// Ordered list of cells as stored on disk (execution order is determined solely by DAG).
    pub cells: Vec<Cell>,
}

impl Notebook {
    /// Construct a new empty notebook with a title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            script_metadata: Vec::new(),
            generated_with: format!("marimo-rs {}", env!("CARGO_PKG_VERSION")),
            cells: Vec::new(),
        }
    }

    /// Add a cell from raw code, computing its static dataflow analysis immediately.
    pub fn push_cell(&mut self, code: impl Into<String>, hide_code: bool) -> usize {
        let id = self.cells.iter().map(|c| c.id).max().map_or(0, |m| m + 1);
        let code = code.into();
        let analysis = analyze_python_cell(&code);
        self.cells.push(Cell {
            id,
            name: "_".to_owned(),
            code,
            hide_code,
            disabled: false,
            analysis,
        });
        id
    }
}

/// Parse a `marimo`-style `.py` notebook file into a structured [`Notebook`].
///
/// Supports `@app.cell`, `@app.cell(hide_code=True, disabled=False)`, named or anonymous `def`,
/// PEP 723 `# /// script` headers, and falls back gracefully if a plain Python script is passed
/// (wrapping it as a single cell when no `@app.cell` decorators are present).
pub fn parse_marimo_py(source: &str) -> Result<Notebook> {
    let lines: Vec<&str> = source.lines().collect();
    let mut script_metadata = Vec::new();
    let mut in_script_meta = false;
    let mut generated_with = format!("marimo-rs {}", env!("CARGO_PKG_VERSION"));
    let mut title = String::new();

    for line in &lines {
        let trimmed = line.trim();
        if trimmed == "# /// script" {
            in_script_meta = true;
            script_metadata.push((*line).to_owned());
            continue;
        }
        if in_script_meta {
            script_metadata.push((*line).to_owned());
            if trimmed == "# ///" {
                in_script_meta = false;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("__generated_with")
            && let Some((_, rhs)) = rest.split_once('=')
        {
            rhs.trim()
                .trim_matches(['"', '\''])
                .clone_into(&mut generated_with);
        }
        if trimmed.starts_with("app = marimo.App(")
            && let Some(idx) = trimmed.find("app_title=")
        {
            let after = &trimmed[idx + "app_title=".len()..];
            if let Some(q) = after.chars().next()
                && (q == '"' || q == '\'')
                && let Some(end) = after[1..].find(q)
            {
                after[1..=end].clone_into(&mut title);
            }
        }
    }

    let mut cells = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("@app.cell") {
            let hide_code = trimmed.contains("hide_code=True");
            let disabled = trimmed.contains("disabled=True");
            i += 1;
            while i < lines.len() && lines[i].trim().is_empty() {
                i += 1;
            }
            if i >= lines.len() || !lines[i].trim_start().starts_with("def ") {
                return Err(MarimoError::Parse {
                    line: i + 1,
                    message: "expected `def` immediately after `@app.cell`".to_owned(),
                });
            }
            let def_line = lines[i].trim_start();
            let name = def_line
                .strip_prefix("def ")
                .and_then(|s| s.split('(').next())
                .unwrap_or("_")
                .trim()
                .to_owned();

            // Skip multi-line `def` signatures until `:`
            while i < lines.len() && !lines[i].trim_end().ends_with(':') {
                i += 1;
            }
            i += 1; // move to first body line

            let mut body_raw = Vec::new();
            while i < lines.len() {
                let raw = lines[i];
                let t = raw.trim();
                let is_top_level = !raw.starts_with(' ') && !raw.starts_with('\t') && !t.is_empty();
                if is_top_level {
                    break;
                }
                body_raw.push(raw);
                i += 1;
            }

            // Trim trailing blank lines
            while body_raw.last().is_some_and(|l| l.trim().is_empty()) {
                body_raw.pop();
            }

            let dedented = dedent_lines(&body_raw);
            let cleaned = strip_marimo_return(&dedented);
            let analysis = analyze_python_cell(&cleaned);
            cells.push(Cell {
                id: cells.len(),
                name,
                code: cleaned,
                hide_code,
                disabled,
                analysis,
            });
        } else {
            i += 1;
        }
    }

    if cells.is_empty() && !source.trim().is_empty() && !source.contains("marimo.App") {
        let cleaned = source.trim().to_owned();
        let analysis = analyze_python_cell(&cleaned);
        cells.push(Cell {
            id: 0,
            name: "_".to_owned(),
            code: cleaned,
            hide_code: false,
            disabled: false,
            analysis,
        });
    }

    Ok(Notebook {
        title,
        script_metadata,
        generated_with,
        cells,
    })
}

fn dedent_lines(lines: &[&str]) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| {
            if l.len() >= min_indent {
                &l[min_indent..]
            } else {
                l.trim_start()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove marimo's trailing cell `return (a, b,)` / `return a,` tuple statement if present.
fn strip_marimo_return(code: &str) -> String {
    let mut lines: Vec<&str> = code.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if let Some(last) = lines.last() {
        let t = last.trim();
        let is_top_level_return = !last.starts_with(' ')
            && !last.starts_with('\t')
            && (t == "return" || t.starts_with("return ") || t.starts_with("return("));
        if is_top_level_return {
            lines.pop();
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
        }
    }
    lines.join("\n")
}

/// Analyze a single Python cell body statically to extract global definitions, free references,
/// imports, `mo.ui.*` bindings, and SQL/markdown flags.
///
/// Honors marimo's scoping contract:
/// - Names starting with `_` are cell-local (neither exported as defs nor treated as global refs).
/// - Nested `def` / `class` locals and parameters stay local.
/// - Python keywords and builtins are never recorded as external refs.
/// - F-string `{expr}` interpolations are scanned for references.
pub fn analyze_python_cell(code: &str) -> CellAnalysis {
    let mut defs = BTreeSet::new();
    let mut local_defs = HashSet::new();
    let mut imports = BTreeSet::new();
    let mut ui_decls = Vec::new();
    let mut all_reads = BTreeSet::new();
    let mut has_sql = false;
    let mut has_markdown = false;

    let lines: Vec<&str> = code.lines().collect();
    let mut i = 0;
    let mut in_multiline_quote: Option<&str> = None;

    while i < lines.len() {
        let raw = lines[i];
        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();

        // Track triple-quoted multi-line strings (including f-strings)
        if let Some(delim) = in_multiline_quote {
            scan_fstring_exprs(raw, &mut all_reads);
            if raw.contains(delim) {
                in_multiline_quote = None;
            }
            i += 1;
            continue;
        }

        let stripped = strip_line_comment(raw);
        let trimmed = stripped.trim();

        // Check if this line opens an unclosed triple-quoted string
        if let Some(delim) = opens_unclosed_triple_quote(trimmed) {
            in_multiline_quote = Some(delim);
        }

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        if trimmed.contains("mo.sql(") {
            has_sql = true;
        }
        if trimmed.contains("mo.md(") {
            has_markdown = true;
        }

        // Top-level definitions (indent == 0)
        if indent == 0 {
            if let Some(rest) = trimmed.strip_prefix("import ") {
                for part in rest.split(',') {
                    let p = part.trim();
                    if let Some((orig, alias)) = p.split_once(" as ") {
                        let a = alias.trim();
                        if is_ident(a) {
                            record_def(a, &mut defs, &mut local_defs);
                            imports.insert(orig.trim().to_owned());
                        }
                    } else if let Some(root) = p.split('.').next()
                        && is_ident(root)
                    {
                        record_def(root, &mut defs, &mut local_defs);
                        imports.insert(p.to_owned());
                    }
                }
                i += 1;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("from ")
                && let Some((module, imp)) = rest.split_once(" import ")
            {
                let clean_imp = imp.trim().trim_matches(['(', ')']);
                for part in clean_imp.split(',') {
                    let p = part.trim();
                    if p.is_empty() || p == "*" {
                        continue;
                    }
                    let bound = p.split_once(" as ").map_or(p, |(_, a)| a).trim();
                    if is_ident(bound) {
                        record_def(bound, &mut defs, &mut local_defs);
                        imports.insert(format!("{}.{p}", module.trim()));
                    }
                }
                i += 1;
                continue;
            }
            if let Some(rest) = trimmed
                .strip_prefix("def ")
                .or_else(|| trimmed.strip_prefix("async def "))
            {
                if let Some(fname) = rest.split('(').next().map(str::trim)
                    && is_ident(fname)
                {
                    record_def(fname, &mut defs, &mut local_defs);
                }
                // Collect function parameter names as local to this def block
                let mut fn_locals = extract_def_params(rest);
                let mut j = i + 1;
                while j < lines.len() {
                    let bl = lines[j];
                    let bt = strip_line_comment(bl);
                    let btrim = bt.trim();
                    let bindent = bl.len() - bl.trim_start_matches([' ', '\t']).len();
                    if !btrim.is_empty() && bindent == 0 {
                        break;
                    }
                    collect_local_targets(btrim, &mut fn_locals);
                    for tok in extract_code_identifiers(btrim) {
                        if !fn_locals.contains(&tok) {
                            all_reads.insert(tok);
                        }
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("class ") {
                if let Some(cname) = rest.split(['(', ':']).next().map(str::trim)
                    && is_ident(cname)
                {
                    record_def(cname, &mut defs, &mut local_defs);
                }
                if let Some(paren_start) = rest.find('(')
                    && let Some(paren_end) = rest.rfind(')')
                {
                    for tok in extract_code_identifiers(&rest[paren_start + 1..paren_end]) {
                        all_reads.insert(tok);
                    }
                }
                i += 1;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("for ")
                && let Some((lhs, rhs)) = rest.split_once(" in ")
            {
                for target in extract_target_idents(lhs) {
                    record_def(&target, &mut defs, &mut local_defs);
                }
                for tok in extract_code_identifiers(rhs) {
                    all_reads.insert(tok);
                }
                i += 1;
                continue;
            }
            if let Some((lhs, rhs)) = split_top_level_assign(trimmed) {
                let targets = extract_target_idents(lhs);
                if targets.len() == 1
                    && let Some(ui) = detect_ui_decl(&targets[0], rhs)
                {
                    ui_decls.push(ui);
                }
                for target in targets {
                    record_def(&target, &mut defs, &mut local_defs);
                }
                for tok in extract_code_identifiers(rhs) {
                    all_reads.insert(tok);
                }
                i += 1;
                continue;
            }
        } else {
            // Indented block inside top-level if/for/with: scan assignments & reads
            if let Some((lhs, rhs)) = split_top_level_assign(trimmed) {
                for target in extract_target_idents(lhs) {
                    record_def(&target, &mut defs, &mut local_defs);
                }
                for tok in extract_code_identifiers(rhs) {
                    all_reads.insert(tok);
                }
                i += 1;
                continue;
            }
        }

        // General expression line
        for tok in extract_code_identifiers(trimmed) {
            all_reads.insert(tok);
        }
        i += 1;
    }

    let refs: BTreeSet<String> = all_reads
        .into_iter()
        .filter(|name| {
            !name.starts_with('_')
                && !defs.contains(name)
                && !local_defs.contains(name)
                && !is_python_keyword_or_builtin(name)
        })
        .collect();

    CellAnalysis {
        defs,
        refs,
        imports,
        ui_decls,
        has_sql,
        has_markdown,
    }
}

fn record_def(name: &str, defs: &mut BTreeSet<String>, locals: &mut HashSet<String>) {
    if name.starts_with('_') {
        locals.insert(name.to_owned());
    } else if !is_python_keyword_or_builtin(name) {
        defs.insert(name.to_owned());
    }
}

fn detect_ui_decl(var_name: &str, rhs: &str) -> Option<UiDecl> {
    let trimmed = rhs.trim();
    let idx = trimmed.find("mo.ui.")?;
    let after = &trimmed[idx + "mo.ui.".len()..];
    let paren = after.find('(')?;
    let kind = after[..paren].trim();
    if !is_ident(kind) {
        return None;
    }
    let rest = &after[paren + 1..];
    let end = rest.rfind(')').unwrap_or(rest.len());
    Some(UiDecl {
        var_name: var_name.to_owned(),
        kind: kind.to_owned(),
        raw_args: rest[..end].trim().to_owned(),
    })
}

fn opens_unclosed_triple_quote(line: &str) -> Option<&'static str> {
    for delim in ["\"\"\"", "'''"] {
        let count = line.matches(delim).count();
        if count % 2 == 1 {
            return Some(delim);
        }
    }
    None
}

fn strip_line_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            out.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            out.push(ch);
            continue;
        }
        if ch == '#' && !in_single && !in_double {
            break;
        }
        out.push(ch);
    }
    out
}

/// Split a single assignment statement `lhs = rhs` or `lhs: Type = rhs` at depth 0,
/// ignoring `==`, `!=`, `<=`, `>=`, and `:=`.
fn split_top_level_assign(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut depth: i32 = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && (in_single || in_double) {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'=' if depth == 0 => {
                    let prev = if i > 0 { bytes[i - 1] } else { 0 };
                    let next = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
                    if matches!(prev, b'=' | b'!' | b'<' | b'>' | b':') || next == b'=' {
                        i += 1;
                        continue;
                    }
                    // Strip augmented op (+=, -=, *=, /=) -> not a pure new def on LHS
                    if matches!(prev, b'+' | b'-' | b'*' | b'/' | b'%' | b'|' | b'&' | b'^') {
                        return None;
                    }
                    let lhs = line[..i].trim();
                    let rhs = line[i + 1..].trim();
                    let lhs_no_type = lhs.split_once(':').map_or(lhs, |(l, _)| l.trim());
                    return Some((lhs_no_type, rhs));
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn extract_target_idents(lhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in lhs.split(',') {
        let p = part.trim().trim_matches(['(', ')', '[', ']', '*']);
        if is_ident(p) {
            out.push(p.to_owned());
        }
    }
    out
}

fn extract_def_params(rest: &str) -> HashSet<String> {
    let mut locals = HashSet::new();
    if let Some(start) = rest.find('(')
        && let Some(end) = rest.rfind(')')
    {
        for param in rest[start + 1..end].split(',') {
            let clean = param
                .split([':', '='])
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches('*');
            if is_ident(clean) {
                locals.insert(clean.to_owned());
            }
        }
    }
    locals
}

fn collect_local_targets(line: &str, locals: &mut HashSet<String>) {
    if let Some((lhs, _)) = split_top_level_assign(line) {
        for t in extract_target_idents(lhs) {
            locals.insert(t);
        }
    }
    if let Some(rest) = line.strip_prefix("for ")
        && let Some((lhs, _)) = rest.split_once(" in ")
    {
        for t in extract_target_idents(lhs) {
            locals.insert(t);
        }
    }
}

/// Extract non-attribute, non-keyword-arg identifier references from a Python code fragment,
/// including identifiers inside f-string `{...}` interpolations.
fn extract_code_identifiers(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut i = 0;

    // Collect comprehension loop variables so `[x for x in xs]` doesn't treat `x` as free ref.
    let mut comp_locals = HashSet::new();
    if code.contains(" for ") && code.contains(" in ") {
        for seg in code.split(" for ").skip(1) {
            if let Some((lhs, _)) = seg.split_once(" in ") {
                for t in extract_target_idents(lhs) {
                    comp_locals.insert(t);
                }
            }
        }
    }

    while i < n {
        let ch = chars[i];
        // Handle string literals (with f-string expression extraction)
        if ch == '\'' || ch == '"' {
            let is_fstring = i > 0
                && matches!(chars[i - 1], 'f' | 'F')
                && (i == 1 || !is_ident_cont(chars[i - 2]));
            let quote = ch;
            let triple = i + 2 < n && chars[i + 1] == quote && chars[i + 2] == quote;
            i += if triple { 3 } else { 1 };
            let start = i;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if triple {
                    if i + 2 < n
                        && chars[i] == quote
                        && chars[i + 1] == quote
                        && chars[i + 2] == quote
                    {
                        break;
                    }
                } else if chars[i] == quote {
                    break;
                }
                i += 1;
            }
            if is_fstring {
                let inner: String = chars[start..i.min(n)].iter().collect();
                let mut freads = BTreeSet::new();
                scan_fstring_exprs(&inner, &mut freads);
                out.extend(freads);
            }
            i += if triple { 3 } else { 1 };
            continue;
        }

        if is_ident_start(ch) {
            let start = i;
            while i < n && is_ident_cont(chars[i]) {
                i += 1;
            }
            let prev_non_ws = (0..start)
                .rev()
                .find(|&k| !chars[k].is_whitespace())
                .map(|k| chars[k]);
            let next_non_ws = (i..n)
                .find(|&k| !chars[k].is_whitespace())
                .map(|k| chars[k]);
            let next_after = (i..n)
                .find(|&k| !chars[k].is_whitespace())
                .and_then(|k| chars.get(k + 1).copied());

            // Skip attribute access `.attr` and keyword argument names `kw=val`
            let is_attr = prev_non_ws == Some('.');
            let is_kwarg = next_non_ws == Some('=') && next_after != Some('=');
            // Skip string prefixes `f"`, `r"`, `b"`
            let is_str_prefix = (i - start <= 2)
                && matches!(chars.get(i).copied(), Some('\'' | '"'))
                && chars[start..i]
                    .iter()
                    .all(|c| matches!(c, 'f' | 'F' | 'r' | 'R' | 'b' | 'B' | 'u' | 'U'));

            if !is_attr && !is_kwarg && !is_str_prefix {
                let ident: String = chars[start..i].iter().collect();
                if !comp_locals.contains(&ident) {
                    out.push(ident);
                }
            }
            continue;
        }
        i += 1;
    }
    out
}

fn scan_fstring_exprs(text: &str, reads: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth -= 1;
                }
                i += 1;
            }
            if depth == 0 && start < i - 1 {
                let expr = &text[start..i - 1];
                let expr_clean = expr.split(':').next().unwrap_or(expr);
                for tok in extract_code_identifiers(expr_clean) {
                    reads.insert(tok);
                }
            }
        } else {
            i += 1;
        }
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if is_ident_start(first) => chars.all(is_ident_cont),
        _ => false,
    }
}

fn is_python_keyword_or_builtin(name: &str) -> bool {
    matches!(
        name,
        "False"
            | "None"
            | "True"
            | "and"
            | "as"
            | "assert"
            | "async"
            | "await"
            | "break"
            | "class"
            | "continue"
            | "def"
            | "del"
            | "elif"
            | "else"
            | "except"
            | "finally"
            | "for"
            | "from"
            | "global"
            | "if"
            | "import"
            | "in"
            | "is"
            | "lambda"
            | "nonlocal"
            | "not"
            | "or"
            | "pass"
            | "raise"
            | "return"
            | "try"
            | "while"
            | "with"
            | "yield"
            | "abs"
            | "all"
            | "any"
            | "bin"
            | "bool"
            | "bytes"
            | "chr"
            | "dict"
            | "dir"
            | "divmod"
            | "enumerate"
            | "filter"
            | "float"
            | "format"
            | "frozenset"
            | "getattr"
            | "hasattr"
            | "hash"
            | "hex"
            | "id"
            | "input"
            | "int"
            | "isinstance"
            | "issubclass"
            | "iter"
            | "len"
            | "list"
            | "map"
            | "max"
            | "min"
            | "next"
            | "object"
            | "oct"
            | "open"
            | "ord"
            | "pow"
            | "print"
            | "range"
            | "repr"
            | "reversed"
            | "round"
            | "set"
            | "setattr"
            | "slice"
            | "sorted"
            | "str"
            | "sum"
            | "super"
            | "tuple"
            | "type"
            | "vars"
            | "zip"
            | "Exception"
            | "ValueError"
            | "TypeError"
            | "KeyError"
            | "RuntimeError"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_marimo_notebook_and_analyzes_scope() {
        let src = r#"
import marimo

__generated_with = "0.25.2"
app = marimo.App(app_title="MNIST Explorer")


@app.cell
def _():
    import marimo as mo
    return (mo,)


@app.cell
def _(mo):
    slider = mo.ui.slider(1, 20, value=5)
    _tmp = slider.value * 2
    return (slider,)


@app.cell(hide_code=True)
def _(mo, slider):
    mo.md(f"Selected: {slider.value}")
    return
"#;
        let nb = parse_marimo_py(src).expect("should parse valid marimo notebook");
        assert_eq!(nb.title, "MNIST Explorer");
        assert_eq!(nb.cells.len(), 3);
        assert!(nb.cells[0].analysis.defs.contains("mo"));
        assert!(nb.cells[1].analysis.defs.contains("slider"));
        assert!(!nb.cells[1].analysis.defs.contains("_tmp"));
        assert!(nb.cells[1].analysis.refs.contains("mo"));
        assert_eq!(nb.cells[1].analysis.ui_decls.len(), 1);
        assert_eq!(nb.cells[1].analysis.ui_decls[0].kind, "slider");
        assert!(nb.cells[2].hide_code);
        assert!(nb.cells[2].analysis.refs.contains("slider"));
        assert!(nb.cells[2].analysis.has_markdown);
    }
}
