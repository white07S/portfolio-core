import unittest

from check_config_reference import differences

SCHEMA = {
    "type": "object",
    "properties": {"streams": {"type": "array", "items": {"$ref": "#/$defs/Stream"}}},
    "required": ["streams"],
    "$defs": {"Stream": {"type": "object", "properties": {
        "kind": {"type": "string", "enum": ["a", "b"]},
        "skew": {"type": "integer", "default": 0},
    }, "required": ["kind"]}},
}

ROWS = [
    "| `data.streams` | array | the streams | required | `[]` |",
    "| `data.streams[].kind` | one of `a`, `b` | the kind | required | `a` |",
    "| `data.streams[].skew` | integer | the skew | `0` | `5` |",
]


def readme(rows):
    head = ["### Configuration reference", "", "| Option | Type | Meaning | Default | Example |",
            "|---|---|---|---|---|"]
    return "\n".join(head + rows + ["", "## Next"])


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

    def test_a_readme_without_the_table_is_refused(self):
        with self.assertRaises(ValueError):
            differences("# Title", {"data": SCHEMA})


if __name__ == "__main__":
    unittest.main()
