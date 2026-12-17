import json
import tempfile
import unittest
from pathlib import Path

from check_config_reference import differences, document_problems, load, options

SCHEMA = {
    "type": "object",
    "properties": {"streams": {
        "description": "the streams", "type": "array", "items": {"$ref": "#/$defs/Stream"},
    }},
    "required": ["streams"],
    "$defs": {"Stream": {"type": "object", "properties": {
        "kind": {"description": "the kind", "type": "string", "enum": ["a", "b"]},
        "skew": {"description": "the skew", "type": "integer", "default": 0},
    }, "required": ["kind"]}},
}


def stream(**values):
    return {"streams": [values]}


class ConfigReference(unittest.TestCase):
    def check(self, section):
        return differences({"data": section}, {"data": SCHEMA})

    def test_agreement(self):
        self.assertEqual(self.check(stream(kind="a", skew=5)), [])

    def test_the_options_may_be_spread_over_the_elements_of_an_array(self):
        self.assertEqual(self.check({"streams": [{"kind": "a"}, {"kind": "b", "skew": 1}]}), [])

    def test_an_option_without_an_example_is_reported(self):
        self.assertEqual(self.check(stream(kind="a")),
                         ["data.streams[].skew: no example in the manifest"])
        self.assertIn("data.streams: no example in the manifest",
                      differences({}, {"data": SCHEMA}))

    def test_an_example_must_satisfy_the_schema(self):
        for section, at in [
            (stream(kind="c", skew=5), "data.streams.0.kind: "),
            (stream(kind="a", skew="5"), "data.streams.0.skew: "),
            (stream(skew=5), "data.streams.0: "),
            ({"streams": {}}, "data.streams: "),
        ]:
            with self.subTest(section=section):
                self.assertTrue(any(problem.startswith(at) for problem in self.check(section)))

    def test_a_section_no_schema_has_is_reported(self):
        manifest = {"data": stream(kind="a", skew=5), "dta": {}}
        self.assertEqual(differences(manifest, {"data": SCHEMA}),
                         ["dta: no schema has this section"])

    def test_a_schema_may_name_the_sections_itself(self):
        schema = {"type": "object", "properties": {
            "session": {"description": "the link", "type": "object", "properties": {
                "venue": {"description": "the venue", "type": "string"},
            }},
        }}
        self.assertEqual(differences({"session": {"venue": "V1"}}, {"": schema}), [])
        self.assertEqual(differences({"session": {"venue": 1}}, {"": schema}),
                         ["session.venue: 1 is not of type 'string'"])

    def test_the_options_of_an_optional_object_need_examples(self):
        schema = {
            "type": "object",
            "properties": {"limits": {
                "description": "the limits", "anyOf": [{"$ref": "#/$defs/Limits"}, {"type": "null"}],
            }},
            "$defs": {"Limits": {"type": "object", "properties": {
                "max": {"description": "the most", "type": "integer", "default": 1},
            }}},
        }
        self.assertEqual(differences({"data": {"limits": {"max": 5}}}, {"data": schema}), [])
        self.assertEqual(differences({"data": {"limits": None}}, {"data": schema}),
                         ["data.limits.max: no example in the manifest"])

    def test_a_description_comes_from_the_key_or_its_definition(self):
        kind = {"type": "string"}
        for key, definition, expected in [
            ({"description": "at the key"}, {}, "at the key"),
            ({}, {"description": "at the definition"}, "at the definition"),
            ({"description": "at the key"}, {"description": "at the definition"}, "at the key"),
            ({}, {}, None),
            ({"description": " "}, {}, None),
            ({"description": " "}, {"description": "at the definition"}, "at the definition"),
        ]:
            with self.subTest(key=key, definition=definition):
                schema = {
                    "type": "object",
                    "properties": {"kind": {"$ref": "#/$defs/Kind", **key}},
                    "required": ["kind"],
                    "$defs": {"Kind": kind | definition},
                }
                problems = differences({"data": {"kind": "a"}}, {"data": schema})
                if expected is None:
                    self.assertEqual(problems, ["data.kind: no description in the schema"])
                else:
                    self.assertEqual(problems, [])
                    self.assertEqual(options(schema, "data")["data.kind"][2]["description"], expected)

    def documented(self, markdown, path="README.md"):
        manifest = {"data": stream(kind="a", skew=5)}
        return document_problems(path, markdown, manifest, {"data": SCHEMA})

    def test_a_documents_json_blocks_must_satisfy_the_schema(self):
        for path, block in [
            ("docs/a.md", '{"data": {"streams": [{"kind": "b"}]}}'),
            ("rust/crates/data-engine/README.md", '{"streams": [{"kind": "b"}]}'),
            ("rust/crates/data-engine/README.md", '"streams": [{"kind": "b"}]'),
        ]:
            with self.subTest(block=block):
                self.assertEqual(self.documented(f"```json\n{block}\n```\n", path), [])
                wrong = block.replace('"b"', '"c"')
                problems = self.documented(f"```json\n{wrong}\n```\n", path)
                self.assertEqual(len(problems), 1)
                self.assertIn(f"{path}:1: data.streams.0.kind: ", problems[0])

    def test_a_json_block_that_is_not_an_example_of_settings_is_reported(self):
        for block in ('{"dta": {}}', '{"data": 1}', "[1]", "{"):
            with self.subTest(block=block):
                self.assertEqual(len(self.documented(f"```json\n{block}\n```\n")), 1)

    def test_a_block_of_another_format_is_named_by_document_and_key(self):
        block = '```json\n{"version": 1, "request_id": "r"}\n```\n'
        self.assertEqual(self.documented(block, "rust/crates/approval-http/README.md"), [])
        self.assertTrue(self.documented(block))

    def test_only_event_envelopes_are_exempt_in_the_contracts_readme(self):
        path = "rust/crates/contracts/README.md"
        event = '```json\n{"occurred_at_ms": 1, "data": {"kind": "admitted"}}\n```\n'
        self.assertEqual(self.documented(event, path), [])
        self.assertTrue(self.documented(event))
        self.assertTrue(self.documented('```json\n{"data": {"streams": 1}}\n```\n', path))

    def test_a_table_of_options_is_reported(self):
        table = "| Option | Default |\n|---|---|\n| `data.streams[].skew` | `0` |\n"
        self.assertEqual(self.documented(table), [
            "README.md:3: data.streams[].skew: a table of options; link its schema instead"])
        self.assertEqual(self.documented("| Rule | Check |\n|---|---|\n| `data` | x |\n"), [])

    def test_only_the_original_record_row_may_repeat_the_schema(self):
        path = "docs/design/book-gaps.md"
        record = {"type": "boolean", "default": False, "description": "Allow\nrecords."}
        fields = {"record": record, "another": record}
        registrations = {"type": "array", "items": {"properties": fields}}
        schemas = {"strategy": {"properties": {"registrations": registrations}}}
        table = ("| Key | Type | Meaning | Default |\n|---|---|---|---|\n"
                 "| `strategy.registrations[].record` | boolean | Allow records. | `false` |\n")
        self.assertEqual(document_problems(path, table, {}, schemas), [])
        self.assertTrue(document_problems(path, table, {}, {}))
        self.assertTrue(document_problems("README.md", table, {}, schemas))
        self.assertTrue(document_problems(path, table.replace(".record", ".another"), {}, schemas))
        for right, wrong in [("boolean", "integer"), ("Allow", "Deny"), ("false", "true")]:
            with self.subTest(wrong=wrong):
                self.assertTrue(document_problems(path, table.replace(right, wrong), {}, schemas))


class LoadingSchemas(unittest.TestCase):
    def load(self, crates):
        """load() over a schema file for each (crate directory, schema)."""
        with tempfile.TemporaryDirectory() as root:
            paths = []
            for crate, schema in crates:
                path = Path(root, crate, "config-schema.json")
                path.parent.mkdir()
                path.write_text(json.dumps(schema))
                paths.append(path)
            return load(paths)

    def test_the_schemas_of_crates_with_sections_are_merged(self):
        merged = self.load([
            ("accounting-file", {"type": "object", "title": "first",
                                 "properties": {"a": {"$ref": "#/$defs/D"}}, "required": ["a"],
                                 "$defs": {"D": {"type": "string"}}}),
            ("connector-client", {"type": "object", "title": "second",
                                  "properties": {"b": {"$ref": "#/$defs/D"}}, "required": ["b"],
                                  "$defs": {"D": {"type": "string"}, "E": {"type": "integer"}}}),
        ])
        self.assertEqual(list(merged), [""])
        self.assertEqual(set(merged[""]["properties"]), {"a", "b"})
        self.assertEqual(set(merged[""]["$defs"]), {"D", "E"})
        self.assertEqual(merged[""]["required"], ["a", "b"])  # the union
        self.assertEqual(merged[""]["title"], "first")  # other keywords are the first's

    def test_a_definition_that_differs_between_them_raises(self):
        with self.assertRaisesRegex(ValueError, "D is defined differently"):
            self.load([
                ("accounting-file", {"$defs": {"D": {"type": "string"}}}),
                ("connector-client", {"$defs": {"D": {"type": "integer"}}}),
            ])

    def test_two_crates_for_one_ordinary_section_raise(self):
        with self.assertRaisesRegex(ValueError, "another crate has the section data"):
            self.load([("data-engine", {"properties": {}}), ("data-file", {"properties": {}})])

    def test_a_crate_for_its_own_section_is_kept_as_it_is(self):
        schema = {"properties": {"x": {"type": "string"}}}
        self.assertEqual(self.load([("data-engine", schema)]), {"data": schema})


if __name__ == "__main__":
    unittest.main()
