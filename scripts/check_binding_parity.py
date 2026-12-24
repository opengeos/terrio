"""Check ``docs/parity.md`` against the names each binding actually exports.

Usage: python scripts/check_binding_parity.py [--root DIR] [--list]

The crosswalk in ``docs/parity.md`` lists, per operation, the names that expose it in core,
Python, JavaScript and R. This script checks the module-level names of the Python, JS and R
columns against the exports each binding really has. The core column (Rust module paths) and the
object methods, which the table writes as ``Class.method``, are not checked.

- **Python:** the ``__all__`` list of ``python/python/terrio/__init__.py`` (with the names added
  after it, ``NetcdfWriter`` and ``partition``).
- **JavaScript:** the ``#[wasm_bindgen]`` exports of ``js/src/*.rs``, their ``js_name`` when the
  attribute sets one, at the module level only (impl methods are not exports).
- **R:** the ``export()`` entries of ``r/NAMESPACE``.

A name the crosswalk lists that a binding does not export is an error, and so is an export that
the crosswalk does not list, except for the names in the allow-list below: the error classes, the
JS worker internals and the other names the crosswalk deliberately leaves out, as the tracking
issue #2272 says. A pull request that adds an export without adding it to the crosswalk fails
here, which is how the crosswalk stays current: add the row (or extend a cell) in the same pull
request. Needs Python 3.11 or later.
"""

from __future__ import annotations

import ast
import pathlib
import re
import sys


def python_exports(root: pathlib.Path) -> set[str]:
    """The module-level names the ``terrio`` Python package exports."""
    source = (root / "python" / "python" / "terrio" / "__init__.py").read_text()
    tree = ast.parse(source)
    names: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign) and any(isinstance(t, ast.Name) and t.id == "__all__" for t in node.targets):
            if isinstance(node.value, (ast.List, ast.Tuple)):
                names = {elt.value for elt in node.value.elts if isinstance(elt, ast.Constant)}
    names |= {"NetcdfWriter", "partition"}
    return names


def r_exports(root: pathlib.Path) -> set[str]:
    """The names ``r/NAMESPACE`` exports."""
    text = (root / "r" / "NAMESPACE").read_text()
    return set(re.findall(r"^export\(([^)]+)\)", text, re.MULTILINE))


def js_exports(root: pathlib.Path) -> set[str]:
    """The module-level ``#[wasm_bindgen]`` exports of ``js/src``.

    A small Rust lexer walks every file, skipping comments, strings (``"..."``, ``b"..."``,
    ``c"..."``, ``r#"..."#``), char literals and lifetimes, and counting braces, so that only the
    attributes at the module level (not impl methods) count. The exported name is the attribute's
    ``js_name`` when it has one, else the name of the ``pub fn``, ``pub struct`` or ``pub type``
    the attribute precedes.
    """
    out: set[str] = set()
    for file in sorted((root / "js" / "src").glob("*.rs")):
        text = file.read_text()
        i, n = 0, len(text)
        depth = 0
        while i < n:
            c = text[i]
            if c == "/" and i + 1 < n and text[i + 1] == "/":
                j = text.find("\n", i)
                i = n if j < 0 else j + 1
                continue
            if c == "/" and i + 1 < n and text[i + 1] == "*":
                j = text.find("*/", i + 2)
                i = n if j < 0 else j + 2
                continue
            if c == "r" and i + 1 < n and text[i + 1] == '"':
                k, hashes = i + 2, 0
                while k < n and text[k] == "#":
                    hashes += 1
                    k += 1
                end = text.find('"' + "#" * hashes, k)
                i = n if end < 0 else end + 1 + hashes
                continue
            if c in ("b", "c") and i + 1 < n and text[i + 1] == '"':
                i += 1
                c = text[i]
            if c == '"':
                j = i + 1
                while j < n:
                    if text[j] == "\\":
                        j += 2
                        continue
                    if text[j] == '"':
                        break
                    j += 1
                i = j + 1
                continue
            if c == "'":
                if i + 1 < n and (text[i + 1].isalnum() or text[i + 1] == "_"):
                    if i + 2 < n and text[i + 2] == "'":
                        i += 3  # a char literal 'x'
                        continue
                    j = i + 1  # a lifetime 'a, 'static, '_
                    while j < n and (text[j].isalnum() or text[j] == "_"):
                        j += 1
                    i = j
                    continue
                j = i + 1  # a char literal with an escape or a space
                while j < n:
                    if text[j] == "\\":
                        j += 2
                        continue
                    if text[j] == "'":
                        break
                    j += 1
                i = j + 1
                continue
            if c == "{":
                depth += 1
                i += 1
                continue
            if c == "}":
                depth -= 1
                i += 1
                continue
            if text.startswith("#[wasm_bindgen", i):
                j = i + len("#[wasm_bindgen")
                brackets = 1
                while j < n and brackets > 0:
                    if text[j] == "[":
                        brackets += 1
                    elif text[j] == "]":
                        brackets -= 1
                    j += 1
                attribute = text[i:j]
                js_name = re.search(r"js_name\s*=\s*(\w+)", attribute)
                # The item may follow after doc comments and other attributes (`#[cfg(...)]`).
                k = j
                while True:
                    k = re.match(r"\s*", text[k:]).end() + k
                    if text.startswith("///", k) or text.startswith("//!", k):
                        end = text.find("\n", k)
                        k = n if end < 0 else end + 1
                        continue
                    if text.startswith("#[", k):
                        b, depth_b = k, 0
                        while b < n:
                            if text[b] == "[":
                                depth_b += 1
                            elif text[b] == "]":
                                depth_b -= 1
                                if depth_b == 0:
                                    b += 1
                                    break
                            b += 1
                        k = b
                        continue
                    break
                function = re.match(r"(?:pub\s+)?(?:async\s+)?fn\s+(\w+)", text[k:])
                item = re.match(r"(?:pub\s+)?(?:struct|type)\s+(\w+)", text[k:])
                if (function or item) and depth == 0:
                    name = (function or item).group(1)
                    out.add(js_name.group(1) if js_name else name)
                i = j
                continue
            i += 1
    return out


# The exports the crosswalk deliberately leaves out (see docs/parity.md and #2272): the Python
# error classes, the JS worker internals and the warnings handle.
ALLOWED_UNLISTED = {
    "Python": {
        "CancelledError",
        "CRSError",
        "InternalError",
        "InvalidArgumentError",
        "InvalidDataError",
        "NotFoundError",
        "ResourceLimitError",
        "TerrioError",
        "TerrioIOError",
        "UnsupportedError",
    },
    "JS": {"takeWarnings", "__terrio_start_worker", "start"},
    "R": {
        # An S3 method of the base generic, registered with S3method, not export().
        "aperm",
    },
}


def cell_names(cell: str) -> set[str]:
    """The module-level names a crosswalk cell lists. Backticks are stripped; ``none``, bracketed
    workarounds (``[...]``), parenthetical notes (as in ``none (a workaround)``, which carry no
    name) and ``Class.method`` names (object methods) are left out."""
    if "(" in cell or "[" in cell:
        return set()
    names: set[str] = set()
    for part in re.split(r",\s*|;\s*", cell.replace("`", "")):
        part = part.strip()
        if not part or part.lower() == "none" or "." in part:
            continue
        names.add(part)
    return names


def crosswalk_names(markdown: str, column: int) -> set[str]:
    """The names of one binding's column of the crosswalk tables (the tables inside ``<details>``
    blocks of ``docs/parity.md``, not the naming table or the decision lists)."""
    names: set[str] = set()
    in_details = False
    for line in markdown.splitlines():
        if line.startswith("<details>"):
            in_details = True
            continue
        if line.startswith("</details>"):
            in_details = False
            continue
        if not in_details or not line.startswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if len(cells) != 5 or cells[0] == "Operation" or all(cell in ("", "---") for cell in cells):
            continue
        names |= cell_names(cells[column])
    return names


def check(root: pathlib.Path, list_names: bool) -> int:
    bindings = {"Python": python_exports(root), "JS": js_exports(root), "R": r_exports(root)}
    markdown = (root / "docs" / "parity.md").read_text()
    failures, notes = [], []
    for binding, column in [("Python", 2), ("JS", 3), ("R", 4)]:
        expected = crosswalk_names(markdown, column)
        missing = sorted(expected - bindings[binding])
        unlisted = sorted(bindings[binding] - expected - ALLOWED_UNLISTED[binding])
        for name in missing:
            failures.append(f"{binding}: the crosswalk lists {name}, which {binding} does not export")
        for name in unlisted:
            failures.append(f"{binding}: {name} is exported but not in the crosswalk (add it to docs/parity.md)")
        if list_names:
            notes.append(f"{binding}: {len(expected)} names in the crosswalk, {len(bindings[binding])} exported")
            if unlisted:
                notes.append(f"{binding} unlisted exports: {', '.join(unlisted)}")
    for note in notes:
        print(note)
    for failure in failures:
        print(failure)
    if failures:
        print(f"{len(failures)} parity difference(s); update docs/parity.md")
        return 1
    print("docs/parity.md matches the exports of Python, JS and R")
    return 0


def main() -> int:
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    root = pathlib.Path(args[0]) if args else pathlib.Path(__file__).resolve().parent.parent
    return check(root, "--list" in sys.argv)


if __name__ == "__main__":
    sys.exit(main())
