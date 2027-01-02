"""Brings the lists of advertisers and trackers up to date.

    python3 scripts/filters.py

They are in the repository, as what users get is made from it alone. Commit
what this changes; the tests of sctoolbox-web-window tell whether the sites it
is for are still let through.
"""
import sys
import urllib.request
from pathlib import Path

FOLDER = Path(__file__).resolve().parent.parent / "crates/web-window/filters"
LISTS = ["easylist", "easyprivacy"]


def main():
    for name in LISTS:
        # Python's own name is turned away.
        request = urllib.request.Request(f"https://easylist.to/easylist/{name}.txt", headers={"User-Agent": "filter-list-update"})
        with urllib.request.urlopen(request, timeout=60) as answer:
            text = answer.read().decode("utf-8")
        if not text.startswith("[Adblock Plus") or text.count("\n") < 10_000:
            sys.exit(f"{name} isn't a whole list")
        (FOLDER / f"{name}.txt").write_text(text, "utf-8", newline="\n")
        print(name, next(line for line in text.splitlines() if line.startswith("! Last modified")))


if __name__ == "__main__":
    main()
