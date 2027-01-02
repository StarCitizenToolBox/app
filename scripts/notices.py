"""Writes THIRD_PARTY_NOTICES.txt: whose work is in the program, and on what terms.

    python3 scripts/notices.py            # writes it
    python3 scripts/notices.py --check    # only looks whether there is a text for everything

package.py runs it for what users get, so the file isn't in the repository. It
fails if a library has no text: put one into `notices/<repository>.txt`.

Needs Cargo and the crates it has fetched; nothing else is installed or
downloaded. What is linked comes from `cargo tree`, without build and test
dependencies and macros; the texts come from the sources of the crates, as
`cargo metadata` names them. A crate that forgot its text gets that of another
crate of the same repository, or `notices/<repository>.txt`, taken from there
by hand. What is in no crate is listed in TAKEN.
"""
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TEXTS = ROOT / "scripts/notices"
TARGET = ROOT / "THIRD_PARTY_NOTICES.txt"
PROGRAMS = ["sctoolbox", "sctoolbox-web-window"]
SYSTEMS = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]

# What, from where, and the files with its terms.
TAKEN = [
    ("Mister Download Manager (the download engine, changed: see vendor/mdm)",
     "https://github.com/anefzaoui/misterdownloadmanager", ["vendor/mdm/LICENSE"]),
    ("PsychoScript (runs the plugins' JavaScript, changed: see vendor/psychoscript)",
     "https://github.com/anomalyco/psychoscript", ["vendor/psychoscript/LICENSE"]),
    ("EasyList and EasyPrivacy by the EasyList authors (the advertisers and trackers that web pages don't get to)",
     "https://easylist.to", ["scripts/notices/easylist.txt"]),
    ("Star Citizen SDK (the schemas of the game's telemetry)",
     "https://github.com/cig-oss/starcitizen-sdk", ["crates/telemetry/sdk/NOTICE", "crates/telemetry/sdk/LICENSE"]),
    ("Source Han Sans CN Regular, the font of the interface",
     "https://github.com/adobe-fonts/source-han-sans", ["scripts/notices/source-han-sans.txt"]),
    ("Icons: outlines from Font Awesome Free 7.2.0",
     "https://fontawesome.com", ["scripts/notices/font-awesome.txt"]),
    ("Icons: outlines from Fabric MDL2 Assets 4.46 and Segoe Fluent Icons 1.34, as in fluent_ui",
     "https://www.microsoft.com/typography/fonts/", ["scripts/notices/microsoft-icons.txt"]),
    ("fluent_ui 4.17.0, the look of whose controls the interface follows",
     "https://github.com/bdlukaa/fluent_ui", ["scripts/notices/fluent-ui.txt"]),
]

# Crates that don't say where they are from.
HOMES = dict.fromkeys(["cranelift-assembler-x64", "wasmtime-internal-core"], "https://github.com/bytecodealliance/wasmtime")

NAME = re.compile(r"^(un)?licen[sc]es?([-_. ].*)?$|^(copying|copyright|notice|ofl|font_notice|third[-_]party.*)([-_.].*)?$", re.I)
CODE = re.compile(r"\.(rs|py|c|h|js|ts|json|toml|sh|ya?ml|html|hbs|tmpl|png|svg)$", re.I)
NOT_LINKED = {"tests", "test", "examples", "example", "benches", "target", "node_modules", "fuzz", "docs", ".git"}
LINE = "=" * 76


def cargo(*arguments):
    run = subprocess.run(["cargo", *arguments, "--offline"], cwd=ROOT, capture_output=True, text=True, encoding="utf-8")
    if run.returncode:
        sys.exit(f"cargo {' '.join(arguments)}\n{run.stderr}")
    return run.stdout


def linked():
    """The packages in the programs on any system, but for our own."""
    found = {}
    for system in SYSTEMS:
        programs = [part for program in PROGRAMS for part in ("-p", program)]
        tree = cargo("tree", *programs, "-e", "normal,no-proc-macro", "--target", system, "--prefix", "none", "--format", "{p}")
        names = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
        metadata = json.loads(cargo("metadata", "--format-version", "1", "--filter-platform", system))
        own = set(metadata["workspace_members"])
        for package in metadata["packages"]:
            if (package["name"], "v" + package["version"]) in names and package["id"] not in own:
                found[package["id"]] = package
    vendored = str(ROOT / "vendor")
    found = [package for package in found.values() if not package["manifest_path"].startswith(vendored)]
    return sorted(found, key=lambda package: (package["name"], package["version"], package["source"] or ""))


def texts_of(package):
    """The files with its terms: its own, and those of the repository around it."""
    folder = Path(package["manifest_path"]).parent
    files = []
    for path, folders, names in os.walk(folder):
        folders[:] = sorted(set(folders) - NOT_LINKED)
        files += [Path(path, name) for name in sorted(names) if NAME.match(name) and not CODE.search(name)]
    # From a repository, or from a copy of one that the patches in Cargo.toml point to.
    if (package["source"] or "git+").startswith("git+"):
        for above in folder.parents:
            files += [file for file in sorted(above.iterdir()) if file.is_file() and NAME.match(file.name) and not CODE.search(file.name)]
            if (above / ".git").exists() or (above / ".cargo-ok").exists():
                break
    if package.get("license_file"):
        files.append(folder / package["license_file"])
    return list(dict.fromkeys(clean(file.read_text("utf-8", "replace")) for file in files if file.is_file()))


def clean(text):
    lines = [line.rstrip() for line in text.replace("\r\n", "\n").replace("\f", "\n").lstrip("\ufeff").split("\n")]
    return "\n".join(lines).strip("\n")


def same(text):
    """Two texts that only break their lines differently are one."""
    return " ".join(text.split())


def name_of(package):
    return f"{package['name']} {package['version']}"


def repository(package):
    return (package["repository"] or HOMES.get(package["name"], "")).removesuffix("/").removesuffix(".git").split("/tree/")[0].lower()


def collect(packages):
    """`(texts, where borrowed from)` for each package."""
    texts = {package["id"]: texts_of(package) for package in packages}
    borrowed = {}
    for package in packages:
        if texts[package["id"]]:
            continue
        siblings = [other for other in packages if other["id"] not in borrowed and texts[other["id"]]
                    and repository(package) and repository(other) == repository(package) and other["license"] == package["license"]]
        if siblings:
            texts[package["id"]] = texts[siblings[0]["id"]]
            borrowed[package["id"]] = name_of(siblings[0])
            continue
        by_hand = TEXTS / f"{repository(package).rsplit('/')[-1]}.txt"
        if by_hand.exists():
            texts[package["id"]] = [clean(by_hand.read_text("utf-8"))]
            borrowed[package["id"]] = by_hand.relative_to(ROOT).as_posix()
    return texts, borrowed


def main():
    packages = linked()
    texts, borrowed = collect(packages)
    without = [package for package in packages if not texts[package["id"]]]

    out = ["Third-party notices of SCToolBox\n\nThe program contains the work of others. This file says whose, and on what\n"
           "terms. Written by scripts/notices.py; changes belong there."]
    out.append(f"{LINE}\nPart 1: taken over into the program's source\n{LINE}")
    for what, where, files in TAKEN:
        terms = "\n\n".join(clean((ROOT / file).read_text("utf-8")) for file in files)
        out.append(f"{what}\n{where}\n\n{terms}\n\n{'-' * 76}")
    out.append(f"{LINE}\nPart 2: libraries\n{LINE}")
    about = lambda package: f"{name_of(package)}: {package['license'] or 'see its text'}. {package['repository'] or ''}".rstrip()
    out.append("\n".join(map(about, packages)))
    if without:
        out.append("Without a text of its terms in its source:\n" + "\n".join(map(name_of, without)))
    groups = {}
    for package in packages:
        for text in texts[package["id"]]:
            groups.setdefault(same(text), (text, []))[1].append(name_of(package))
    out.append(f"{LINE}\nPart 3: the terms of the libraries\n{LINE}")
    for text, names in groups.values():
        out.append(f"{', '.join(names)}:\n\n{text}\n\n{'-' * 76}")
    written = "\n\n".join(out) + "\n"

    print(f"{len(packages)} libraries, {len(groups)} different texts, {len(written.encode()) // 1024} KB")
    for package in packages:
        if package["id"] in borrowed:
            print(f"  {name_of(package)}: no text of its own; from {borrowed[package['id']]}")
    for package in without:
        print(f"  {name_of(package)} ({package['license']}): NO TEXT. {package['repository']}")
    if without:
        sys.exit("Put the missing texts into scripts/notices/<repository>.txt")
    if "--check" not in sys.argv:
        TARGET.write_text(written, "utf-8", newline="\n")


main()
