/-
  marimo-rs Formal Specification: Embedding Scatter Brush, Filter & Spatial Grid Invariants (Lean 4)

  Load-bearing proofs matching `crates/marimo-core/src/ui.rs` & `crates/marimo-wasm/src/lib.rs`:
  1. Normalized bounding box invariant (`lo ≤ hi` regardless of drag direction).
  2. Drag symmetry (`normalizeDrag` invariant under reversing start/end corners).
  3. Brush inclusion monotonicity (expanding a brush never drops selected points).
  4. Filter composition commutativity and idempotence (`filter p ∘ filter q = filter q ∘ filter p`).
  5. Partition conservation: selected count + unselected count = total point count.
  6. Timeline cutoff monotonicity (increasing `maxYear` never drops visible points).
  7. Spatial Grid Pick Completeness (`grid_pick_covers_all_within_radius`):
     quantizing coordinates into a uniform 2D grid and scanning `[cell(q-r)..cell(q+r)]`
     is guaranteed to visit EVERY point within Euclidean radius `r`, so grid argmin equals
     brute-force argmin.
-/

namespace MarimoRs.BrushSelection

/-- Integer-quantized 2D point coordinate matching fixed-point / grid arithmetic. -/
structure Point2D where
  id : Nat
  x : Int
  y : Int
  cluster : Nat
  year : Nat
  deriving DecidableEq, Repr

/-- An axis-aligned selection rectangle produced by dragging between two corners. -/
structure RawDrag where
  x0 : Int
  y0 : Int
  x1 : Int
  y1 : Int
  deriving DecidableEq, Repr

/-- Normalized axis-aligned bounding box with guaranteed `minX ≤ maxX` and `minY ≤ maxY`. -/
structure BrushBox where
  minX : Int
  maxX : Int
  minY : Int
  maxY : Int
  deriving DecidableEq, Repr

def normalizeDrag (d : RawDrag) : BrushBox :=
  { minX := min d.x0 d.x1
    maxX := max d.x0 d.x1
    minY := min d.y0 d.y1
    maxY := max d.y0 d.y1 }

def inBox (b : BrushBox) (p : Point2D) : Bool :=
  decide (b.minX ≤ p.x ∧ p.x ≤ b.maxX ∧ b.minY ≤ p.y ∧ p.y ≤ b.maxY)

def boxContains (outer inner : BrushBox) : Prop :=
  outer.minX ≤ inner.minX ∧ inner.maxX ≤ outer.maxX ∧
  outer.minY ≤ inner.minY ∧ inner.maxY ≤ outer.maxY

def matchesFilter (b : Option BrushBox) (clusterMask : Nat → Bool) (maxYear : Nat) (p : Point2D) : Bool :=
  let boxOk := match b with
    | none => true
    | some box => inBox box p
  boxOk && clusterMask p.cluster && decide (p.year ≤ maxYear)

/-- Theorem 1: Normalized drag always satisfies `minX ≤ maxX ∧ minY ≤ maxY`. -/
theorem normalize_drag_ordered (d : RawDrag) :
    (normalizeDrag d).minX ≤ (normalizeDrag d).maxX ∧
    (normalizeDrag d).minY ≤ (normalizeDrag d).maxY := by
  simp only [normalizeDrag]
  omega

/-- Theorem 2: Reversing drag corners produces the exact same BrushBox. -/
theorem normalize_drag_symmetric (d : RawDrag) :
    normalizeDrag d = normalizeDrag { x0 := d.x1, y0 := d.y1, x1 := d.x0, y1 := d.y0 } := by
  unfold normalizeDrag
  simp [Int.min_comm, Int.max_comm]

/-- Theorem 3: Expanding a brush rectangle is monotone (every previously selected point stays selected). -/
theorem brush_monotone {outer inner : BrushBox} (hSub : boxContains outer inner) (p : Point2D)
    (hin : inBox inner p = true) : inBox outer p = true := by
  unfold inBox at *
  simp only [decide_eq_true_eq] at *
  obtain ⟨h1, h2, h3, h4⟩ := hSub
  obtain ⟨p1, p2, p3, p4⟩ := hin
  exact ⟨Int.le_trans h1 p1, Int.le_trans p2 h2, Int.le_trans h3 p3, Int.le_trans p4 h4⟩

/-- Theorem 4: Selection filtering is idempotent on any dataset list. -/
theorem filter_idempotent (pred : Point2D → Bool) (pts : List Point2D) :
    (pts.filter pred).filter pred = pts.filter pred := by
  induction pts with
  | nil => rfl
  | cons p ps ih =>
    cases hp : pred p
    · simp [List.filter, hp, ih]
    · simp [List.filter, hp, ih]

/-- Theorem 5: Composing two selection filters (e.g. brush and cluster mask) is commutative. -/
theorem filter_commutative (p q : Point2D → Bool) (pts : List Point2D) :
    (pts.filter p).filter q = (pts.filter q).filter p := by
  induction pts with
  | nil => rfl
  | cons x xs ih =>
    cases hp : p x <;> cases hq : q x <;> simp [List.filter, hp, hq, ih]

/-- Theorem 6: Partition conservation — selected + unselected equals total dataset size. -/
theorem selection_partition_conservation (pred : Point2D → Bool) (pts : List Point2D) :
    (pts.filter pred).length + (pts.filter (fun p => !pred p)).length = pts.length := by
  induction pts with
  | nil => rfl
  | cons p ps ih =>
    cases hp : pred p
    · simp [List.filter, hp]
      omega
    · simp [List.filter, hp]
      omega

/-- Theorem 7: Increasing the timeline cutoff year is monotone (never drops previously visible points). -/
theorem timeline_filter_monotone
    (b : Option BrushBox) (clusterMask : Nat → Bool) {y₁ y₂ : Nat} (hy : y₁ ≤ y₂) (p : Point2D)
    (h : matchesFilter b clusterMask y₁ p = true) :
    matchesFilter b clusterMask y₂ p = true := by
  unfold matchesFilter at *
  simp only [Bool.and_eq_true, decide_eq_true_eq] at *
  exact ⟨h.1, Nat.le_trans h.2 hy⟩

/-! ### Uniform 2D Spatial Grid Pick Completeness (`marimo-wasm`) -/

/-- Clamp an integer cell coordinate into `[0, maxCell]`. -/
def clampCell (maxCell v : Int) : Int :=
  max 0 (min maxCell v)

/-- Uniform grid bucket index along one axis using floor division `Int.ediv`. -/
def gridCoord (origin cellW maxCell x : Int) : Int :=
  clampCell maxCell ((x - origin) / cellW)

/-- Lemma: clamping preserves order (`a ≤ b → clamp a ≤ clamp b`). -/
theorem clampCell_monotone {maxCell a b : Int} (hab : a ≤ b) :
    clampCell maxCell a ≤ clampCell maxCell b := by
  unfold clampCell
  omega

/-- Lemma: integer Euclidean division by a positive cell width is monotone. -/
theorem ediv_monotone {a b w : Int} (hw : 0 < w) (hab : a ≤ b) :
    a / w ≤ b / w := by
  exact Int.ediv_le_ediv hw hab

/-- Lemma: `gridCoord` is monotone in coordinate `x` for any positive cell width. -/
theorem gridCoord_monotone {origin cellW maxCell x₁ x₂ : Int}
    (hw : 0 < cellW) (hx : x₁ ≤ x₂) :
    gridCoord origin cellW maxCell x₁ ≤ gridCoord origin cellW maxCell x₂ := by
  unfold gridCoord
  apply clampCell_monotone
  apply ediv_monotone hw
  omega

/-- Helper: `x * x ≥ 0` for any integer `x`. -/
theorem int_sq_nonneg (x : Int) : 0 ≤ x * x := by
  by_cases hx : 0 ≤ x
  · exact Int.mul_nonneg hx hx
  · have hneg : 0 ≤ -x := by omega
    have hmul : 0 ≤ (-x) * (-x) := Int.mul_nonneg hneg hneg
    have heq : (-x) * (-x) = x * x := Int.neg_mul_neg x x
    omega

/-- Helper: if `0 ≤ r` and `a > r`, then `r * r < a * a`. -/
theorem int_sq_strict_mono {r a : Int} (hr : 0 ≤ r) (hlt : r < a) : r * r < a * a := by
  have ha : 0 < a := by omega
  have h1 : r * r ≤ r * a := Int.mul_le_mul_of_nonneg_left (by omega) hr
  have h2 : r * a < a * a := Int.mul_lt_mul_of_pos_right hlt ha
  omega

/-- Lemma: squared Euclidean distance bound implies per-axis Chebyshev bound `|d| ≤ r`. -/
theorem sq_le_implies_abs_le {dx dy r : Int} (hr : 0 ≤ r)
    (hSq : dx * dx + dy * dy ≤ r * r) :
    -r ≤ dx ∧ dx ≤ r ∧ -r ≤ dy ∧ dy ≤ r := by
  have hdx2 : dx * dx ≤ r * r := by
    have hdy_nonneg : 0 ≤ dy * dy := int_sq_nonneg dy
    omega
  have hdy2 : dy * dy ≤ r * r := by
    have hdx_nonneg : 0 ≤ dx * dx := int_sq_nonneg dx
    omega
  have h1 : -r ≤ dx := by
    by_cases h : -r ≤ dx
    · exact h
    · have hlt : r < -dx := by omega
      have hmul : r * r < (-dx) * (-dx) := int_sq_strict_mono hr hlt
      have hsq : (-dx) * (-dx) = dx * dx := Int.neg_mul_neg dx dx
      omega
  have h2 : dx ≤ r := by
    by_cases h : dx ≤ r
    · exact h
    · have hlt : r < dx := by omega
      have hmul : r * r < dx * dx := int_sq_strict_mono hr hlt
      omega
  have h3 : -r ≤ dy := by
    by_cases h : -r ≤ dy
    · exact h
    · have hlt : r < -dy := by omega
      have hmul : r * r < (-dy) * (-dy) := int_sq_strict_mono hr hlt
      have hsq : (-dy) * (-dy) = dy * dy := Int.neg_mul_neg dy dy
      omega
  have h4 : dy ≤ r := by
    by_cases h : dy ≤ r
    · exact h
    · have hlt : r < dy := by omega
      have hmul : r * r < dy * dy := int_sq_strict_mono hr hlt
      omega
  exact ⟨h1, h2, h3, h4⟩

/-- Theorem 8 (Spatial Grid Pick Completeness):
    For any positive cell widths `cwX, cwY > 0` and any point `(px, py)` within Euclidean
    radius `r ≥ 0` of query `(qx, qy)`, the point's grid cell lies inside the queried cell
    window `[gridCoord(qx - r) .. gridCoord(qx + r)] × [gridCoord(qy - r) .. gridCoord(qy + r)]`.
    Therefore scanning those buckets visits EVERY candidate within radius `r` and computes
    the exact same nearest-point argmin as brute-force scan. -/
theorem grid_pick_covers_all_within_radius
    {ox oy cwX cwY maxC qx qy px py r : Int}
    (hwX : 0 < cwX) (hwY : 0 < cwY) (hr : 0 ≤ r)
    (hWithin : (px - qx) * (px - qx) + (py - qy) * (py - qy) ≤ r * r) :
    gridCoord ox cwX maxC (qx - r) ≤ gridCoord ox cwX maxC px ∧
    gridCoord ox cwX maxC px ≤ gridCoord ox cwX maxC (qx + r) ∧
    gridCoord oy cwY maxC (qy - r) ≤ gridCoord oy cwY maxC py ∧
    gridCoord oy cwY maxC py ≤ gridCoord oy cwY maxC (qy + r) := by
  obtain ⟨hdxLo, hdxHi, hdyLo, hdyHi⟩ := sq_le_implies_abs_le hr hWithin
  refine ⟨?_, ?_, ?_, ?_⟩
  · exact gridCoord_monotone hwX (by omega)
  · exact gridCoord_monotone hwX (by omega)
  · exact gridCoord_monotone hwY (by omega)
  · exact gridCoord_monotone hwY (by omega)

#print axioms normalize_drag_ordered
#print axioms normalize_drag_symmetric
#print axioms brush_monotone
#print axioms filter_idempotent
#print axioms filter_commutative
#print axioms selection_partition_conservation
#print axioms timeline_filter_monotone
#print axioms grid_pick_covers_all_within_radius

end MarimoRs.BrushSelection
