# Technical layers: roles, front/back pairs and flipping

Board Setup can add assembly drawings and 3D body outlines independently of
fabrication artwork. Select **Assembly drawing** or **3D body outline**, choose a
side and apply the draft. The same edit uses `pcb.set_board_setup` through the
command API. See [board layer identity](design/pcb-representation.md#layer-identity-purpose-and-physical-order).

## Current behavior

A board layer has a stable ID, a display name, a typed purpose and an optional
`front` or `back` side. Mask, paste, silkscreen, adhesive, fabrication, assembly, 3D body and
courtyard layers always have a side, outline layers never do, and mechanical and
user layers may.

Legacy footprint artwork has one of three purposes: fabrication, silkscreen or
courtyard. Pads supply copper, mask and paste openings. Placement resolves both
against the part's side, so a part on the back is mirrored about its origin, its
artwork is drawn on the back side, its silkscreen goes to the bottom legend, and
its pads go to the bottom copper, mask and paste files. Courtyard artwork feeds
the per-side courtyard overlap check and the Gerber X3 courtyard; fabrication
artwork feeds the X3 body outline.

A board drawing, added with `pcb.add_drawing`, names one non-copper board layer
by ID. It belongs to the board, not to any part.

## Purpose and role

Purpose says which surface or process a layer serves and decides the output file.
A role says what a drawing is for, independent of the layer's name and purpose.
Roles let a board carry several drawing layers of the same purpose, such as
mechanical layers for assembly, 3D bodies and dimensions, and let a footprint say
which of them each piece of artwork belongs on.

Board `purpose` values `assembly` and `body_3d` require a side. A purpose that
a project file names but this version does not know opens as a user layer; the
original string (1–80 characters, no surrounding whitespace or control
characters) is written back, and `project.board.layer_warnings` names the layer
and its purpose in project inspection. The desktop editor does not show that
warning yet. Setup commands accept such a purpose only on the layer that already
has it, unchanged, so an inspected setup can be sent back; any other purpose
outside the published list is refused.

The optional `role` on a board drawing layer or footprint `user_layers` entry
uses the vocabulary below. Copper and outline layers take no role. Assembly,
courtyard and body layers accept only their matching known role. Unknown tokens
are kept and reported, not interpreted. A token is 1–40 lowercase ASCII letters,
digits or underscores, starting with a letter. Footprint layer roles and new
technical purposes use [format 27](libraries/footprint-schema.md) and, in the
library editor, library item format 21. On a board, a role, the `assembly` or
`body_3d` purpose, or a purpose kept from a file needs board format 101.

## Roles

Part roles describe a part and follow it to the side it is placed on. Board roles
document the board as a whole and do not follow a part.

| Role | Kind | What it holds | Sided | Planned use |
| --- | --- | --- | --- | --- |
| `assembly` | part | Part outlines and reference designators for assembly | yes | Assembly drawings (#59) |
| `courtyard` | part | Keep-clear area around a part | yes | Courtyard overlap check, Gerber X3 courtyard |
| `body_3d` | part | Outline of the part's 3D body, seen from above | yes | Gerber X3 body outline, 3D view |
| `keep_out` | part | Mechanical keep-out area, drawn for documentation | yes | Assembly and fabrication drawings; not a routing rule |
| `glue` | part | Adhesive dots placed before soldering | yes | Adhesive output (#59) |
| `fabrication_notes` | board | Notes and drawings for the fabricator | no | Fabrication drawing (#59) |
| `dimensions` | board | Dimension lines and measurements | no | Fabrication drawing (#59) |
| `assembly_notes` | board | Board or panel notes that are not part outlines | no | Assembly drawings (#59) |

Roles are stored, saved, reopened and reported today. They can qualify a layer
for a pair, but do not yet control design checks or manufacturing output.
Footprint artwork on the new `assembly`, `body_3d` and
`courtyard` technical layers is drawn in the board view on the matching front or
back drawing layer of the board setup, when the setup has one, but it does not
reach the Gerber X3 layers or the 3D view. The uses above are planned. The
courtyard check and the Gerber X3 output that exist today work from footprint
courtyard outlines and part data, not from roles.

## Front/back pairs

A board setup keeps a table of front/back layer pairs. Each pair is a role and the
IDs of two catalog layers: `top`, the front layer, and `bottom`, the back layer.
A pair is declared, never matched by name, and it changes nothing about either
layer's name, purpose, side or role.

| Pair role | A layer can stand in it when |
| --- | --- |
| `assembly` | its purpose is `assembly`, or it is a mechanical or user layer with the `assembly` role |
| `body_3d` | its purpose is `body_3d`, or it is a mechanical or user layer with the `body_3d` role |
| `courtyard` | its purpose is `courtyard`, or it is a mechanical or user layer with the `courtyard` role |
| `fabrication` | its purpose is `fabrication`, or it is a mechanical or user layer with the `fabrication_notes` role |
| `silkscreen` | its purpose is `silkscreen` |
| `mask` | its purpose is `mask` |
| `paste` | its purpose is `paste` |
| `adhesive` | its purpose is `adhesive`, or it is a mechanical or user layer with the `glue` role |
| `mechanical` | it is a mechanical or user layer |

Both layers must be in the catalog and differ. The top layer must not be a back
layer and the bottom layer must not be a front layer; a mechanical or user layer
without a side may stand on either side. A layer belongs to at most one pair, and
a board keeps at most 64 pairs. A role may have several pairs. Anything else is
refused before any change, naming the layer.

An unknown purpose alone does not invalidate a saved pair. A known drawing
role must still fit: for example, `dimensions` is valid on a fabrication layer
but not on an assembly layer. To create a new pair, including after removal,
a layer with an unknown purpose must qualify as a user layer in the table above.

`pcb.inspect_layer_pairs` lists the pairs, ordered by role and then by front
layer ID, with both layer records. `pcb.add_layer_pair` takes `role`, `top` and
`bottom`; `pcb.remove_layer_pair` takes either `layer` of a pair. Each change is
one undo step and leaves both layers and their drawings in place. The pairs are
also the optional `layer_pairs` list of the setup that `pcb.set_board_setup`
takes: when the list is omitted, the pairs whose two layers remain are kept, and
`[]` removes every pair. Removing a paired layer drops its pair. In the desktop
editor, the **Layers** page of Board setup lists the pairs under **Top/bottom
pairs**, with **Remove** beside each, and adds one from a role and a top and
bottom layer; the change is applied with the rest of the draft.

Pairs are saved in board format 101 and in the current setup profile format.
Nothing uses them yet: when a part changes side, its artwork resolves by purpose
and side as below. Pair-aware flipping is the next step.

## Which layer holds artwork (proposed)

For artwork with a part role on a part placed on side S:

1. If the role's layer is in a pair, the pair's layer on S.
2. Otherwise, the one layer with that role on S or with no side.
3. Otherwise, no layer.

Artwork with a board role resolves to the one layer with that role and no side,
whichever side the part is on; otherwise to no layer. Artwork without a role
resolves by purpose and side, as today.

## Flipping a footprint (proposed for pairs)

Flipping mirrors the part about its origin, moves its pads to the other side's
copper, mask and paste, and resolves each piece of artwork again on the new side
with the rules above. A paired part role moves to the partner layer; a layer with
no side holds its artwork on both sides. The resolution is never saved: the file
records only the part's side, so flipping back restores the same bytes.

A missing counterpart never refuses the flip. Refusing would block a placement edit
because of a documentation layer, and choosing some other layer would move a
drawing nobody asked to move. Instead, artwork whose role has no layer on the new
side keeps its role and geometry and is reported with no layer in the board view
and project inspection. Outputs that consume that role refuse until the user makes
an explicit choice: add the missing layer, declare the pair, or remove the role from
the footprint. Because the resolution is not saved, adding the layer later resolves
the part without editing it. Artwork without a role whose back layer is missing,
such as fabrication artwork on a board with no back fabrication layer, moves to the
back side as it does today.

## Board-level notes and drawings

Board drawings and notes stay on their assigned layers. Flipping a part, declaring,
changing or removing a pair, or changing a layer's role never moves them or
changes their points. Removing an occupied layer, or changing its purpose, still
requires explicit reassignment or rejection.

## Fixture

`crates/engine/src/board/side_layer_tests.rs` sets up a two-layer board from the
resistor fixture with every preset technical layer except the back fabrication
layer. It adds board drawings on the front fabrication and front silkscreen
layers, then flips a resistor with silkscreen, fabrication, courtyard and paste to
the back. The flip is accepted; the artwork is mirrored onto the back side; the
paste is in the bottom paste file and the silkscreen in the bottom legend; the
board drawings and layers are unchanged; and flipping back restores the saved
bytes. When flipping follows pairs, the same fixture gains role artwork: assembly
artwork moves to the back layer of its pair, artwork whose role has no back layer
reports no layer, and board-role artwork stays on its layer.

## Order of work

1. This note and the flip fixture.
2. Roles on board layers and footprint artwork, with their storage.
3. Front/back pairs, with their storage and commands.
4. Role resolution when a part changes side, extending the fixture.
