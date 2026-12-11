"""Check the example manifest against the configuration schemas.

A crate with settings commits `rust/crates/<name>/config-schema.json`, which its own test keeps
equal to the types it reads. The schema is the only place an option's type, default and meaning are
written. The example manifest is one JSON object holding an example of every option: the options of
`<name>-engine`, `<name>-file`, `<name>-http` and `<name>-nats` are under the key `<name>`. A crate
in `SECTIONS` has a schema whose properties are manifest sections, which are keys of their own.
Every section must satisfy its schema, every option must appear in it, and every option needs a
description in its schema, at the key or at the definition the key refers to.
"""

import json
from pathlib import Path
import sys

from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = "docs/guides/example-manifest.json"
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


def present(value, parts):
    """Whether the value holds the option; `name[]` looks into every element of an array."""
    name, rest = parts[0].removesuffix("[]"), parts[1:]
    if not isinstance(value, dict) or name not in value:
        return False
    if not rest:
        return True
    below = value[name] if parts[0].endswith("[]") else [value[name]]
    return isinstance(below, list) and any(present(item, rest) for item in below)


def differences(manifest, schemas):
    """What disagrees between the manifest and {prefix: schema}."""
    problems, known = [], set()
    for name, schema in sorted(schemas.items()):
        if name:
            keys = {name}
            section = manifest.get(name)
        else:
            keys = set(schema["properties"])
            section = {key: manifest[key] for key in keys if key in manifest}
        known |= keys
        if section is not None:
            for error in Draft202012Validator(schema).iter_errors(section):
                at = ".".join(map(str, [*([name] if name else []), *error.absolute_path]))
                problems.append(f"{at}: {error.message}")
        for option, (_, _, value) in options(schema, name).items():
            if not present(manifest, option.split(".")):
                problems.append(f"{option}: no example in the manifest")
            if not value.get("description", "").strip():
                problems.append(f"{option}: no description in the schema")
    problems += [f"{key}: no schema has this section" for key in sorted(set(manifest) - known)]
    return problems


def main():
    schemas = {
        prefix(path.parent.name): json.loads(path.read_text())
        for path in sorted(ROOT.glob("rust/crates/*/config-schema.json"))
    }
    if not schemas:
        raise ValueError("no configuration schema found")
    problems = differences(json.loads((ROOT / MANIFEST).read_text()), schemas)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        sys.exit(1)
    print("The example manifest agrees with the schemas.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError) as error:
        print(f"configuration reference check failed: {error}", file=sys.stderr)
        sys.exit(1)
