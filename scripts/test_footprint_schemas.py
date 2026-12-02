"""Regressions for schema string validation and checker setup failures."""

import copy
import json
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

ROOT = Path(__file__).resolve().parent.parent
CHECKER = ROOT / "scripts/check-footprint-schemas.py"


class FootprintSchemaTests(unittest.TestCase):
    """Keep canonical string constraints consistent across schema consumers."""

    @classmethod
    def setUpClass(cls):
        """Load the published schema and an existing native library definition."""
        cls.schema = json.loads((ROOT / "docs/schemas/footprint-v1.schema.json").read_text())
        cls.validator = Draft202012Validator(cls.schema)
        cls.definition = json.loads((ROOT / "libraries/basic-components/footprints/resistor-0402.json").read_text())

    def test_circular_non_plated_holes_require_new_format_and_no_terminal(self):
        """Accept only bounded mechanical records and leave the legacy schema closed."""
        schema = json.loads((ROOT / "docs/schemas/footprint-v4.schema.json").read_text())
        registry = Registry().with_resource(self.schema["$id"], Resource.from_contents(self.schema))
        validator = Draft202012Validator(schema, registry=registry)
        hole = {"center": {"x_nm": 0, "y_nm": 0}, "diameter_nm": 3200000}
        value = dict(self.definition, format="pcbcraft-footprint/4", non_plated_holes=[hole, hole])
        validator.validate(value)
        validator.validate(dict(value, pads=[]))
        self.assertFalse(self.validator.is_valid(value))
        self.assertFalse(validator.is_valid(self.definition))
        for invalid in ([], None, [dict(hole, number="1")], [dict(hole, diameter_nm=0)], [hole] * 129):
            self.assertFalse(validator.is_valid(dict(value, non_plated_holes=invalid)))

    def test_format_6_schema_accepts_any_supported_mix(self):
        """Historical format 6 reads any supported pad and hole mix while format 5 keeps its slot rule."""
        npth, slots, current = [
            json.loads((ROOT / f"docs/schemas/footprint-v{version}.schema.json").read_text())
            for version in (4, 5, 6)
        ]
        registry = Registry().with_resources(
            (schema["$id"], Resource.from_contents(schema)) for schema in (self.schema, npth, slots, current)
        )
        validator = Draft202012Validator(current, registry=registry)
        hole = {"center": {"x_nm": 2000000, "y_nm": 0}, "diameter_nm": 500000}
        plain = dict(self.definition, format="pcbcraft-footprint/6")
        smd, template = plain["pads"]
        pth = dict(template, copper="all_copper", drill_nm=300000)
        slot = dict(template, number="SH", copper="all_copper",
                    plated_slot={"width_nm": 250000, "length_nm": 400000, "rotation_mdeg": 0})
        mixed = dict(plain, pads=[smd, pth, slot], non_plated_holes=[hole])
        for value in (plain, mixed, dict(plain, pads=[], non_plated_holes=[hole])):
            validator.validate(value)
        for value in (dict(plain, pads=[]), dict(plain, non_plated_holes=[]),
                      dict(plain, pads=[dict(slot, drill_nm=300000)])):
            self.assertFalse(validator.is_valid(value))
        historical = Draft202012Validator(slots, registry=registry)
        historical.validate(dict(mixed, format="pcbcraft-footprint/5"))
        self.assertFalse(historical.is_valid(dict(plain, format="pcbcraft-footprint/5")))

    def test_pad_stacks_require_their_format_and_a_closed_record(self):
        """Accept stacked pads and holes only in the pad-stack format, with every record closed."""
        schemas = [json.loads((ROOT / "docs/schemas" / f"footprint-v{n}.schema.json").read_text()) for n in (1, 4, 5, 6, 7, 8, 9, 10, 14)]
        registry = Registry().with_resources((schema["$id"], Resource.from_contents(schema)) for schema in schemas)
        oriented, padstack, layer_padstack, polygon_pad, stacks = (Draft202012Validator(schema, registry=registry) for schema in schemas[-5:])
        through = {"number": "3", "center": {"x_nm": 0, "y_nm": 2540000}, "stack": {
            "hole": {"shape": "obround", "width_nm": 800000, "length_nm": 1600000, "rotation_mdeg": 90000, "plating": "plated",
                     "drilled": {"width_nm": 900000, "length_nm": 1700000}, "tool": {"size_nm": 900000}},
            "lands": {"component_side": {"shape": "roundrect", "size_x_nm": 1400000, "size_y_nm": 2200000, "radius_ratio_ppm": 250000},
                      "inner": "same", "opposite_side": "same", "inner_by_index": [{"index": 1, "land": "none"}]},
            "thermal": [{"purpose": "inner", "connect": "relief", "spokes": 4, "spoke_width_nm": 250000, "gap_nm": 250000, "angle_mdeg": 45000}],
            "mask": {"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "pad"}}}}
        mechanical = {"center": {"x_nm": 5000000, "y_nm": 0}, "stack": {
            "hole": {"shape": "circle", "width_nm": 3200000, "plating": "non_plated",
                     "countersink": [{"side": "component_side", "diameter_nm": 6000000, "angle_mdeg": 90000}]},
            "lands": {"component_side": "none", "inner": "none", "opposite_side": "none"}}}
        value = dict(self.definition, format="pcbcraft-footprint/14", pad_stacks=[through, mechanical])
        stacks.validate(value)
        stacks.validate(dict(value, pads=[], orientation={"polarized": True, "pin_1": "3"}))
        self.assertFalse(oriented.is_valid(dict(value, format="pcbcraft-footprint/7")))
        self.assertFalse(padstack.is_valid(dict(value, format="pcbcraft-footprint/8")))
        self.assertFalse(layer_padstack.is_valid(dict(value, format="pcbcraft-footprint/9")))
        poly_pad = {k: v for k, v in self.definition["pads"][0].items() if k != "corner_radius_nm"}
        poly_pad["shape"] = {"polygon": {"points": [{"x_nm": -300000, "y_nm": -250000}, {"x_nm": 300000, "y_nm": -250000}, {"x_nm": 0, "y_nm": 250000}], "stroke_nm": 0}}
        v10_valid = dict(self.definition, format="pcbcraft-footprint/10", pads=[poly_pad, self.definition["pads"][1]])
        polygon_pad.validate(v10_valid)
        self.assertFalse(polygon_pad.is_valid(dict(v10_valid, pad_stacks=[through])))
        self.assertFalse(stacks.is_valid(dict(v10_valid, format="pcbcraft-footprint/14")))
        plain = dict(self.definition, format="pcbcraft-footprint/14")
        stacks.validate(plain)
        stacks.validate(dict(plain, pads=[]))
        empty = {key: item for key, item in plain.items() if key not in ("artwork", "silkscreen")}
        self.assertFalse(stacks.is_valid(dict(empty, pads=[])))
        self.assertFalse(stacks.is_valid(dict(value, orientation={"pin_1": "3"})))
        hole = through["stack"]["hole"]
        circle_hole = {"shape": "circle", "width_nm": 1000000, "plating": "plated"}
        rect_hole = {"shape": "rect", "width_nm": 800000, "length_nm": 1600000, "plating": "plated"}
        tol = {"plus_nm": 50000, "minus_nm": 50000}
        cbore = [{"side": "component_side", "diameter_nm": 1400000, "depth_nm": 300000}]
        csink = [{"side": "component_side", "diameter_nm": 1500000, "angle_mdeg": 90000}]
        rect_land = {"shape": "rect", "size_x_nm": 1400000, "size_y_nm": 2200000}
        surface = {"number": "5", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
            "lands": {"component_side": rect_land, "inner": "none", "opposite_side": "none"}}}

        no_lands = {"component_side": "none", "inner": "none", "opposite_side": "none"}
        explicit_shapes = {"mode": "shapes", "shapes": [rect_land]}

        # Valid conditional forms: antipad-only thermal, non-plated with explicit false flags,
        # chamfered_rect, omitted opening mode, surface pad mask from="pad", component-side
        # surface thermal, explicit mask/paste openings without copper, indexed-only copper,
        # and rule-only unconnected_inner or none-only inner_by_index on mechanical holes.
        valid_stacks = (
            [dict(through, stack=dict(through["stack"], thermal=[{"purpose": "inner", "antipad_clearance_nm": 300000}]))],
            [dict(mechanical, stack=dict(mechanical["stack"],
                  hole=dict(mechanical["stack"]["hole"], press_fit=False, castellated=False)))],
            [dict(mechanical, stack=dict(mechanical["stack"], unconnected_inner="same"))],
            [dict(mechanical, stack=dict(mechanical["stack"], unconnected_inner="none",
                  lands=dict(no_lands, inner_by_index=[{"index": 1, "land": "none"}]),
                  mask={"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "hole"}}))],
            [dict(through, stack=dict(through["stack"], lands=dict(through["stack"]["lands"], component_side={
                "shape": "chamfered_rect", "size_x_nm": 1400000, "size_y_nm": 2200000,
                "chamfer_nm": 200000, "chamfered_corners": ["top_left"]})))],
            [dict(through, stack={"hole": circle_hole,
                  "lands": dict(no_lands, inner_by_index=[{"index": 2, "land": rect_land}])})],
            [dict(through, stack={"hole": circle_hole, "lands": no_lands,
                  "mask": {"opposite_side": explicit_shapes}})],
            [dict(surface, stack=dict(surface["stack"], mask={"component_side": {}}))],
            [dict(surface, stack=dict(surface["stack"],
                  mask={"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "pad"}}))],
            [dict(surface, stack=dict(surface["stack"], unconnected_inner="none",
                  thermal=[{"purpose": "component_side", "connect": "direct"}]))],
            [{"number": "6", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "lands": no_lands, "mask": {"component_side": explicit_shapes}}}],
            [{"number": "7", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "lands": no_lands, "paste": {"opposite_side": explicit_shapes}}}],
        )
        for valid in valid_stacks:
            stacks.validate(dict(value, pad_stacks=valid))

        def with_stack(**overrides):
            return [dict(through, stack=dict(through["stack"], **overrides))]

        def with_land(shape):
            return [dict(through, stack=dict(through["stack"],
                         lands=dict(through["stack"]["lands"], component_side=shape)))]

        def with_surface(**overrides):
            return [dict(surface, stack=dict(surface["stack"], **overrides))]

        def with_mechanical(**overrides):
            return [dict(mechanical, stack=dict(mechanical["stack"], **overrides))]

        invalid_stacks = (
            [], None, [dict(through, colour="red")],
            with_stack(hole=dict(hole, drill_nm=1)),
            with_stack(hole=dict(hole, shape="circle")),
            with_stack(lands=dict(through["stack"]["lands"], inner="half")),
            with_stack(lands=dict(through["stack"]["lands"], component_side="same")),
            [dict(mechanical, number="1\n")],
            # Hole conditional constraints
            with_stack(hole=dict(circle_hole, length_tolerance=tol)),
            with_stack(hole=dict(hole, counterbore=cbore)),
            with_stack(hole=dict(hole, countersink=csink)),
            with_stack(hole=dict(rect_hole, counterbore=cbore)),
            with_stack(hole=dict(rect_hole, countersink=csink)),
            with_mechanical(hole=dict(mechanical["stack"]["hole"], press_fit=True)),
            with_mechanical(hole=dict(mechanical["stack"]["hole"], castellated=True)),
            # Stacked pad / PadStack::validate number, plating, lands, thermal and opening parity
            [dict(mechanical, number="1")],
            with_stack(hole=mechanical["stack"]["hole"]),
            [{"center": {"x_nm": 0, "y_nm": 0}, "stack": through["stack"]}],
            [{"center": {"x_nm": 0, "y_nm": 0}, "stack": {"hole": circle_hole, "lands": no_lands}}],
            [{"center": {"x_nm": 0, "y_nm": 0}, "stack": surface["stack"]}],
            [{"center": {"x_nm": 0, "y_nm": 0}, "stack": {"lands": no_lands, "mask": {"component_side": explicit_shapes}}}],
            with_mechanical(lands=dict(no_lands, component_side=rect_land)),
            with_mechanical(lands=dict(no_lands, inner="same")),
            with_mechanical(lands=dict(no_lands, inner=rect_land)),
            with_mechanical(lands=dict(no_lands, opposite_side="same")),
            with_mechanical(lands=dict(no_lands, opposite_side=rect_land)),
            with_mechanical(lands=dict(no_lands, inner_by_index=[{"index": 1, "land": "same"}])),
            with_mechanical(lands=dict(no_lands, inner_by_index=[{"index": 1, "land": rect_land}])),
            with_mechanical(unconnected_inner=rect_land),
            with_mechanical(thermal=[{"purpose": "component_side", "connect": "direct"}]),
            with_surface(lands=dict(surface["stack"]["lands"], inner="same")),
            with_surface(lands=dict(surface["stack"]["lands"], inner=rect_land)),
            with_surface(lands=dict(surface["stack"]["lands"], opposite_side="same")),
            with_surface(lands=dict(surface["stack"]["lands"], opposite_side=rect_land)),
            with_surface(lands=dict(surface["stack"]["lands"], inner_by_index=[{"index": 1, "land": "none"}])),
            with_surface(lands=dict(surface["stack"]["lands"], inner_by_index=[{"index": 1, "land": rect_land}])),
            with_surface(unconnected_inner=rect_land),
            with_surface(thermal=[{"purpose": "inner", "connect": "direct"}]),
            with_surface(thermal=[{"purpose": "opposite_side", "connect": "direct"}]),
            [{"number": "5", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "lands": no_lands, "mask": {"component_side": explicit_shapes},
                "thermal": [{"purpose": "component_side", "connect": "direct"}]}}],
            [{"number": "5", "center": {"x_nm": 0, "y_nm": 0}, "stack": {"lands": no_lands}}],
            [{"number": "5", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "lands": no_lands, "mask": {"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "pad"}}}}],
            [{"number": "3", "center": {"x_nm": 0, "y_nm": 0}, "stack": {"hole": circle_hole, "lands": no_lands}}],
            [{"number": "3", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "hole": circle_hole, "lands": {"component_side": "none", "inner": "same", "opposite_side": "same"}}}],
            [{"number": "3", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "hole": circle_hole, "lands": dict(no_lands, inner_by_index=[{"index": 1, "land": "same"}])}}],
            [{"number": "3", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
                "hole": circle_hole, "lands": no_lands, "unconnected_inner": rect_land}}],
            # Land shape conditional constraints
            with_land({"shape": "roundrect", "size_x_nm": 1000000, "size_y_nm": 1000000}),
            with_land({"shape": "roundrect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "radius_nm": 100000, "radius_ratio_ppm": 250000}),
            with_land({"shape": "roundrect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "radius_nm": 100000, "chamfer_nm": 100000}),
            with_land({"shape": "chamfered_rect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "chamfer_nm": 100000}),
            with_land({"shape": "chamfered_rect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "chamfered_corners": ["top_left"]}),
            with_land({"shape": "chamfered_rect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "chamfer_nm": 100000, "chamfer_ratio_ppm": 100000, "chamfered_corners": ["top_left"]}),
            with_land({"shape": "chamfered_rect", "size_x_nm": 1000000, "size_y_nm": 1000000,
                       "chamfer_nm": 100000, "chamfered_corners": ["top_left"], "radius_nm": 100000}),
            with_land(dict(rect_land, radius_nm=100000)),
            with_land({"shape": "circle", "size_x_nm": 1000000, "size_y_nm": 1000000, "chamfer_nm": 100000}),
            with_land({"shape": "oval", "size_x_nm": 1000000, "size_y_nm": 1500000, "radius_ratio_ppm": 200000}),
            with_land({"shape": "polygon", "vertices": [{"x_nm": 0, "y_nm": 0}, {"x_nm": 100, "y_nm": 0}, {"x_nm": 0, "y_nm": 100}],
                       "chamfered_corners": ["top_left"]}),
            # Opening mode conditional constraints
            with_stack(mask={"component_side": {"expansion_nm": 50000}}),
            with_stack(mask={"component_side": {"from": "pad"}}),
            with_stack(mask={"component_side": {"shapes": [rect_land]}}),
            with_stack(mask={"component_side": {"mode": "rule", "expansion_nm": 50000}}),
            with_stack(mask={"component_side": {"mode": "none", "from": "pad"}}),
            with_stack(mask={"component_side": {"mode": "none", "shapes": [rect_land]}}),
            with_stack(mask={"component_side": {"mode": "expansion"}}),
            with_stack(mask={"component_side": {"mode": "expansion", "expansion_nm": 50000, "shapes": [rect_land]}}),
            with_stack(mask={"component_side": {"mode": "shapes"}}),
            with_stack(mask={"component_side": {"mode": "shapes", "shapes": [rect_land], "expansion_nm": 0}}),
            with_stack(mask={"component_side": {"mode": "shapes", "shapes": [rect_land], "from": "pad"}}),
            [dict(surface, stack=dict(surface["stack"],
                  mask={"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "hole"}}))],
            # Thermal conditional constraints
            with_stack(thermal=[{"purpose": "inner"}]),
            with_stack(thermal=[{"purpose": "inner", "connect": "relief", "spokes": 4}]),
            with_stack(thermal=[{"purpose": "inner", "connect": "direct", "spokes": 4}]),
            with_stack(thermal=[{"purpose": "inner", "connect": "none", "gap_nm": 250000}]),
            with_stack(thermal=[{"purpose": "inner", "antipad_clearance_nm": 300000, "angle_mdeg": 45000}]),
            with_stack(thermal=[{"purpose": "inner", "connect": "direct"}, {"purpose": "inner", "connect": "none"}]),
        )
        for invalid in invalid_stacks:
            self.assertFalse(stacks.is_valid(dict(value, pad_stacks=invalid)), invalid)

    def test_first_pad_stack_fixtures_validate(self):
        """Accept a surface pad, a plated pad with lands that differ by layer, and a mechanical hole."""
        schemas = [json.loads((ROOT / "docs/schemas" / f"footprint-v{n}.schema.json").read_text()) for n in (1, 4, 5, 6, 7, 14)]
        registry = Registry().with_resources((schema["$id"], Resource.from_contents(schema)) for schema in schemas)
        stacks = Draft202012Validator(schemas[-1], registry=registry)
        surface = {"number": "1", "center": {"x_nm": -2540000, "y_nm": 0}, "stack": {
            "lands": {"component_side": {"shape": "rect", "size_x_nm": 600000, "size_y_nm": 500000}, "inner": "none", "opposite_side": "none"},
            "mask": {"component_side": {"mode": "expansion", "expansion_nm": 50000, "from": "pad"}},
            "paste": {"component_side": {"mode": "expansion", "expansion_nm": -25000, "from": "pad"}}}}
        through = {"number": "2", "center": {"x_nm": 0, "y_nm": 0}, "stack": {
            "hole": {"shape": "circle", "width_nm": 1000000, "plating": "plated"},
            "lands": {"component_side": {"shape": "rect", "size_x_nm": 1800000, "size_y_nm": 1800000},
                      "inner": {"shape": "circle", "size_x_nm": 1400000, "size_y_nm": 1400000},
                      "opposite_side": {"shape": "oval", "size_x_nm": 1800000, "size_y_nm": 2400000},
                      "inner_by_index": [{"index": 2, "land": "none"}]}}}
        mechanical = {"center": {"x_nm": 3810000, "y_nm": 0}, "stack": {
            "hole": {"shape": "circle", "width_nm": 3200000, "plating": "non_plated"},
            "lands": {"component_side": "none", "inner": "none", "opposite_side": "none"}}}
        stacks.validate(dict(self.definition, format="pcbcraft-footprint/14", pads=[], pad_stacks=[surface, through, mechanical]))

    def test_reference_metadata_and_pad_identifiers_reject_control_characters(self):
        """Catch newline suffixes that Python's dollar anchor previously accepted."""
        paths = [
            ("library",), ("id",), ("name",), ("license",),
            ("source", "kind"), ("source", "reference"), ("source", "locator"),
            ("pads", 0, "number"),
        ]
        self.validator.validate(self.definition)
        for path in paths:
            for suffix in ["\n", "\r\n", "\x00", "\x85"]:
                with self.subTest(path=path, suffix=repr(suffix)):
                    value = copy.deepcopy(self.definition)
                    parent = value
                    for key in path[:-1]:
                        parent = parent[key]
                    parent[path[-1]] += suffix
                    self.assertFalse(self.validator.is_valid(value))

    def test_artwork_text_rejects_control_characters(self):
        """Exercise the text pattern through a complete footprint definition."""
        value = copy.deepcopy(self.definition)
        value["artwork"] = [{"purpose": "fabrication", "graphic": {
            "geometry": {"type": "text", "at": {"x_nm": 0, "y_nm": 0},
                         "text": "REF", "height_nm": 1000000, "rotation": 0, "align": "middle"},
            "stroke_nm": 100000, "fill": "none",
        }}]
        self.validator.validate(value)
        for suffix in ["\n", "\r\n", "\x00", "\x85"]:
            with self.subTest(suffix=repr(suffix)):
                value["artwork"][0]["graphic"]["geometry"]["text"] = "REF" + suffix
                self.assertFalse(self.validator.is_valid(value))

    @unittest.skipUnless(shutil.which("node"), "Node.js is needed for the JavaScript pattern check")
    def test_patterns_agree_in_python_and_javascript(self):
        """Check valid strings and forbidden suffixes using both regex dialects."""
        cases = []
        for pattern, valid in [
            (self.schema["$defs"]["library_id"]["pattern"], "resistor-0402"),
            (self.schema["$defs"]["terminal_id"]["pattern"], "A1"),
            (self.schema["properties"]["name"]["pattern"], "Reference label"),
        ]:
            for suffix in ["", "\n", "\r\n", "\x00", "\x85"]:
                text = valid + suffix
                expected = suffix == ""
                validator = Draft202012Validator({"type": "string", "pattern": pattern})
                self.assertEqual(validator.is_valid(text), expected)
                cases.append({"pattern": pattern, "text": text, "expected": expected})
        program = """
const fs = require('fs');
const cases = JSON.parse(fs.readFileSync(0, 'utf8'));
for (const item of cases) {
    if (new RegExp(item.pattern).test(item.text) !== item.expected) {
        throw new Error(JSON.stringify(item));
    }
}
"""
        subprocess.run(["node", "-e", program], input=json.dumps(cases), text=True, check=True, capture_output=True)

    def test_local_print_overrides_are_sparse_and_typed(self):
        """Saved placement print records agree with the runtime's sparse constraints."""
        schema = json.loads((ROOT / "docs/schemas/footprint-placement-v15.schema.json").read_text())
        validator = Draft202012Validator(schema["properties"]["reference_text"])
        for value in [{"text": "Power input"}, {"visible": False}, {"rotation": 0},
                      {"size": {"height_nm": 1500000, "stroke_width_nm": 150000}}]:
            with self.subTest(valid=value):
                validator.validate(value)
        for value in [{}, None, {"text": ""}, {"text": "R1\n"}, {"text": "R" * 129},
                      {"text": None}, {"visible": 1}, {"font": "unknown"},
                      {"rotation": 360}, {"align": "left"}, {"unknown": True},
                      {"size": {"height_nm": 1500000}},
                      {"size": {"height_nm": 0, "stroke_width_nm": 1}}]:
            with self.subTest(invalid=value):
                self.assertFalse(validator.is_valid(value))

    def test_format_7_accepts_orientation_and_artwork_only_footprints(self):
        """Format 7 accepts authored orientation, supported holes and artwork-only definitions."""
        npth, slots, historical, schema = [
            json.loads((ROOT / f"docs/schemas/footprint-v{version}.schema.json").read_text())
            for version in (4, 5, 6, 7)
        ]
        registry = Registry().with_resources(
            (item["$id"], Resource.from_contents(item)) for item in (self.schema, npth, slots, historical)
        )
        validator = Draft202012Validator(schema, registry=registry)
        historical = Draft202012Validator(historical, registry=registry)
        value = copy.deepcopy(self.definition)
        value["format"] = "pcbcraft-footprint/7"
        value["orientation"] = {"polarized": True, "pin_1": "1", "zero": "ipc-7351"}
        validator.validate(value)
        self.assertFalse(self.validator.is_valid(value), "format 1 has no orientation")
        hole = {"center": {"x_nm": 0, "y_nm": 2000000}, "diameter_nm": 500000}
        validator.validate(dict(value, non_plated_holes=[hole]))
        validator.validate(dict(value, pads=[], non_plated_holes=[hole]))
        slot = {"width_nm": 125000, "length_nm": 400000, "rotation_mdeg": 30000}
        slotted_pad = dict(value["pads"][0], copper="all_copper", plated_slot=slot)
        validator.validate(dict(value, pads=[slotted_pad, value["pads"][1]], non_plated_holes=[hole]))
        self.assertFalse(validator.is_valid(dict(value, pads=[dict(slotted_pad, drill_nm=125000)])))
        artwork_only = dict(value, pads=[])
        del artwork_only["orientation"]
        validator.validate(artwork_only)
        empty = {key: item for key, item in artwork_only.items() if key not in ("artwork", "silkscreen")}
        self.assertFalse(validator.is_valid(empty), "a footprint needs a pad, a hole, or artwork")
        self.assertFalse(validator.is_valid(dict(value, non_plated_holes=[])))
        self.assertFalse(Draft202012Validator(npth, registry=registry).is_valid(dict(value, format="pcbcraft-footprint/4", non_plated_holes=[hole])))
        self.assertFalse(historical.is_valid(dict(value, format="pcbcraft-footprint/6")), "format 6 has no orientation")
        for orientation in [
            None, {}, [True, "1", "ipc-7351"], {"polarized": None},
            {"polarized": True, "zero": "ipc-7350"}, {"polarized": True, "zero": {"ipc-7351": None}},
            {"polarized": True, "pin_1": None}, {"polarized": True, "side": "top"},
        ]:
            with self.subTest(orientation=orientation):
                value["orientation"] = orientation
                self.assertFalse(validator.is_valid(value))
        del value["orientation"]
        validator.validate(value)
        validator.validate(dict(value, non_plated_holes=[hole]))
        historical.validate(dict(value, format="pcbcraft-footprint/6", non_plated_holes=[hole]))
        self.assertFalse(validator.is_valid(dict(value, format="pcbcraft-footprint/6")))

    def test_checker_selects_the_schema_by_format(self):
        """Supplied format-7 definitions pass with or without a statement; an oriented one as format 1, 4, 6 or 2 fails."""
        import tempfile
        value = copy.deepcopy(self.definition)
        value["format"] = "pcbcraft-footprint/7"
        value["orientation"] = {"polarized": True}
        value["non_plated_holes"] = [{"center": {"x_nm": 0, "y_nm": 2000000}, "diameter_nm": 500000}]
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "diode.json"
            path.write_text(json.dumps(value))
            result = subprocess.run([sys.executable, str(CHECKER), str(path)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            plain = dict(value)
            del plain["orientation"]
            path.write_text(json.dumps(plain))
            result = subprocess.run([sys.executable, str(CHECKER), str(path)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            for other in ["pcbcraft-footprint/1", "pcbcraft-footprint/4", "pcbcraft-footprint/6", "pcbcraft-footprint/2"]:
                with self.subTest(format=other):
                    value["format"] = other
                    path.write_text(json.dumps(value))
                    result = subprocess.run([sys.executable, str(CHECKER), str(path)], capture_output=True, text=True)
                    self.assertEqual(result.returncode, 1)

    def test_missing_dependency_has_a_setup_message(self):
        """A Python environment without site packages receives an installation hint."""
        result = subprocess.run([sys.executable, "-S", str(CHECKER)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn('pip install "jsonschema>=4.18"', result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_older_dependency_has_a_version_message(self):
        """Reject a reported pre-registry version before validating any records."""
        program = """
import runpy
import sys
from unittest.mock import patch
with patch('importlib.metadata.version', return_value='4.17.3'):
    runpy.run_path(sys.argv[1], run_name='__main__')
"""
        result = subprocess.run([sys.executable, "-c", program, str(CHECKER)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("requires jsonschema 4.18 or later", result.stderr)
        self.assertNotIn("Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
