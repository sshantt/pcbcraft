# Teardrop records

`pcb.edit_teardrops` adds or removes checked straight-via, curved T-junction, and width-change teardrop intents.
It takes a board UUID, the current `expected_revision`, and an `edits`
object with `add` records and `remove` UUIDs. Each add record has `id`, `via`,
`track` and `parameters`; use a fresh UUID for `id`. A `length` is
`{"percent":20}` or `{"nanometres":100000}`; name the width limit
`width_pct` and use `max_length_nm` and `max_width_nm` for optional caps.
For an add-only or remove-only batch, supply an empty list for the other field.

A straight-via intent names one physical board, a via and a straight track by
identity. The track must end at the via center; the track supplies the layer
and the departure direction. The extension past the outer land on the track
centerline can be set in nanometres or as a whole percentage of the via's outer
diameter. A length cap can reduce that request. The width percentage and
optional absolute width cap limit the finished via-side chord; a contour that
exceeds that limit is refused rather than changing the tangent construction.
Absolute values are positive and bounded by the board coordinate limit;
percentage conversion rounds to the nearest nanometre, ties up.

The outline joins the track-side corners at that extension to the outer
same-side tangents of the via circle. It is a clockwise quadrilateral in
board coordinates (Y down). Coordinates are rounded to the nearest nanometre,
ties away from zero. The rounded vertices must be bounded and strictly convex.
The result is disposable: derive it from the current board view, never write
vertices back as authored data. This is an additive copper outline, not a drill
outline or a checked routing decision. The isolated construction does not query
other copper or need a curved track representation.

## Curved T-junctions

To add one, put `{id, host_track, track, parameters}` in `edits.add_junctions`,
with `track` naming the stem. The stem must end at an interior point of the host's
centerline. Both tracks must be axis-aligned, perpendicular and on the same copper
layer. The host width is the basis for percentages. The width cap limits the
shoulder chord; nearby host endpoints can limit it further. A flare needs at least
8 nm of half-width beyond the stem, with an extension of at least 64 nm to keep
the whole-nm chord stations distinct. Up to 128 curved junctions are supported per board,
within the overall 8,192-intent limit. Remove intents of either kind by UUID.

The quadratic shoulders are represented as eight chords each, at integer
nanometres. Clearance, board DRC and Gerber use the same represented outline;
Gerber emits one closed copper region at 1 nm precision on the stem layer.
Checks refuse a taper that would join distinct copper islands. Snapshot copper
clearance queries include the outline. The ratsnest continues to use the existing
islands because approved tapers cannot join them. Route planning still refuses
boards with active teardrops.

The native board stores only intent. A board with any width-change taper uses
[format 72](../formats/native-project-storage.md#teardrop-intents); a board with
T-junction teardrops and no width-change tapers uses format 70; via-only boards
continue to use the ordinary current format.
PCB Layout renders saved via, T-junction and width-change teardrops on visible copper layers,
inspects saved intents in **Board Properties** (board summary and selected copper,
including stale width-change tapers and copper lock hints),
adds curved T-junction teardrops via **Modify → Add T-junction Teardrop** or
**Board Properties** when two perpendicular same-layer T-junction tracks are selected,
adds width-change tapers via **Modify → Add Width-Change Taper** or
**Board Properties** when two different-width end-connected same-layer tracks within 10° are selected,
and removes individual or all intents (**Remove All Teardrops**) through the same
revision-checked `pcb.edit_teardrops` command and background copper worker.

## Track width-change tapers

To add explicit width-change tapers, pass `{id, track, other_track, length_nm?, shape?}`
entries in `edits.add_width_changes`. To discover eligible end-to-end transitions
across the whole board or selected intended nets (`ClassTarget`), pass
`edits.width_change_scope` with `{"kind":"board","shape?":...}` or
`{"kind":"nets","nets":[...],"shape?":...}`. Both tracks must be on the same copper
layer, share exactly one endpoint, differ in width, and meet within 10° of straight
(branches with three or more track ends at one point are skipped by scope discovery).
The default length is `3 * (wide_nm - narrow_nm)` clamped to at least 0.1 mm; `shape`
defaults to `"straight"` and also supports `"curved"` (8 chorded stations). Existing
teardrops at the joint and locked tracks or locked vias at the joint are skipped and
reported under `teardrops.width_changes` (`skipped`, `locked`, `stale`).
`edits.width_change_auto_regen` toggles automatic regeneration on retained width-change
tapers; disabling it stores a fixed input basis (never polygon vertices) and flags
tapers as stale after subsequent copper edits move or resize their source tracks.
`edits.remove_width_changes` removes existing width-change tapers by UUID.
Browser copper edits still refuse active teardrops for track/via regeneration. Zone-fill
integration, circular tracks, other attachment or angle types, automatic insertion
while routing and rule-based resizing are not implemented.

## Editing tracks and vias

The shared track and via edit commands regenerate teardrops
against the proposed board before committing in the native engine. Browser
copper edits refuse boards with active intents before preparing an edit;
regeneration is not yet available in the browser. `pcb.unroute_connection` and
`pcb.merge_tracks` refuse boards with active intents in both preview and apply.
Unroute does not regenerate teardrops, and a merge could absorb a track named
by an intent without reporting the loss in preview. To move a centered via and
keep its taper, move the attached track and via together with `pcb.move_tracks`.
To move a T-junction and keep its taper, move the stem and host together.
Deleting either source or breaking an attachment removes the intent;
an attachment whose requested taper no longer fits also loses its intent.
Undo restores the copper edit and any removed intents in one step.

Copper preparation checks surviving polygons against the new copper and
outline using the same rules as an addition. The native worker builds a
private per-layer and spanning spatial index in batches. Each taper queries
the base copper and previously approved tapers, in intent ID order, without
rescanning the entire list of earlier tapers. Crowded queries can yield
between groups of spatial visits and clearance decisions. The worker collects
local via net assignments in batches and resolves each distinct target once for
rule setup. To prepare outline containment, it indexes closed path edges and
groups paths whose edges actually meet; open paths contribute clearance edges
but do not change containment. Both setup and the final outline check can yield:
the worker steps through anchor containment and blocking edges before accepting
a taper. Inside a cutout it reports the innermost enclosing component, breaking
drawing ties by ID just as when adding a taper. If a surviving taper fails, the edit is refused with the intent, obstacle and rule. Publication
adopts the checked candidate only if its source snapshot still matches.
Canceling before publication discards both the candidate copper and any pruned
intents.

On boards with active intents, additions need explicit track width and, for
any new vias, explicit diameter and drill. A via with an explicit net target
can still use that target's defaults without a copper-contact lookup. Other
contact-based defaults and board edits that cannot account for teardrops
remain unavailable until the intents are removed.

## Add and remove preview

The read-only engine planner takes a board view, its current intent list, and
proposed adds and removes. It rejects unknown removals, ambiguous IDs or
sites, and records for another board before asking about rules. Removals are
projected first. The planner then checks new sites in UUID order, so the rule
evaluator sees retained intents and earlier accepted additions in a stable
order. The diff records approved additions, requested removals, and rejected
sites. A rule rejection includes the rule, obstacle, required distance and
actual signed gap. If the evaluator cannot complete a check, or supplies an
incomplete or contradictory report, no diff is returned. A copper clearance
report requires a gap strictly below the required clearance; conflicting copper
contact includes zero gap. Edge spacing requires a nonnegative gap strictly
below the required clearance. An edge entering the copper interior is a
separate crossing report, valid at zero gap and zero required clearance; copper
outside the closed outline is a separate report regardless of edge distance.

The command uses the board's copper clearance query, including applicable net
class rules, and the same outline predicates as board DRC. An addition needs a
closed outline and cannot join separate copper islands. It reports rejected
intents with the rule, obstacle and distances or a geometry reason. For edge
clearance it reports the nearest outline drawing UUID; for crossing it reports
the nearest crossing drawing. For copper outside the outline it references the
nearest closed drawing, not an open path; for copper inside a cut-out (a closed
outline nested in another) it references the innermost closed drawing enclosing
the copper's off-board point, which is the cut-out itself, not an island inside
it or the outer outline. Distance ties in the other cases pick the lowest
drawing UUID. Reports for approved additions include derived vertices. A `dry_run: true`
validates the candidate, including the native board size limit, without changing
revision or undo history. Applying the batch rechecks it and records the
accepted additions and removals in one undo step.
A fully rejected batch without removals does not take an undo step. Native save
and reopen preserve the accepted intents, not the session's undo history.
