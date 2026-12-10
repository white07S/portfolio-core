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

ROWS = [
    "| `data.streams` | array | the streams | required | `[]` |",
    "| `data.streams[].kind` | one of `a`, `b` | the kind | required | `a` |",
    "| `data.streams[].skew` | integer | the skew | `0` | `5` |",
]


def readme(rows, *after):
    head = ["### Configuration reference", "", "| Option | Type | Meaning | Default | Example |",
            "|---|---|---|---|---|"]
    return "\n".join([*head, *rows, "", *after, "## Next"])


class ConfigReference(unittest.TestCase):
    def check(self, rows):
        return differences(readme(rows), {"data": SCHEMA})

    def test_agreement(self):
        self.assertEqual(self.check(ROWS), [])

    def test_every_disagreement_is_reported(self):
        for rows, expected in [
            (ROWS[:2], "missing from the README"),
            (ROWS + ["| `data.extra` | integer | x | required | `1` |"], "not in the schema"),
            (ROWS + ROWS[:1], "listed twice"),
            (ROWS[:2] + [ROWS[2].replace("integer", "string")], "type is"),
            (ROWS[:2] + [ROWS[2].replace("`0`", "required")], "default is"),
            (ROWS[:2] + [ROWS[2].replace("`5`", "")], "needs a meaning"),
        ]:
            with self.subTest(expected):
                self.assertIn(expected, "\n".join(self.check(rows)))

    def test_an_example_must_be_a_value_of_its_option(self):
        for row, example in [
            (2, "`not-an-integer`"),
            (2, '`"5"`'),
            (2, "`true`"),
            (2, "see below"),
            (1, "`c`"),
            (0, "`{}`"),
            (0, "`[{}]`"),
            (0, "see below"),  # with no JSON block
        ]:
            with self.subTest(example=example, row=row):
                rows = list(ROWS)
                cells = rows[row].split("|")
                cells[-2] = f" {example} "
                rows[row] = "|".join(cells)
                self.assertIn("example:", "\n".join(self.check(rows)))

    def test_the_json_block_must_satisfy_the_schema(self):
        rows = [ROWS[0].replace("`[]`", "see below"), *ROWS[1:]]
        for block, expected in [
            ('{"streams": [{"kind": "a"}]}', []),
            ('{"streams": [{"kind": "c"}]}', ["JSON block 1: does not satisfy any schema"]),
        ]:
            with self.subTest(block):
                text = readme(rows, "```json", block, "```")
                self.assertEqual(differences(text, {"data": SCHEMA}), expected)

    def test_an_optional_object_is_followed_and_its_options_need_rows(self):
        schema = {
            "type": "object",
            "properties": {"limits": {
                "description": "the limits", "anyOf": [{"$ref": "#/$defs/Limits"}, {"type": "null"}],
            }},
            "$defs": {"Limits": {"type": "object", "properties": {
                "max": {"description": "the most", "type": "integer", "default": 1},
            }}},
        }
        rows = [
            "| `data.limits` | object | the limits | none | see below |",
            "| `data.limits.max` | integer | the most | `1` | `5` |",
        ]
        text = readme(rows, "```json", '{"limits": {"max": 5}}', "```")
        self.assertEqual(differences(text, {"data": schema}), [])
        without_row = differences(readme(rows[:1], "```json", '{"limits": {"max": 5}}', "```"), {"data": schema})
        self.assertIn("missing from the README", "\n".join(without_row))
        self.assertIn("data.limits.max", "\n".join(without_row))

    def test_a_description_comes_from_the_key_or_its_definition(self):
        kind = {"type": "string"}
        rows = ["| `data.kind` | string | the kind | required | `a` |"]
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
                problems = differences(readme(rows), {"data": schema})
                if expected is None:
                    self.assertEqual(problems, ["data.kind: no description in the schema"])
                else:
                    self.assertEqual(problems, [])
                    self.assertEqual(options(schema, "data")["data.kind"][2]["description"], expected)

    def test_a_readme_without_the_table_is_refused(self):
        with self.assertRaises(ValueError):
            differences("# Title", {"data": SCHEMA})


if __name__ == "__main__":
    unittest.main()
