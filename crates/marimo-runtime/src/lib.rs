//! Reactive notebook execution runtime for `marimo-rs`.
//!
//! Combines:
//! - [`sql::SqlEngine`] — zero-config bundled SQLite reactive SQL evaluator (`mo.sql(...)`).
//! - [`python::PythonRunner`] — real Python subprocess execution honoring the Rust DAG's topological order.
//! - [`session::NotebookSession`] — live reactive state container supporting `Autorun` and `Lazy` modes,
//!   UI widget updates, cell deletion scrubbing, and brushable embedding scatter selections.

pub mod python;
pub mod session;
pub mod sql;

pub use session::{CellOutput, NotebookSession, OutputKind, RuntimeError, TableOutput};
pub use sql::SqlEngine;
