//! Formally verified reactive dataflow DAG engine matching `proof/ReactiveDag.lean`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::error::{MarimoError, Result};
use crate::parser::Notebook;

/// Runtime reactivity mode: eager autorun or lazy staleness marking (for expensive notebooks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    /// Automatically re-run all affected downstream cells when a cell or UI control changes.
    #[default]
    Autorun,
    /// Mark affected downstream cells stale without executing them immediately.
    Lazy,
}

/// Execution freshness state of a cell (mirrors `MarimoRs.ReactiveDag.CellStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    /// Up to date with all upstream producers.
    #[default]
    Fresh,
    /// Upstream producer or UI value changed; awaiting re-execution.
    Stale,
    /// Disabled by user (`@app.cell(disabled=True)`).
    Disabled,
    /// Failed during last execution.
    Error,
}

/// A directed dataflow edge `from -> to` labeled with the shared global symbol names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagEdge {
    /// Producer cell ID.
    pub from: usize,
    /// Consumer cell ID.
    pub to: usize,
    /// Global variable names flowing along this edge.
    pub variables: Vec<String>,
}

/// Serializable snapshot of a notebook's reactive dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagSnapshot {
    /// All active cell IDs in topological execution order.
    pub topo_order: Vec<usize>,
    /// Directed dependency edges between cells.
    pub edges: Vec<DagEdge>,
    /// Mapping from global symbol name to the unique cell ID defining it.
    pub def_owners: BTreeMap<String, usize>,
    /// Execution status per cell ID.
    pub statuses: BTreeMap<usize, CellStatus>,
    /// Active runtime mode.
    pub mode: RuntimeMode,
}

/// Compiled reactive dataflow graph for a [`Notebook`].
#[derive(Debug, Clone)]
pub struct CellGraph {
    cell_ids: BTreeSet<usize>,
    def_owners: BTreeMap<String, usize>,
    cell_defs: BTreeMap<usize, BTreeSet<String>>,
    children: BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>>,
    parents: BTreeMap<usize, BTreeSet<usize>>,
    topo_order: Vec<usize>,
    statuses: BTreeMap<usize, CellStatus>,
    mode: RuntimeMode,
}

impl CellGraph {
    /// Build and validate the reactive DAG for `notebook`.
    ///
    /// Enforces `proof/ReactiveDag.lean` invariants:
    /// - Unique global definitions across active cells (`MultipleDefinition`).
    /// - Acyclicity via deterministic Kahn topological sort (`Cycle`).
    pub fn build(notebook: &Notebook) -> Result<Self> {
        let mut cell_ids = BTreeSet::new();
        let mut def_owners: BTreeMap<String, usize> = BTreeMap::new();
        let mut duplicates: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut cell_defs: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        let mut statuses = BTreeMap::new();

        for cell in &notebook.cells {
            if cell.disabled {
                statuses.insert(cell.id, CellStatus::Disabled);
                continue;
            }
            cell_ids.insert(cell.id);
            statuses.insert(cell.id, CellStatus::Fresh);
            cell_defs.insert(cell.id, cell.analysis.defs.clone());
            for sym in &cell.analysis.defs {
                if let Some(&prev) = def_owners.get(sym) {
                    let entry = duplicates.entry(sym.clone()).or_insert_with(|| vec![prev]);
                    entry.push(cell.id);
                } else {
                    def_owners.insert(sym.clone(), cell.id);
                }
            }
        }

        if let Some((symbol, cells)) = duplicates.into_iter().next() {
            return Err(MarimoError::MultipleDefinition { symbol, cells });
        }

        let mut children: BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>> = BTreeMap::new();
        let mut parents: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        let mut indegree: BTreeMap<usize, usize> = cell_ids.iter().map(|&id| (id, 0)).collect();

        for &id in &cell_ids {
            children.insert(id, BTreeMap::new());
            parents.insert(id, BTreeSet::new());
        }

        for cell in &notebook.cells {
            if cell.disabled {
                continue;
            }
            for sym in &cell.analysis.refs {
                if let Some(&owner) = def_owners.get(sym)
                    && owner != cell.id
                {
                    let edge_vars = children
                        .entry(owner)
                        .or_default()
                        .entry(cell.id)
                        .or_default();
                    let is_new_edge = edge_vars.is_empty();
                    edge_vars.insert(sym.clone());
                    if is_new_edge {
                        parents.entry(cell.id).or_default().insert(owner);
                        if let Some(deg) = indegree.get_mut(&cell.id) {
                            *deg += 1;
                        }
                    }
                }
            }
        }

        // Deterministic Kahn's algorithm using a BTreeSet min-heap so topological order
        // is completely independent of the visual order cells appear in the source file.
        let mut ready: BTreeSet<usize> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut topo_order = Vec::with_capacity(cell_ids.len());

        while let Some(curr) = ready.pop_first() {
            topo_order.push(curr);
            if let Some(nexts) = children.get(&curr) {
                for &child in nexts.keys() {
                    if let Some(deg) = indegree.get_mut(&child) {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.insert(child);
                        }
                    }
                }
            }
        }

        if topo_order.len() != cell_ids.len() {
            let remaining: BTreeSet<usize> = indegree
                .into_iter()
                .filter_map(|(id, deg)| (deg > 0).then_some(id))
                .collect();
            let cycle = extract_cycle_witness(&remaining, &children);
            debug_assert!(verify_cycle_certificate(
                &collect_edge_pairs(&children),
                &cycle
            ));
            return Err(MarimoError::Cycle { cycle });
        }

        // Runtime certificate verification matching Lean 4 `MarimoRs.ReactiveDag.checkTopo`.
        let edge_pairs = collect_edge_pairs(&children);
        if !verify_topo_certificate(&edge_pairs, &topo_order) {
            return Err(MarimoError::Cycle { cycle: topo_order });
        }

        Ok(Self {
            cell_ids,
            def_owners,
            cell_defs,
            children,
            parents,
            topo_order,
            statuses,
            mode: RuntimeMode::Autorun,
        })
    }

    /// Return all directed `(from, to)` edges for certificate verification.
    pub fn edge_pairs(&self) -> Vec<(usize, usize)> {
        collect_edge_pairs(&self.children)
    }

    /// Return the global variable names defined by `cell_id`.
    pub fn defs_of(&self, cell_id: usize) -> Vec<String> {
        self.cell_defs
            .get(&cell_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Return the deterministic topological execution order of all active cells.
    pub fn topo_order(&self) -> &[usize] {
        &self.topo_order
    }

    /// Look up the unique active cell defining `symbol`.
    pub fn owner_of(&self, symbol: &str) -> Option<usize> {
        self.def_owners.get(symbol).copied()
    }

    /// Current runtime execution mode (`Autorun` or `Lazy`).
    pub fn mode(&self) -> RuntimeMode {
        self.mode
    }

    /// Switch runtime mode between eager `Autorun` and `Lazy`.
    pub fn set_mode(&mut self, mode: RuntimeMode) {
        self.mode = mode;
    }

    /// Compute the exact transitive reactive closure starting from `roots` (inclusive),
    /// returned in deterministic topological execution order.
    pub fn reactive_closure(&self, roots: &[usize]) -> Result<Vec<usize>> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for &r in roots {
            if !self.cell_ids.contains(&r) {
                return Err(MarimoError::UnknownCell(r));
            }
            if visited.insert(r) {
                queue.push_back(r);
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(nexts) = self.children.get(&curr) {
                for &child in nexts.keys() {
                    if visited.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
        }
        Ok(self
            .topo_order
            .iter()
            .copied()
            .filter(|id| visited.contains(id))
            .collect())
    }

    /// Return strict downstream cells triggered when UI variable `var_name` mutates
    /// (excluding the defining cell itself, matching marimo's UI reactivity rule!).
    pub fn ui_triggered_cells(&self, var_name: &str) -> Vec<usize> {
        let Some(&owner) = self.def_owners.get(var_name) else {
            return Vec::new();
        };
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(nexts) = self.children.get(&owner) {
            for (&child, vars) in nexts {
                if vars.contains(var_name) && visited.insert(child) {
                    queue.push_back(child);
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(nexts) = self.children.get(&curr) {
                for &child in nexts.keys() {
                    if visited.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
        }
        self.topo_order
            .iter()
            .copied()
            .filter(|id| visited.contains(id))
            .collect()
    }

    /// Apply a change to `roots`: in `Lazy` mode marks descendants stale and returns only `roots`
    /// to execute; in `Autorun` mode marks them fresh and returns the full reactive closure.
    pub fn notify_changed(&mut self, roots: &[usize]) -> Result<Vec<usize>> {
        let closure = self.reactive_closure(roots)?;
        match self.mode {
            RuntimeMode::Autorun => {
                for &id in &closure {
                    self.statuses.insert(id, CellStatus::Fresh);
                }
                Ok(closure)
            }
            RuntimeMode::Lazy => {
                let root_set: BTreeSet<usize> = roots.iter().copied().collect();
                for &id in &closure {
                    if !root_set.contains(&id) {
                        self.statuses.insert(id, CellStatus::Stale);
                    }
                }
                Ok(roots.to_vec())
            }
        }
    }

    /// Compute the globals to scrub and downstream cells affected if `cell_id` is deleted
    /// (zero hidden state guarantee, `proof/ReactiveDag.lean` theorem `delete_scrubs_all_defs`).
    pub fn deletion_impact(&self, cell_id: usize) -> Result<(Vec<String>, Vec<usize>)> {
        if !self.cell_ids.contains(&cell_id) {
            return Err(MarimoError::UnknownCell(cell_id));
        }
        let scrubbed: Vec<String> = self
            .cell_defs
            .get(&cell_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let downstream: Vec<usize> = self
            .reactive_closure(&[cell_id])?
            .into_iter()
            .filter(|&id| id != cell_id)
            .collect();
        Ok((scrubbed, downstream))
    }

    /// Produce a serializable [`DagSnapshot`] for web UI / CLI / MCP inspection.
    pub fn snapshot(&self) -> DagSnapshot {
        let mut edges = Vec::new();
        for (&from, nexts) in &self.children {
            for (&to, vars) in nexts {
                edges.push(DagEdge {
                    from,
                    to,
                    variables: vars.iter().cloned().collect(),
                });
            }
        }
        DagSnapshot {
            topo_order: self.topo_order.clone(),
            edges,
            def_owners: self.def_owners.clone(),
            statuses: self.statuses.clone(),
            mode: self.mode,
        }
    }

    /// Return direct upstream parent cell IDs for `cell_id`.
    pub fn parents_of(&self, cell_id: usize) -> Vec<usize> {
        self.parents
            .get(&cell_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Return current status of `cell_id`.
    pub fn status_of(&self, cell_id: usize) -> Option<CellStatus> {
        self.statuses.get(&cell_id).copied()
    }
}

fn collect_edge_pairs(
    children: &BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>>,
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for (&from, nexts) in children {
        for &to in nexts.keys() {
            pairs.push((from, to));
        }
    }
    pairs
}

/// Executable topological certificate checker (1:1 port of Lean 4 `MarimoRs.ReactiveDag.checkTopo`).
///
/// Proved in `proof/ReactiveDag.lean` (`checkTopo_forbids_all_cycles`) to rule out directed cycles
/// of ALL lengths whenever it returns `true`.
pub fn verify_topo_certificate(edges: &[(usize, usize)], order: &[usize]) -> bool {
    let mut pos = BTreeMap::new();
    for (idx, &node) in order.iter().enumerate() {
        if pos.insert(node, idx).is_some() {
            return false; // Duplicate node violates `Nodup`
        }
    }
    edges
        .iter()
        .all(|&(u, v)| matches!((pos.get(&u), pos.get(&v)), (Some(&i), Some(&j)) if i < j))
}

/// Executable cycle witness certificate checker (1:1 port of Lean 4 `MarimoRs.ReactiveDag.checkCycle`).
///
/// Proved in `proof/ReactiveDag.lean` (`checkCycle_implies_no_topo`) to refute ANY topological order.
pub fn verify_cycle_certificate(edges: &[(usize, usize)], path: &[usize]) -> bool {
    let Some(&head) = path.first() else {
        return false;
    };
    let Some(&last) = path.last() else {
        return false;
    };
    let edge_set: BTreeSet<(usize, usize)> = edges.iter().copied().collect();
    for win in path.windows(2) {
        if !edge_set.contains(&(win[0], win[1])) {
            return false;
        }
    }
    edge_set.contains(&(last, head))
}

/// Extract an actual simple directed cycle path from the non-zero-indegree subgraph via DFS,
/// excluding mere downstream descendants of a cycle.
fn extract_cycle_witness(
    remaining: &BTreeSet<usize>,
    children: &BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>>,
) -> Vec<usize> {
    fn dfs(
        u: usize,
        remaining: &BTreeSet<usize>,
        children: &BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>>,
        color: &mut BTreeMap<usize, u8>,
        stack: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        color.insert(u, 1);
        stack.push(u);
        if let Some(nexts) = children.get(&u) {
            for &v in nexts.keys() {
                if !remaining.contains(&v) {
                    continue;
                }
                match color.get(&v).copied().unwrap_or(0) {
                    1 => {
                        if let Some(pos) = stack.iter().position(|&x| x == v) {
                            return Some(stack[pos..].to_vec());
                        }
                    }
                    0 => {
                        if let Some(found) = dfs(v, remaining, children, color, stack) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
        }
        stack.pop();
        color.insert(u, 2);
        None
    }

    // 0 = unvisited, 1 = on current DFS stack, 2 = finished
    let mut color: BTreeMap<usize, u8> = BTreeMap::new();
    let mut stack: Vec<usize> = Vec::new();

    for &start in remaining {
        if color.get(&start).copied().unwrap_or(0) == 0
            && let Some(cycle) = dfs(start, remaining, children, &mut color, &mut stack)
        {
            return cycle;
        }
    }
    remaining.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Notebook;

    #[test]
    fn topo_order_is_independent_of_cell_position() {
        let mut nb = Notebook::new("out-of-order");
        // Consumer appears BEFORE producer on the page
        let c_out = nb.push_cell("result = x + y", false);
        let c_mid = nb.push_cell("y = x * 2", false);
        let c_src = nb.push_cell("x = 10", false);

        let dag = CellGraph::build(&nb).expect("valid acyclic graph");
        assert_eq!(dag.topo_order(), &[c_src, c_mid, c_out]);
        assert_eq!(
            dag.reactive_closure(&[c_src]).expect("closure"),
            vec![c_src, c_mid, c_out]
        );
    }

    #[test]
    fn rejects_multiple_definitions_and_cycles() {
        let mut dup = Notebook::new("dup");
        dup.push_cell("x = 1", false);
        dup.push_cell("x = 2", false);
        assert!(matches!(
            CellGraph::build(&dup),
            Err(MarimoError::MultipleDefinition { symbol, .. }) if symbol == "x"
        ));

        let mut cyc = Notebook::new("cycle");
        let ca = cyc.push_cell("a = b + 1", false);
        let cb = cyc.push_cell("b = a + 1", false);
        let cc = cyc.push_cell("c = b * 2", false); // descendant of cycle, NOT part of cycle!
        match CellGraph::build(&cyc) {
            Err(MarimoError::Cycle { cycle }) => {
                assert!(cycle.contains(&ca) && cycle.contains(&cb));
                assert!(
                    !cycle.contains(&cc),
                    "descendant must not pollute cycle witness"
                );
            }
            other => panic!("expected Cycle error, got {other:?}"),
        }
    }

    #[test]
    fn lazy_mode_marks_exact_descendants_stale_and_deletion_scrubs() {
        let mut nb = Notebook::new("lazy");
        let c0 = nb.push_cell("a = 1", false);
        let c1 = nb.push_cell("b = a + 2", false);
        let c2 = nb.push_cell("c = 99", false);
        let mut dag = CellGraph::build(&nb).expect("valid dag");
        dag.set_mode(RuntimeMode::Lazy);
        let run = dag.notify_changed(&[c0]).expect("notify");
        assert_eq!(run, vec![c0]);
        assert_eq!(dag.status_of(c1), Some(CellStatus::Stale));
        assert_eq!(dag.status_of(c2), Some(CellStatus::Fresh));

        let (scrubbed, downstream) = dag.deletion_impact(c0).expect("impact");
        assert_eq!(scrubbed, vec!["a".to_owned()]);
        assert_eq!(downstream, vec![c1]);
    }
}
