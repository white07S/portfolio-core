# /// script
# requires-python = ">=3.11"
# dependencies = ["markdown-it-py==4.0.0"]
# ///
"""Compare the README's configuration reference with the configuration schemas.

A crate with settings commits `rust/crates/<name>/config-schema.json`, which its own test keeps
equal to the types it reads. The options of `<name>-engine` are listed under `<name>.`.
"""

import json
from pathlib import Path
import sys

from markdown_it import MarkdownIt

ROOT = Path(__file__).resolve().parents[1]
HEADING = "Configuration reference"
COLUMNS = ["Option", "Type", "Meaning", "Default", "Example"]


def resolve(schema, root):
    while "$ref" in schema:
        schema = root["$defs"][schema["$ref"].removeprefix("#/$defs/")]
    return schema


def type_name(schema):
    if "enum" in schema:
        return "one of " + ", ".join(schema["enum"])
    kinds = schema.get("type")
    if isinstance(kinds, list):
        kinds = [kind for kind in kinds if kind != "null"]
        kinds = kinds[0] if len(kinds) == 1 else None
    if kinds not in ("array", "boolean", "integer", "object", "string"):
        raise ValueError(f"unsupported schema: {schema}")
    return kinds


def options(schema, prefix, root=None):
    """Every option below `schema` as {path: (type, default)}."""
    root = root or schema
    found = {}
    required = schema.get("required", [])
    for name, declared in schema.get("properties", {}).items():
        path = f"{prefix}.{name}"
        value = resolve(declared, root)
        if name in required:
            default = "required"
        elif "default" in declared:
            default = json.dumps(declared["default"])
        else:
            default = "none"
        found[path] = (type_name(value), default)
        if value.get("type") == "object":
            found |= options(value, path, root)
        elif value.get("type") == "array":
            found |= options(resolve(value["items"], root), f"{path}[]", root)
    return found


def reference_rows(text):
    """The cells of the first table under the reference's heading, header row included."""
    tokens = MarkdownIt("commonmark").enable("table").parse(text)
    starts = [index for index, token in enumerate(tokens)
              if token.type == "heading_open" and tokens[index + 1].content == HEADING]
    if len(starts) != 1:
        raise ValueError(f"the README must have exactly one '{HEADING}' heading")
    rows, in_table = [], False
    for token in tokens[starts[0] + 3:]:
        if token.type == "heading_open":
            break
        if token.type == "table_open":
            in_table = True
        elif token.type == "table_close":
            return rows
        elif token.type == "tr_open":
            rows.append([])
        elif in_table and token.type == "inline":
            rows[-1].append("".join(child.content for child in token.children).strip())
    raise ValueError(f"no table under '{HEADING}'")


def differences(readme, schemas):
    """What disagrees between the README text and {prefix: schema}."""
    header, *rows = reference_rows(readme)
    if header != COLUMNS:
        return [f"the table's columns must be {COLUMNS}"]
    expected = {}
    for prefix, schema in schemas.items():
        expected |= options(schema, prefix)
    problems, listed = [], set()
    for option, kind, meaning, default, example in rows:
        if option in listed:
            problems.append(f"{option}: listed twice")
        listed.add(option)
        if option not in expected:
            problems.append(f"{option}: not in the schema")
            continue
        want_kind, want_default = expected[option]
        if kind != want_kind:
            problems.append(f"{option}: type is '{want_kind}', the README says '{kind}'")
        if default != want_default:
            problems.append(f"{option}: default is '{want_default}', the README says '{default}'")
        if not meaning or not example:
            problems.append(f"{option}: needs a meaning and an example")
    problems += [f"{option}: missing from the README" for option in sorted(set(expected) - listed)]
    return problems


def main():
    schemas = {
        path.parent.name.removesuffix("-engine"): json.loads(path.read_text())
        for path in sorted(ROOT.glob("rust/crates/*/config-schema.json"))
    }
    if not schemas:
        raise ValueError("no configuration schema found")
    problems = differences((ROOT / "README.md").read_text(), schemas)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        sys.exit(1)
    print("The configuration reference agrees with the schemas.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError) as error:
        print(f"configuration reference check failed: {error}", file=sys.stderr)
        sys.exit(1)
