//! Reactive UI primitives and brushable 2D embedding scatter-plot state
//! (matching formal invariants in `proof/BrushSelection.lean`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// A reactive UI control rendered in a notebook cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiElement {
    /// Numeric range slider (`mo.ui.slider`).
    Slider {
        id: String,
        label: String,
        min: f64,
        max: f64,
        step: f64,
        value: f64,
    },
    /// Free-text search or input box (`mo.ui.text`).
    Text {
        id: String,
        label: String,
        placeholder: String,
        value: String,
    },
    /// Single-choice dropdown (`mo.ui.dropdown`).
    Dropdown {
        id: String,
        label: String,
        options: Vec<String>,
        value: String,
    },
    /// Boolean toggle (`mo.ui.checkbox` / `mo.ui.switch`).
    Checkbox {
        id: String,
        label: String,
        value: bool,
    },
    /// Interactive 2D brushable embedding scatter plot (`mo.ui.embedding_scatter`).
    EmbeddingScatter {
        id: String,
        title: String,
        state: EmbeddingScatterState,
    },
}

/// Live value payload transmitted when a user interacts with a UI element.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UiValue {
    /// Numeric scalar value.
    Number(f64),
    /// Boolean flag value.
    Bool(bool),
    /// Text or option value.
    Text(String),
    /// Brush rectangle update from an embedding scatter plot.
    Brush(Option<BrushRect>),
}

/// A single point in a 2D semantic embedding scatter plot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingPoint {
    /// Unique stable identifier.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Horizontal embedding coordinate.
    pub x: f64,
    /// Vertical embedding coordinate.
    pub y: f64,
    /// Cluster / category index (`0..63`).
    pub cluster: u32,
    /// Human-readable cluster name.
    pub cluster_name: String,
    /// Optional year tag for timeline filtering.
    pub year: u32,
    /// Relative size/depth weight (e.g., study hours or importance).
    pub weight: f64,
    /// Item kind (`"concept"`, `"project"`, `"digit"`, etc.).
    pub kind: String,
    /// Optional short summary or claim.
    #[serde(default)]
    pub summary: String,
}

/// A typed link between two embedding points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingEdge {
    /// Source point ID.
    pub source: String,
    /// Target point ID.
    pub target: String,
    /// Semantic relation label.
    pub relation: String,
}

/// Normalized axis-aligned brush rectangle (`min_x <= max_x && min_y <= max_y`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BrushRect {
    /// Minimum x bound.
    pub min_x: f64,
    /// Maximum x bound.
    pub max_x: f64,
    /// Minimum y bound.
    pub min_y: f64,
    /// Maximum y bound.
    pub max_y: f64,
}

impl BrushRect {
    /// Construct a normalized brush rectangle from raw drag start/end coordinates.
    ///
    /// Matches `MarimoRs.BrushSelection.normalizeDrag` (`min_x <= max_x`, `min_y <= max_y`).
    pub fn from_drag(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            min_x: x0.min(x1),
            max_x: x0.max(x1),
            min_y: y0.min(y1),
            max_y: y0.max(y1),
        }
    }

    /// True if point `(x, y)` lies inside or on the boundary of this rectangle.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        self.min_x <= x && x <= self.max_x && self.min_y <= y && y <= self.max_y
    }
}

/// Freehand closed polygon lasso selection in 2D embedding coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LassoPolygon {
    /// Ordered vertices `(x, y)` defining the closed polygon.
    pub vertices: Vec<(f64, f64)>,
}

impl LassoPolygon {
    /// Even-odd ray-casting containment test with bounding-box fast rejection.
    pub fn contains(&self, px: f64, py: f64) -> bool {
        let n = self.vertices.len();
        if n < 3 || !px.is_finite() || !py.is_finite() {
            return false;
        }
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        for &(x, y) in &self.vertices {
            if !x.is_finite() || !y.is_finite() {
                return false;
            }
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        if px < min_x || px > max_x || py < min_y || py > max_y {
            return false;
        }
        let mut inside = false;
        let mut j = n - 1;
        for i in 0..n {
            let (xi, yi) = self.vertices[i];
            let (xj, yj) = self.vertices[j];
            // `(yi > py) != (yj > py)` guarantees `yj != yi`, so denominator is strictly non-zero.
            let intersects =
                ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi);
            if intersects {
                inside = !inside;
            }
            j = i;
        }
        inside
    }
}

/// Reactive state of a 2D embedding scatter widget.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingScatterState {
    /// Dataset points.
    pub points: Vec<EmbeddingPoint>,
    /// Optional semantic edges between points.
    #[serde(default)]
    pub edges: Vec<EmbeddingEdge>,
    /// Active brush rectangle, if any.
    #[serde(default)]
    pub brush: Option<BrushRect>,
    /// Active freehand lasso polygon, if any.
    #[serde(default)]
    pub lasso: Option<LassoPolygon>,
    /// Active cluster filter (`None` = all clusters enabled).
    #[serde(default)]
    pub active_clusters: Option<BTreeSet<u32>>,
    /// Maximum year cutoff (`None` = no year filter).
    #[serde(default)]
    pub max_year: Option<u32>,
    /// Optional case-insensitive text query.
    #[serde(default)]
    pub query: String,
}

/// Reactive selection output propagated downstream to tables, KPI cards, and detail panels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingSelection {
    /// Total points in the underlying dataset.
    pub total_count: usize,
    /// Number of selected points.
    pub selected_count: usize,
    /// Number of unselected points (`selected_count + unselected_count == total_count`).
    pub unselected_count: usize,
    /// Ordered IDs of selected points.
    pub selected_ids: Vec<String>,
    /// Selected point count grouped by cluster name.
    pub cluster_counts: BTreeMap<String, usize>,
    /// Sum of `weight` across selected points.
    pub total_weight: f64,
    /// Edges connecting two selected points.
    pub internal_edges: Vec<EmbeddingEdge>,
}

impl EmbeddingScatterState {
    /// Evaluate reactive selection predicates deterministically.
    pub fn evaluate_selection(&self) -> EmbeddingSelection {
        let q = self.query.trim().to_lowercase();
        let mut selected_ids = Vec::new();
        let mut selected_set = BTreeSet::new();
        let mut cluster_counts = BTreeMap::new();
        let mut total_weight = 0.0;
        let mut unselected_count = 0usize;

        for p in &self.points {
            let keep = p.x.is_finite()
                && p.y.is_finite()
                && self
                    .active_clusters
                    .as_ref()
                    .is_none_or(|cs| cs.contains(&p.cluster))
                && self.max_year.is_none_or(|max_y| p.year <= max_y)
                && (q.is_empty()
                    || p.label.to_lowercase().contains(&q)
                    || p.cluster_name.to_lowercase().contains(&q)
                    || p.summary.to_lowercase().contains(&q))
                && self.brush.is_none_or(|b| b.contains(p.x, p.y))
                && self.lasso.as_ref().is_none_or(|l| l.contains(p.x, p.y));
            if !keep {
                unselected_count += 1;
                continue;
            }
            selected_ids.push(p.id.clone());
            selected_set.insert(p.id.as_str());
            *cluster_counts.entry(p.cluster_name.clone()).or_insert(0) += 1;
            total_weight += p.weight;
        }

        let internal_edges = self
            .edges
            .iter()
            .filter(|e| {
                selected_set.contains(e.source.as_str()) && selected_set.contains(e.target.as_str())
            })
            .cloned()
            .collect();

        let total_count = self.points.len();
        let selected_count = selected_ids.len();
        EmbeddingSelection {
            total_count,
            selected_count,
            unselected_count,
            selected_ids,
            cluster_counts,
            total_weight,
            internal_edges,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brush_drag_normalizes_and_conserves_partition() {
        let b1 = BrushRect::from_drag(1.5, 2.0, -0.5, -1.0);
        let b2 = BrushRect::from_drag(-0.5, -1.0, 1.5, 2.0);
        assert_eq!(b1, b2);
        assert!(b1.min_x <= b1.max_x && b1.min_y <= b1.max_y);

        let state = EmbeddingScatterState {
            points: vec![
                EmbeddingPoint {
                    id: "p1".into(),
                    label: "Optics".into(),
                    x: 0.2,
                    y: 0.3,
                    cluster: 0,
                    cluster_name: "Physics".into(),
                    year: 2021,
                    weight: 4.5,
                    kind: "concept".into(),
                    summary: String::new(),
                },
                EmbeddingPoint {
                    id: "p2".into(),
                    label: "Outside".into(),
                    x: 4.0,
                    y: 4.0,
                    cluster: 1,
                    cluster_name: "AI".into(),
                    year: 2025,
                    weight: 2.0,
                    kind: "concept".into(),
                    summary: String::new(),
                },
            ],
            brush: Some(b1),
            ..Default::default()
        };
        let sel = state.evaluate_selection();
        assert_eq!(sel.selected_count, 1);
        assert_eq!(sel.selected_count + sel.unselected_count, sel.total_count);
        assert_eq!(sel.selected_ids, vec!["p1".to_owned()]);
    }
}
