# Design rules

A design rule sets one dimension for the objects its scope selects. Rules
belong to the project and are saved in `project.json` beside the
[net classes](../formats/net-classes.md), so class rules can be written before a board
exists. A `boards` scope term limits a rule to chosen boards. Rules do not
change the [board defaults](board-rules.md) or the classes.

Copy and Cut leave design rules in the source project. Schematic fragments,
board circuits and reusable blocks do not carry them. A project created from
a template keeps its rules, with board selectors pointing to the copied boards.

Use `rules.inspect` to resolve one dimension on one board object, or
`rules.explain` to inspect every contributing rule, source, applied or rejected
value, reason, and conflict for one copper object or explicit selector. Neither
command combines rules for pairs of objects or changes routing and design
checks; those consumers still use their existing defaults and class resolution.

## Find the owner of a rule kind

Run `rules.kinds` with `{}` in an open project, including a schematic without
boards. This read-only command returns `revision`, `format` (`pcbcraft-rule-kinds/1`),
`evaluation` (`not_evaluated`) and a stable list `kinds`. Look up the `kind`
key, not its position. Each entry names one `owner` (the record family for
this kind), its `targets`, `unit` (null for references and sets) and the
`authoring_command` to use. A null command reserves vocabulary only: the kind
cannot be authored through the catalogue or passed to `rules.create`.

- `design_rule` lists the dimensions below with inclusive `minimum` and
  `maximum` input bounds and a `role` of minimum, maximum or preference.
  It describes scoped rules, not the source of a resolved value. Existing net
  classes and board defaults still have their own commands.
- `electrical_intent` includes working voltage, maximum continuous current and
  allowed temperature rise on a net or net class.
  Impedance, length and delay targets are reserved.
- `matching_group` points to [board matching groups](../formats/matching-groups.md)
  for length tolerance and intra-pair skew. These limits are not pair-class defaults.
- `pair_class` reserves pair targets, and `routing_policy` reserves layer,
  via and reference-net requirements. A logical reference requirement is
  distinct from [board reference planes](reference-planes.md).

Discovery does not inspect assignments, resolve conflicts or verify physical
support. Neither a width nor a layer name establishes impedance, delay or
reference coverage. Use the owner's inspection command for actual records.

## The rule record

| Field | Meaning |
| --- | --- |
| `id` | Stable UUID. It never changes when the rule or the objects it names are edited. |
| `revision` | 1 when created; increased by each update that changes a field. |
| `name` | Display name, 1–200 characters. Names need not be unique; the UUID identifies the rule. |
| `kind` | The dimension the rule sets, from the net-class property list: `clearance_nm`, `min_track_width_nm`, `edge_clearance_nm`, `min_annular_ring_nm`, `min_via_diameter_nm`, `max_via_diameter_nm`, `min_via_drill_nm`, `max_via_drill_nm`, `preferred_track_width_nm`, `preferred_via_diameter_nm` or `preferred_via_drill_nm`. The plated drill and slot limits of the net-class list are not rule kinds; set them as [board rules](board-rules.md) or net-class overrides. |
| `scope` | The objects the rule applies to (below). |
| `value_nm` or `rule_set` | Exactly one: an inline integer nanometre value in the kind's range, or the UUID of a named set supplying this kind. |
| `priority` | An integer from 0 to 4,294,967,295. Among rules of equal specificity a larger priority wins; priority never beats a more specific scope. |
| `enabled` | `{"live": bool, "full": bool}`: whether the rule is checked while editing, and in a full design check. The two are independent. |

### Scope

A scope is the AND of its present terms. Each set term is an OR of its ids.

| Term | Selects | Specificity |
| --- | --- | --- |
| (none: `{}`) | Every object in the project | project |
| `boards` | Objects on any listed board | board |
| `net_classes` | Objects whose net belongs to any listed class | class |
| `part_groups` | Objects whose part instance belongs to any listed [part group](../formats/part-groups.md) | class |
| `nets` | Objects on any listed persistent net | net |
| `object_kinds` | Objects whose copper kind is any listed kind (`track`, `arc`, `via`, `pad`, `zone`) | filter (no level change) |
| `regions` | Objects at a point inside any listed axis-aligned board rectangle (`{min, max}`, edges included) | filter (no level change) |

Each id list (`boards`, `net_classes`, `part_groups`, `nets`) holds 1–256 distinct UUIDs from
the corresponding project catalog. `object_kinds` holds 1–5 distinct kinds in
canonical order (`track`, `arc`, `via`, `pad`, `zone`). `regions` holds 1–64
distinct axis-aligned rectangles `{min:{x_nm,y_nm}, max:{x_nm,y_nm}}` in board
nanometres with `min <= max` on each axis (edges and corners included; a
degenerate `min == max` rectangle matches that exact point) and requires
`boards` to list **exactly one** board because coordinates belong to that
board. Moving a board outline does not move rule regions. Commands sort every
set term; saved files keep them in ascending order. A scope with several terms
selects objects matching all of them. A retired net's saved UUID stays in the
scope; the rule does not silently transfer to its successors.

A unary scope can also specify **one** of `layer` (a board setup layer UUID)
or `layer_group` (`outer`, `inner`, `plane`, `signal`, or a lowercase hyphenated
user-group UUID). For example, `{"layer_group":"inner"}` selects inner copper.
Use `pcb.inspect_layer_groups` to see [current memberships](board-materials.md#layer-groups).
Mixed-role copper matches both plane and signal. Membership follows stack edits;
remove or retarget a referencing rule before deleting its layer or user group.
Class-pair cells do not accept `part_groups`, layer, `object_kinds` or `regions` selectors.

## Resolving a dimension

```json
{"command":"rules.inspect","params":{"resolve":{"board":"<board UUID>",
 "net":"<persistent net UUID>","part_instance":"component-1","layer":"<layer UUID>",
 "object_kind":"track","at":{"x_nm":500000,"y_nm":500000},"kind":"clearance_nm","mode":"live"}}}
```

Use `live` or `full` to choose the enable flag. The board must exist. If you
supply a net it must be active; the lookup reads its current class bindings.
Supply `part_instance` (for example `"component-1"`) to read that part
instance's current part-group memberships; omit `part_instance` to skip rules
with a `part_groups` term. Omit both `net` and `part_instance` when neither
applies: only project and board rules can match. Of the enabled matches of the
requested kind, the highest level wins: net beats class (both `net_classes` and
`part_groups`), class beats board, and board beats project.
The most specific term determines the level, regardless of list length or
additional terms. Supply `layer` to resolve on a layer of this board; omit it
to consider only rules without layer selectors. Supply `object_kind` or `at`
to evaluate rules with `object_kinds` or `regions` terms; omitting either
skips rules that constrain that term. `object_kinds` and `regions` filter
matches without changing specificity level or layer rank; to make a kind- or
region-scoped rule beat one without those filters at the same level and
layer specificity, give it a higher priority. Within each level, an exact layer beats a matching group,
which beats an unrestricted rule. Ties (including overlapping groups) go to
the highest priority. For each kind, combine the rules tied at that level,
layer specificity and priority using the shared per-property policy:

| Property kind | Policy | Winner | When tied values differ |
| --- | --- | --- | --- |
| Hard minimums (`clearance_nm`, `min_track_width_nm`, `edge_clearance_nm`, `min_annular_ring_nm`, `min_via_diameter_nm`, `min_via_drill_nm`) | `stricter_minimum` | Largest value (lowest UUID among equal maximums) | Non-blocking entry in `warnings` naming every tied rule (`active` / `less_restrictive`) |
| Hard maximums (`max_via_diameter_nm`, `max_via_drill_nm`) | `stricter_maximum` | Smallest value (lowest UUID among equal minimums) | Non-blocking entry in `warnings` naming every tied rule (`active` / `less_restrictive`) |
| Allowed sets (`allowed_layers`, `allowed_vias`, authoring reserved in `rules.kinds`) | `intersect_allowed_set` | Intersection of equally ranked sets; `null` when empty | Non-blocking warning when differing sets still overlap (`active` / `less_restrictive`); blocking conflict naming every contributor (`conflicting`) when the intersection is empty |
| Preferences (`preferred_track_width_nm`, `preferred_via_diameter_nm`, `preferred_via_drill_nm`) | `must_agree` | Lowest UUID if all agree; otherwise `null` | Blocking entry in `conflicts` naming every tied rule (`conflicting`) |

For example, 0.20 mm and 0.30 mm clearances tied at the same level, layer
specificity and priority require 0.30 mm and emit a non-blocking warning in
`warnings`:

```json
{"property":"clearance_nm","policy":"stricter_minimum","effective_value_nm":300000,
 "message":"Equally ranked rules set different minimums; the strictest minimum applies.",
 "contributors":[
   {"id":"<rule A>","revision":1,"kind":"clearance_nm","value_nm":200000,"status":"less_restrictive"},
   {"id":"<rule B>","revision":1,"kind":"clearance_nm","value_nm":300000,"status":"active"}
 ]}
```

The result contains `revision`, the requested `level`, its `policy` (omitted
when no rule matched), and the complete `winner` rule. Only when several rules
supply the same effective value does the lowest UUID choose which one to
display; UUID order never decides an engineering outcome. `contributors` lists
the top-ranked inputs (`kind`, `id`, `revision`, `value_nm`), grouped by kind
and ordered by UUID within each kind. It includes related inputs for reported
conflicts. `warnings` is omitted when empty (for a single rule, a higher-priority
winner, or equally ranked rules that agree on the same value).

Check `conflicts` for incompatible requirements involving this dimension.
Each entry names the `properties`, an optional `policy` (set for equal-rank
preference disagreement), a `message`, the implicated `contributors` with
their status (`active`, `less_restrictive` or `conflicting`), and an optional
`derived_floor` when a current-based minimum track width floor sets or
co-defines the limiting bound. For example, a via
minimum above its maximum leaves both unresolved. Conflicting preferences
are unresolved too; raise one rule's priority to choose. A preference outside a
hard limit leaves the hard limit in force and never weakens a hard bound. An
unresolved dimension has a null `winner` and retains its `level`. With no match,
both are null, `policy` and `warnings` are omitted, and `contributors` and
`conflicts` are empty.

## Scopes from a query

Give `rules.inspect` a `scope_query` instead of `resolve` to turn
[object-query text](../design/object-queries.md#grammar) into a rule scope:

```json
{"command":"rules.inspect","params":{"scope_query":{"board":"<board UUID>",
 "text":"(net_class = \"Power\" or net_class = \"HV\") and kind = \"track\""}}}
```

The reply holds `revision` and a structured `scope`, here
`{"boards":["…"],"net_classes":["…","…"],"object_kinds":["track"]}`. Use it unchanged
as the `scope` of a rule definition. The command creates no rule and edits
nothing. Rules store the resulting UUIDs, not the text, so a later rename does
not change them, and they resolve exactly like rules written by hand.

A query always addresses one board, so the scope names that board. `true` alone
selects the whole board. To widen a scope to the project, remove its `boards`
term before you create the rule.

| Query term | Scope term | Values joined with `or` |
| --- | --- | --- |
| `kind = "track"` (`arc`, `via`, `pad`, `zone`) | `object_kinds` | yes |
| `layer = "…"` | `layer` | no |
| `net_class = "…"` | `net_classes` | yes, up to 256 |
| `part_group = "…"` | `part_groups` | yes, up to 256 |
| `net = "…"` | `nets` | yes, up to 256 |

Join different terms with `and`, using each selector once. Names are
case-sensitive. Net names are those that
[board copper evaluation](../design/object-queries.md#board-copper-evaluation)
accepts, and the net must have one saved identity; board-local nets have none.
A layer must belong to the board setup.

A query that a scope cannot express exactly is refused as a whole, with the
byte position and the reason. This covers `not` and `!=`, `false`, `true` inside a
larger query, `or` between different selectors, `and` inside `or`, individual
part (`part_reference`) and footprint selectors, numeric properties, several
layers, and unknown or ambiguous names. The structure is checked before any name. For several layers,
write one rule per layer or use a `layer_group`. Queries cannot name layer
groups, regions or class pairs; write those terms directly.

## Named sets and class-pair cells

Create a set once, then reuse its UUID from `rules.inspect` in place of
`value_nm` on any number of rules. A set has a name and a nonempty `values`
map of the eleven rule kinds above, with net-class ranges and consistency checks.
Plated drill and slot limits cannot be stored in a named set.
It has no scope and never applies by itself. For example:

```json
{"command":"rules.create","params":{"expected_revision":5,
 "definition":{"name":"Isolation","values":{"clearance_nm":300000,"min_track_width_nm":250000}}}}
```

A unary scope reads the dimension named by `kind`. When it wins, `rules.inspect`
returns its `winner` with the effective `value_nm` and reference UUID, and the
source set as `rule_set` alongside it. Use the authored record from the list,
not the expanded winner, as the starting point for edits.

To assign a clearance to a matrix cell, use a `class_pair` of two distinct
class UUIDs. Their order does not matter. The only other selector allowed is
`boards`. The pair resolver has no mode switch, so use `clearance_nm` with
both checks enabled. These cells do not participate in unary lookup.

```json
{"command":"rules.create","params":{"expected_revision":6,
 "definition":{"name":"Power to logic","kind":"clearance_nm",
  "scope":{"class_pair":["<power UUID>","<logic UUID>"]},"rule_set":"<set UUID>",
  "priority":0,"enabled":{"live":true,"full":true}}}}
```

For each matching pair, a board-specific cell beats a project cell, and higher
priority wins next; equal-priority ties tighten to the strictest (largest)
clearance under `stricter_minimum`, emit a non-blocking `warning` on the cell
naming every tied cell (`active` / `less_restrictive`) when clearances differ,
and use lowest rule UUID only to stabilize display order among equal clearances
(`warning` is omitted when tied cells agree or a single cell wins). To
override one pair, create a cell for that pair with `boards` and an inline
`value_nm` or another set.
`net_classes.resolve` with two class sets reports the selected `cells`,
including each authored rule, effective value, any source set and any equal-rank
`warning`. The strictest selected value, existing `clearance_to` minima and both
objects' own clearance requirements all contribute to the final maximum.

To change a shared value, use `rules.update` with the set UUID as `rule` and
the complete replacement `name` and `values` as `definition`. All references
see the change together, in one undo step. The set's revision changes, not
the references' revisions. Remove references first before deleting the set
or dropping a dimension they use. Set and rule identities are not interchangeable.


## Explaining which rules apply (`rules.explain`)

```json
{"command":"rules.explain","params":{"board":"<board UUID>",
 "object":"<track/arc/via/zone UUID or footprint:pad>","mode":"live"}}
```

`rules.explain` runs the same shared unary rule resolver as `rules.inspect` and
returns the full resolution explanation for either one selected copper object
(`object`) or an explicit selector (`net`, `part_instance`, `object_kind`,
`layer`, `at`). `object` excludes `net`, `part_instance`, and `object_kind`,
while `layer` and `at` may accompany either form; when `object` is a track,
arc, or single-layer zone, an explicit `layer` must match that object's layer.
UUID object inputs are accepted case-insensitively and normalized to canonical
lowercase in `target.object`. `target.net_state` distinguishes `persistent`
(active registry net), `derived` (schematic net without a persistent record),
`local` (board-local net assignment without schematic class authority), and
`unassigned` copper. Copper islands with conflicting intended nets, an inactive
explicit via assignment, or unprojectable compound pad geometry are rejected
rather than silently retargeted; pads without projected copper lands (such as
unconfigured stackups or center-only markers) resolve from their accepted or
board-local pad membership. Omit `kind` to
explain all eleven rule kinds together, or pass `kind` to inspect one
dimension. Pass `"include_non_matching":true` to include rules whose scope does
not match the target, together with their mismatch axes.

Each entry in `kinds` reports:

- `status`: `resolved`, `conflict`, `unresolved` (when current-based width
  sizing is requested for `min_track_width_nm` but inconclusive), or `no_rule`.
- `effective_value_nm` and `level` (matching `rules.inspect` resolution,
  including current-based minimum track width floors and inconclusive nulls),
  plus `policy` (always present on every kind in `rules.explain`;
  `rules.inspect` omits `policy` when no rule matched).
- `combining`: `true` whenever two or more enabled rules tie at the winning
  rank. `rules.explain` never fabricates a single winner when constraints
  combine; instead `active_rules` lists every contributing rule that attains
  the effective value, ordered by UUID for stable presentation only.
- `entries`: matching rules of that kind (also non-matches when requested)
  in stable presentation order, each with its
  `source` (`{"kind":"inline"}` or `{"kind":"rule_set","id":…,"revision":…,"name":…}`),
  `outcome` (`applied` or `rejected`), `status` (`active`, `less_restrictive`,
  `conflicting`, `unresolved`, `outranked`, `disabled`, or `not_matching`),
  `outranked_by` (`level`, `layer`, or `priority` — never `id`), `mismatches`,
  and plain-text `reason`.
- `warnings`, `conflicts`, `related_rules`, `derived`, and `related_derived`:
  equal-rank combining warnings, preference disagreements, cross-property
  hard-limit/preference contradictions, deduplicated provenance and reasons
  (`related_rules`, omitted when empty) for rules of other kinds cited in
  `conflicts` even when filtered to one `kind`, the `derived` current-based
  width report on `min_track_width_nm` when current/temperature-rise intent
  applies (omitted otherwise), and `related_derived` on
  `preferred_track_width_nm` (when a preference matches and a current/rise target applies)
  carrying the shared `min_track_width_nm` `derived` report, `binding` flag,
  and plain-text `reason` so filtered preference queries still expose the
  derived floor, owner (`source`), or `layer_required`/inconclusive status.

Single-object resolution counts excluded pairwise `class_pair` rules in
`class_pair_rules_excluded`; with `"include_non_matching":true`, returned
clearance entries for pairs include `"class_pair"` among their `mismatches`.
When the query omits `layer` or `at` while enabled rules in scope constrain
that dimension (including cross-kind conflict partners when filtering by `kind`),
`unevaluated_scope_dimensions` lists each omitted dimension
(`layer` or `region`), rule count, affected kinds, and reason instead of hiding
incomplete evaluation. In PCB Layout, selecting one track, arc, via, pad, or
zone shows a collapsible read-only **Design rules** section in **Properties**
populated from `rules.explain`, displaying rule and rule-set IDs/revisions and
any unevaluated scope notices so the inspector and MCP present the same result
for the same selection. Switch **Live** / **Full** to see which rules are enabled
in each mode. Expand a dimension to inspect rejected values and their reasons.
A conflict or an inconclusive calculation is not a passing check.

On desktop, Properties prepares cold copper data in the background. Live MCP
uses the editor's snapshot-check queue, so a request can return `busy` while
another check is running. Retry after it finishes. If the project changed,
query the current selection again. Headless queries run synchronously.

## Current-based minimum width

```json
{"command":"rules.inspect","params":{"resolve":{"board":"<board UUID>",
 "net":"<active net UUID>","layer":"<copper layer UUID>","kind":"min_track_width_nm","mode":"full"}}}
```

`winner` and `level` still describe the saved rule, and any equal-rank tie
`warnings` or authored-rule `contributors` statuses classify those saved rules
against the authored tie result (`winner.value_nm`). Use `value_nm` for the
final floor-adjusted minimum: the larger of that authored winner and the
calculated floor, or the only available bound. If a saved preference falls below
this bound, both `min_track_width_nm` and `preferred_track_width_nm` queries
report the conflict and name the implicated authored rules; whenever the
calculated floor sets or co-defines the limiting minimum (no saved minimum or
`derived.value_nm >= winner.value_nm`), the conflict entry also includes
`derived_floor` (`property`, `value_nm`, `layer` and `source` naming the net or
net classes). When a saved minimum is strictly stricter than the floor,
`derived_floor` is omitted and the stricter saved minimum applies. The floor
stays in force. The `derived` report is null without a current or rise
target. A [net declaration](../formats/electrical-intent.md) of either input
takes precedence over class targets. Otherwise, classes that declare either
input must agree on both. Values from different owners are never combined.

For example, `derived.current_a` and `derived.rise_k` are exact decimal strings.
`source` names the net or classes. `layer`, `copper_class`, `thickness_nm`,
`thickness_basis` and `thickness_source` identify the stack inputs. Prefer
finished copper (including plating); if absent, use only explicitly stated
base foil thickness (`stated_base`), not weight or assumed plating. Nominal
values are estimates, not guaranteed minima. `method` and `constants` identify
IPC-2221A Figure 6-4: solve `A = (I / (k × ΔT^0.44))^(1/0.725)` in square
mils with `k` = 0.048 for outer or 0.024 for inner copper. Divide by thickness
in mils and round up to whole nanometres for `derived.value_nm`.

For 3 A and a 10 K rise on outer copper, the required area is about 74.2
square mils. With 35 µm stated base foil the estimate is 1.367 mm. For a
fictional stack with 46 µm minimum finished copper, the estimate is
1.040 mm (40.95 mil).

A computed estimate has `status: unverified`; it does not prove ampacity,
thermal performance, IPC-2152 compliance or isolation. `needs_review` (a split),
`conflicting_classes`, `incomplete_intent`, `layer_required`, `unknown_thickness`
or `out_of_range` leaves the resolved value null even with a saved winner.
Current-based sizing applies to `min_track_width_nm` on an active net and needs
a copper layer on this board with known thickness (non-copper layers report
`unknown_thickness`). The calculation does not edit the saved rules.


## Commands

Edits name boards only in a scope. Each edit
takes `expected_revision` and is one undo step. A refused edit changes nothing.

- `rules.create` takes `definition`: an object with `name`, `kind`, `scope`,
  `value_nm` or `rule_set`, `priority` and `enabled`; or `name` and `values`
  for a set. Each gets a fresh UUID and revision 1. A project can hold up to
  1,024 rules and sets combined, including disabled rules. At the limit, update an existing rule or remove one before creating another.
- `rules.update` takes the `rule` UUID and a complete replacement
  `definition`. An update that changes nothing adds no history.
- `rules.remove` takes the `rule` UUID.
- `rules.inspect` without parameters returns `revision`, `rules` and `sets`,
  each list in ascending UUID order. `resolve` and `scope_query` cannot be
  combined. All forms work in read-only sessions.
  Project inspection also lists `design_rules` and `rule_sets`.
- `rules.explain` explains unary rule resolution for a copper `object` or
  explicit target across one `kind` or all eleven rule kinds in `live` or
  `full` mode. Works in read-only sessions and powers the **Design rules**
  section in PCB Layout **Properties**.

```json
{"command":"rules.create","params":{"expected_revision":4,
 "definition":{"name":"Power clearance","kind":"clearance_nm",
  "scope":{"net_classes":["<class UUID>"]},"value_nm":400000,"priority":0,
  "enabled":{"live":true,"full":true}}}}
```

To turn off live checking only, update the rule with `"enabled":{"live":false,"full":true}`.

### Reusing rules on another project

`rules.export_set` packages inline unary rules with board rules and net classes for
`rules.import_set`, `rules.export_csv` / `rules.preview_csv_import` / `rules.import_csv` exchange
rules together with active class memberships in versioned CSV, and `rules.diff` compares two rule
set files. The portable formats, including the templates of `rules.export_template` and versioned
CSV, cannot represent part-group, layer, object-kind or region selectors, named sets or class-pair
cells, so these exports refuse projects containing any of them. See [Rule sets](../formats/rule-sets.md).

### Removing a class or part group that a rule names

`net_classes.remove` refuses a net class and `part_groups.remove` refuses a
part group that any rule scope names, even with `rebind`, and lists the ids of
those rules. Change or remove the rules first. A rebind never rewrites a rule's
scope.

## Storage

Rules are an optional `design_rules` record in `project.json` after the net
classes. They use `pcbcraft-project/68` or the format already required by other
features, such as `/69` for assembly variants. They add no format number.
Earlier project headers refuse the record, and builds that do
not know it refuse it as an unknown field. The record uses the oldest format
that expresses its content: `pcbcraft-design-rules/1` for inline rules
without a `nets`, `part_groups`, `layer`, `layer_group`, `object_kinds` or
`regions` term,
`pcbcraft-design-rules/2` when a rule has a `nets` term,
`pcbcraft-design-rules/3` when the record holds a named set or a class-pair
cell (with or without `nets` terms), `pcbcraft-design-rules/4` when a rule has
a `layer` or `layer_group` selector (with or without `nets` terms, sets or
cells), `pcbcraft-design-rules/5` when a rule has an `object_kinds` or
`regions` term (with or without any earlier scope term, sets or cells), and
`pcbcraft-design-rules/6` when a rule has a `part_groups` term (with or without
any earlier scope term, sets or cells). Each
label must match the content. Builds that read only an earlier format refuse
newer record labels, but still open projects whose record needs no newer format:

```json
  "design_rules": {"format":"pcbcraft-design-rules/1","rules":[
    {"id":"…","revision":1,"name":"Power clearance","kind":"clearance_nm","scope":{"net_classes":["…"]},"value_nm":400000,"priority":0,"enabled":{"live":true,"full":true}}
  ]},
```

Each rule is on its own line, in ascending UUID order. Named sets and class-pair
cells select `pcbcraft-design-rules/3`, layer or layer-group selectors select
`pcbcraft-design-rules/4`, `object_kinds` or `regions` terms select
`pcbcraft-design-rules/5`, and `part_groups` terms select
`pcbcraft-design-rules/6`; `/3` through `/6` also store a `sets` array.
A project without rules or sets omits the record, so its bytes are unchanged. Board documents do not change. See
[project storage](../formats/native-project-storage.md#design-rule-records).

### Opening a project in a build that reads only `/1`

Such a build refuses a project once it holds a net-scoped rule, and refuses a
recovery entry if either its recovery snapshot or its final replayed state holds
one (even if a later journaled edit removed the last net-scoped rule). A refused
open does not delete the project or recovery entry.

- **From a saved project:** Open the project in a build that reads `/2`, use
  Save As to write a separate compatibility copy at a new destination, and
  confirm that the save succeeded before editing so ordinary Save writes only to
  the compatibility copy while keeping the original untouched.
- **From a recovery entry:** Recover the entry in a build that reads `/2`. On
  desktop, completing a first Save As of the current recovered state adopts that
  destination and starts removing the source recovery entry
  ([opening abandoned work](../formats/native-project-storage.md#opening-abandoned-work));
  [headless recovery](../automation/headless-mcp.md#headless-recovery)
  `file.save_as` writes a copy without deleting the source entry.
  - **If replay stopped early (partial recovery, such as at a damaged journal
    record):** The desktop reports partial recovery, and the export contains
    only the last readable state, not necessarily the latest work. A successful
    desktop Save As still starts deleting the source recovery entry, so do not
    complete desktop Save As until you have preserved the source entry (for
    example, by closing without saving and backing up its files from the
    [recovery store](../formats/native-project-storage.md#unsaved-work-recovery-store),
    or by exporting with headless recovery) if you need to inspect its
    remaining journal.
  - **If the recovered final state still holds net-scoped rules:** Before
    editing any rules, use Save As to write a first, unchanged recovery export
    holding the recovered final state. On desktop, once that Save As completes
    and removes the source entry, this first export becomes the only durable
    copy of those recovered net-scoped definitions. Confirm that the save
    succeeded and verify that this unchanged export opens intact in a `/2`
    build matching the recovered final state before converting anything. Then
    use Save As again to write a separate compatibility copy at a second
    destination, confirm that the second save succeeded, and convert only that
    second copy—do not edit the first export in place and overwrite it with
    Save.
  - **If a later journaled edit removed the last net-scoped rule:** Recovery
    replays the journal and returns the final replayed state, so the recovered
    project and its export contain no net-scoped rules and do not preserve the
    earlier snapshot's removed net-scoped definitions. On desktop, completing
    that first Save As still starts removing the source recovery entry. Do not
    complete that Save As if you still need the earlier snapshot definitions
    (preserve the source entry first, or export with headless recovery).
    Otherwise, use Save As to save the recovered final state, confirm that the
    save succeeded, and verify that the export matches the recovered final
    state and opens in the `/1` build; because no net-scoped rules remain, it
    already writes `/1` (or omits `design_rules` if no rules remain) and needs
    no second compatibility copy.

When converting a compatibility copy that holds net-scoped rules, remove each
rule with a `nets` term, or replace its `nets` term with a board or class term,
and save that copy. It then uses `/1` (or omits `design_rules` if no rules
remain); verify that it opens in the `/1` build. Removing only the `nets` term
can make a rule apply to more objects, so check each replacement before saving.
Keep the original project (or, when the recovered final state held net-scoped
rules, the verified first recovery export) untouched.

A build that reads `/1` or `/2` but not `/3` likewise refuses a project once it
holds a named set or a class-pair cell, and refuses a recovery entry if either
its recovery snapshot or its final replayed state holds one (even if a later
journaled edit removed the last named set and class-pair cell). Follow the same
saved-project or recovery-entry steps above in a build that reads `/3`: preserve
the source recovery entry before desktop Save As on partial recovery or if you
still need earlier snapshot definitions, write and verify a first unchanged
recovery export in a `/3` build whenever the recovered final state still holds a
named set or class-pair cell (or still needs net-scoped rules converted for a
`/1` build), then make and convert only a separate compatibility copy. To convert that
copy, remove the class-pair cells, give each remaining rule that references a
set an inline `value_nm`, then remove the sets (and, for a `/1` build, also
convert any remaining `nets` terms as above), and save. The copy then uses `/2`
if a rule keeps a `nets` term, `/1` if only inline rules without `nets` remain,
or omits `design_rules` if no rules remain; verify that it opens in the target
build. Removing a cell can change the clearance between its two classes, so
check the affected pairs with `net_classes.resolve` before saving. Keep the
original project (or verified first recovery export) untouched.

A build that reads `/1`, `/2` or `/3` but not `/4` likewise refuses a project
once it holds a layer or layer-group selector, and refuses a recovery entry if
either its recovery snapshot or its final replayed state holds one (even if a
later journaled edit removed the last layer or layer-group selector). Follow the
same saved-project or recovery-entry steps above in a build that reads `/4`:
preserve the source recovery entry before desktop Save As on partial recovery or
if you still need earlier snapshot definitions, write and verify a first
unchanged recovery export in a `/4` build whenever the recovered final state
still holds a layer or layer-group selector (or still needs `/3` or `/2`
features converted for an earlier build), then make and convert only a separate
compatibility copy. To convert that copy, remove each rule with a `layer` or
`layer_group` selector or clear its layer selector (and, for a `/2` or `/1`
build, also convert any named sets, class-pair cells or `nets` terms as above),
and save. The copy then uses `/3`, `/2` or `/1` according to the remaining rules
and sets, or omits `design_rules` if no rules or sets remain; verify that it
opens in the target build. Clearing a layer selector makes a rule apply to all
layers, so check each replacement before saving. Keep the original project (or
verified first recovery export) untouched.

A build that reads `/1` through `/4` but not `/5` likewise refuses a project
once it holds an `object_kinds` or `regions` term, and refuses a recovery entry
if either its recovery snapshot or its final replayed state holds one. Follow
the same saved-project or recovery-entry steps above in a build that reads `/5`,
removing each rule with `object_kinds` or `regions` or clearing those terms on
a separate compatibility copy before saving for an earlier build. Clearing a
kind or region filter makes the rule apply more broadly, so check each
replacement before saving and keep the original project untouched.

A build that reads `/1` through `/5` but not `/6` likewise refuses a project
once it holds a `part_groups` term, and refuses a recovery entry if either its
recovery snapshot or its final replayed state holds one. Follow the same
saved-project or recovery-entry steps above in a build that reads `/6`, removing
each rule with `part_groups` or clearing that term on a separate compatibility
copy before saving for an earlier build. Clearing a `part_groups` term makes
the rule apply to components outside those groups, so check each replacement
before saving and keep the original project untouched.
