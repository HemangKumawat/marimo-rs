//! Pure-Rust Python 3.12+ AST parser and lexical scope analyzer for `marimo`-compatible `.py` notebooks.
//!
//! Uses `rustpython-parser` for real Python syntax parsing (multiline expressions, comprehensions,
//! lambdas, f-strings, match patterns, decorators, `with ... as`, `except ... as`, walrus `:=`,
//! class scopes, `global`/`nonlocal`, and multiline `return (...)` stripping).

use std::collections::{BTreeSet, HashSet};

use rustpython_parser::Parse as _;
use rustpython_parser::ast::{
    self, Arg, Arguments, Comprehension, ExceptHandler, Expr, ExprContext, Pattern, Ranged, Stmt,
};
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

/// Static dataflow analysis extracted from a cell's AST without executing Python.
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
    /// Syntax error diagnostic if the cell body failed Python AST parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax_error: Option<String>,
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
    /// Optional notebook title (`app_title=...`).
    pub title: String,
    /// Verbatim raw argument text inside `marimo.App(...)` if preserved from source.
    #[serde(default)]
    pub app_args: String,
    /// Optional PEP 723 script metadata header lines (`# /// script ... # ///`).
    pub script_metadata: Vec<String>,
    /// Generator version string (`__generated_with`).
    pub generated_with: String,
    /// Ordered list of cells as stored on disk (execution order is determined solely by DAG).
    pub cells: Vec<Cell>,
    /// Unmodeled top-level chunks (`with app.setup:`, `@app.function`, helper defs, etc.).
    /// Non-empty prevents silent destructive overwrite on `Save`.
    #[serde(default)]
    pub unmodeled_chunks: Vec<String>,
}

impl Notebook {
    /// Construct a new empty notebook with a title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            app_args: String::new(),
            script_metadata: Vec::new(),
            generated_with: format!("marimo-rs {}", env!("CARGO_PKG_VERSION")),
            cells: Vec::new(),
            unmodeled_chunks: Vec::new(),
        }
    }

    /// True if the parsed notebook contained top-level constructs not modeled as `@app.cell`.
    pub fn has_unmodeled_chunks(&self) -> bool {
        !self.unmodeled_chunks.is_empty()
    }

    /// Add a cell from raw code, computing its static AST dataflow analysis immediately.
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

/// Parse a `marimo`-style `.py` notebook file into a structured [`Notebook`] using a real
/// Python 3.12+ AST parser.
pub fn parse_marimo_py(source: &str) -> Result<Notebook> {
    let mut script_metadata = Vec::new();
    let mut in_script_meta = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed == "# /// script" {
            in_script_meta = true;
            script_metadata.push(line.to_owned());
            continue;
        }
        if in_script_meta {
            script_metadata.push(line.to_owned());
            if trimmed == "# ///" {
                in_script_meta = false;
            }
        }
    }

    let suite = ast::Suite::parse(source, "<notebook>").map_err(|err| {
        let offset = usize::from(err.offset);
        let line = source
            .get(..offset.min(source.len()))
            .map_or(1, |prefix| prefix.lines().count().max(1));
        MarimoError::Parse {
            line,
            message: err.error.to_string(),
        }
    })?;

    let mut generated_with = format!("marimo-rs {}", env!("CARGO_PKG_VERSION"));
    let mut title = String::new();
    let mut app_args = String::new();
    let mut saw_marimo_app = false;
    let mut cells = Vec::new();
    let mut unmodeled_chunks = Vec::new();

    for stmt in &suite {
        match stmt {
            Stmt::Import(imp) if imp.names.len() == 1 && imp.names[0].name.as_str() == "marimo" => {
                // Standard boilerplate `import marimo`
            }
            Stmt::Assign(assign)
                if assign.targets.len() == 1 && is_name(&assign.targets[0], "__generated_with") =>
            {
                if let Some(s) = extract_str_const(&assign.value) {
                    generated_with = s;
                }
            }
            Stmt::Assign(assign)
                if assign.targets.len() == 1
                    && is_name(&assign.targets[0], "app")
                    && is_marimo_app_call(&assign.value) =>
            {
                saw_marimo_app = true;
                if let Expr::Call(call) = assign.value.as_ref() {
                    let call_src = slice_range(source, call.range);
                    if let Some(open) = call_src.find('(')
                        && let Some(close) = call_src.rfind(')')
                        && close > open
                    {
                        call_src[open + 1..close].trim().clone_into(&mut app_args);
                    }
                    for kw in &call.keywords {
                        if kw.arg.as_deref() == Some("app_title")
                            && let Some(s) = extract_str_const(&kw.value)
                        {
                            title = s;
                        }
                    }
                }
            }
            Stmt::FunctionDef(fdef) if has_app_cell_decorator(&fdef.decorator_list) => {
                let (hide_code, disabled) = parse_cell_decorator_flags(&fdef.decorator_list);
                let cleaned = extract_cell_body(source, &fdef.body);
                let analysis = analyze_python_cell(&cleaned);
                cells.push(Cell {
                    id: cells.len(),
                    name: fdef.name.to_string(),
                    code: cleaned,
                    hide_code,
                    disabled,
                    analysis,
                });
            }
            Stmt::AsyncFunctionDef(fdef) if has_app_cell_decorator(&fdef.decorator_list) => {
                let (hide_code, disabled) = parse_cell_decorator_flags(&fdef.decorator_list);
                let cleaned = extract_cell_body(source, &fdef.body);
                let analysis = analyze_python_cell(&cleaned);
                cells.push(Cell {
                    id: cells.len(),
                    name: fdef.name.to_string(),
                    code: cleaned,
                    hide_code,
                    disabled,
                    analysis,
                });
            }
            Stmt::If(if_stmt) if is_main_app_run(if_stmt) => {
                // Standard boilerplate `if __name__ == "__main__": app.run()`
            }
            other => {
                let chunk = slice_range(source, other.range()).trim();
                if !chunk.is_empty() {
                    unmodeled_chunks.push(chunk.to_owned());
                }
            }
        }
    }

    if cells.is_empty() && !saw_marimo_app && !source.trim().is_empty() {
        // Plain Python script fallback: treat the entire file as cell 0.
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
        unmodeled_chunks.clear();
    }

    Ok(Notebook {
        title,
        app_args,
        script_metadata,
        generated_with,
        cells,
        unmodeled_chunks,
    })
}

fn slice_range(source: &str, range: rustpython_parser::text_size::TextRange) -> &str {
    let start = usize::from(range.start()).min(source.len());
    let end = usize::from(range.end()).min(source.len());
    if start <= end {
        &source[start..end]
    } else {
        ""
    }
}

fn is_name(expr: &Expr, expected: &str) -> bool {
    matches!(expr, Expr::Name(n) if n.id.as_str() == expected)
}

fn extract_str_const(expr: &Expr) -> Option<String> {
    if let Expr::Constant(c) = expr
        && let ast::Constant::Str(ref s) = c.value
    {
        return Some(s.clone());
    }
    None
}

fn is_marimo_app_call(expr: &Expr) -> bool {
    if let Expr::Call(call) = expr {
        return match call.func.as_ref() {
            Expr::Attribute(attr) => attr.attr.as_str() == "App" && is_name(&attr.value, "marimo"),
            Expr::Name(n) => n.id.as_str() == "App",
            _ => false,
        };
    }
    false
}

fn is_app_cell_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Attribute(attr) => attr.attr.as_str() == "cell" && is_name(&attr.value, "app"),
        Expr::Call(call) => is_app_cell_expr(&call.func),
        _ => false,
    }
}

fn has_app_cell_decorator(decorators: &[Expr]) -> bool {
    decorators.iter().any(is_app_cell_expr)
}

fn parse_cell_decorator_flags(decorators: &[Expr]) -> (bool, bool) {
    let mut hide_code = false;
    let mut disabled = false;
    for dec in decorators {
        if let Expr::Call(call) = dec
            && is_app_cell_expr(&call.func)
        {
            for kw in &call.keywords {
                let is_true = matches!(
                    &kw.value,
                    Expr::Constant(c) if matches!(c.value, ast::Constant::Bool(true))
                );
                match kw.arg.as_deref() {
                    Some("hide_code") => hide_code = is_true,
                    Some("disabled") => disabled = is_true,
                    _ => {}
                }
            }
        }
    }
    (hide_code, disabled)
}

fn is_main_app_run(if_stmt: &ast::StmtIf) -> bool {
    let is_name_main = matches!(
        if_stmt.test.as_ref(),
        Expr::Compare(cmp)
            if is_name(&cmp.left, "__name__")
                && cmp.comparators.len() == 1
                && extract_str_const(&cmp.comparators[0]).as_deref() == Some("__main__")
    );
    if !is_name_main || if_stmt.body.len() != 1 || !if_stmt.orelse.is_empty() {
        return false;
    }
    matches!(
        &if_stmt.body[0],
        Stmt::Expr(e)
            if matches!(
                e.value.as_ref(),
                Expr::Call(call)
                    if matches!(
                        call.func.as_ref(),
                        Expr::Attribute(attr)
                            if attr.attr.as_str() == "run" && is_name(&attr.value, "app")
                    )
            )
    )
}

/// Extract the dedented cell body from a `@app.cell` function AST, cleanly omitting a trailing
/// top-level `return ...` (including multi-line Black-formatted `return (\n ... \n)` tuples).
fn extract_cell_body(source: &str, body: &[Stmt]) -> String {
    let effective = match body.last() {
        Some(Stmt::Return(_)) => &body[..body.len() - 1],
        _ => body,
    };
    if effective.is_empty() {
        return String::new();
    }
    if effective.len() == 1 && matches!(effective[0], Stmt::Pass(_)) {
        return String::new();
    }

    let first_start = usize::from(effective[0].range().start()).min(source.len());
    let last_end = usize::from(effective[effective.len() - 1].range().end()).min(source.len());
    // Walk back to the start of the first statement's line so leading indentation is preserved
    // uniformly across every line before dedenting.
    let line_start = source[..first_start].rfind('\n').map_or(0, |pos| pos + 1);
    let raw_slice = &source[line_start..last_end];
    dedent_lines(raw_slice)
}

fn dedent_lines(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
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
        .trim_end()
        .to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ScopeKind {
    #[default]
    Module,
    Function,
    Class,
    Comprehension,
}

#[derive(Debug, Default)]
struct Scope {
    kind: ScopeKind,
    locals: HashSet<String>,
    globals: HashSet<String>,
    nonlocals: HashSet<String>,
}

struct ScopeAnalyzer<'a> {
    source: &'a str,
    scopes: Vec<Scope>,
    defs: BTreeSet<String>,
    refs: BTreeSet<String>,
    imports: BTreeSet<String>,
    ui_decls: Vec<UiDecl>,
    has_sql: bool,
    has_markdown: bool,
}

impl<'a> ScopeAnalyzer<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            scopes: vec![Scope {
                kind: ScopeKind::Module,
                ..Scope::default()
            }],
            defs: BTreeSet::new(),
            refs: BTreeSet::new(),
            imports: BTreeSet::new(),
            ui_decls: Vec::new(),
            has_sql: false,
            has_markdown: false,
        }
    }

    fn current_kind(&self) -> ScopeKind {
        self.scopes.last().map_or(ScopeKind::Module, |s| s.kind)
    }

    /// Record a binding (`Store` / `Del` / `def` / `class` / `import` / `as` / pattern bind).
    fn bind(&mut self, name: &str) {
        if name.is_empty() || name == "*" {
            return;
        }
        let is_explicit_global = self.scopes.last().is_some_and(|s| s.globals.contains(name));
        let is_explicit_nonlocal = self
            .scopes
            .last()
            .is_some_and(|s| s.nonlocals.contains(name));

        if is_explicit_nonlocal {
            return;
        }
        if self.current_kind() == ScopeKind::Module || is_explicit_global {
            if let Some(m) = self.scopes.first_mut() {
                m.locals.insert(name.to_owned());
            }
            if !name.starts_with('_') {
                self.defs.insert(name.to_owned());
            }
        } else if let Some(s) = self.scopes.last_mut() {
            s.locals.insert(name.to_owned());
        }
    }

    /// PEP 572: `:=` walrus target inside a comprehension binds in the nearest enclosing
    /// non-comprehension scope (function or module).
    fn bind_walrus(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        for idx in (0..self.scopes.len()).rev() {
            match self.scopes[idx].kind {
                ScopeKind::Comprehension => {}
                ScopeKind::Module => {
                    self.scopes[idx].locals.insert(name.to_owned());
                    if !name.starts_with('_') {
                        self.defs.insert(name.to_owned());
                    }
                    return;
                }
                ScopeKind::Function | ScopeKind::Class => {
                    if self.scopes[idx].globals.contains(name) {
                        if let Some(m) = self.scopes.first_mut() {
                            m.locals.insert(name.to_owned());
                        }
                        if !name.starts_with('_') {
                            self.defs.insert(name.to_owned());
                        }
                    } else if !self.scopes[idx].nonlocals.contains(name) {
                        self.scopes[idx].locals.insert(name.to_owned());
                    }
                    return;
                }
            }
        }
    }

    /// Resolve a `Load` of `name` using Python's LEGB rules (skipping enclosing `Class` scopes
    /// when resolving from inside nested functions/comprehensions).
    fn record_load(&mut self, name: &str) {
        if name.is_empty() || name.starts_with('_') {
            return;
        }
        let top = self.scopes.len().saturating_sub(1);
        for idx in (0..self.scopes.len()).rev() {
            let scope = &self.scopes[idx];
            if idx < top && scope.kind == ScopeKind::Class {
                // Python methods do NOT lexically see enclosing class body attributes.
                continue;
            }
            if scope.globals.contains(name) {
                // Explicitly references module scope.
                let in_mod = self.scopes.first().is_some_and(|m| m.locals.contains(name));
                if !in_mod {
                    self.refs.insert(name.to_owned());
                }
                return;
            }
            if scope.locals.contains(name) {
                return;
            }
        }
        // Unresolved free variable: record as external ref.
        // We intentionally do NOT strip Python builtins here — `dag.rs` drops any ref with no
        // defining cell in `def_owners`, so shadowing builtins like `filter = ...` creates a
        // real reactive edge!
        self.refs.insert(name.to_owned());
    }

    fn visit_suite(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.visit_stmt(stmt);
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::FunctionDef(f) => {
                for dec in &f.decorator_list {
                    self.visit_expr(dec);
                }
                self.visit_arg_defaults_and_annotations(&f.args);
                if let Some(ret) = &f.returns {
                    self.visit_expr(ret);
                }
                self.bind(f.name.as_str());
                self.visit_function_body(&f.args, &f.body);
            }
            Stmt::AsyncFunctionDef(f) => {
                for dec in &f.decorator_list {
                    self.visit_expr(dec);
                }
                self.visit_arg_defaults_and_annotations(&f.args);
                if let Some(ret) = &f.returns {
                    self.visit_expr(ret);
                }
                self.bind(f.name.as_str());
                self.visit_function_body(&f.args, &f.body);
            }
            Stmt::ClassDef(c) => {
                for dec in &c.decorator_list {
                    self.visit_expr(dec);
                }
                for base in &c.bases {
                    self.visit_expr(base);
                }
                for kw in &c.keywords {
                    self.visit_expr(&kw.value);
                }
                self.bind(c.name.as_str());
                self.scopes.push(Scope {
                    kind: ScopeKind::Class,
                    ..Scope::default()
                });
                self.visit_suite(&c.body);
                self.scopes.pop();
            }
            Stmt::Return(r) => {
                if let Some(val) = &r.value {
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                for target in &d.targets {
                    self.visit_target(target);
                }
            }
            Stmt::Assign(a) => {
                self.visit_expr(&a.value);
                // Detect `var = mo.ui.<kind>(...)` at module scope
                if self.current_kind() == ScopeKind::Module
                    && a.targets.len() == 1
                    && let Expr::Name(n) = &a.targets[0]
                    && !n.id.as_str().starts_with('_')
                {
                    self.maybe_record_ui_decl(n.id.as_str(), &a.value);
                }
                for target in &a.targets {
                    self.visit_target(target);
                }
            }
            Stmt::AugAssign(a) => {
                // `x += y` reads BOTH `x` and `y`, then binds `x`.
                self.visit_aug_target_reads(&a.target);
                self.visit_expr(&a.value);
                self.visit_target(&a.target);
            }
            Stmt::AnnAssign(a) => {
                self.visit_expr(&a.annotation);
                if let Some(val) = &a.value {
                    self.visit_expr(val);
                    if self.current_kind() == ScopeKind::Module
                        && let Expr::Name(n) = a.target.as_ref()
                        && !n.id.as_str().starts_with('_')
                    {
                        self.maybe_record_ui_decl(n.id.as_str(), val);
                    }
                    self.visit_target(&a.target);
                } else {
                    // Bare annotation `x: int` at class/local scope or module scope
                    self.visit_target(&a.target);
                }
            }
            Stmt::TypeAlias(ta) => {
                self.visit_expr(&ta.value);
                self.visit_target(&ta.name);
            }
            Stmt::For(f) => {
                self.visit_expr(&f.iter);
                self.visit_target(&f.target);
                self.visit_suite(&f.body);
                self.visit_suite(&f.orelse);
            }
            Stmt::AsyncFor(f) => {
                self.visit_expr(&f.iter);
                self.visit_target(&f.target);
                self.visit_suite(&f.body);
                self.visit_suite(&f.orelse);
            }
            Stmt::While(w) => {
                self.visit_expr(&w.test);
                self.visit_suite(&w.body);
                self.visit_suite(&w.orelse);
            }
            Stmt::If(i) => {
                self.visit_expr(&i.test);
                self.visit_suite(&i.body);
                self.visit_suite(&i.orelse);
            }
            Stmt::With(w) => {
                for item in &w.items {
                    self.visit_expr(&item.context_expr);
                    if let Some(opt) = &item.optional_vars {
                        self.visit_target(opt);
                    }
                }
                self.visit_suite(&w.body);
            }
            Stmt::AsyncWith(w) => {
                for item in &w.items {
                    self.visit_expr(&item.context_expr);
                    if let Some(opt) = &item.optional_vars {
                        self.visit_target(opt);
                    }
                }
                self.visit_suite(&w.body);
            }
            Stmt::Match(m) => {
                self.visit_expr(&m.subject);
                for case in &m.cases {
                    self.visit_pattern(&case.pattern);
                    if let Some(g) = &case.guard {
                        self.visit_expr(g);
                    }
                    self.visit_suite(&case.body);
                }
            }
            Stmt::Raise(r) => {
                if let Some(exc) = &r.exc {
                    self.visit_expr(exc);
                }
                if let Some(cause) = &r.cause {
                    self.visit_expr(cause);
                }
            }
            Stmt::Try(t) => {
                self.visit_suite(&t.body);
                for handler in &t.handlers {
                    self.visit_except_handler(handler);
                }
                self.visit_suite(&t.orelse);
                self.visit_suite(&t.finalbody);
            }
            Stmt::TryStar(t) => {
                self.visit_suite(&t.body);
                for handler in &t.handlers {
                    self.visit_except_handler(handler);
                }
                self.visit_suite(&t.orelse);
                self.visit_suite(&t.finalbody);
            }
            Stmt::Assert(a) => {
                self.visit_expr(&a.test);
                if let Some(msg) = &a.msg {
                    self.visit_expr(msg);
                }
            }
            Stmt::Import(imp) => {
                let at_module = self.current_kind() == ScopeKind::Module;
                for alias in &imp.names {
                    let bound = alias.asname.as_deref().unwrap_or_else(|| {
                        alias
                            .name
                            .as_str()
                            .split('.')
                            .next()
                            .unwrap_or(alias.name.as_str())
                    });
                    self.bind(bound);
                    if at_module && !bound.starts_with('_') {
                        self.imports.insert(bound.to_owned());
                    }
                }
            }
            Stmt::ImportFrom(imp) => {
                let at_module = self.current_kind() == ScopeKind::Module;
                for alias in &imp.names {
                    if alias.name.as_str() == "*" {
                        continue;
                    }
                    let bound = alias.asname.as_deref().unwrap_or(alias.name.as_str());
                    self.bind(bound);
                    if at_module && !bound.starts_with('_') {
                        self.imports.insert(bound.to_owned());
                    }
                }
            }
            Stmt::Global(g) => {
                if let Some(s) = self.scopes.last_mut() {
                    for name in &g.names {
                        s.globals.insert(name.to_string());
                    }
                }
            }
            Stmt::Nonlocal(nl) => {
                if let Some(s) = self.scopes.last_mut() {
                    for name in &nl.names {
                        s.nonlocals.insert(name.to_string());
                    }
                }
            }
            Stmt::Expr(e) => self.visit_expr(&e.value),
            Stmt::Pass(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
        }
    }

    fn visit_except_handler(&mut self, handler: &ExceptHandler) {
        let ExceptHandler::ExceptHandler(h) = handler;
        if let Some(ty) = &h.type_ {
            self.visit_expr(ty);
        }
        if let Some(name) = &h.name {
            self.bind(name.as_str());
        }
        self.visit_suite(&h.body);
    }

    fn visit_arg_defaults_and_annotations(&mut self, args: &Arguments) {
        for a in args
            .posonlyargs
            .iter()
            .chain(args.args.iter())
            .chain(args.kwonlyargs.iter())
        {
            if let Some(ann) = &a.def.annotation {
                self.visit_expr(ann);
            }
            if let Some(def) = &a.default {
                self.visit_expr(def);
            }
        }
        if let Some(va) = &args.vararg
            && let Some(ann) = &va.annotation
        {
            self.visit_expr(ann);
        }
        if let Some(ka) = &args.kwarg
            && let Some(ann) = &ka.annotation
        {
            self.visit_expr(ann);
        }
    }

    fn visit_function_body(&mut self, args: &Arguments, body: &[Stmt]) {
        let mut scope = Scope {
            kind: ScopeKind::Function,
            ..Scope::default()
        };
        collect_arg_names(args, &mut scope.locals);
        // Python locals are function-wide: pre-collect all local bindings in `body` before visiting.
        collect_function_bindings(body, &mut scope);
        self.scopes.push(scope);
        self.visit_suite(body);
        self.scopes.pop();
    }

    fn visit_aug_target_reads(&mut self, target: &Expr) {
        match target {
            Expr::Name(n) => self.record_load(n.id.as_str()),
            Expr::Attribute(a) => self.visit_expr(&a.value),
            Expr::Subscript(s) => {
                self.visit_expr(&s.value);
                self.visit_expr(&s.slice);
            }
            _ => {}
        }
    }

    /// Visit an assignment/for/with/del target: binds `Name` targets, and records `Load`s inside
    /// `obj[key] = val` or `obj.attr = val` (so `cfg[key] = val` records BOTH `cfg` and `key`!).
    fn visit_target(&mut self, target: &Expr) {
        match target {
            Expr::Name(n) => self.bind(n.id.as_str()),
            Expr::Tuple(t) => {
                for elt in &t.elts {
                    self.visit_target(elt);
                }
            }
            Expr::List(l) => {
                for elt in &l.elts {
                    self.visit_target(elt);
                }
            }
            Expr::Starred(s) => self.visit_target(&s.value),
            Expr::Attribute(a) => self.visit_expr(&a.value),
            Expr::Subscript(s) => {
                self.visit_expr(&s.value);
                self.visit_expr(&s.slice);
            }
            _ => self.visit_expr(target),
        }
    }

    fn visit_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::MatchValue(v) => self.visit_expr(&v.value),
            Pattern::MatchSingleton(_) => {}
            Pattern::MatchSequence(s) => {
                for p in &s.patterns {
                    self.visit_pattern(p);
                }
            }
            Pattern::MatchMapping(m) => {
                for k in &m.keys {
                    self.visit_expr(k);
                }
                for p in &m.patterns {
                    self.visit_pattern(p);
                }
                if let Some(rest) = &m.rest {
                    self.bind(rest.as_str());
                }
            }
            Pattern::MatchClass(c) => {
                self.visit_expr(&c.cls);
                for p in &c.patterns {
                    self.visit_pattern(p);
                }
                for p in &c.kwd_patterns {
                    self.visit_pattern(p);
                }
            }
            Pattern::MatchStar(s) => {
                if let Some(name) = &s.name {
                    self.bind(name.as_str());
                }
            }
            Pattern::MatchAs(a) => {
                if let Some(p) = &a.pattern {
                    self.visit_pattern(p);
                }
                if let Some(name) = &a.name {
                    self.bind(name.as_str());
                }
            }
            Pattern::MatchOr(o) => {
                for p in &o.patterns {
                    self.visit_pattern(p);
                }
            }
        }
    }

    fn visit_comprehensions(
        &mut self,
        generators: &[Comprehension],
        visit_body: impl FnOnce(&mut Self),
    ) {
        // First generator's `iter` is evaluated in the ENCLOSING scope (exact Python rule).
        if let Some(first) = generators.first() {
            self.visit_expr(&first.iter);
        }
        self.scopes.push(Scope {
            kind: ScopeKind::Comprehension,
            ..Scope::default()
        });
        for (idx, comp) in generators.iter().enumerate() {
            if idx > 0 {
                self.visit_expr(&comp.iter);
            }
            self.visit_target(&comp.target);
            for cond in &comp.ifs {
                self.visit_expr(cond);
            }
        }
        visit_body(self);
        self.scopes.pop();
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::BoolOp(b) => {
                for v in &b.values {
                    self.visit_expr(v);
                }
            }
            Expr::NamedExpr(n) => {
                self.visit_expr(&n.value);
                if let Expr::Name(target) = n.target.as_ref() {
                    self.bind_walrus(target.id.as_str());
                }
            }
            Expr::BinOp(b) => {
                self.visit_expr(&b.left);
                self.visit_expr(&b.right);
            }
            Expr::UnaryOp(u) => self.visit_expr(&u.operand),
            Expr::Lambda(l) => {
                self.visit_arg_defaults_and_annotations(&l.args);
                let mut scope = Scope {
                    kind: ScopeKind::Function,
                    ..Scope::default()
                };
                collect_arg_names(&l.args, &mut scope.locals);
                self.scopes.push(scope);
                self.visit_expr(&l.body);
                self.scopes.pop();
            }
            Expr::IfExp(i) => {
                self.visit_expr(&i.test);
                self.visit_expr(&i.body);
                self.visit_expr(&i.orelse);
            }
            Expr::Dict(d) => {
                for k in d.keys.iter().flatten() {
                    self.visit_expr(k);
                }
                for v in &d.values {
                    self.visit_expr(v);
                }
            }
            Expr::Set(s) => {
                for e in &s.elts {
                    self.visit_expr(e);
                }
            }
            Expr::ListComp(c) => {
                self.visit_comprehensions(&c.generators, |this| this.visit_expr(&c.elt));
            }
            Expr::SetComp(c) => {
                self.visit_comprehensions(&c.generators, |this| this.visit_expr(&c.elt));
            }
            Expr::DictComp(c) => {
                self.visit_comprehensions(&c.generators, |this| {
                    this.visit_expr(&c.key);
                    this.visit_expr(&c.value);
                });
            }
            Expr::GeneratorExp(c) => {
                self.visit_comprehensions(&c.generators, |this| this.visit_expr(&c.elt));
            }
            Expr::Await(a) => self.visit_expr(&a.value),
            Expr::Yield(y) => {
                if let Some(v) = &y.value {
                    self.visit_expr(v);
                }
            }
            Expr::YieldFrom(y) => self.visit_expr(&y.value),
            Expr::Compare(c) => {
                self.visit_expr(&c.left);
                for comp in &c.comparators {
                    self.visit_expr(comp);
                }
            }
            Expr::Call(c) => {
                if let Expr::Attribute(attr) = c.func.as_ref()
                    && is_name(&attr.value, "mo")
                {
                    if attr.attr.as_str() == "sql" {
                        self.has_sql = true;
                    } else if attr.attr.as_str() == "md" {
                        self.has_markdown = true;
                    }
                }
                self.visit_expr(&c.func);
                for a in &c.args {
                    self.visit_expr(a);
                }
                for kw in &c.keywords {
                    self.visit_expr(&kw.value);
                }
            }
            Expr::FormattedValue(fv) => {
                self.visit_expr(&fv.value);
                if let Some(spec) = &fv.format_spec {
                    self.visit_expr(spec);
                }
            }
            Expr::JoinedStr(js) => {
                for v in &js.values {
                    self.visit_expr(v);
                }
            }
            Expr::Constant(_) => {}
            Expr::Attribute(a) => self.visit_expr(&a.value),
            Expr::Subscript(s) => {
                self.visit_expr(&s.value);
                self.visit_expr(&s.slice);
            }
            Expr::Starred(s) => self.visit_expr(&s.value),
            Expr::Name(n) => {
                if matches!(n.ctx, ExprContext::Load) {
                    self.record_load(n.id.as_str());
                } else {
                    self.bind(n.id.as_str());
                }
            }
            Expr::List(l) => {
                for e in &l.elts {
                    self.visit_expr(e);
                }
            }
            Expr::Tuple(t) => {
                for e in &t.elts {
                    self.visit_expr(e);
                }
            }
            Expr::Slice(s) => {
                if let Some(lo) = &s.lower {
                    self.visit_expr(lo);
                }
                if let Some(hi) = &s.upper {
                    self.visit_expr(hi);
                }
                if let Some(st) = &s.step {
                    self.visit_expr(st);
                }
            }
        }
    }

    fn maybe_record_ui_decl(&mut self, var_name: &str, value: &Expr) {
        if let Expr::Call(call) = value
            && let Expr::Attribute(outer) = call.func.as_ref()
            && let Expr::Attribute(inner) = outer.value.as_ref()
            && is_name(&inner.value, "mo")
            && inner.attr.as_str() == "ui"
        {
            let call_src = slice_range(self.source, call.range);
            let raw_args = call_src
                .find('(')
                .and_then(|o| {
                    call_src
                        .rfind(')')
                        .filter(|&c| c > o)
                        .map(|c| &call_src[o + 1..c])
                })
                .unwrap_or("")
                .trim()
                .to_owned();
            self.ui_decls.push(UiDecl {
                var_name: var_name.to_owned(),
                kind: outer.attr.to_string(),
                raw_args,
            });
        }
    }
}

fn collect_arg_names(args: &Arguments, locals: &mut HashSet<String>) {
    for a in args
        .posonlyargs
        .iter()
        .chain(args.args.iter())
        .chain(args.kwonlyargs.iter())
    {
        locals.insert(a.def.arg.to_string());
    }
    if let Some(va) = &args.vararg {
        collect_single_arg(va, locals);
    }
    if let Some(ka) = &args.kwarg {
        collect_single_arg(ka, locals);
    }
}

fn collect_single_arg(a: &Arg, locals: &mut HashSet<String>) {
    locals.insert(a.arg.to_string());
}

/// Pre-scan a function body (without descending into nested `def`/`class`/`lambda`) for
/// `global`, `nonlocal`, and locally bound names so forward references within a function body
/// follow Python's exact function-wide lexical scoping rules.
fn collect_function_bindings(stmts: &[Stmt], scope: &mut Scope) {
    let mut raw_binds = HashSet::new();
    for stmt in stmts {
        scan_stmt_bindings(stmt, scope, &mut raw_binds);
    }
    for name in raw_binds {
        if !scope.globals.contains(&name) && !scope.nonlocals.contains(&name) {
            scope.locals.insert(name);
        }
    }
}

fn scan_stmt_bindings(stmt: &Stmt, scope: &mut Scope, out: &mut HashSet<String>) {
    match stmt {
        Stmt::Global(g) => {
            for n in &g.names {
                scope.globals.insert(n.to_string());
            }
        }
        Stmt::Nonlocal(nl) => {
            for n in &nl.names {
                scope.nonlocals.insert(n.to_string());
            }
        }
        Stmt::FunctionDef(f) => {
            out.insert(f.name.to_string());
        }
        Stmt::AsyncFunctionDef(f) => {
            out.insert(f.name.to_string());
        }
        Stmt::ClassDef(c) => {
            out.insert(c.name.to_string());
        }
        Stmt::Assign(a) => {
            for t in &a.targets {
                scan_target_names(t, out);
            }
            scan_expr_walrus(&a.value, out);
        }
        Stmt::AugAssign(a) => {
            scan_target_names(&a.target, out);
            scan_expr_walrus(&a.value, out);
        }
        Stmt::AnnAssign(a) => {
            scan_target_names(&a.target, out);
            if let Some(v) = &a.value {
                scan_expr_walrus(v, out);
            }
        }
        Stmt::Delete(d) => {
            for t in &d.targets {
                scan_target_names(t, out);
            }
        }
        Stmt::For(f) => {
            scan_target_names(&f.target, out);
            for s in f.body.iter().chain(f.orelse.iter()) {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::AsyncFor(f) => {
            scan_target_names(&f.target, out);
            for s in f.body.iter().chain(f.orelse.iter()) {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::While(w) => {
            scan_expr_walrus(&w.test, out);
            for s in w.body.iter().chain(w.orelse.iter()) {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::If(i) => {
            scan_expr_walrus(&i.test, out);
            for s in i.body.iter().chain(i.orelse.iter()) {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::With(w) => {
            for item in &w.items {
                if let Some(v) = &item.optional_vars {
                    scan_target_names(v, out);
                }
            }
            for s in &w.body {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::AsyncWith(w) => {
            for item in &w.items {
                if let Some(v) = &item.optional_vars {
                    scan_target_names(v, out);
                }
            }
            for s in &w.body {
                scan_stmt_bindings(s, scope, out);
            }
        }
        Stmt::Try(t) => {
            for s in t
                .body
                .iter()
                .chain(t.orelse.iter())
                .chain(t.finalbody.iter())
            {
                scan_stmt_bindings(s, scope, out);
            }
            for ExceptHandler::ExceptHandler(h) in &t.handlers {
                if let Some(name) = &h.name {
                    out.insert(name.to_string());
                }
                for s in &h.body {
                    scan_stmt_bindings(s, scope, out);
                }
            }
        }
        Stmt::TryStar(t) => {
            for s in t
                .body
                .iter()
                .chain(t.orelse.iter())
                .chain(t.finalbody.iter())
            {
                scan_stmt_bindings(s, scope, out);
            }
            for ExceptHandler::ExceptHandler(h) in &t.handlers {
                if let Some(name) = &h.name {
                    out.insert(name.to_string());
                }
                for s in &h.body {
                    scan_stmt_bindings(s, scope, out);
                }
            }
        }
        Stmt::Match(m) => {
            for case in &m.cases {
                scan_pattern_names(&case.pattern, out);
                for s in &case.body {
                    scan_stmt_bindings(s, scope, out);
                }
            }
        }
        Stmt::Import(imp) => {
            for alias in &imp.names {
                let bound = alias.asname.as_deref().unwrap_or_else(|| {
                    alias
                        .name
                        .as_str()
                        .split('.')
                        .next()
                        .unwrap_or(alias.name.as_str())
                });
                out.insert(bound.to_owned());
            }
        }
        Stmt::ImportFrom(imp) => {
            for alias in &imp.names {
                if alias.name.as_str() != "*" {
                    let bound = alias.asname.as_deref().unwrap_or(alias.name.as_str());
                    out.insert(bound.to_owned());
                }
            }
        }
        Stmt::Expr(e) => scan_expr_walrus(&e.value, out),
        Stmt::Return(r) => {
            if let Some(v) = &r.value {
                scan_expr_walrus(v, out);
            }
        }
        Stmt::TypeAlias(ta) => scan_target_names(&ta.name, out),
        Stmt::Raise(_) | Stmt::Assert(_) | Stmt::Pass(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
    }
}

fn scan_target_names(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                scan_target_names(e, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                scan_target_names(e, out);
            }
        }
        Expr::Starred(s) => scan_target_names(&s.value, out),
        _ => {}
    }
}

fn scan_pattern_names(pat: &Pattern, out: &mut HashSet<String>) {
    match pat {
        Pattern::MatchAs(a) => {
            if let Some(p) = &a.pattern {
                scan_pattern_names(p, out);
            }
            if let Some(n) = &a.name {
                out.insert(n.to_string());
            }
        }
        Pattern::MatchStar(s) => {
            if let Some(n) = &s.name {
                out.insert(n.to_string());
            }
        }
        Pattern::MatchSequence(s) => {
            for p in &s.patterns {
                scan_pattern_names(p, out);
            }
        }
        Pattern::MatchMapping(m) => {
            for p in &m.patterns {
                scan_pattern_names(p, out);
            }
            if let Some(r) = &m.rest {
                out.insert(r.to_string());
            }
        }
        Pattern::MatchClass(c) => {
            for p in c.patterns.iter().chain(c.kwd_patterns.iter()) {
                scan_pattern_names(p, out);
            }
        }
        Pattern::MatchOr(o) => {
            for p in &o.patterns {
                scan_pattern_names(p, out);
            }
        }
        Pattern::MatchValue(_) | Pattern::MatchSingleton(_) => {}
    }
}

fn scan_expr_walrus(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::NamedExpr(n) => {
            scan_target_names(&n.target, out);
            scan_expr_walrus(&n.value, out);
        }
        Expr::BoolOp(b) => {
            for v in &b.values {
                scan_expr_walrus(v, out);
            }
        }
        Expr::BinOp(b) => {
            scan_expr_walrus(&b.left, out);
            scan_expr_walrus(&b.right, out);
        }
        Expr::UnaryOp(u) => scan_expr_walrus(&u.operand, out),
        Expr::IfExp(i) => {
            scan_expr_walrus(&i.test, out);
            scan_expr_walrus(&i.body, out);
            scan_expr_walrus(&i.orelse, out);
        }
        Expr::Call(c) => {
            scan_expr_walrus(&c.func, out);
            for a in &c.args {
                scan_expr_walrus(a, out);
            }
            for kw in &c.keywords {
                scan_expr_walrus(&kw.value, out);
            }
        }
        Expr::ListComp(c) => {
            scan_expr_walrus(&c.elt, out);
            for g in &c.generators {
                scan_expr_walrus(&g.iter, out);
                for f in &g.ifs {
                    scan_expr_walrus(f, out);
                }
            }
        }
        Expr::SetComp(c) => {
            scan_expr_walrus(&c.elt, out);
            for g in &c.generators {
                scan_expr_walrus(&g.iter, out);
                for f in &g.ifs {
                    scan_expr_walrus(f, out);
                }
            }
        }
        Expr::DictComp(c) => {
            scan_expr_walrus(&c.key, out);
            scan_expr_walrus(&c.value, out);
            for g in &c.generators {
                scan_expr_walrus(&g.iter, out);
                for f in &g.ifs {
                    scan_expr_walrus(f, out);
                }
            }
        }
        Expr::GeneratorExp(c) => {
            scan_expr_walrus(&c.elt, out);
            for g in &c.generators {
                scan_expr_walrus(&g.iter, out);
                for f in &g.ifs {
                    scan_expr_walrus(f, out);
                }
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                scan_expr_walrus(e, out);
            }
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                scan_expr_walrus(e, out);
            }
        }
        Expr::Set(s) => {
            for e in &s.elts {
                scan_expr_walrus(e, out);
            }
        }
        Expr::Dict(d) => {
            for k in d.keys.iter().flatten() {
                scan_expr_walrus(k, out);
            }
            for v in &d.values {
                scan_expr_walrus(v, out);
            }
        }
        Expr::Compare(c) => {
            scan_expr_walrus(&c.left, out);
            for comp in &c.comparators {
                scan_expr_walrus(comp, out);
            }
        }
        _ => {}
    }
}

/// Analyze a single Python cell body statically using a full Python 3.12+ AST visitor.
pub fn analyze_python_cell(code: &str) -> CellAnalysis {
    let suite = match ast::Suite::parse(code, "<cell>") {
        Ok(s) => s,
        Err(err) => {
            return CellAnalysis {
                syntax_error: Some(err.error.to_string()),
                ..CellAnalysis::default()
            };
        }
    };

    let mut analyzer = ScopeAnalyzer::new(code);
    analyzer.visit_suite(&suite);
    // Remove module-defined symbols from refs unless explicitly referenced BEFORE assignment
    // (we already tracked module locals sequentially in `visit_suite`, so `x = x + 1` keeps `x`
    // in `refs`, while `x = 1; y = x` does not put `x` in `refs`!).
    CellAnalysis {
        defs: analyzer.defs,
        refs: analyzer.refs,
        imports: analyzer.imports,
        ui_decls: analyzer.ui_decls,
        has_sql: analyzer.has_sql,
        has_markdown: analyzer.has_markdown,
        syntax_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dag::CellGraph;

    #[test]
    fn parses_real_marimo_notebook_with_multiline_constructs_and_return() {
        let src = r#"
import marimo

__generated_with = "0.2.0"
app = marimo.App(width="medium", app_title="Multiline AST Test")

@app.cell
def _():
    from math import (
        sin,
        cos,
    )
    import marimo as mo
    return (
        cos,
        mo,
        sin,
    )

@app.cell
def _(mo):
    s1 = mo.ui.slider(
        start=1,
        stop=10,
        label="First",
    )
    return (s1,)

@app.cell
def _(mo):
    s2 = mo.ui.slider(
        start=2,
        stop=20,
        label="Second",
    )
    return (s2,)

@app.cell
def _(cos, s1, s2, sin):
    class Helper:
        attr = 42
        def compute(self, x):
            local_tmp = x + 1
            return local_tmp

    with open("/dev/null") as fh:
        _ = fh

    fn = lambda a, b: a + b
    vals = [sin(c) + cos(i) for c in range(3) for i in range(2)]
    cfg = {}
    key = "k"
    cfg[key] = fn(s1.value, s2.value)
    width = 6
    msg = f"{s1.value=} {cfg[key]:>{width}} {s2.value!r}"
    return (Helper, cfg, fn, key, msg, vals, width)
"#;

        let nb = parse_marimo_py(src).expect("parse");
        assert_eq!(nb.title, "Multiline AST Test");
        assert!(nb.app_args.contains("width=\"medium\""));
        assert!(!nb.has_unmodeled_chunks());
        assert_eq!(nb.cells.len(), 4);

        // Multi-line imports produce real defs, and multi-line return is stripped cleanly.
        assert!(nb.cells[0].analysis.defs.contains("sin"));
        assert!(nb.cells[0].analysis.defs.contains("cos"));
        assert!(!nb.cells[0].code.contains("return ("));

        // Multi-line kwargs (`start=`, `label=`) MUST NOT become global defs!
        assert_eq!(nb.cells[1].analysis.defs, BTreeSet::from(["s1".to_owned()]));
        assert_eq!(nb.cells[2].analysis.defs, BTreeSet::from(["s2".to_owned()]));
        assert_eq!(nb.cells[1].analysis.ui_decls.len(), 1);
        assert_eq!(nb.cells[1].analysis.ui_decls[0].kind, "slider");

        // Class attributes, method locals, `self`, `fh`, lambda params, comprehension vars, `!r`
        // MUST NOT leak into defs or refs!
        let c3 = &nb.cells[3].analysis;
        assert!(c3.defs.contains("Helper"));
        assert!(!c3.defs.contains("attr"));
        assert!(!c3.defs.contains("local_tmp"));
        assert!(!c3.refs.contains("self"));
        assert!(!c3.refs.contains("fh"));
        assert!(!c3.refs.contains("a"));
        assert!(!c3.refs.contains("b"));
        assert!(!c3.refs.contains("c"));
        assert!(!c3.refs.contains("i"));
        assert!(!c3.refs.contains("r"));
        assert!(c3.refs.contains("sin"));
        assert!(c3.refs.contains("cos"));
        assert!(c3.refs.contains("s1"));
        assert!(c3.refs.contains("s2"));

        // Full DAG builds cleanly with zero duplicate-def error on `label`!
        let dag = CellGraph::build(&nb).expect("valid dag");
        assert_eq!(dag.topo_order()[0], 0);
        assert_eq!(*dag.topo_order().last().expect("last"), 3);
    }

    #[test]
    fn shadowed_builtin_and_subscript_assign_create_real_edges() {
        let mut nb = Notebook::new("shadow");
        let c0 = nb.push_cell("filter = 42\nkey = 'a'\ncfg = {}", false);
        let c1 = nb.push_cell("cfg[key] = filter + 1", false);
        let dag = CellGraph::build(&nb).expect("dag");
        assert_eq!(dag.topo_order(), &[c0, c1]);
        assert!(nb.cells[0].analysis.defs.contains("filter"));
        assert!(nb.cells[1].analysis.refs.contains("filter"));
        assert!(nb.cells[1].analysis.refs.contains("cfg"));
        assert!(nb.cells[1].analysis.refs.contains("key"));
    }

    #[test]
    fn preserves_unmodeled_top_level_chunks() {
        let src = r"
import marimo
app = marimo.App()

with app.setup:
    import math

@app.cell
def _():
    x = math.pi
    return (x,)
";
        let nb = parse_marimo_py(src).expect("parse");
        assert!(nb.has_unmodeled_chunks());
        assert_eq!(nb.unmodeled_chunks.len(), 1);
    }
}
