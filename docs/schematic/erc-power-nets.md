# ERC power and ground nets

The `power_nets` rule in the ERC registry (`crates/engine/src/erc/power_nets.rs`)
checks that every net with power inputs has something that supplies it.
`schematic.run_erc` runs it with the other rules, from the schematic editor and
from MCP alike; the same revision gives the same findings, and a run never
changes the project, its revision or its undo history.

> **Scope and status:** this is the first power check. Declared external
> sources, shorted supplies, supply names that differ only in letter case,
> unplaced units with power pins, net-tie exceptions and the rail voltage fit
> remain follow-up work under
> [#47](https://github.com/tangency-labs/pcbcraft/issues/47).

## Supply identity

Supply identity comes only from the electrical type each pin declares in its
library definition ([symbol library format](../libraries/symbol-library.md)), never from a
symbol's drawing or display name:

- a `power_in` pin consumes a supply;
- a `power_out` pin, such as a regulator output, supplies its net;
- a power symbol (a definition with an explicit power behavior, named by its
  component's Value, see [net labels](net-labels.md)) declares the global supply
  of the net it sits on. Its own terminal counts as the supply, not as a
  consumer, even though bundled power symbols declare it `power_in`.

## `power_input_not_driven` (error)

A net that carries at least one `power_in` pin but no `power_out` pin and no
power symbol gives one error. The finding names the net (as the Net Inspector
shows it) and every `power_in` pin on it, each with the places it is drawn.
A logical pin drawn on several units of one part is listed once.

A `power_in` pin that is on no net at all is left to the
[no-connect check](no-connect-markers.md), which reports it as unconnected.

## Report shape

The rule's result is `{"power_nets_check": ...}` with `project`, `revision`,
`findings`, `total_findings`, `error_count`, `warning_count`, `nets_checked`
(nets with at least one `power_in` pin) and `truncated`. Each finding has:

- `key`: `power_nets/<kind>/net/<net uuid>` when the net registry names the
  net, otherwise `power_nets/<kind>/terminal/component-<ordinal>/<pin>` from the
  net's first logical pin. Keys never depend on report order.
- `rule`, `kind` (`power_input_not_driven`), `severity` (`error` or `warning`).
- `net_id` (when assigned) and `net`.
- `total_members`, `members_truncated` and `members`: the named pins, each with
  `part`, `reference`, `terminal`, optional `name` and `appearances`.

At most 256 findings and 64 pins per finding are listed; the totals stay exact
and `truncated` says when a list is cut.
