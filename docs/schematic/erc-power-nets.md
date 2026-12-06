# ERC power and ground nets

The `power_nets` rule in the ERC registry (`crates/engine/src/erc/power_nets.rs`)
checks that every connected net with power inputs has something that supplies
it. `schematic.run_erc` runs it with the other rules, from the schematic editor
(**Analyze → ERC**) and from MCP alike; the same revision gives the same
findings, and a run never changes the project, its revision or its undo history.

> **Scope and status:** this is the first power check. Explicit external-supply
> markers (to declare a rail powered externally, e.g. from a passive connector),
> shorted supplies, supply names that differ only in letter case, unplaced units
> with power pins, net-tie exceptions and rail voltage fit remain follow-up work
> under [#47](https://github.com/tangency-labs/pcbcraft/issues/47).

## Supply identity

Supply identity comes only from the effective electrical type each pin declares
in its library definition ([symbol library format](../libraries/symbol-library.md)),
including any selected alternate pin function, never from a symbol's drawing or
display name:

- a `power_in` pin consumes a supply;
- a `power_out` pin, such as a regulator output, supplies its net;
- an ordinary power symbol (a definition with an explicit power behavior, named
  by its component's Value, see [net labels](net-labels.md)) **labels** the
  global rail without supplying it. Its own terminal is excluded from consumers
  (so a bare power symbol on a passive net does not self-flag) and does not mark
  the net supplied.

## `power_input_not_driven` (warning)

A connected net that carries at least one `power_in` pin and no `power_out` pin
(or explicit external-supply marker, once declared) gives one `warning`. The
finding names the rail (`net`, as the Net Inspector shows it), includes a
`message` explaining that the rail can be driven by a `power_out` pin or cleared
with an explicit external-supply marker when powered externally, and lists every
`power_in` pin on the rail with each place it is drawn so **Analyze → ERC** and
MCP can navigate straight to it. A logical pin drawn on several units of one
part is listed once.

A `power_in` pin that is on no wired or named net—including bare stacked pins in
format-7+ symbols with no wire or net label—is left to the
[no-connect check](no-connect-markers.md), which reports it as unconnected.

## Report shape

The rule's result is `{"power_nets_check": ...}` with `project`, `revision`,
`findings`, `total_findings`, `error_count`, `warning_count`, `nets_checked`
(connected nets with at least one `power_in` pin) and `truncated`. Each finding
has:

- `key`: `power_nets/<kind>/net/<net uuid>` when the net registry names the
  net, otherwise `power_nets/<kind>/terminal/component-<ordinal>/<pin>` from the
  net's first logical pin. Keys never depend on report order.
- `rule`, `kind` (`power_input_not_driven`), `severity` (`warning` for
  `power_input_not_driven`, or `error` for later error rules).
- `net_id` (when assigned), `net` and `message` (naming the rail and the
  external-supply marker remedy).
- `total_members`, `members_truncated` and `members`: the named pins, each with
  `part`, `reference`, `terminal`, optional effective `name` and `appearances`.

At most 256 findings and 64 pins per finding are listed; the totals stay exact
and `truncated` says when a list is cut.
