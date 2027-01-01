#!/usr/bin/env python3
"""Run the recorded programs on one or more CPythons, and compare.

The suite's expected values are CPython 3.13's, recorded in the repository.
This runs the whole programs among them on another CPython and reports where
its answer is not the one recorded: what a new version changed, found by
running it. A weekly workflow does so for every version from 3.13 to the
next pre-release (.github/workflows/cpython.yml); locally:

    just cpython-check                     # every python3.X on the PATH
    just cpython-check python3.14 /path/to/python3.15

The programs are found in the fixtures, so adding one there adds it here:

- tests/fixtures/runtime/<name>_checks.py, appended to examples/<name>.py (or
  the main.py of the project examples/<name>/): each `runtime_check_*`
  function answers 1, and each `runtime_check_negative_*` one 0;
- tests/fixtures/runtime/<name>.stdout, .stderr, and .stdin: examples/<name>.py
  run with the arguments and the exit status in commands.json;
- tests/fixtures/re/runtime_patterns.py and its .out.

The programs importing `js` need a browser, and are left to that gate.

A version whose answer differs has its own output recorded beside 3.13's with
the version in its name (runtime_patterns.3.14.out); a run is compared with
the newest one recorded up to its own version. What Waspy does not answer yet
is listed in tests/fixtures/cpython_differences.json, and only a difference
that is not there is news.

Exits with 1 when a version in that file's "stable" list (the targets that
are not previews) differs at all, or when a version could not be checked.
Differences on any other version are reported and do not fail.
"""

import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUNTIME = ROOT / "tests/fixtures/runtime"
PATTERNS = ROOT / "tests/fixtures/re/runtime_patterns.py"
DIFFERENCES = ROOT / "tests/fixtures/cpython_differences.json"
BOARD = ROOT / "docs/src/_data/modules.json"
TIMEOUT = 120

# Calls each check in a program's own module, one line of output each.
CALL_CHECKS = """
import main
for _name in sorted(vars(main)):
    if _name.startswith("runtime_check_"):
        print(_name, getattr(main, _name)())
"""


class Unusable(Exception):
    """An interpreter that could not be run."""


def version_of(python):
    """The `3.X` an interpreter is, and its full version."""
    code = "import sys; print('%d.%d' % sys.version_info[:2], sys.version.split()[0])"
    try:
        out = subprocess.run(
            [python, "-c", code], capture_output=True, text=True, timeout=TIMEOUT, check=True
        ).stdout.split()
    except (OSError, subprocess.SubprocessError) as error:
        raise Unusable(f"{python} could not be run: {error}") from error
    return out[0], out[1]


def minor(version):
    return int(version.split(".")[1])


def recorded(path, version):
    """The output recorded for `version`: its own, or the newest before it."""
    best, name = -1, path
    for other in path.parent.glob(f"{path.stem}.3.*{path.suffix}"):
        found = re.fullmatch(re.escape(path.stem) + r"\.3\.(\d+)" + re.escape(path.suffix), other.name)
        if found and best < int(found[1]) <= minor(version):
            best, name = int(found[1]), other
    return name.read_text(encoding="utf-8")


def run(python, args, cwd, stdin=""):
    """A program's output as one text: what it wrote, and its exit status."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("PYTHON")}
    env["PYTHONIOENCODING"] = "utf-8"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    try:
        done = subprocess.run(
            [python, *args],
            cwd=cwd,
            env=env,
            input=stdin,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        return report("", "", f"still running after {TIMEOUT} seconds")
    return report(done.stdout, done.stderr, done.returncode)


def report(stdout, stderr, code):
    return f"{stdout}--- stderr\n{stderr}--- exit {code}\n"


def programs(version, scratch):
    """Every recorded program: its name, how to run it, and what it answers."""
    for checks in sorted(RUNTIME.glob("*_checks.py")):
        name = checks.name.removesuffix("_checks.py")
        source = ROOT / "examples" / f"{name}.py"
        project = ROOT / "examples" / name
        directory = scratch / name
        directory.mkdir()
        if not source.exists():
            source = project / "main.py"
            for file in project.glob("*.py"):
                shutil.copy(file, directory)
        text = source.read_text(encoding="utf-8") + checks.read_text(encoding="utf-8")
        (directory / "main.py").write_text(text, encoding="utf-8")
        (directory / "call_checks.py").write_text(CALL_CHECKS, encoding="utf-8")
        names = sorted(re.findall(r"^def (runtime_check_\w+)\(", checks.read_text("utf-8"), re.M))
        want = "".join(f"{n} {int(not n.startswith('runtime_check_negative_'))}\n" for n in names)
        yield name, ["call_checks.py"], directory, "", report(want, "", 0)

    commands = json.loads((RUNTIME / "commands.json").read_text(encoding="utf-8"))
    for name, command in commands.items():
        want = report(
            recorded(RUNTIME / f"{name}.stdout", version),
            recorded(RUNTIME / f"{name}.stderr", version),
            command["exit"],
        )
        args = [str(ROOT / "examples" / f"{name}.py"), *command["args"]]
        stdin = (RUNTIME / f"{name}.stdin").read_text(encoding="utf-8")
        yield name, args, scratch, stdin, want

    want = report(recorded(PATTERNS.with_suffix(".out"), version), "", 0)
    yield PATTERNS.stem, ["-W", "ignore", str(PATTERNS)], scratch, "", want


def difference(want, got):
    """The lines that differ: `-` as recorded, `+` as this CPython has it."""
    lines = difflib.unified_diff(want.splitlines(), got.splitlines(), lineterm="", n=0)
    return [line for line in list(lines)[2:] if not line.startswith("@@")]


def known_differences():
    """The differences on record, each checked to name an open board item."""
    data = json.loads(DIFFERENCES.read_text(encoding="utf-8"))
    status = {}

    def items(node):
        if isinstance(node, dict):
            if "status" in node and "name" in node:
                status[node["name"]] = node["status"]
            for value in node.values():
                items(value)
        elif isinstance(node, list):
            for value in node:
                items(value)

    items(json.loads(BOARD.read_text(encoding="utf-8")))
    for entry in data["differences"]:
        if entry["item"] not in status:
            sys.exit(f"{DIFFERENCES.name}: no board feature is named {entry['item']!r}")
        if status[entry["item"]] == "done":
            sys.exit(
                f"{DIFFERENCES.name}: {entry['item']!r} is done on the board. Record the "
                "version's output beside 3.13's and remove the entry"
            )
    return data["stable"], data["differences"]


def check(python, stable, known):
    """Check one interpreter: whether it passes, and its part of the report."""
    version, full = version_of(python)
    held = version in stable
    out = [f"## CPython {full}", ""]
    new = 0
    count = 0
    with tempfile.TemporaryDirectory(prefix="waspy-cpython-") as scratch:
        for name, args, cwd, stdin, want in programs(version, Path(scratch)):
            count += 1
            lines = difference(want, run(python, args, cwd, stdin))
            entries = [
                e for e in known if e["program"] == name and minor(e["since"]) <= minor(version)
            ]
            expected = [line for e in entries for line in e["lines"]]
            if sorted(lines) == sorted(expected):
                out += [f"- {name}: known, \"{e['item']}\"" for e in entries]
                continue
            new += 1
            out += [f"### {name}", ""]
            if expected:
                out += ["Not the difference on record, which was:", "", "```diff", *expected, "```", ""]
            if lines:
                out += ["`-` is the output on record, `+` is this CPython's:", "", "```diff"]
                out += lines[:200]
                if len(lines) > 200:
                    out.append(f"... and {len(lines) - 200} lines more")
                out += ["```", ""]
            else:
                out += ["It now answers as recorded.", ""]
    told = "no new difference" if new == 0 else f"{new} with a new difference"
    out.insert(2, f"{count} programs, {told}.")
    out.insert(3, "")
    if os.environ.get("GITHUB_ACTIONS") and new:
        level = "error" if held else "warning"
        print(f"::{level}::CPython {full}: {new} of {count} recorded programs answer differently")
    return not (held and new), "\n".join(out).rstrip() + "\n"


def main():
    pythons = sys.argv[1:]
    if not pythons:
        pythons = [p for n in range(13, 30) if (p := shutil.which(f"python3.{n}"))]
    if not pythons:
        sys.exit("no python3.13 or later on the PATH: name an interpreter")
    stable, known = known_differences()
    passed = True
    for python in pythons:
        try:
            ok, text = check(python, stable, known)
        except Unusable as error:
            ok, text = False, f"## {python}\n\n{error}\n"
        passed = passed and ok
        print(text)
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a", encoding="utf-8") as file:
                file.write(text + "\n")
    sys.exit(0 if passed else 1)


if __name__ == "__main__":
    main()
