"""The checks a change has to pass, and what failed in short.

    python3 scripts/checks.py clippy [crate..]
    python3 scripts/checks.py test [crate..]

Clippy goes crate by crate: each has to build with only the features it asks
for. The tests are built all at once: one by one, the features of what they
share differ, and the same crates are built up to five times.

Goes on after a failure. At the end it lists what ran, and of what failed the
lines that matter; on GitHub that is also the page of the run.
"""
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FEATURES = {"sctoolbox-plugins": ["--features", "sctoolbox-plugins/testing"]}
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


def features(crates):
    return [part for crate in crates for part in FEATURES.get(crate, [])]


def programs(output):
    """`(name, whether it passed, seconds)` of each program with tests."""
    found, name = [], None
    for line in output.splitlines():
        running = re.match(r"\s+Running (?:unittests )?(\S+) \(.*?([^/\\]+)-[0-9a-f]+(?:\.exe)?\)$", line)
        doc = re.match(r"\s+Doc-tests (\S+)$", line)
        if running or doc:
            if name:
                found.append((name, False, 0))
            name = f"{running[2]} ({running[1]})".replace("\\", "/") if running else f"{doc[1]} (documentation)"
        elif name and (result := re.match(r"test result: (\w+)\. (\d+) passed; (\d+) failed; .* finished in ([\d.]+)s$", line)):
            if result[2] != "0" or result[3] != "0":
                found.append((name, result[1] == "ok", float(result[4])))
            name = None
    # One that ended without a result has crashed.
    return found + [(name, False, 0)] * bool(name)


def run(arguments):
    command = ["cargo", *arguments]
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
    if len(sys.argv) < 2 or sys.argv[1] not in ("clippy", "test"):
        sys.exit(__doc__)
    what, chosen, results = sys.argv[1], sys.argv[2:] or crates(), []
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if what == "clippy":
        for crate in chosen:
            arguments = ["clippy", "--locked", "-p", crate, "--all-targets", *features([crate]), "--", "-D", "warnings"]
            results.append((crate, *run(arguments)))
        rows = [result[:3] for result in results]
    else:
        arguments = [*(part for crate in chosen for part in ("-p", crate)), *features(chosen)]
        built = run(["test", "--locked", "--no-run", *arguments])
        results, rows = [("build", *built)], [("build", *built[:2])]
        if built[0]:
            results.append(("tests", *run(["test", "--locked", "--no-fail-fast", *arguments])))
            rows += programs(results[-1][-1])
    report = [f"### {what}, {sys.platform}", "", "| | | Seconds |", "|---|---|---|"]
    report += [f"| {name} | {'passed' if good else '**failed**'} | {took:.0f} |" for name, good, took in rows]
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
