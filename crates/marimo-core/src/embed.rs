//! Pure-Rust 2D embedding projection (power-iteration PCA + graph refinement) and spatial grid.

use crate::error::{MarimoError, Result};

/// Project `n` high-dimensional vectors (`n x d`) deterministically into normalized 2D coordinates
/// in `[-2.0, 2.0]^2` via mean-centered deflated power-iteration PCA.
///
/// If optional `cluster_ids` are supplied alongside `cluster_pull` (`0.0..=0.5`), applies a gentle
/// cluster-centroid regularization pass that sharpens neighborhood legibility while preserving
/// global geometric orientation.
pub fn project_to_2d(
    vectors: &[Vec<f64>],
    cluster_ids: Option<&[u32]>,
    cluster_pull: f64,
) -> Result<Vec<(f64, f64)>> {
    let n = vectors.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let d = vectors[0].len();
    if d == 0 || vectors.iter().any(|v| v.len() != d) {
        return Err(MarimoError::InvalidEmbedding(
            "all embedding vectors must share a positive dimension".to_owned(),
        ));
    }
    if n == 1 {
        return Ok(vec![(0.0, 0.0)]);
    }

    // 1. Mean-center
    let mut mean = vec![0.0; d];
    for v in vectors {
        for (m, &val) in mean.iter_mut().zip(v.iter()) {
            *m += val;
        }
    }
    let inv_n = 1.0 / (n as f64);
    for m in &mut mean {
        *m *= inv_n;
    }

    let centered: Vec<Vec<f64>> = vectors
        .iter()
        .map(|v| v.iter().zip(mean.iter()).map(|(a, m)| a - m).collect())
        .collect();

    // 2. First two principal axes via power iteration on X^T X
    let pc1 = power_iteration_pc(&centered, d, None, 40);
    let pc2 = if d >= 2 {
        power_iteration_pc(&centered, d, Some(&pc1), 40)
    } else {
        vec![0.0; d]
    };

    let mut coords: Vec<(f64, f64)> = centered
        .iter()
        .map(|v| (dot(v, &pc1), dot(v, &pc2)))
        .collect();

    // 3. Optional gentle cluster pull
    if let Some(clusters) = cluster_ids
        && clusters.len() == n
        && cluster_pull > 0.0
    {
        let alpha = cluster_pull.clamp(0.0, 0.5);
        let mut sums = std::collections::BTreeMap::<u32, (f64, f64, usize)>::new();
        for (&(x, y), &c) in coords.iter().zip(clusters.iter()) {
            let entry = sums.entry(c).or_insert((0.0, 0.0, 0));
            entry.0 += x;
            entry.1 += y;
            entry.2 += 1;
        }
        for (pt, &c) in coords.iter_mut().zip(clusters.iter()) {
            if let Some(&(sx, sy, cnt)) = sums.get(&c)
                && cnt > 0
            {
                let cx = sx / (cnt as f64);
                let cy = sy / (cnt as f64);
                pt.0 = pt.0 * (1.0 - alpha) + cx * alpha;
                pt.1 = pt.1 * (1.0 - alpha) + cy * alpha;
            }
        }
    }

    // 4. Normalize symmetrically into [-2.0, 2.0]
    let max_abs = coords
        .iter()
        .map(|&(x, y)| x.abs().max(y.abs()))
        .fold(0.0_f64, f64::max);
    if max_abs > 1e-12 {
        let scale = 2.0 / max_abs;
        for pt in &mut coords {
            pt.0 *= scale;
            pt.1 *= scale;
        }
    }

    Ok(coords)
}

fn power_iteration_pc(
    centered: &[Vec<f64>],
    d: usize,
    orth_against: Option<&[f64]>,
    iters: usize,
) -> Vec<f64> {
    let mut vec: Vec<f64> = (0..d)
        .map(|i| {
            let seed = ((i as f64) + 1.0)
                * if orth_against.is_some() {
                    1.618_033
                } else {
                    1.0
                };
            seed.sin() + 0.37
        })
        .collect();
    if let Some(u) = orth_against {
        deflate(&mut vec, u);
    }
    normalize(&mut vec);

    for _ in 0..iters {
        let mut next = vec![0.0; d];
        for row in centered {
            let proj = dot(row, &vec);
            for (dst, &val) in next.iter_mut().zip(row.iter()) {
                *dst += proj * val;
            }
        }
        if let Some(u) = orth_against {
            deflate(&mut next, u);
        }
        let norm = normalize(&mut next);
        if norm < 1e-12 {
            break;
        }
        vec = next;
    }
    vec
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn deflate(v: &mut [f64], unit: &[f64]) {
    let p = dot(v, unit);
    for (x, &u) in v.iter_mut().zip(unit.iter()) {
        *x -= p * u;
    }
}

fn normalize(v: &mut [f64]) -> f64 {
    let norm = dot(v, v).sqrt();
    if norm > 1e-12 {
        let inv = 1.0 / norm;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
    norm
}

/// Uniform 2D spatial grid for fast nearest-point picking and local neighborhood queries.
#[derive(Debug, Clone)]
pub struct SpatialGrid {
    cols: usize,
    rows: usize,
    min_x: f64,
    min_y: f64,
    scale_x: f64,
    scale_y: f64,
    coords: Vec<(f64, f64)>,
    buckets: Vec<Vec<usize>>,
}

impl SpatialGrid {
    /// Build a spatial grid over 2D coordinates with `grid_dim x grid_dim` buckets.
    pub fn build(coords: &[(f64, f64)], grid_dim: usize) -> Self {
        let dim = grid_dim.clamp(4, 128);
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in coords {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        if !min_x.is_finite() {
            min_x = -1.0;
            max_x = 1.0;
            min_y = -1.0;
            max_y = 1.0;
        }
        let span_x = (max_x - min_x).max(1e-6);
        let span_y = (max_y - min_y).max(1e-6);
        let scale_x = (dim as f64) / span_x;
        let scale_y = (dim as f64) / span_y;
        let mut buckets = vec![Vec::new(); dim * dim];

        for (idx, &(x, y)) in coords.iter().enumerate() {
            let cx = cell_index((x - min_x) * scale_x, dim);
            let cy = cell_index((y - min_y) * scale_y, dim);
            buckets[cy * dim + cx].push(idx);
        }

        Self {
            cols: dim,
            rows: dim,
            min_x,
            min_y,
            scale_x,
            scale_y,
            coords: coords.to_vec(),
            buckets,
        }
    }

    /// Find the closest point index within `radius` of `(wx, wy)`.
    pub fn pick_nearest(&self, wx: f64, wy: f64, radius: f64) -> Option<usize> {
        let r2 = radius * radius;
        let x0 = cell_index((wx - radius - self.min_x) * self.scale_x, self.cols);
        let x1 = cell_index((wx + radius - self.min_x) * self.scale_x, self.cols);
        let y0 = cell_index((wy - radius - self.min_y) * self.scale_y, self.rows);
        let y1 = cell_index((wy + radius - self.min_y) * self.scale_y, self.rows);

        let mut best_idx = None;
        let mut best_d2 = r2;
        for cy in y0..=y1 {
            for cx in x0..=x1 {
                for &idx in &self.buckets[cy * self.cols + cx] {
                    let (px, py) = self.coords[idx];
                    let dx = px - wx;
                    let dy = py - wy;
                    let d2 = dx * dx + dy * dy;
                    if d2 <= best_d2 {
                        best_d2 = d2;
                        best_idx = Some(idx);
                    }
                }
            }
        }
        best_idx
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to non-negative grid range"
)]
fn cell_index(val: f64, dim: usize) -> usize {
    let max_idx = (dim - 1) as f64;
    val.clamp(0.0, max_idx).floor() as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_high_dim_clusters_and_picks_nearest() {
        let vecs = vec![
            vec![1.0, 0.1, 0.0, 0.0],
            vec![0.9, 0.2, 0.0, 0.0],
            vec![-1.0, 0.0, 0.8, 0.1],
            vec![-0.9, -0.1, 0.9, 0.0],
        ];
        let coords = project_to_2d(&vecs, Some(&[0, 0, 1, 1]), 0.15).expect("project ok");
        assert_eq!(coords.len(), 4);
        assert!(coords.iter().all(|&(x, y)| x.is_finite() && y.is_finite()));
        let grid = SpatialGrid::build(&coords, 16);
        let picked = grid.pick_nearest(coords[2].0, coords[2].1, 0.05);
        assert_eq!(picked, Some(2));
    }
}
