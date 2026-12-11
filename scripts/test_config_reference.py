import unittest

from check_config_reference import differences, options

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


if __name__ == "__main__":
    unittest.main()
