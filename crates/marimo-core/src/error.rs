//! Error types for `marimo-core`.

use thiserror::Error;

/// Result alias for `marimo-core` operations.
pub type Result<T> = std::result::Result<T, MarimoError>;

/// Errors produced when parsing, validating, or converting reactive notebooks.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MarimoError {
    /// Failed to parse a `.py` reactive notebook.
    #[error("notebook parse error at line {line}: {message}")]
    Parse {
        /// 1-based line number where parsing failed.
        line: usize,
        /// Human-readable diagnostic.
        message: String,
    },

    /// Two or more active cells define the same global symbol.
    #[error("multiple cells define global `{symbol}`: cells {cells:?}")]
    MultipleDefinition {
        /// Conflicting global symbol name.
        symbol: String,
        /// Cell IDs defining the symbol.
        cells: Vec<usize>,
    },

    /// The cell dependency graph contains at least one cycle.
    #[error("cyclic cell dependency detected involving cells {cycle:?}")]
    Cycle {
        /// Ordered cell IDs participating in a cycle.
        cycle: Vec<usize>,
    },

    /// Referenced cell ID does not exist.
    #[error("unknown cell id {0}")]
    UnknownCell(usize),

    /// Failed to parse a Jupyter `.ipynb` file.
    #[error("invalid ipynb notebook: {0}")]
    InvalidIpynb(String),

    /// Invalid numeric/embedding input.
    #[error("invalid embedding input: {0}")]
    InvalidEmbedding(String),

    /// Refused to overwrite a notebook containing unmodeled top-level statements (`with app.setup:`, `@app.function`, etc.).
    #[error("refusing lossy save: notebook contains {count} unmodeled top-level statement(s)")]
    LossySave {
        /// Number of preserved top-level raw chunks that cannot be round-tripped safely.
        count: usize,
    },
}
