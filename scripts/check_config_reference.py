"""Compare the README's configuration reference with the configuration schemas.

A crate with settings commits `rust/crates/<name>/config-schema.json`, which its own test keeps
equal to the types it reads. The options of `<name>-engine`, `<name>-file`, `<name>-http` and
`<name>-nats` are listed under `<name>.`. A crate in `SECTIONS` has a schema whose properties are manifest
sections, and its options are listed under those names.
An example cell holds a string as it is and any other value as JSON. An object or array may say
"see below" instead; the section's JSON blocks must then satisfy a schema.
Every option needs a description in its schema, at the key or at the definition the key refers to.
"""

import json
from pathlib import Path
import sys

from jsonschema import Draft202012Validator
from markdown_it import MarkdownIt

ROOT = Path(__file__).resolve().parents[1]
HEADING = "Configuration reference"
COLUMNS = ["Option", "Type", "Meaning", "Default", "Example"]
SEE_BELOW = "see below"
# Crates whose schema names the manifest sections itself.
SECTIONS = {"connector-client"}


def resolve(schema, root):
    while True:
        # An optional object is `anyOf` its definition and null.
        variants = [item for item in schema.get("anyOf", []) if item != {"type": "null"}]
        if len(variants) == 1 and len(schema["anyOf"]) == 2:
            schema = variants[0]
        elif "$ref" in schema:
            schema = root["$defs"][schema["$ref"].removeprefix("#/$defs/")]
        else:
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
    """Every option below `schema` as {path: (type, default, schema of its value)}."""
    root = root or schema
    found = {}
    required = schema.get("required", [])
    for name, declared in schema.get("properties", {}).items():
        path = f"{prefix}.{name}" if prefix else name
        value = resolve(declared, root)
        if name in required:
            default = "required"
        elif "default" in declared:
            default = json.dumps(declared["default"])
        else:
            default = "none"
        described = value | {"$defs": root.get("$defs", {})}
        # What is written at the key says more than what is written at the shared definition.
        if declared.get("description", "").strip():
            described["description"] = declared["description"]
        found[path] = (type_name(value), default, described)
        if value.get("type") == "object":
            found |= options(value, path, root)
        elif value.get("type") == "array":
            found |= options(resolve(value["items"], root), f"{path}[]", root)
    return found


def prefix(crate):
    """What the options of a crate's schema are listed under; nothing for `SECTIONS`."""
    if crate in SECTIONS:
        return ""
    for kind in ("-engine", "-file", "-http", "-nats"):
        crate = crate.removesuffix(kind)
    return crate


def reference(text):
    """The reference section's first table (header row included) and its JSON blocks."""
    tokens = MarkdownIt("commonmark").enable("table").parse(text)
    starts = [index for index, token in enumerate(tokens)
              if token.type == "heading_open" and tokens[index + 1].content == HEADING]
    if len(starts) != 1:
        raise ValueError(f"the README must have exactly one '{HEADING}' heading")
    rows, blocks, in_table = [], [], False
    for token in tokens[starts[0] + 3:]:
        if token.type == "heading_open":
            break
        if token.type == "table_open":
            in_table = not rows
        elif token.type == "table_close":
            in_table = False
        elif in_table and token.type == "tr_open":
            rows.append([])
        elif in_table and token.type == "inline":
            rows[-1].append("".join(child.content for child in token.children).strip())
        elif token.type == "fence" and token.info.strip() == "json":
            blocks.append(token.content)
    if not rows:
        raise ValueError(f"no table under '{HEADING}'")
    return rows, blocks


def example_problem(example, kind, schema, blocks):
    """Why the example cell is not a value of its option, or None."""
    if example == SEE_BELOW and kind in ("array", "object"):
        return None if blocks else "there is no JSON block below"
    value = example
    if schema.get("enum") is None and kind != "string":
        try:
            value = json.loads(example)
        except json.JSONDecodeError:
            return f"'{example}' is not JSON"
    error = next(Draft202012Validator(schema).iter_errors(value), None)
    return error and error.message


def differences(readme, schemas):
    """What disagrees between the README text and {prefix: schema}."""
    (header, *rows), blocks = reference(readme)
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
        want_kind, want_default, schema = expected[option]
        if kind != want_kind:
            problems.append(f"{option}: type is '{want_kind}', the README says '{kind}'")
        if default != want_default:
            problems.append(f"{option}: default is '{want_default}', the README says '{default}'")
        if not meaning or not example:
            problems.append(f"{option}: needs a meaning and an example")
        if example and (problem := example_problem(example, want_kind, schema, blocks)):
            problems.append(f"{option}: example: {problem}")
    for number, block in enumerate(blocks, 1):
        value = json.loads(block)
        if not any(Draft202012Validator(schema).is_valid(value) for schema in schemas.values()):
            problems.append(f"JSON block {number}: does not satisfy any schema")
    problems += [f"{option}: no description in the schema"
                 for option, (_, _, schema) in expected.items()
                 if not schema.get("description", "").strip()]
    problems += [f"{option}: missing from the README" for option in sorted(set(expected) - listed)]
    return problems


def main():
    schemas = {
        prefix(path.parent.name): json.loads(path.read_text())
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
