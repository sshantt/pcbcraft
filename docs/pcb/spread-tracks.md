# Spread tracks to target spacing

After routing, parallel tracks often stay at their minimum clearance even where
the board has room. `pcb.spread_tracks` moves existing tracks apart to the
edge-to-edge gap you ask for. It has no menu item yet; agents use it through the
[command's parameters](../automation/headless-mcp.md).

## What moves

Two straight tracks of different nets on one layer have a gap when they run in
the same direction, at a multiple of 45 degrees, beside each other. The full
plan opens each gap below the target to the full target, or explains why it
stays unchanged:

- Both tracks move half of the missing distance. If that is blocked, one of them
  moves all of it.
- A track in the way is pushed along if it may move too. No gap that was below
  the target gets smaller, and no other gap drops below the target.
- A track with a plain corner to another track of its net keeps that corner: the
  other track gets longer or shorter on its own line. The report lists it as
  `reshaped`.

Moved and reshaped tracks keep every clearance to copper and holes under the net
class rules, the net's distance to the board edge, and rule areas that forbid
tracks. The same holds for the area they pass over, so a large target can't move
a track across a via, a pad or other copper that stays. They keep every contact
and make no new one. Zones near a change must still join the same pads and vias. The design check must not introduce any new
finding (or leave an unverified truncated page); otherwise the changes it names are taken back.

## What stays

These tracks never move. The report lists them under `skipped`:

| Reason | Tracks |
| --- | --- |
| `locked` | Locked tracks |
| `differential_pair` | Tracks of a net in a differential pair |
| `length_matched` | Tracks of a net in a matching group, also as part of a signal path |
| `length_tuned` | Tracks belonging to a standalone length-tuning meander or serpentine route |
| `conflicting_nets` | Tracks whose copper joins more than one net |
| `unsupported_angle` | Tracks that do not run at a multiple of 45 degrees |
| `target_below_clearance` | Tracks whose net needs a clearance larger than `gap_nm` |
| `component_connection` | Tracks that touch a pad |
| `via_connection` | Tracks that touch a via |
| `branch_connection` | Tracks joined by an arc or by another track other than at a plain corner |
| `held_corner` | Tracks whose neighbour at a corner is locked, tuned, runs at another angle or continues in the same line |

Pad, via and branch connections stay intact; the opposite end of a connected leg
may still be lengthened or shortened (`reshaped`) when a reviewed corner moves.
Arcs do not move, and gaps to them are not listed.

## Review, then apply

1. Preview with `dry_run: true`, `gap_nm` and `expected_revision`, for the whole
   board, for listed `tracks`, or for one `target` net. Only the tracks you
   address may move.
2. Review the reply. `gaps` lists below-target gaps beside addressed tracks,
   newly facing neighbors and directly facing gaps whose spacing changes, each
   with its old and proposed size (`null` when tracks did not overlap in that
   state), track IDs, nets and any `limit` that keeps it below target. `changes`
   lists every moved or reshaped track with its old and new ends, `retained` the
   addressed tracks that do not change, `spread` the tracks you can select, and
   `plan_token` the token binding that preview's request and proposed edits.
3. Apply the same request with `selection` set to the tracks to move,
   `plan_token` from the preview, and `expected_revision` set to the preview's
   revision. Add `selection` to a preview (`dry_run: true`) to review a smaller
   selection and obtain its `plan_token`.

Tracks left out of `selection` stay in place, and the selected ones move on
their previewed lines. The remaining changes are checked together again, and
only moves supporting a selected below-target opening (and its required push
chain) are kept. If the `plan_token` does not match the request or proposed
endpoints, if the remaining set is unsafe, if a track left out would have to
change at a shared corner, if omitting one side of a split opening would leave a
gap only partway open, or if a selected track's previewed shift depends on
excluded tracks, the whole edit is refused. A stale revision or an oversized
report (`cap_exceeded`, enforced early while enumerating pairs) is refused too.
A refusal or abandoned preview leaves the board and its Undo/Redo history
unchanged.

The edit is one Undo step, and repeating an applied selection at the resulting
revision changes nothing. The command runs to its end without a cancel step; to
abandon a preview, don't apply it.
