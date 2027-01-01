# Placement guide for length limits

When a net carries an authored maximum length limit (`max_length_nm` in [electrical intent](../formats/electrical-intent.md)), PCBCraft can show the feasible placement region for any footprint connected to that net before routing.

## Canvas overlay and live pass/fail indicator

In **PCB Layout**, selecting a single footprint or moving/dragging a footprint (`M`, drag, `R` to rotate, `F` to flip) draws its feasible placement region when it participates in at least one active maximum length limit:

- The drawn region is the exact convex polygon of valid footprint-origin positions at the footprint's current or previewed rotation and mounting side.
- For a single connection with maximum length $L$, the region's edge lies at distance $L$ from the anchored far pad under the chosen distance metric, shifted by the near pad's rotated/flipped local offset.
- When multiple maximum length limits apply to the footprint, their regions are intersected into one convex polygon. If no origin satisfies every limit simultaneously, no polygon is drawn and the indicator reports `Length FAIL (unreachable)`.
- A live indicator badge follows the footprint and switches between passing (`Length OK (+margin)`) and failing (`Length FAIL (-over)`) as you move the footprint across the boundary.

If more than 64 authored pad pairs apply, the canvas shows `Length unavailable (too many limits)` with no polygon. The query reports `too_many_limits`, `pass: false`, null margin and region, and no detail rows. This means the placement was not evaluated, not that it is impossible.

If an authored maximum length limit affecting the footprint cannot be mapped onto the current board snapshot (for example, a pending board update or an ambiguous net identity), the canvas shows `Length unavailable (board update pending)` or `Length unavailable (unresolved net)` with no polygon, and the query reports `unavailable`, `pass: false`, null margin and region, a `reason`, and no detail rows. Unrelated footprints and explicit `limits` overrides remain unaffected.

Use **View → Display** to control the overlay per view without modifying project data or undo history:

- **Show length guide** (on by default): toggle the placement guide polygon and indicator badge.
- **Octilinear length guide** (off by default): switch between **Manhattan** (`|dx| + |dy| <= L`, L1 diamond) and **octilinear** (`max(|dx|, |dy|) + (sqrt(2) - 1) * min(|dx|, |dy|) <= L`, 45-degree octagon) routing distance.

## Engine and window commands

- `pcb.placement_length_guide` (read-only; available in live and headless MCP, including read-only scope):
  - `footprint` (required): target footprint ID (`footprint-N`).
  - `board` (optional): board UUID.
  - `metric` (optional): `"manhattan"` (default) or `"octilinear"`.
  - `pose` (optional): `{at?, rotation?, side?}` candidate pose override; defaults to the footprint's current pose.
  - `limits` (optional): 1 to 64 explicit `{near_pad, far: {footprint, pad}, max_length_nm}` constraints for what-if queries; omit to read authored `max_length_nm` electrical intent from the project's net registry.
  - Returns `placement_length_guide` with `version`, `board`, `footprint`, `reference`, `metric`, `basis` (`"estimated_straight_path"`), `pose`, `status` (`"pass" | "fail" | "no_limits" | "unreachable" | "too_many_limits" | "unavailable"`), `pass`, `min_margin_nm`, `region` (convex polygon vertices in nanometres or `null`), `reason`, `limits`, and `warnings`.
- `view.set_length_guide` (window command):
  - `view` (required): board view ID.
  - `visible` (optional boolean) and/or `metric` (`"manhattan"` or `"octilinear"`).
  - Reflected in `inspect_editor` under `board.length_guide_visible` and `board.length_guide_metric`.