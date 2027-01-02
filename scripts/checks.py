"""The checks a change has to pass, crate by crate, and what failed in short.

    python3 scripts/checks.py clippy [crate..]
    python3 scripts/checks.py test [crate..]

Goes on after a failure. At the end it lists the crates, and of those that
failed the lines that matter; on GitHub that is also the page of the run.
"""
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FEATURES = {"sctoolbox-plugins": ["--features", "testing"]}
COMMANDS = {
    "clippy": lambda crate: ["clippy", "--locked", "-p", crate, "--all-targets", *FEATURES.get(crate, []), "--", "-D", "warnings"],
    "test": lambda crate: ["test", "--locked", "-p", crate, "--no-fail-fast", *FEATURES.get(crate, [])],
}
LINES = 80


def crates():
    metadata = subprocess.run(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                              cwd=ROOT, check=True, capture_output=True)
    return sorted(package["name"] for package in json.loads(metadata.stdout)["packages"])


def what_failed(output):
    """The names of failed tests, and the errors and what failed tests said."""
    names = re.findall(r"^test (.+) \.\.\. FAILED$", output, re.M)
    parts, part = [], None
    for line in output.splitlines():
        if re.fullmatch(r"---- .+ ----", line) or not part and re.match(r"error(\[\w+\])?: ", line):
            part = [line]
            parts.append(part)
        # A test's words may have empty lines, the compiler's end with one.
        elif line == "failures:" or not line and part and part[0].startswith("error"):
            part = None
        elif part:
            part.append(line)
    return names, ["\n".join(part).rstrip() for part in parts] or [output[-4000:]]


def check(what, crate):
    command = ["cargo", *COMMANDS[what](crate)]
    print(f"::group::{' '.join(command)}", flush=True)
    began, output = time.monotonic(), []
    with subprocess.Popen(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as run:
        for line in run.stdout:
            line = line.decode("utf-8", "replace").replace("\r\n", "\n")
            output.append(line)
            print(line, end="", flush=True)
    print("::endgroup::", flush=True)
    return run.returncode == 0, time.monotonic() - began, "".join(output)


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in COMMANDS:
        sys.exit(__doc__)
    what, results = sys.argv[1], []
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    for crate in sys.argv[2:] or crates():
        results.append((crate, *check(what, crate)))
    report = [f"### {what}, {sys.platform}", "", "| Crate | | Seconds |", "|---|---|---|"]
    report += [f"| {crate} | {'passed' if good else '**failed**'} | {took:.0f} |" for crate, good, took, _ in results]
    for crate, good, _, output in results:
        if good:
            continue
        names, parts = what_failed(output)
        print(f"::error title={crate}::{what} failed{': ' + ', '.join(names) if names else ''}")
        lines = "\n\n".join(parts).splitlines()
        report += ["", f"#### {crate}", *(f"- `{name}`" for name in names), "", "````text", *lines[:LINES], "````"]
        if len(lines) > LINES:
            report.append(f"{len(lines) - LINES} more lines are in the log.")
    print("\n".join(report))
    if page := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(page, "a", encoding="utf-8") as file:
            file.write("\n".join(report) + "\n")
    sys.exit(not all(good for _, good, _, _ in results))


if __name__ == "__main__":
    main()
