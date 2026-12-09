"""Refuse tracked build output and very large files, naming each path.

Checks what git tracks (the index: in a fresh checkout, the commit's tree), not the working copy.
"""

from fnmatch import fnmatchcase
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
MAX_BYTES = 5_000_000
OUTPUT_COMPONENTS = ("target*", "node_modules")
OUTPUT_FILES = ("*.o", "*.rlib", "*.rmeta")


def tracked(root):
    """Yield (path, size in bytes) for each tracked entry; a submodule has no size (None)."""
    listing = subprocess.run(
        ["git", "ls-files", "-z", "--format=%(objectsize)%x09%(path)"],
        cwd=root, check=True, capture_output=True, text=True, errors="surrogateescape",
    ).stdout
    for entry in listing.split("\0")[:-1]:
        size, path = entry.split("\t", 1)
        yield path, None if size.strip() == "-" else int(size)


def problems(files):
    for path, size in files:
        parts = path.split("/")
        if any(fnmatchcase(part, pattern) for part in parts for pattern in OUTPUT_COMPONENTS) \
                or any(fnmatchcase(parts[-1], pattern) for pattern in OUTPUT_FILES):
            yield f"build output: {path!r}"
        if size is not None and size > MAX_BYTES:
            yield f"larger than {MAX_BYTES} bytes: {path!r} ({size} bytes)"


def main(root=ROOT):
    found = list(problems(tracked(root)))
    for problem in found:
        print(problem, file=sys.stderr)
    if found:
        print("Remove these from the commit (git rm --cached <path>).", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
