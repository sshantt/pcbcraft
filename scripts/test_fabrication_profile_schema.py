"""Published command shapes for fabrication profiles, paired with engine pinning tests."""
import json
from pathlib import Path
import unittest

from jsonschema import Draft202012Validator, FormatChecker


class FabricationProfileSchema(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        contracts = Path(__file__).resolve().parents[1] / 'docs/schemas/command-contracts.json'
        commands = json.loads(contracts.read_text())['commands']
        schema = commands['pcb.set_fabrication_profile']['params']
        cls.validator = Draft202012Validator(schema, format_checker=FormatChecker())
        check_params = commands['pcb.check_design']['params']
        cls.check_validator = Draft202012Validator(check_params, format_checker=FormatChecker())
        cls.inline_schema = check_params['properties']['fabrication_profile']

    def test_check_profile_matches_pinned_content_but_not_retirement(self):
        branches = self.validator.schema['properties']['content']['oneOf']
        self.assertEqual([{'type': 'null'}, self.inline_schema], branches)
        self.assertFalse(Draft202012Validator(self.inline_schema).is_valid(None))

    def test_command_content(self):
        profile = 'ab123456-1234-1234-1234-123456789abc'
        content = dict(format='pcbcraft-fabrication-profile/1', id=profile, name='Std 4L',
                       revision=1, version_date='2026-12-01', provenance={'document': 'Table'},
                       units={'length': 'nm', 'ratio': '1'}, constraints={})
        def valid(**changes):
            return self.validator.is_valid(dict(profile=profile, expected_revision=0,
                                                content={**content, **changes}))
        cases = Path(__file__).resolve().parents[1] / 'crates/engine/tests/fixtures/profile-via-capabilities.json'
        for expected, vias in json.loads(cases.read_text()):
            with self.subTest(vias=vias):
                constraints = {'via_capabilities': vias}
                self.assertEqual(valid(constraints=constraints), expected)
                check = {'board': profile, 'fabrication_profile': {**content, 'constraints': constraints}}
                self.assertEqual(self.check_validator.is_valid(check), expected)
        self.assertTrue(valid(version_date='2024-02-29'))
        self.assertTrue(valid(constraints={'via_capabilities': {'microvia': {'supported': False}}}))
        self.assertTrue(valid(provenance={'document': 'Table', 'locator': 'https://example.invalid/a@b'}))
        for revision in (1, 1.0, json.loads('1e0')):
            self.assertTrue(valid(revision=revision))
        for change in [dict(name=' padded'), dict(name='   '), dict(fabricator='a\nb'),
                       dict(version_date='2025-02-29'), dict(version_date='1899-12-31'),
                       dict(provenance={'document': 'Table', 'locator': 'file:local'}),
                       dict(provenance={'document': 'Table', 'locator': 'FiLe:local'}),
                       dict(constraints={'via_capabilities': {'microvia': {'supported': True}}}),
                       dict(revision=1.1), dict(id=profile.replace('-', '')),
                       dict(constraints={'copper': {'unknown': 1}}),
                       dict(constraints={'copper': {'min_trace_width_nm': 100000.5}}),
                       dict(offered_stackups=[{'other': 1}]),
                       dict(offered_stackups=[dict(id=profile, name='A', setup={'layers': []})])]:
            with self.subTest(change=change):
                self.assertFalse(valid(**change))


if __name__ == '__main__':
    unittest.main()
