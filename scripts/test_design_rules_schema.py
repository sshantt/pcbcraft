"""Regressions for published `rules.create` and `rules.update` schema validation."""

import json
import unittest
import uuid
from pathlib import Path

from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parent.parent
CONTRACTS = ROOT / "docs/schemas/command-contracts.json"

SAMPLE_ID = "01234567-89ab-4cde-8fab-0123456789ab"
MAX_SCOPE_IDS = 256
KIND_RANGES = {
    "clearance_nm": (0, 987_300_000),
    "min_track_width_nm": (0, 10_000_000),
    "edge_clearance_nm": (0, 987_300_000),
    "min_annular_ring_nm": (0, 987_300_000),
    "min_via_diameter_nm": (50_001, 10_000_000),
    "max_via_diameter_nm": (50_001, 10_000_000),
    "min_via_drill_nm": (50_000, 9_999_999),
    "max_via_drill_nm": (50_000, 9_999_999),
    "preferred_track_width_nm": (10_000, 10_000_000),
    "preferred_via_diameter_nm": (50_001, 10_000_000),
    "preferred_via_drill_nm": (50_000, 9_999_999),
}


def make_definition(kind="clearance_nm", value_nm=0, scope=None, enabled=None):
    """Build a valid design-rule definition object with optional field overrides."""
    return {
        "name": "Rule",
        "kind": kind,
        "scope": {} if scope is None else scope,
        "value_nm": value_nm,
        "priority": 0,
        "enabled": {"live": True, "full": True} if enabled is None else enabled,
    }


class DesignRulesSchemaTests(unittest.TestCase):
    """Evaluate published `rules.create` and `rules.update` `definition` schemas."""

    @classmethod
    def setUpClass(cls):
        """Load the published `definition` schemas for create and update."""
        contracts = json.loads(CONTRACTS.read_text(encoding="utf-8"))
        cls.schemas = {
            command: contracts["commands"][command]["params"]["properties"]["definition"]
            for command in ("rules.create", "rules.update")
        }
        cls.validators = {
            command: Draft202012Validator(schema, format_checker=Draft202012Validator.FORMAT_CHECKER)
            for command, schema in cls.schemas.items()
        }
        cls.inspect_validator = Draft202012Validator(
            contracts["commands"]["rules.inspect"]["params"],
            format_checker=Draft202012Validator.FORMAT_CHECKER,
        )
        cls.explain_validator = Draft202012Validator(
            contracts["commands"]["rules.explain"]["params"],
            format_checker=Draft202012Validator.FORMAT_CHECKER,
        )

    def test_scope_sets_enforce_non_empty_bounds_uniqueness_and_non_null(self):
        """Empty lists, over-limit lists, duplicates and explicit nulls fail; 1..256 unique UUIDs pass."""
        at_limit = [str(uuid.UUID(int=index)) for index in range(1, MAX_SCOPE_IDS + 1)]
        over_limit = [str(uuid.UUID(int=index)) for index in range(1, MAX_SCOPE_IDS + 2)]
        for command, schema in self.schemas.items():
            validator = self.validators[command]
            self.assertTrue(validator.is_valid(make_definition(scope={})))
            for term in ("boards", "net_classes", "part_groups", "nets"):
                term_schema = schema["properties"]["scope"]["properties"][term]
                self.assertEqual((term_schema["minItems"], term_schema["maxItems"], term_schema["uniqueItems"]), (1, MAX_SCOPE_IDS, True))
                self.assertTrue(validator.is_valid(make_definition(scope={term: [SAMPLE_ID]})))
                self.assertTrue(validator.is_valid(make_definition(scope={term: at_limit})))
                for bad_value in ([], over_limit, [SAMPLE_ID, SAMPLE_ID], None):
                    with self.subTest(command=command, term=term, bad_value=type(bad_value).__name__):
                        self.assertFalse(validator.is_valid(make_definition(scope={term: bad_value})))
            self.assertFalse(validator.is_valid(make_definition(scope={"boards": [SAMPLE_ID], "net_classes": None})))
            self.assertFalse(validator.is_valid(make_definition(scope={"boards": None, "net_classes": [SAMPLE_ID]})))
            self.assertFalse(validator.is_valid(make_definition(scope={"boards": [SAMPLE_ID], "part_groups": None})))
            self.assertFalse(validator.is_valid(make_definition(scope={"boards": None, "part_groups": [SAMPLE_ID]})))

    def test_class_pairs_require_clearance_in_both_modes(self):
        """Cell constraints apply to either value source, but not to unary scopes."""
        pair = {"class_pair": [str(uuid.UUID(int=1)), str(uuid.UUID(int=2))]}
        for command, validator in self.validators.items():
            for source in ("value_nm", "rule_set"):
                cell = make_definition(scope=pair)
                if source == "rule_set":
                    del cell["value_nm"]
                    cell["rule_set"] = SAMPLE_ID
                with self.subTest(command=command, source=source):
                    self.assertTrue(validator.is_valid(cell))
                    for change in (
                        {"kind": "min_track_width_nm"},
                        {"enabled": {"live": False, "full": True}},
                        {"enabled": {"live": True, "full": False}},
                    ):
                        with self.subTest(change=change):
                            self.assertFalse(validator.is_valid({**cell, **change}))
                            self.assertTrue(validator.is_valid({**cell, **change, "scope": {}}))

    def test_definitions_take_exactly_one_form(self):
        """A named set, an inline rule and a borrowing rule are valid alone and refused when mixed."""
        inline = make_definition()
        reference = {**inline, "rule_set": SAMPLE_ID}
        del reference["value_nm"]
        shared = {"name": "Isolation", "values": {"clearance_nm": 300_000}}
        for command, validator in self.validators.items():
            with self.subTest(command=command):
                for definition in (inline, reference, shared):
                    self.assertTrue(validator.is_valid(definition))
                self.assertFalse(validator.is_valid({**inline, "rule_set": SAMPLE_ID}))
                self.assertFalse(validator.is_valid({"name": "Nothing"}))
                for field, value in [*reference.items(), ("value_nm", 0)]:
                    if field != "name":
                        with self.subTest(field=field):
                            self.assertFalse(validator.is_valid({**shared, field: value}))
                self.assertFalse(validator.is_valid({**inline, **shared}))
                self.assertFalse(validator.is_valid({**reference, **shared}))

    def test_positional_arrays_fail_for_definition_scope_and_enabled(self):
        """Object-shaped definition, scope and enabled schemas reject positional arrays."""
        for command, validator in self.validators.items():
            with self.subTest(command=command):
                self.assertFalse(validator.is_valid(["Rule", "clearance_nm", {}, 0, 0, {"live": True, "full": True}]))
                self.assertFalse(validator.is_valid(make_definition(scope=[None, None])))
                self.assertFalse(validator.is_valid(make_definition(scope=[[SAMPLE_ID], [SAMPLE_ID]])))
                self.assertFalse(validator.is_valid(make_definition(enabled=[True, False])))

    def test_per_kind_value_nm_ranges_match_property_bounds(self):
        """Every Property kind accepts its min/max bounds and rejects min-1, max+1 and non-integers."""
        for command, schema in self.schemas.items():
            validator = self.validators[command]
            self.assertEqual(set(schema["properties"]["kind"]["enum"]), set(KIND_RANGES))
            for kind, (min_nm, max_nm) in KIND_RANGES.items():
                for accepted in (min_nm, max_nm):
                    with self.subTest(command=command, kind=kind, accepted=accepted):
                        self.assertTrue(validator.is_valid(make_definition(kind=kind, value_nm=accepted)))
                for rejected in (min_nm - 1, max_nm + 1, 1.5, True, False, "100", None):
                    with self.subTest(command=command, kind=kind, rejected=rejected):
                        self.assertFalse(validator.is_valid(make_definition(kind=kind, value_nm=rejected)))

    def test_layer_and_layer_group_selectors_validate_mutually_exclusively(self):
        """Layer and layer-group selectors enforce non-nil canonical IDs, mutual exclusion and class-pair refusal."""
        nil_id = str(uuid.UUID(int=0))
        pair = [str(uuid.UUID(int=1)), str(uuid.UUID(int=2))]
        for command, validator in self.validators.items():
            for scope in (
                {"layer": SAMPLE_ID},
                {"layer_group": "outer"},
                {"layer_group": "inner"},
                {"layer_group": "plane"},
                {"layer_group": "signal"},
                {"layer_group": SAMPLE_ID},
            ):
                with self.subTest(command=command, valid=scope):
                    self.assertTrue(validator.is_valid(make_definition(scope=scope)))
            for scope in (
                {"layer": nil_id},
                {"layer": None},
                {"layer_group": "mixed"},
                {"layer_group": nil_id},
                {"layer_group": SAMPLE_ID.upper()},
                {"layer_group": None},
                {"layer": SAMPLE_ID, "layer_group": "outer"},
                {"class_pair": pair, "layer": SAMPLE_ID},
                {"class_pair": pair, "layer_group": "outer"},
            ):
                with self.subTest(command=command, invalid=scope):
                    self.assertFalse(validator.is_valid(make_definition(scope=scope)))

        base = {"board": SAMPLE_ID, "kind": "clearance_nm", "mode": "full"}
        self.assertTrue(self.inspect_validator.is_valid({"resolve": {**base, "layer": SAMPLE_ID}}))
        self.assertFalse(self.inspect_validator.is_valid({"resolve": {**base, "layer": None}}))

    def test_object_kind_and_region_terms_validate_bounds_board_requirement_and_class_pair(self):
        """Object-kind and region terms enforce bounds, single-board requirement and class-pair refusal."""
        pair = [str(uuid.UUID(int=1)), str(uuid.UUID(int=2))]
        rect = {"min": {"x_nm": 0, "y_nm": 0}, "max": {"x_nm": 1000, "y_nm": 1000}}
        at_limit_regions = [
            {"min": {"x_nm": index, "y_nm": 0}, "max": {"x_nm": index, "y_nm": 0}}
            for index in range(64)
        ]
        over_limit_regions = [
            {"min": {"x_nm": index, "y_nm": 0}, "max": {"x_nm": index, "y_nm": 0}}
            for index in range(65)
        ]
        for command, validator in self.validators.items():
            for scope in (
                {"object_kinds": ["track"]},
                {"object_kinds": ["track", "arc", "via", "pad", "zone"]},
                {"boards": [SAMPLE_ID], "regions": [rect]},
                {"boards": [SAMPLE_ID], "regions": at_limit_regions},
                {"boards": [SAMPLE_ID], "object_kinds": ["track", "pad"], "regions": [rect]},
            ):
                with self.subTest(command=command, valid=scope):
                    self.assertTrue(validator.is_valid(make_definition(scope=scope)))
            for scope in (
                {"object_kinds": []},
                {"object_kinds": ["track", "track"]},
                {"object_kinds": ["tracks"]},
                {"object_kinds": ["TRACK"]},
                {"object_kinds": None},
                {"boards": [SAMPLE_ID], "regions": []},
                {"boards": [SAMPLE_ID], "regions": over_limit_regions},
                {"boards": [SAMPLE_ID], "regions": [rect, rect]},
                {"boards": [SAMPLE_ID], "regions": None},
                {"boards": [SAMPLE_ID], "regions": [{"min": {"x_nm": 987_300_001, "y_nm": 0}, "max": {"x_nm": 0, "y_nm": 0}}]},
                {"regions": [rect]},
                {"boards": pair, "regions": [rect]},
                {"class_pair": pair, "part_groups": [SAMPLE_ID]},
                {"class_pair": pair, "object_kinds": ["track"]},
                {"class_pair": pair, "boards": [SAMPLE_ID], "regions": [rect]},
            ):
                with self.subTest(command=command, invalid=scope):
                    self.assertFalse(validator.is_valid(make_definition(scope=scope)))

        base = {"board": SAMPLE_ID, "kind": "clearance_nm", "mode": "full"}
        self.assertTrue(
            self.inspect_validator.is_valid(
                {"resolve": {**base, "part_instance": "component-1", "object_kind": "track", "at": {"x_nm": 0, "y_nm": 0}}}
            )
        )
        for bad_extra in (
            {"part_instance": "component-0"},
            {"part_instance": "component-01"},
            {"part_instance": "R1"},
            {"part_instance": ""},
            {"part_instance": None},
            {"object_kind": "tracks"},
            {"object_kind": None},
            {"at": None},
            {"at": [0, 0]},
            {"at": {"x_nm": 987_300_001, "y_nm": 0}},
        ):
            with self.subTest(bad_resolve=bad_extra):
                self.assertFalse(self.inspect_validator.is_valid({"resolve": {**base, **bad_extra}}))

    def test_scope_query_requires_a_board_and_bounded_text(self):
        """A scope query is an object holding exactly a board UUID and bounded query text."""
        base = {"board": SAMPLE_ID, "text": 'kind = "track"'}
        resolve = {"board": SAMPLE_ID, "kind": "clearance_nm", "mode": "full"}
        self.assertTrue(self.inspect_validator.is_valid({}))
        self.assertTrue(self.inspect_validator.is_valid({"resolve": resolve}))
        self.assertTrue(self.inspect_validator.is_valid({"scope_query": base}))
        self.assertFalse(self.inspect_validator.is_valid({"scope_query": base, "resolve": resolve}))
        self.assertTrue(self.inspect_validator.is_valid({"scope_query": {**base, "text": "x" * 16_384}}))
        for bad in (
            None,
            [SAMPLE_ID, "true"],
            {"board": SAMPLE_ID},
            {"text": "true"},
            {**base, "board": "board-1"},
            {**base, "text": None},
            {**base, "text": "x" * 16_385},
            {**base, "mode": "live"},
        ):
            with self.subTest(bad=type(bad).__name__):
                self.assertFalse(self.inspect_validator.is_valid({"scope_query": bad}))

    def test_explain_params_enforce_modes_targets_and_mutual_exclusion(self):
        """`rules.explain` accepts board+mode plus either an object or explicit selectors, never both."""
        base = {"board": SAMPLE_ID, "mode": "live"}
        for valid in (
            base,
            {"board": SAMPLE_ID, "mode": "full", "kind": "clearance_nm", "include_non_matching": True},
            {**base, "object": SAMPLE_ID},
            {**base, "object": "footprint-1:A1", "layer": SAMPLE_ID, "at": {"x_nm": 0, "y_nm": 0}},
            {**base, "net": SAMPLE_ID, "part_instance": "component-2", "object_kind": "pad", "layer": SAMPLE_ID},
        ):
            with self.subTest(valid=valid):
                self.assertTrue(self.explain_validator.is_valid(valid))
        nil_uuid = str(uuid.UUID(int=0))
        for invalid in (
            {"board": SAMPLE_ID},
            {"mode": "live"},
            {**base, "mode": "both"},
            {**base, "object": nil_uuid},
            {**base, "object": "footprint-0:1"},
            {**base, "object": "R1:1"},
            {**base, "object": SAMPLE_ID, "net": SAMPLE_ID},
            {**base, "object": SAMPLE_ID, "part_instance": "component-1"},
            {**base, "object": SAMPLE_ID, "object_kind": "track"},
            {**base, "layer": 123},
            {**base, "object_kind": "footprint"},
            {**base, "kind": "min_plated_drill_nm"},
            {**base, "include_non_matching": None},
            {**base, "extra": True},
        ):
            with self.subTest(invalid=invalid):
                self.assertFalse(self.explain_validator.is_valid(invalid))


if __name__ == "__main__":
    unittest.main()
