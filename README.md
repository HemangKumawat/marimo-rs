# marimo-rs

> **Formally verified pure-Rust reactive notebook, incremental Python/SQL kernel, and WASM 2D embedding explorer inspired by [marimo](https://github.com/marimo-team/marimo).**  
> Clean-room open-source (`MIT OR Apache-2.0`) · `#![forbid(unsafe_code)]` across core/runtime/server/CLI · **17 load-bearing zero-`sorryAx` Lean 4 theorems**.

`marimo-rs` rebuilds the reactive notebook architecture from first principles in Rust:

1. **Real Python 3.12+ AST Scope & DAG Analysis (`marimo-core`):** Parses `marimo` `@app.cell` `.py` notebooks with `rustpython-parser` and a full LEGB lexical scope visitor (multi-line kwargs/imports/returns, class scopes, comprehensions, lambdas, f-strings, walrus `:=`, `with`/`except as`, `global`/`nonlocal`, shadowed builtins). Enforces unique global definitions (`MultipleDefinition`), runs the Lean-certified `verify_topo_certificate` check on every build, extracts minimal certified cycle witnesses (`verify_cycle_certificate`), and refuses lossy saves when unmodeled top-level chunks (`with app.setup:`, `@app.function`) are present.
2. **Load-Bearing Lean 4 Invariants (`proof/`):** 17 kernel-checked theorems across `proof/ReactiveDag.lean` (9) and `proof/BrushSelection.lean` (8) (`0 sorryAx`, `0 warnings`), including:
   - `checkTopo_forbids_all_cycles` (executable certificate forbids directed cycles of *all* lengths),
   - `checkCycle_implies_no_topo` (executable cycle witness refutes *any* topological order),
   - `closure_contains_all_reachable` & `lazy_stale_covers_reachable`,
   - **`incremental_equiv_full_rerun`** (the Fundamental Theorem of Incremental Reactivity: running only a downstream-closed affected slice matches full rerun),
   - **`grid_pick_covers_all_within_radius`** (2D spatial grid argmin equals brute-force argmin within radius `r`), plus filter commutativity, idempotence, and independent partition conservation.
3. **Incremental Persistent Kernel & Parameterized SQL (`marimo-runtime`):** Long-lived Python worker isolating its line-delimited JSON protocol onto a duplicated FD (`os.dup2(2, 1)`), scrubbing only affected globals and re-executing only the reactive closure (moving a slider never re-runs unrelated cells), preserving widget types (`int` sliders stay `int`), catching `BaseException` (`sys.exit()` never kills the kernel), skipping descendants of errored cells, and supporting parameterized `mo.sql(query, params=...)` plus bundled Rust SQLite (`SqlEngine`).
4. **Hardened Rust/WASM Embedding Atlas Engine (`marimo-wasm`):** Compiles the reactive filter graph, 64-cluster bitmask, CSR `32×32` spatial grid picker, normalized brush, bbox-accelerated decimated lasso, and O(N + k log k) `select_nth_unstable_by` k-NN engine into a zero-dependency `wasm32-unknown-unknown` binary (~45 KB) with phase-guarded linear memory safety and strict CSP (`connect-src 'none'`). Powers the interactive knowledge embedding explorer on [hemang.science](https://hemang.science/#atlas).
5. **Hardened Single-Binary Server, Exporter & MCP (`marimo-server`, `marimo-cli`):** Mode-isolated routers (`marimo-rs run` unmounts all edit/save endpoints), startup 128-bit cryptographic session token (constant-time comparison), strict `Host` & same-origin `Origin` middleware, SHA-256 Content-Security-Policy headers and offline `<meta>` CSP, non-blocking `RwLock` snapshots, atomic saves, reconciled cell DOM (never drops unsent edits), sandboxed `mo.Html` iframes, and a JSON-RPC 2.0 stdio `mcp` server.

---

## Workspace Layout

```text
marimo-rs/
├── crates/
│   ├── marimo-core/      # rustpython AST parser/scope visitor, certified DAG, cycle witness, .ipynb converter, 2D PCA
│   ├── marimo-runtime/   # persistent incremental Python worker, parameterized SQLite engine, Autorun/Lazy session
│   ├── marimo-wasm/      # zero-dependency wasm32-unknown-unknown reactive brush/lasso/spatial-index/k-NN engine
│   ├── marimo-server/    # hardened Axum HTTP+WS IDE & App server, reconciled UI, offline single-file HTML/WASM export
│   └── marimo-cli/       # `marimo-rs` CLI + stdio MCP server + Lean-parity invariant verifier
├── proof/
│   ├── ReactiveDag.lean      # 9 kernel-checked DAG, certificate, closure & incremental-equiv theorems
│   ├── BrushSelection.lean   # 8 kernel-checked brush, commutativity, partition & grid-pick theorems
│   └── check.sh              # zero-sorryAx, zero-warning Lean 4 verification gate
└── examples/
    ├── embedding_explorer.py # interactive brushable 2D embedding scatter notebook
    └── sql_analytics.py      # reactive slider + SQLite query notebook
```

## Quick Start

```bash
# 1. Verify all 17 Lean 4 theorems (0 sorryAx, 0 warnings)
bash proof/check.sh

# 2. Run static AST + DAG validation (no Python needed)
marimo-rs check examples/embedding_explorer.py --json

# 3. Verify runtime invariants
marimo-rs verify --json

# 4. Launch the interactive reactive notebook IDE (or read-only app mode)
marimo-rs edit examples/embedding_explorer.py --port 2718
marimo-rs run  examples/embedding_explorer.py --port 2718

# 5. Export a zero-CDN offline single-file HTML/WASM app (strict SHA-256 CSP)
marimo-rs export html examples/embedding_explorer.py -o explorer.html --wasm dist/marimo_wasm.wasm

# 6. Convert a Jupyter notebook to reactive .py
marimo-rs convert notebook.ipynb -o notebook.py

# 7. Start stdio MCP server for AI agents
marimo-rs mcp
```

## Build From Source

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo build --release --bin marimo-rs
cargo build --release -p marimo-wasm --target wasm32-unknown-unknown
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
