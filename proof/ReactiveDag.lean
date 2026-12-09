/-
  marimo-rs Formal Specification: Reactive Dataflow DAG Invariants (Lean 4)

  Load-bearing, executable-certificate proofs matching `crates/marimo-core/src/dag.rs`
  and `crates/marimo-runtime/src/session.rs`:
  1. Executable topological certificate checker `checkTopo` (ported verbatim to Rust `dag.rs`)
     proved to forbid cycles of ALL lengths (`¬TransGen (HasEdge edges) a a`).
  2. Executable cycle witness checker `checkCycle` proved to refute ANY topological order
     (`checkCycle edges path = true → ∀ order, checkTopo edges order = false`).
  3. Downstream closure soundness over `Reachable` (`closure_contains_all_reachable`) and
     lazy staleness soundness tied directly to `Reachable`.
  4. Fundamental Theorem of Incremental Reactivity (`incremental_equiv_full_rerun`):
     skipping unaffected cells outside a downstream-closed reactive closure produces the
     exact same final variable environment as executing the entire notebook from scratch.
  5. Unique global definitions (`UniqueDefs`) and zero hidden state on cell deletion.
-/

namespace MarimoRs.ReactiveDag

/-- A notebook cell identified by a numeric id with defined and referenced global names. -/
structure Cell where
  id : Nat
  defs : List String
  refs : List String
  deriving DecidableEq, Repr

/-- Directed dependency edge `src -> dst` between cell IDs. -/
structure Edge where
  src : Nat
  dst : Nat
  deriving DecidableEq, Repr

/-- Direct edge membership predicate. -/
def HasEdge (edges : List Edge) (u v : Nat) : Prop :=
  ⟨u, v⟩ ∈ edges

/-- Non-empty directed path (transitive closure of `HasEdge`). -/
inductive TransGen (R : Nat → Nat → Prop) : Nat → Nat → Prop where
  | single {a b : Nat} : R a b → TransGen R a b
  | tail {a b c : Nat} : TransGen R a b → R b c → TransGen R a c

/-- Reflexive-transitive reachability along `HasEdge`. -/
inductive Reachable (edges : List Edge) : Nat → Nat → Prop where
  | refl (x : Nat) : Reachable edges x x
  | step {x y z : Nat} : HasEdge edges x y → Reachable edges y z → Reachable edges x z

/-- Executable edge-order check: `src` appears strictly before `dst` in `order`. -/
def checkEdgeOrder (order : List Nat) (e : Edge) : Bool :=
  match order.idxOf? e.src, order.idxOf? e.dst with
  | some i, some j => decide (i < j)
  | _, _ => false

/-- Executable topological certificate checker (mirrored in `crates/marimo-core/src/dag.rs`). -/
def checkTopo (edges : List Edge) (order : List Nat) : Bool :=
  decide order.Nodup && edges.all (checkEdgeOrder order)

/-- Lemma: a passing topological certificate enforces strictly rising indices along every edge. -/
theorem checkTopo_edge_lt
    {edges : List Edge} {order : List Nat} (hCert : checkTopo edges order = true)
    {u v : Nat} (he : HasEdge edges u v) :
    ∃ i j, order.idxOf? u = some i ∧ order.idxOf? v = some j ∧ i < j := by
  unfold checkTopo at hCert
  simp only [Bool.and_eq_true, List.all_eq_true] at hCert
  have hEdge := hCert.2 ⟨u, v⟩ he
  unfold checkEdgeOrder at hEdge
  cases hu : order.idxOf? u with
  | none => simp [hu] at hEdge
  | some i =>
    cases hv : order.idxOf? v with
    | none => simp [hu, hv] at hEdge
    | some j =>
      simp only [hu, hv, decide_eq_true_eq] at hEdge
      exact ⟨i, j, rfl, rfl, hEdge⟩

/-- Lemma: indices rise strictly along any non-empty directed path (`TransGen`). -/
theorem checkTopo_transGen_lt
    {edges : List Edge} {order : List Nat} (hCert : checkTopo edges order = true)
    {u v : Nat} (hPath : TransGen (HasEdge edges) u v) :
    ∃ i j, order.idxOf? u = some i ∧ order.idxOf? v = some j ∧ i < j := by
  induction hPath with
  | single he => exact checkTopo_edge_lt hCert he
  | tail _ hbc ih =>
    obtain ⟨i, j, hi, hj, hlt1⟩ := ih
    obtain ⟨j', k, hj', hk, hlt2⟩ := checkTopo_edge_lt hCert hbc
    rw [hj] at hj'
    injection hj' with eq_j
    subst eq_j
    exact ⟨i, k, hi, hk, Nat.lt_trans hlt1 hlt2⟩

/-- Theorem 1: A passing `checkTopo` certificate forbids directed cycles of ALL lengths. -/
theorem checkTopo_forbids_all_cycles
    {edges : List Edge} {order : List Nat} (hCert : checkTopo edges order = true)
    (a : Nat) : ¬ TransGen (HasEdge edges) a a := by
  intro hCyc
  obtain ⟨i, j, hi, hj, hlt⟩ := checkTopo_transGen_lt hCert hCyc
  rw [hi] at hj
  injection hj with eq_ij
  subst eq_ij
  exact Nat.lt_irrefl i hlt

/-- Executable consecutive-edge path verifier. -/
def checkPathEdges (edges : List Edge) : List Nat → Bool
  | [] => true
  | [_] => true
  | u :: v :: rest => decide (⟨u, v⟩ ∈ edges) && checkPathEdges edges (v :: rest)

/-- Last element of a non-empty list, with fallback `head`. -/
def lastOr (head : Nat) : List Nat → Nat
  | [] => head
  | x :: xs => lastOr x xs

/-- Executable cycle witness certificate checker (mirrored in `crates/marimo-core/src/dag.rs`). -/
def checkCycle (edges : List Edge) : List Nat → Bool
  | [] => false
  | head :: rest =>
    checkPathEdges edges (head :: rest) && decide (⟨lastOr head rest, head⟩ ∈ edges)

/-- Lemma: `checkPathEdges` implies reachability from the head to `lastOr`. -/
theorem checkPathEdges_reachable (edges : List Edge) (u : Nat) (rest : List Nat)
    (h : checkPathEdges edges (u :: rest) = true) :
    Reachable edges u (lastOr u rest) := by
  induction rest generalizing u with
  | nil => exact Reachable.refl u
  | cons v vs ih =>
    unfold checkPathEdges at h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at h
    exact Reachable.step h.1 (ih v h.2)

/-- Helper: reachability followed by one edge yields a non-empty `TransGen` path. -/
theorem reachable_then_edge_transGen {edges : List Edge} {a b c : Nat}
    (hr : Reachable edges a b) (he : HasEdge edges b c) :
    TransGen (HasEdge edges) a c := by
  induction hr with
  | refl _ => exact TransGen.single he
  | step hxy _ ih =>
    have hrest := ih he
    clear ih he
    induction hrest with
    | single hyz => exact TransGen.tail (TransGen.single hxy) hyz
    | tail _ hzw ih2 => exact TransGen.tail ih2 hzw

/-- Theorem 2: A certified cycle witness proves NO topological order can exist. -/
theorem checkCycle_implies_no_topo
    {edges : List Edge} {path : List Nat} (hCyc : checkCycle edges path = true)
    (order : List Nat) : checkTopo edges order = false := by
  cases path with
  | nil => simp [checkCycle] at hCyc
  | cons head rest =>
    unfold checkCycle at hCyc
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hCyc
    have hr := checkPathEdges_reachable edges head rest hCyc.1
    have hLoop : TransGen (HasEdge edges) head head := reachable_then_edge_transGen hr hCyc.2
    cases hT : checkTopo edges order with
    | false => rfl
    | true => exact False.elim (checkTopo_forbids_all_cycles hT head hLoop)

/-- Downstream closure predicate for a boolean membership set `S`. -/
def Closed (edges : List Edge) (S : Nat → Bool) : Prop :=
  ∀ e ∈ edges, S e.src = true → S e.dst = true

/-- Theorem 3: Reachability is transitive (multi-hop UI -> cell -> chart -> table reactivity). -/
theorem reachable_trans
    {edges : List Edge} {a b c : Nat}
    (hab : Reachable edges a b) (hbc : Reachable edges b c) :
    Reachable edges a c := by
  induction hab with
  | refl _ => exact hbc
  | step hxy _ ih => exact Reachable.step hxy (ih hbc)

/-- Helper: a downstream-closed set starting at `S a = true` covers everything reachable from `a`. -/
theorem closed_propagates
    {edges : List Edge} {S : Nat → Bool}
    (hClosed : Closed edges S)
    {a x : Nat} (hReach : Reachable edges a x) (hStart : S a = true) :
    S x = true := by
  induction hReach with
  | refl _ => exact hStart
  | step hxy _ ih => exact ih (hClosed ⟨_, _⟩ hxy hStart)

/-- Theorem 4: Any downstream-closed set containing `roots` contains every reachable descendant. -/
theorem closure_contains_all_reachable
    {edges : List Edge} {roots : List Nat} {S : Nat → Bool}
    (hRoots : ∀ r ∈ roots, S r = true)
    (hClosed : Closed edges S)
    {r x : Nat} (hr : r ∈ roots) (hReach : Reachable edges r x) :
    S x = true :=
  closed_propagates hClosed hReach (hRoots r hr)

/-- Execution state of a cell in eager vs lazy runtime modes. -/
inductive CellStatus where
  | fresh
  | stale
  deriving DecidableEq, Repr

/-- Mark cells stale in lazy mode using a downstream-closed reactive set `S`. -/
def markStale (S : Nat → Bool) (id : Nat) : CellStatus :=
  if S id then CellStatus.stale else CellStatus.fresh

/-- Theorem 5: Lazy staleness covers every cell reachable from any edited root. -/
theorem lazy_stale_covers_reachable
    {edges : List Edge} {roots : List Nat} {S : Nat → Bool}
    (hRoots : ∀ r ∈ roots, S r = true)
    (hClosed : Closed edges S)
    {r x : Nat} (hr : r ∈ roots) (hReach : Reachable edges r x) :
    markStale S x = CellStatus.stale := by
  unfold markStale
  rw [closure_contains_all_reachable hRoots hClosed hr hReach]
  rfl

/-- Theorem 6: Cells outside the reactive closure remain fresh (minimal recomputation). -/
theorem unaffected_remains_fresh (S : Nat → Bool) (id : Nat) (h : S id = false) :
    markStale S id = CellStatus.fresh := by
  unfold markStale
  simp [h]

/-! ### Fundamental Theorem of Incremental Reactivity -/

/-- Variable store mapping global variable names to values. -/
abbrev Env := String → Nat

/-- Executable cell semantics: reads `refs`, writes `defs`, deterministic state transformer. -/
structure ExecCell where
  id : Nat
  defs : List String
  refs : List String
  eval : Env → Env

/-- Locality law: a cell modifies only its declared `defs` and depends only on its `refs`. -/
def LocalCell (c : ExecCell) : Prop :=
  (∀ env v, v ∉ c.defs → c.eval env v = env v) ∧
  (∀ env₁ env₂, (∀ r ∈ c.refs, env₁ r = env₂ r) → ∀ v ∈ c.defs, c.eval env₁ v = c.eval env₂ v)

/-- Execute every cell in schedule order (full rerun from scratch). -/
def runSchedule (cells : List ExecCell) (env : Env) : Env :=
  cells.foldl (fun e c => c.eval e) env

/-- Execute only cells in `affected`, skipping unaffected cells (incremental DAG execution). -/
def runIncremental (affected : Nat → Bool) (cells : List ExecCell) (env : Env) : Env :=
  cells.foldl (fun e c => if affected c.id then c.eval e else e) env

/-- An unaffected cell is already consistent (fixed point) on `env` when its outputs match `env`. -/
def FixedOn (c : ExecCell) (env : Env) : Prop :=
  ∀ v ∈ c.defs, c.eval env v = env v

/-- Downstream closure at the variable level: no affected cell writes a ref of an unaffected cell. -/
def NoLeakToUnaffected (affected : Nat → Bool) (cells : List ExecCell) : Prop :=
  ∀ c ∈ cells, affected c.id = true →
    ∀ d ∈ cells, affected d.id = false →
      ∀ v, v ∈ c.defs → v ∉ d.refs

/-- Helper: if a cell is local and already fixed on `env`, running it leaves `env` unchanged. -/
theorem local_fixed_eq {c : ExecCell} {env : Env}
    (hLoc : LocalCell c) (hFix : FixedOn c env) : c.eval env = env := by
  funext v
  by_cases hv : v ∈ c.defs
  · exact hFix v hv
  · exact hLoc.1 env v hv

/-- Helper: running an affected cell preserves fixed-point consistency of every unaffected cell
    when no affected cell writes to any unaffected cell's `refs` or `defs`. -/
theorem affected_step_preserves_fixed
    {c d : ExecCell} {env : Env}
    (hLocC : LocalCell c) (hLocD : LocalCell d)
    (hFixD : FixedOn d env)
    (hNoRef : ∀ v, v ∈ c.defs → v ∉ d.refs)
    (hDisjDef : ∀ v, v ∈ c.defs → v ∉ d.defs) :
    FixedOn d (c.eval env) := by
  intro v hv
  have hRefEq : ∀ r ∈ d.refs, c.eval env r = env r := by
    intro r hr
    have hNotInC : r ∉ c.defs := fun hc => hNoRef r hc hr
    exact hLocC.1 env r hNotInC
  have hEvalEq : d.eval (c.eval env) v = d.eval env v := hLocD.2 (c.eval env) env hRefEq v hv
  have hEnvEq : c.eval env v = env v := by
    have hNotInC : v ∉ c.defs := fun hc => hDisjDef v hc hv
    exact hLocC.1 env v hNotInC
  rw [hEvalEq, hEnvEq]
  exact hFixD v hv

/-- Theorem 7 (Incremental ≡ Full Rerun):
    Under cell locality, unique definitions across affected/unaffected cells, downstream closure
    (`NoLeakToUnaffected`), and prior consistency of unaffected cells, executing ONLY the
    affected reactive closure yields the exact same final environment as a full rerun. -/
theorem incremental_equiv_full_rerun
    (affected : Nat → Bool) (cells : List ExecCell) (env : Env)
    (hLocal : ∀ c ∈ cells, LocalCell c)
    (hFixed : ∀ c ∈ cells, affected c.id = false → FixedOn c env)
    (hClosed : NoLeakToUnaffected affected cells)
    (hDisjDefs : ∀ c ∈ cells, affected c.id = true →
      ∀ d ∈ cells, affected d.id = false → ∀ v, v ∈ c.defs → v ∉ d.defs) :
    runIncremental affected cells env = runSchedule cells env := by
  induction cells generalizing env with
  | nil => rfl
  | cons c cs ih =>
    unfold runIncremental runSchedule
    simp only [List.foldl_cons]
    have hLocC : LocalCell c := hLocal c (by simp)
    have hLocalRest : ∀ x ∈ cs, LocalCell x := fun x hx => hLocal x (by simp [hx])
    have hClosedRest : NoLeakToUnaffected affected cs := fun a ha hAff b hb hUnaff v hv =>
      hClosed a (by simp [ha]) hAff b (by simp [hb]) hUnaff v hv
    have hDisjRest : ∀ a ∈ cs, affected a.id = true →
        ∀ b ∈ cs, affected b.id = false → ∀ v, v ∈ a.defs → v ∉ b.defs :=
      fun a ha hAff b hb hUnaff v hv =>
        hDisjDefs a (by simp [ha]) hAff b (by simp [hb]) hUnaff v hv
    cases hAff : affected c.id with
    | true =>
      simp only [ite_true]
      have hFixedNext : ∀ d ∈ cs, affected d.id = false → FixedOn d (c.eval env) := by
        intro d hd hUnaff
        exact affected_step_preserves_fixed hLocC (hLocalRest d hd)
          (hFixed d (by simp [hd]) hUnaff)
          (hClosed c (by simp) hAff d (by simp [hd]) hUnaff)
          (hDisjDefs c (by simp) hAff d (by simp [hd]) hUnaff)
      exact ih (c.eval env) hLocalRest hFixedNext hClosedRest hDisjRest
    | false =>
      simp only [Bool.false_eq_true, ite_false]
      have hEq : c.eval env = env := local_fixed_eq hLocC (hFixed c (by simp) hAff)
      rw [hEq]
      have hFixedRest : ∀ d ∈ cs, affected d.id = false → FixedOn d env :=
        fun d hd hUnaff => hFixed d (by simp [hd]) hUnaff
      exact ih env hLocalRest hFixedRest hClosedRest hDisjRest

/-! ### Unique Global Definitions & Zero Hidden State on Deletion -/

/-- Whether cell `c` defines global variable `v`. -/
def defines (c : Cell) (v : String) : Prop := v ∈ c.defs

/-- A notebook satisfies unique global definitions when no two distinct cells define the same name. -/
def UniqueDefs (cells : List Cell) : Prop :=
  ∀ c₁ ∈ cells, ∀ c₂ ∈ cells, ∀ v, defines c₁ v → defines c₂ v → c₁.id = c₂.id

/-- Theorem 8: UniqueDefs is preserved when deleting a cell from the notebook. -/
theorem delete_preserves_unique_defs
    {cells : List Cell} (hU : UniqueDefs cells) (targetId : Nat) :
    UniqueDefs (cells.filter (fun c => c.id != targetId)) := by
  intro c₁ h₁ c₂ h₂ v hd₁ hd₂
  exact hU c₁ (List.mem_filter.mp h₁).1 c₂ (List.mem_filter.mp h₂).1 v hd₁ hd₂

/-- Theorem 9: Deleting a cell with UniqueDefs scrubs every variable it defined from the notebook. -/
theorem delete_scrubs_all_defs
    {cells : List Cell} (hU : UniqueDefs cells)
    {removed : Cell} (hRem : removed ∈ cells) {v : String} (hv : defines removed v) :
    ∀ c ∈ cells.filter (fun x => x.id != removed.id), ¬ defines c v := by
  intro c hc hdef
  have hmem := List.mem_filter.mp hc
  have hne : c.id ≠ removed.id := by
    have hb := hmem.2
    simp only [bne_iff_ne] at hb
    exact hb
  exact hne (hU c hmem.1 removed hRem v hdef hv)

#print axioms checkTopo_forbids_all_cycles
#print axioms checkCycle_implies_no_topo
#print axioms reachable_trans
#print axioms closure_contains_all_reachable
#print axioms lazy_stale_covers_reachable
#print axioms unaffected_remains_fresh
#print axioms incremental_equiv_full_rerun
#print axioms delete_preserves_unique_defs
#print axioms delete_scrubs_all_defs

end MarimoRs.ReactiveDag
