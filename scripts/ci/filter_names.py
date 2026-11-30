"""Fail when a nextest filter names a test that no longer exists (#2589).

A gated target's `-E` filter that names a deleted test still passes: nextest
just runs the rest. The recipe then claims coverage it no longer has. This
check reads every `test(NAME)` and `test(=NAME)` in the Makefile's filters and
the workflows' `filter:` lines and looks for a matching `fn` in the Rust
source. It reads source rather than `cargo nextest list`, so it needs no build.

Regex filters (`test(/.../)`) are skipped: a pattern matching nothing says
nothing about one particular test.

Usage: filter_names.py [ROOT]
"""
import re
import sys
from pathlib import Path

# A nextest test() predicate. Its argument runs to the closing parenthesis,
# which a plain or exact test name never contains.
TEST_PREDICATE = re.compile(r"\btest\(([^)]*)\)")
FUNCTION = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
SOURCE_DIRECTORIES = ("src", "tests", "benches")
WORKFLOW_FILTER = re.compile(r"^\s*filter:\s*(.+)$")


def filter_expressions(root):
    """Yield (where, expression) for every nextest filter the gates run."""
    makefile = root / "Makefile"
    for number, line in enumerate(makefile.read_text().splitlines(), 1):
        for expression in re.findall(r"-E\s+'([^']*)'", line):
            yield f"Makefile:{number}", expression
    for workflow in sorted((root / ".github/workflows").glob("*.yml")):
        for number, line in enumerate(workflow.read_text().splitlines(), 1):
            match = WORKFLOW_FILTER.match(line)
            if match:
                yield f"{workflow.relative_to(root)}:{number}", match.group(1)


def named_tests(expression):
    """The (exact, name) pairs an expression names; regex predicates are skipped."""
    for argument in TEST_PREDICATE.findall(expression):
        argument = argument.strip()
        if argument.startswith("/"):
            continue
        if argument.startswith("="):
            yield True, argument[1:]
        elif argument.startswith("~"):
            yield False, argument[1:]
        else:
            yield False, argument


def module_path(root, path):
    """The module segments a source file contributes to its tests' names."""
    relative = path.relative_to(root)
    parts = list(relative.with_suffix("").parts)
    if parts[-1] in ("mod", "lib", "main"):
        parts.pop()
    if parts[0] == "src":
        parts = parts[1:]
        if parts[:1] == ["bin"]:
            parts = parts[2:]
    else:
        # tests/NAME.rs is binary NAME; tests/NAME/MODULE.rs is MODULE in it.
        parts = parts[2:]
    return parts


def source_index(root):
    """Map each function name to the module paths of the files defining it."""
    index = {}
    for directory in SOURCE_DIRECTORIES:
        for path in sorted((root / directory).rglob("*.rs")):
            modules = module_path(root, path)
            for name in FUNCTION.findall(path.read_text(errors="replace")):
                index.setdefault(name, []).append(modules)
    return index


def exists(index, exact, name):
    """Whether some test in the source could match test(=name) or test(name)."""
    *modules, function = name.split("::")
    if not exact:
        # nextest matches a substring of the full name; the source can only
        # tell us functions, so match the name's last segment against them.
        return any(function in candidate for candidate in index) if function else True
    # An inline `mod tests` adds a segment the file path doesn't carry, and
    # a tests.rs file carries one; compare both without it.
    modules = [segment for segment in modules if segment != "tests"]
    for file_modules in index.get(function, []):
        file_modules = [segment for segment in file_modules if segment != "tests"]
        if modules[:len(file_modules)] == file_modules:
            return True
    return False


def stale_names(root):
    """(where, predicate) for every named test the source doesn't define."""
    index = source_index(root)
    stale = []
    for where, expression in filter_expressions(root):
        for exact, name in named_tests(expression):
            if not exists(index, exact, name):
                stale.append((where, f"test({'=' if exact else ''}{name})"))
    return stale


def main(argv):
    root = Path(argv[1]) if len(argv) > 1 else Path(__file__).resolve().parents[2]
    stale = stale_names(root)
    for where, predicate in stale:
        print(f"{where}: {predicate} names no test in the source", file=sys.stderr)
    return 1 if stale else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
