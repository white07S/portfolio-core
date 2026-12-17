"""Check the example manifest against the configuration schemas.

A crate with settings commits `rust/crates/<name>/config-schema.json`, which its own test keeps
equal to the types it reads. The schema is the only place an option's type, default and meaning are
written. The example manifest is one JSON object holding an example of every option: the options of
`<name>-engine`, `<name>-file`, `<name>-http` and `<name>-nats` are under the key `<name>`. A crate
in `SECTIONS` has a schema whose properties are manifest sections, which are keys of their own.
Every section must satisfy its schema, every option must appear in it, and every option needs a
description in its schema, at the key or at the definition the key refers to.

The published documents are checked too. A JSON block is an example of settings: its keys are
manifest sections or, in the README of a crate with a schema, keys of that crate's section. The
keys it writes replace those of the manifest's section, which must then satisfy the schema.
`NOT_SETTINGS` names the blocks that show another format. Tables must link to the schema unless
the original design lists an option whose entire row is checked against the schema below.
"""

import json
from pathlib import Path
import sys

from jsonschema import Draft202012Validator
from markdown_it import MarkdownIt

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = "docs/guides/example-manifest.json"
# Crates whose schema names the manifest sections itself.
SECTIONS = {"accounting-file", "connector-client", "node-app"}
DOCUMENTS = ("README.md", "CHANGELOG.md", "docs/**/*.md", "rust/crates/*/README.md")
# {document: a key only its blocks of another format have}
NOT_SETTINGS = {
    "rust/crates/approval-http/README.md": "request_id",  # the body of an approval request
    "rust/crates/operator-http/README.md": "command_id",  # the body of an operator command
    "rust/crates/backtest/README.md": "sources",  # the manifest of a data set
    "rust/crates/contracts/README.md": "occurred_at_ms",  # an event envelope
}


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
    if "oneOf" in schema:
        # Externally tagged alternatives, e.g. a secret reference selects one string key.
        variants = []
        for variant in schema["oneOf"]:
            key, = variant["required"]
            variants.append(f"{{{key}: {type_name(variant['properties'][key])}}}")
        return "one of " + ", ".join(variants)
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


def present(value, parts):
    """Whether the value holds the option; `name[]` looks into every element of an array."""
    name, rest = parts[0].removesuffix("[]"), parts[1:]
    if not isinstance(value, dict) or name not in value:
        return False
    if not rest:
        return True
    below = value[name] if parts[0].endswith("[]") else [value[name]]
    return isinstance(below, list) and any(present(item, rest) for item in below)


def errors(manifest, name, schema, written):
    """Where the section `name`, with `written` in place of its keys, does not satisfy its schema."""
    if name:
        section = manifest.get(name, {}) | written
    else:
        section = {key: manifest[key] for key in schema["properties"] if key in manifest} | written
    for error in Draft202012Validator(schema).iter_errors(section):
        at = ".".join(map(str, [*([name] if name else []), *error.absolute_path]))
        yield f"{at}: {error.message}"


def example_problems(path, text, manifest, schemas):
    """What is wrong with a JSON block that stands for settings in the document at `path`."""
    parts = path.split("/")
    own = prefix(parts[2]) if parts[:2] == ["rust", "crates"] else None
    # A block may show one member of an object, without the braces.
    if text.lstrip().startswith('"'):
        text = "{" + text + "}"
    try:
        value = json.loads(text)
    except json.JSONDecodeError as error:
        return [f"not JSON: {error}"]
    if not isinstance(value, dict):
        return ["not an object"]
    if NOT_SETTINGS.get(path) in value:
        return []
    sections = {key: name for name, schema in schemas.items()
                for key in ([name] if name else schema["properties"])}
    if own and own in schemas and not value.keys() <= sections.keys():
        value = {own: value}
    problems, written = [], {}
    for key, below in value.items():
        if key not in sections:
            problems.append(f"{key}: no schema has this section")
        elif sections[key] == "":
            written.setdefault("", {})[key] = below
        elif isinstance(below, dict):
            written[key] = below
        else:
            problems.append(f"{key}: not an object")
    for name, keys in written.items():
        problems += errors(manifest, name, schemas[name], keys)
    return problems


def matches_design_row(tokens, index, key, option):
    """The book design predates the setting. Check all four cells against its schema."""
    kind, default, schema = option
    cells = []
    for token in tokens[index:]:
        if token.type == "tr_close":
            break
        if token.type == "inline":
            cells.append(token.content)
    meaning = schema.get("description", "").replace("\n", " ")
    return cells == [f"`{key}`", kind, meaning, f"`{default}`"]


def document_problems(path, text, manifest, schemas):
    """The settings examples that do not satisfy their schema, and the tables of options."""
    # A name without a dot, such as `session`, is also an ordinary word of the documents.
    known = {key: value for name, schema in schemas.items()
             for key, value in options(schema, name).items() if "." in key}
    tokens = MarkdownIt("commonmark").enable("table").parse(text)
    problems = []
    for index, token in enumerate(tokens):
        if token.type == "fence" and token.info.split(",")[0].strip() == "json":
            problems += [f"{path}:{token.map[0] + 1}: {problem}" for problem in
                         example_problems(path, token.content, manifest, schemas)]
        elif token.type == "tr_open":
            first = tokens[index + 2]  # the inline token of the row's first cell
            for child in first.children or []:
                key = child.content
                if child.type != "code_inline":
                    continue
                at = f"{path}:{token.map[0] + 1}: {key}"
                if path == "docs/design/book-gaps.md" and key == "strategy.registrations[].record":
                    if key not in known or not matches_design_row(tokens, index, key, known[key]):
                        problems.append(f"{at}: design row differs from the schema")
                elif key in known:
                    problems.append(f"{at}: a table of options; link its schema instead")
    return problems


def differences(manifest, schemas):
    """What disagrees between the manifest and {prefix: schema}."""
    problems, known = [], set()
    for name, schema in sorted(schemas.items()):
        keys = {name} if name else set(schema["properties"])
        known |= keys
        if keys & set(manifest):
            problems += errors(manifest, name, schema, {})
        for option, (_, _, value) in options(schema, name).items():
            if not present(manifest, option.split(".")):
                problems.append(f"{option}: no example in the manifest")
            if not value.get("description", "").strip():
                problems.append(f"{option}: no description in the schema")
    problems += [f"{key}: no schema has this section" for key in sorted(set(manifest) - known)]
    return problems


def load(paths):
    """{prefix: schema}. The schemas of the `SECTIONS` crates are one: their sections are all keys
    of the manifest, so their `properties`, `$defs` and `required` are merged and a definition
    that differs between them raises. Every other keyword is the first schema's. Any other prefix
    is the section of one crate: two schemas for it raise."""
    schemas = {}
    for path in paths:
        schema = json.loads(path.read_text())
        key = prefix(path.parent.name)
        if key not in schemas:
            schemas[key] = schema
            continue
        if key != "":
            raise ValueError(f"{path}: another crate has the section {key}")
        held = schemas[key]
        for part in ("properties", "$defs"):
            for name, value in schema.get(part, {}).items():
                if held.setdefault(part, {}).setdefault(name, value) != value:
                    raise ValueError(f"{path}: {name} is defined differently by another crate")
        held["required"] = sorted({*held.get("required", []), *schema.get("required", [])})
    return schemas


def main():
    schemas = load(sorted(ROOT.glob("rust/crates/*/config-schema.json")))
    if not schemas:
        raise ValueError("no configuration schema found")
    manifest = json.loads((ROOT / MANIFEST).read_text())
    problems = differences(manifest, schemas)
    for path in sorted(path for pattern in DOCUMENTS for path in ROOT.glob(pattern)):
        problems += document_problems(path.relative_to(ROOT).as_posix(), path.read_text(),
                                      manifest, schemas)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        sys.exit(1)
    print("The example manifest and the documents agree with the schemas.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError) as error:
        print(f"configuration reference check failed: {error}", file=sys.stderr)
        sys.exit(1)
