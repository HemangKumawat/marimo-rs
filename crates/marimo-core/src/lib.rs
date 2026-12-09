//! Pure-Rust reactive notebook core inspired by `marimo`.
//!
//! Provides zero-unsafe parsing and serialization of `.py` reactive notebooks,
//! Jupyter `.ipynb` conversion, a formally verified dataflow DAG (`proof/ReactiveDag.lean`),
//! reactive UI & brushable 2D embedding scatter primitives (`proof/BrushSelection.lean`),
//! and deterministic 2D embedding projection + spatial indexing.

pub mod convert;
pub mod dag;
pub mod embed;
pub mod error;
pub mod format;
pub mod parser;
pub mod ui;

pub use convert::convert_ipynb;
pub use dag::{
    CellGraph, CellStatus, DagEdge, DagSnapshot, RuntimeMode, verify_cycle_certificate,
    verify_topo_certificate,
};
pub use embed::{SpatialGrid, project_to_2d};
pub use error::{MarimoError, Result};
pub use format::{to_marimo_py, to_marimo_py_checked};
pub use parser::{Cell, CellAnalysis, Notebook, UiDecl, analyze_python_cell, parse_marimo_py};
pub use ui::{
    BrushRect, EmbeddingEdge, EmbeddingPoint, EmbeddingScatterState, EmbeddingSelection,
    LassoPolygon, UiElement, UiValue,
};
