# marimo-rs

> **Formally verified pure-Rust reactive notebook, SQL engine, and WASM 2D embedding explorer inspired by [marimo](https://github.com/marimo-team/marimo).**  
> Clean-room open-source (`MIT OR Apache-2.0`) · `#![forbid(unsafe_code)]` across core/runtime/server/CLI · **14 zero-`sorryAx` Lean 4 theorems**.

`marimo-rs` rebuilds the reactive notebook architecture from first principles in Rust:

1. **Zero-Python Static DAG Analysis (`marimo-core`):** Parses and serializes real `marimo` `@app.cell` `.py` notebooks and converts Jupyter `.ipynb` files into reactive `.py` notebooks. Enforces unique global definitions (`MultipleDefinition`), rejects cycles, and computes deterministic topological schedules independent of visual cell order.
2. **Kernel-Checked Lean 4 Invariants (`proof/`):** 14 theorems across `proof/ReactiveDag.lean` and `proof/BrushSelection.lean` (`0 sorryAx`, `0 warnings`) proving topological order invariance, zero hidden state on cell deletion, lazy staleness soundness, normalized drag-box symmetry, brush monotonicity, and selection partition conservation (`selected + unselected == total`).
3. **Reactive Execution & Native SQL (`marimo-runtime`):** Bundles an in-memory SQLite engine for `mo.sql(...)`, a topological Python execution bridge with built-in `mo.*` compatibility shim (`mo.md`, `mo.ui.slider`, `mo.ui.dropdown`, `mo.ui.text`, `mo.ui.table`, `mo.ui.embedding_scatter`), and `Autorun` / `Lazy` runtime modes.
4. **Zero-Dependency Rust/WASM Embedding Atlas Engine (`marimo-wasm`):** Compiles the reactive filter graph, CSR `32×32` spatial grid picker, rectangular brush, freehand polygon lasso, and k-NN neighborhood engine into a tiny standalone `wasm32-unknown-unknown` binary (~35 KB) embeddable inside offline single-file HTML apps with strict CSP (`connect-src 'none'`). Powers the interactive knowledge embedding explorer on [hemang.science](https://hemang.science/#atlas).
5. **Single-Binary Server, Exporter & MCP (`marimo-server`, `marimo-cli`):** Ships `marimo-rs new`, `edit`, `run`, `check`, `convert`, `export html`, `export script`, `verify`, and a JSON-RPC 2.0 stdio `mcp` server.

---

## Workspace Layout

```text
marimo-rs/
├── crates/
│   ├── marimo-core/      # .py parser/serializer, scope analyzer, verified DAG, .ipynb converter, 2D PCA & spatial grid
│   ├── marimo-runtime/   # bundled SQLite SQL engine, Python DAG runner, Autorun/Lazy session state
│   ├── marimo-wasm/      # zero-dependency wasm32-unknown-unknown reactive brush/lasso/spatial-index engine
│   ├── marimo-server/    # Axum HTTP + WebSocket notebook IDE, app runner, offline single-file HTML/WASM exporter
│   └── marimo-cli/       # `marimo-rs` CLI + stdio MCP server + Lean-parity invariant verifier
├── proof/
│   ├── ReactiveDag.lean      # 8 kernel-checked DAG reactivity & zero-hidden-state theorems
│   ├── BrushSelection.lean   # 6 kernel-checked brush normalization & partition conservation theorems
│   └── check.sh              # zero-sorryAx, zero-warning Lean 4 verification gate
└── examples/
    ├── embedding_explorer.py # interactive brushable 2D embedding scatter notebook
    └── sql_analytics.py      # reactive slider + SQLite query notebook
```

## Quick Start

```bash
# 1. Verify all 14 Lean 4 theorems (0 sorryAx, 0 warnings)
bash proof/check.sh

# 2. Run static DAG validation (no Python needed)
marimo-rs check examples/embedding_explorer.py --json

# 3. Verify runtime invariants
marimo-rs verify --json

# 4. Launch the interactive reactive notebook IDE (or read-only app mode)
marimo-rs edit examples/embedding_explorer.py --port 2718
marimo-rs run  examples/embedding_explorer.py --port 2718

# 5. Export a zero-CDN offline single-file HTML/WASM app
marimo-rs export html examples/embedding_explorer.py -o explorer.html --wasm target/wasm32-unknown-unknown/release/marimo_wasm.wasm

# 6. Convert a Jupyter notebook to reactive .py
marimo-rs convert notebook.ipynb -o notebook.py

# 7. Start stdio MCP server for AI agents
marimo-rs mcp
```

## Build From Source

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --workspace
cargo build --release --bin marimo-rs
cargo build --release -p marimo-wasm --target wasm32-unknown-unknown
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
