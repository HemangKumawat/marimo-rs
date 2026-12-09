//! Zero-dependency Rust/WASM reactive embedding scatter, spatial index, and brush/lasso engine.
//!
//! Designed to be embedded directly inside `marimo-rs export html` single-file interactive apps
//! and static websites with strict Content-Security-Policy (`connect-src 'none'`).
//! Implements the exact normalized brush & partition-conservation invariants proved in
//! `proof/BrushSelection.lean`.

use std::sync::Mutex;

const MAX_CLUSTERS: usize = 32;
const GRID_DIM: usize = 32;
const GRID_CELLS: usize = GRID_DIM * GRID_DIM;

/// Internal reactive engine state held in WASM linear memory.
#[derive(Debug)]
pub struct Engine {
    // Point arrays (SoA layout for cache locality and zero-copy JS typed array views)
    n_points: usize,
    px: Vec<f32>,
    py: Vec<f32>,
    p_cluster: Vec<u8>,
    p_kind: Vec<u8>,
    p_year: Vec<u16>,
    p_depth: Vec<f32>,
    p_weight: Vec<f32>,
    p_search_ok: Vec<u8>,

    // Edge arrays
    n_edges: usize,
    e_src: Vec<u32>,
    e_dst: Vec<u32>,
    e_rel: Vec<u8>,

    // Spatial grid (CSR format for cache-friendly O(1) picking)
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    grid_offsets: Vec<u32>,
    grid_entries: Vec<u32>,

    // Reactive filter signals
    cluster_mask: u32,
    kind_mask: u32,
    year_max: f32,
    search_active: bool,
    brush_active: bool,
    brush_min_x: f32,
    brush_max_x: f32,
    brush_min_y: f32,
    brush_max_y: f32,
    lasso_active: bool,
    lasso_x: Vec<f32>,
    lasso_y: Vec<f32>,

    // Derived reactive outputs (read directly by host canvas / table renderer)
    visible_mask: Vec<u8>,
    selected_mask: Vec<u8>,
    selected_indices: Vec<u32>,
    visible_count: u32,
    selected_count: u32,
    selected_projects: u32,
    selected_weight_sum: f32,
    cluster_visible_counts: [u32; MAX_CLUSTERS],
    cluster_selected_counts: [u32; MAX_CLUSTERS],
    active_edges: Vec<u32>,
    knn_out: Vec<u32>,
    bounds_out: [f32; 4],
}

impl Engine {
    fn new() -> Self {
        Self {
            n_points: 0,
            px: Vec::new(),
            py: Vec::new(),
            p_cluster: Vec::new(),
            p_kind: Vec::new(),
            p_year: Vec::new(),
            p_depth: Vec::new(),
            p_weight: Vec::new(),
            p_search_ok: Vec::new(),
            n_edges: 0,
            e_src: Vec::new(),
            e_dst: Vec::new(),
            e_rel: Vec::new(),
            min_x: -2.5,
            max_x: 2.5,
            min_y: -2.5,
            max_y: 2.5,
            grid_offsets: vec![0; GRID_CELLS + 1],
            grid_entries: Vec::new(),
            cluster_mask: u32::MAX,
            kind_mask: u32::MAX,
            year_max: 2026.0,
            search_active: false,
            brush_active: false,
            brush_min_x: 0.0,
            brush_max_x: 0.0,
            brush_min_y: 0.0,
            brush_max_y: 0.0,
            lasso_active: false,
            lasso_x: Vec::new(),
            lasso_y: Vec::new(),
            visible_mask: Vec::new(),
            selected_mask: Vec::new(),
            selected_indices: Vec::new(),
            visible_count: 0,
            selected_count: 0,
            selected_projects: 0,
            selected_weight_sum: 0.0,
            cluster_visible_counts: [0; MAX_CLUSTERS],
            cluster_selected_counts: [0; MAX_CLUSTERS],
            active_edges: Vec::new(),
            knn_out: Vec::new(),
            bounds_out: [-2.5, 2.5, -2.5, 2.5],
        }
    }

    /// Initialize fixed-capacity buffers for `n_points` and `n_edges`.
    pub fn reset(&mut self, n_points: usize, n_edges: usize) {
        self.n_points = n_points;
        self.px = vec![0.0; n_points];
        self.py = vec![0.0; n_points];
        self.p_cluster = vec![0; n_points];
        self.p_kind = vec![0; n_points];
        self.p_year = vec![2024; n_points];
        self.p_depth = vec![0.5; n_points];
        self.p_weight = vec![1.0; n_points];
        self.p_search_ok = vec![1; n_points];

        self.n_edges = n_edges;
        self.e_src = vec![0; n_edges];
        self.e_dst = vec![0; n_edges];
        self.e_rel = vec![0; n_edges];

        self.visible_mask = vec![1; n_points];
        self.selected_mask = vec![1; n_points];
        self.selected_indices = Vec::with_capacity(n_points);
        self.active_edges = Vec::with_capacity(n_edges);
        self.knn_out = Vec::with_capacity(32);

        self.cluster_mask = u32::MAX;
        self.kind_mask = u32::MAX;
        self.year_max = 2026.0;
        self.search_active = false;
        self.brush_active = false;
        self.lasso_active = false;
        self.lasso_x.clear();
        self.lasso_y.clear();
    }

    /// Set a single embedding point's attributes.
    pub fn set_point(
        &mut self,
        idx: usize,
        x: f32,
        y: f32,
        cluster: u8,
        kind: u8,
        year: u16,
        depth: f32,
        weight: f32,
    ) {
        if idx >= self.n_points {
            return;
        }
        self.px[idx] = x;
        self.py[idx] = y;
        self.p_cluster[idx] = cluster.min((MAX_CLUSTERS - 1) as u8);
        self.p_kind[idx] = kind;
        self.p_year[idx] = year;
        self.p_depth[idx] = depth;
        self.p_weight[idx] = weight;
    }

    /// Set a semantic edge between two point indices.
    pub fn set_edge(&mut self, idx: usize, src: u32, dst: u32, rel: u8) {
        if idx >= self.n_edges {
            return;
        }
        self.e_src[idx] = src;
        self.e_dst[idx] = dst;
        self.e_rel[idx] = rel;
    }

    /// Compute bounds and build the CSR spatial grid index after loading points.
    pub fn finalize(&mut self) {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for i in 0..self.n_points {
            let x = self.px[i];
            let y = self.py[i];
            if x.is_finite() && y.is_finite() {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        if !min_x.is_finite() {
            min_x = -2.5;
            max_x = 2.5;
            min_y = -2.5;
            max_y = 2.5;
        }
        let pad_x = ((max_x - min_x) * 0.06).max(0.1);
        let pad_y = ((max_y - min_y) * 0.06).max(0.1);
        self.min_x = min_x - pad_x;
        self.max_x = max_x + pad_x;
        self.min_y = min_y - pad_y;
        self.max_y = max_y + pad_y;
        self.bounds_out = [self.min_x, self.max_x, self.min_y, self.max_y];

        // Build CSR spatial grid
        let mut counts = vec![0u32; GRID_CELLS];
        for i in 0..self.n_points {
            let c = self.grid_cell(self.px[i], self.py[i]);
            counts[c] += 1;
        }
        self.grid_offsets.fill(0);
        let mut sum = 0u32;
        for (c, &cnt) in counts.iter().enumerate() {
            self.grid_offsets[c] = sum;
            sum += cnt;
        }
        self.grid_offsets[GRID_CELLS] = sum;
        self.grid_entries.resize(self.n_points, 0);
        let mut cursors = self.grid_offsets[..GRID_CELLS].to_vec();
        for i in 0..self.n_points {
            let c = self.grid_cell(self.px[i], self.py[i]);
            let pos = cursors[c] as usize;
            self.grid_entries[pos] = i as u32;
            cursors[c] += 1;
        }

        self.recompute();
    }

    fn grid_cell(&self, x: f32, y: f32) -> usize {
        let sx = (self.max_x - self.min_x).max(1e-6);
        let sy = (self.max_y - self.min_y).max(1e-6);
        let gx = (((x - self.min_x) / sx) * (GRID_DIM as f32)).clamp(0.0, (GRID_DIM - 1) as f32)
            as usize;
        let gy = (((y - self.min_y) / sy) * (GRID_DIM as f32)).clamp(0.0, (GRID_DIM - 1) as f32)
            as usize;
        gy * GRID_DIM + gx
    }

    /// Update normalized rectangular brush (`min_x <= max_x && min_y <= max_y`).
    pub fn set_brush(&mut self, active: bool, x0: f32, y0: f32, x1: f32, y1: f32) {
        self.brush_active = active;
        if active {
            self.brush_min_x = x0.min(x1);
            self.brush_max_x = x0.max(x1);
            self.brush_min_y = y0.min(y1);
            self.brush_max_y = y0.max(y1);
            self.lasso_active = false;
        }
    }

    /// Clear lasso polygon selection.
    pub fn clear_lasso(&mut self) {
        self.lasso_active = false;
        self.lasso_x.clear();
        self.lasso_y.clear();
    }

    /// Push a vertex to the freehand lasso polygon.
    pub fn push_lasso_vertex(&mut self, x: f32, y: f32) {
        self.lasso_x.push(x);
        self.lasso_y.push(y);
    }

    /// Activate the freehand lasso polygon once at least 3 vertices exist.
    pub fn close_lasso(&mut self) {
        if self.lasso_x.len() >= 3 {
            self.lasso_active = true;
            self.brush_active = false;
        } else {
            self.clear_lasso();
        }
    }

    fn lasso_contains(&self, px: f32, py: f32) -> bool {
        let n = self.lasso_x.len();
        if n < 3 {
            return false;
        }
        let mut inside = false;
        let mut j = n - 1;
        for i in 0..n {
            let xi = self.lasso_x[i];
            let yi = self.lasso_y[i];
            let xj = self.lasso_x[j];
            let yj = self.lasso_y[j];
            let intersects =
                ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi + 1e-7) + xi);
            if intersects {
                inside = !inside;
            }
            j = i;
        }
        inside
    }

    /// Evaluate the reactive filter + brush/lasso graph and update all derived buffers.
    pub fn recompute(&mut self) -> u32 {
        self.selected_indices.clear();
        self.cluster_visible_counts.fill(0);
        self.cluster_selected_counts.fill(0);
        self.visible_count = 0;
        self.selected_count = 0;
        self.selected_projects = 0;
        self.selected_weight_sum = 0.0;

        let spatial_filter = self.brush_active || self.lasso_active;

        for i in 0..self.n_points {
            let c = self.p_cluster[i] as usize;
            let c_bit = 1u32 << (c & 31);
            let k_bit = 1u32 << (self.p_kind[i] & 31);
            let vis = (self.cluster_mask & c_bit) != 0
                && (self.kind_mask & k_bit) != 0
                && (f32::from(self.p_year[i]) <= self.year_max + 0.001)
                && (!self.search_active || self.p_search_ok[i] != 0);

            self.visible_mask[i] = u8::from(vis);
            if vis {
                self.visible_count += 1;
                self.cluster_visible_counts[c] += 1;
            }

            let sel = if !vis {
                false
            } else if !spatial_filter {
                true
            } else if self.brush_active {
                let x = self.px[i];
                let y = self.py[i];
                x >= self.brush_min_x
                    && x <= self.brush_max_x
                    && y >= self.brush_min_y
                    && y <= self.brush_max_y
            } else {
                self.lasso_contains(self.px[i], self.py[i])
            };

            self.selected_mask[i] = u8::from(sel);
            if sel {
                self.selected_count += 1;
                self.cluster_selected_counts[c] += 1;
                self.selected_indices.push(i as u32);
                self.selected_weight_sum += self.p_weight[i];
                if self.p_kind[i] == 2 {
                    self.selected_projects += 1;
                }
            }
        }

        // Compute edges whose both endpoints are selected (or touch selected when brushed)
        self.active_edges.clear();
        for ei in 0..self.n_edges {
            let s = self.e_src[ei] as usize;
            let t = self.e_dst[ei] as usize;
            if s < self.n_points
                && t < self.n_points
                && self.selected_mask[s] != 0
                && self.selected_mask[t] != 0
            {
                self.active_edges.push(ei as u32);
            }
        }

        self.selected_count
    }

    /// Pick the closest visible point within `radius` (prioritizing projects on close ties).
    pub fn pick_point(&self, wx: f32, wy: f32, radius: f32) -> i32 {
        if self.n_points == 0 {
            return -1;
        }
        let sx = (self.max_x - self.min_x).max(1e-6);
        let sy = (self.max_y - self.min_y).max(1e-6);
        let x0 = ((((wx - radius) - self.min_x) / sx) * (GRID_DIM as f32))
            .clamp(0.0, (GRID_DIM - 1) as f32) as usize;
        let x1 = ((((wx + radius) - self.min_x) / sx) * (GRID_DIM as f32))
            .clamp(0.0, (GRID_DIM - 1) as f32) as usize;
        let y0 = ((((wy - radius) - self.min_y) / sy) * (GRID_DIM as f32))
            .clamp(0.0, (GRID_DIM - 1) as f32) as usize;
        let y1 = ((((wy + radius) - self.min_y) / sy) * (GRID_DIM as f32))
            .clamp(0.0, (GRID_DIM - 1) as f32) as usize;

        let r2 = radius * radius;
        let mut best_idx: i32 = -1;
        let mut best_score = r2;

        for gy in y0..=y1 {
            for gx in x0..=x1 {
                let cell = gy * GRID_DIM + gx;
                let start = self.grid_offsets[cell] as usize;
                let end = self.grid_offsets[cell + 1] as usize;
                for &idx_u32 in &self.grid_entries[start..end] {
                    let i = idx_u32 as usize;
                    if self.visible_mask[i] == 0 {
                        continue;
                    }
                    let dx = self.px[i] - wx;
                    let dy = self.py[i] - wy;
                    let d2 = dx * dx + dy * dy;
                    // Give shipped projects (kind==2) a slight pick priority so diamonds are effortless to click
                    let score = if self.p_kind[i] == 2 { d2 * 0.55 } else { d2 };
                    if d2 <= r2 && score <= best_score {
                        best_score = score;
                        best_idx = i32::try_from(i).unwrap_or(-1);
                    }
                }
            }
        }
        best_idx
    }

    /// Compute the `k` nearest visible semantic neighbors of `point_idx` in 2D embedding space.
    pub fn compute_knn(&mut self, point_idx: usize, k: usize) -> usize {
        self.knn_out.clear();
        if point_idx >= self.n_points || k == 0 {
            return 0;
        }
        let tx = self.px[point_idx];
        let ty = self.py[point_idx];
        let mut pairs: Vec<(f32, u32)> = Vec::new();
        for i in 0..self.n_points {
            if i == point_idx || self.visible_mask[i] == 0 {
                continue;
            }
            let dx = self.px[i] - tx;
            let dy = self.py[i] - ty;
            pairs.push((dx * dx + dy * dy, i as u32));
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        for &(_, idx) in pairs.iter().take(k) {
            self.knn_out.push(idx);
        }
        self.knn_out.len()
    }
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
    let mut guard = ENGINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let eng = guard.get_or_insert_with(Engine::new);
    f(eng)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_reset(n_points: u32, n_edges: u32) {
    with_engine(|e| e.reset(n_points as usize, n_edges as usize));
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_set_point(
    idx: u32,
    x: f32,
    y: f32,
    cluster: u32,
    kind: u32,
    year: u32,
    depth: f32,
    weight: f32,
) {
    with_engine(|e| {
        e.set_point(
            idx as usize,
            x,
            y,
            cluster as u8,
            kind as u8,
            year as u16,
            depth,
            weight,
        );
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_set_edge(idx: u32, src: u32, dst: u32, rel: u32) {
    with_engine(|e| e.set_edge(idx as usize, src, dst, rel as u8));
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_finalize() {
    with_engine(Engine::finalize);
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_set_filters(
    cluster_mask: u32,
    kind_mask: u32,
    year_max: f32,
    search_active: u32,
) {
    with_engine(|e| {
        e.cluster_mask = cluster_mask;
        e.kind_mask = kind_mask;
        e.year_max = year_max;
        e.search_active = search_active != 0;
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_set_search_bit(idx: u32, matched: u32) {
    with_engine(|e| {
        let i = idx as usize;
        if i < e.n_points {
            e.p_search_ok[i] = u8::from(matched != 0);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_set_brush(active: u32, x0: f32, y0: f32, x1: f32, y1: f32) {
    with_engine(|e| e.set_brush(active != 0, x0, y0, x1, y1));
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_clear_lasso() {
    with_engine(Engine::clear_lasso);
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_push_lasso_vertex(x: f32, y: f32) {
    with_engine(|e| e.push_lasso_vertex(x, y));
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_close_lasso() {
    with_engine(Engine::close_lasso);
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_recompute() -> u32 {
    with_engine(Engine::recompute)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_pick(wx: f32, wy: f32, radius: f32) -> i32 {
    with_engine(|e| e.pick_point(wx, wy, radius))
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_compute_knn(point_idx: u32, k: u32) -> u32 {
    with_engine(|e| e.compute_knn(point_idx as usize, k as usize) as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_visible_count() -> u32 {
    with_engine(|e| e.visible_count)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_selected_count() -> u32 {
    with_engine(|e| e.selected_count)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_selected_projects() -> u32 {
    with_engine(|e| e.selected_projects)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_selected_weight_sum() -> f32 {
    with_engine(|e| e.selected_weight_sum)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_active_edge_count() -> u32 {
    with_engine(|e| e.active_edges.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_visible_mask_ptr() -> *const u8 {
    with_engine(|e| e.visible_mask.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_selected_mask_ptr() -> *const u8 {
    with_engine(|e| e.selected_mask.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_selected_indices_ptr() -> *const u32 {
    with_engine(|e| e.selected_indices.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_active_edges_ptr() -> *const u32 {
    with_engine(|e| e.active_edges.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_cluster_selected_ptr() -> *const u32 {
    with_engine(|e| e.cluster_selected_counts.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_cluster_visible_ptr() -> *const u32 {
    with_engine(|e| e.cluster_visible_counts.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_knn_ptr() -> *const u32 {
    with_engine(|e| e.knn_out.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn marimo_bounds_ptr() -> *const f32 {
    with_engine(|e| e.bounds_out.as_ptr())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_engine_brush_lasso_and_knn_invariants() {
        let mut eng = Engine::new();
        eng.reset(4, 2);
        eng.set_point(0, -1.0, -1.0, 0, 0, 2020, 0.5, 3.0);
        eng.set_point(1, -0.8, -0.9, 0, 2, 2022, 0.9, 10.0);
        eng.set_point(2, 1.2, 1.1, 1, 0, 2024, 0.7, 5.0);
        eng.set_point(3, 1.4, 1.3, 1, 1, 2026, 0.8, 2.0);
        eng.set_edge(0, 0, 1, 0);
        eng.set_edge(1, 1, 2, 1);
        eng.finalize();

        assert_eq!(eng.selected_count, 4);
        assert_eq!(eng.active_edges.len(), 2);

        // Reversed drag box should normalize and select points 0 and 1
        eng.set_brush(true, -0.5, -0.5, -1.5, -1.5);
        assert_eq!(eng.recompute(), 2);
        assert_eq!(eng.selected_projects, 1);
        assert_eq!(eng.active_edges, vec![0]);

        // Spatial grid picking
        assert_eq!(eng.pick_point(-0.81, -0.91, 0.25), 1);

        // k-NN
        assert_eq!(eng.compute_knn(0, 2), 2);
        assert_eq!(eng.knn_out[0], 1);

        // Lasso polygon around upper-right cluster (points 2 & 3)
        eng.set_brush(false, 0.0, 0.0, 0.0, 0.0);
        eng.clear_lasso();
        eng.push_lasso_vertex(0.5, 0.5);
        eng.push_lasso_vertex(2.0, 0.5);
        eng.push_lasso_vertex(2.0, 2.0);
        eng.push_lasso_vertex(0.5, 2.0);
        eng.close_lasso();
        assert_eq!(eng.recompute(), 2);
        assert_eq!(eng.selected_indices, vec![2, 3]);
    }
}
