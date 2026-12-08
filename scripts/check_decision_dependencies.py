"""Classify every workspace member, then let cargo-deny check each pure graph."""

import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
WORKSPACE = ROOT / "rust"


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate policy key: {key}")
        result[key] = value
    return result


def package_names(label, names):
    if not isinstance(names, list) or not all(isinstance(name, str) and name for name in names):
        raise ValueError(f"{label} must be a list of package names")
    return names


def check_direction(policy, members):
    """Refuse a pure crate's direct edge to a crate that does not list it as a dependent.

    Only workspace members can depend on a member, so direct edges cover the whole direction.
    """
    rules = policy["dependents"]
    if not isinstance(rules, dict):
        raise ValueError("dependents must map a pure crate to the pure crates that may use it")
    pure = set(policy["pure"])
    for target, allowed in rules.items():
        unknown = ({target} | set(package_names(f"dependents of {target}", allowed))) - pure
        if unknown:
            raise ValueError(f"dependents names crates that are not pure: {sorted(unknown)}")
    for package in members:
        for dependency in package["dependencies"]:
            # Cargo reports a normal dependency's kind as null.
            allowed = rules.get(dependency["name"])
            if dependency["kind"] != "dev" and allowed is not None and package["name"] not in allowed:
                raise ValueError(f"{package['name']} must not depend on {dependency['name']}")


def pure_members(policy, metadata):
    if not isinstance(policy, dict) or set(policy) != {"pure", "adapters", "tooling", "dependents"}:
        raise ValueError("policy must contain exactly pure, adapters, tooling and dependents")
    classified = []
    for group in ("pure", "adapters", "tooling"):
        classified.extend(package_names(group, policy[group]))
    if len(classified) != len(set(classified)):
        raise ValueError("each member must be classified exactly once")
    member_ids = set(metadata["workspace_members"])
    members = {package["name"]: package for package in metadata["packages"] if package["id"] in member_ids}
    if set(members) != set(classified):
        raise ValueError(f"workspace coverage: unclassified={sorted(set(members) - set(classified))}, "
                         f"stale={sorted(set(classified) - set(members))}")
    return [members[name] for name in policy["pure"]]


def main():
    policy = json.loads((WORKSPACE / "dependency-policy.json").read_text(), object_pairs_hook=unique_object)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"], cwd=WORKSPACE,
    ))
    # Cargo-deny owns graph traversal, feature resolution and target-specific edges.
    # Do not exclude adapter packages: a pure crate reaching one must fail too.
    pure = pure_members(policy, metadata)
    check_direction(policy, pure)
    for package in pure:
        print(f"Checking pure dependency graph: {package['name']}", flush=True)
        subprocess.run([
            "cargo", "deny", "--manifest-path", package["manifest_path"],
            "--config", str(WORKSPACE / "deny.toml"), "--all-features", "--locked",
            "--exclude-dev", "check", "bans",
        ], cwd=WORKSPACE, check=True)
    print("Every workspace member is classified; direction rules and pure graphs passed.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"dependency check failed: {error}", file=sys.stderr)
        sys.exit(1)
