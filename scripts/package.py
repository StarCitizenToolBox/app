"""Makes what users get out of a built program.

    python3 scripts/package.py <program> --to <folder> (--plugins <folder> | --no-plugins) [--release]

On Windows: the folder `windows`, and from it the portable .zip, the installer
and the Store's package. On Linux: a .tar.gz. And SHA256SUMS.txt over them.

`--plugins` is what `node scripts/bundle.mjs` of the plugins repository made
from preinstalled.json. `--release` is for what users get: it stops where a
build to try may lack something.

Needs Python 3.11 and Cargo, and on Windows the Windows SDK and Inno Setup 6.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path
from xml.sax.saxutils import escape

import fetch

ROOT = Path(__file__).resolve().parent.parent
SOURCES = ROOT / "packaging"
WINDOWS_PROGRAM = "SCToolBox.exe"
# The one with web pages, built beside the program and looked for there by it.
WEB = "sctoolbox-web"
TEXTS = {
    "LICENSE.txt": "LICENSE",
    "THIRD_PARTY_NOTICES.txt": "THIRD_PARTY_NOTICES.txt",
    "starcitizen-sdk/LICENSE": "crates/telemetry/sdk/LICENSE",
    "starcitizen-sdk/NOTICE": "crates/telemetry/sdk/NOTICE",
}
# Visual C++'s own, which not every Windows has or has in order.
RUNTIME = re.compile(r"(msvcp|vcruntime|concrt|vccorlib|vcomp|vcamp)\d+(_\w+)?\.dll")
# Names that Windows itself resolves.
API_SET = re.compile(r"(api|ext)-ms-.*\.dll")


def version():
    return tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["workspace"]["package"]["version"]


def numbers(text):
    """`4.1.0-beta.2` as Windows writes it. The Store wants the last to be 0."""
    return f"{text.partition('-')[0]}.0"


def imports(data):
    """The libraries a Windows program or library can't start without."""
    header = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[header:header + 4] != b"PE\0\0":
        raise ValueError("not a Windows program")
    count, size = struct.unpack_from("<H", data, header + 6)[0], struct.unpack_from("<H", data, header + 20)[0]
    optional = header + 24
    if struct.unpack_from("<H", data, optional)[0] != 0x20B:
        raise ValueError("not for 64 bits")
    sections = [struct.unpack_from("<IIII", data, optional + size + 40 * i + 8) for i in range(count)]

    def at(address):
        for virtual, start, length, offset in sections:
            if start <= address < start + max(virtual, length):
                return address - start + offset
        raise ValueError("an address outside of the file")

    table = struct.unpack_from("<I", data, optional + 112 + 8)[0]
    names = []
    while table:
        name = struct.unpack_from("<I", data, at(table) + 12)[0]
        if not name:
            break
        start = at(name)
        names.append(data[start:data.index(b"\0", start)].decode("ascii").lower())
        table += 20
    return names


def add_runtime(folder, own, system, also=()):
    """Copies what of Visual C++ the programs in the folder need, what that
    needs, and what is in `also`. `own` are folders to take it from, `system`
    tells what every Windows has."""
    waiting = [path for path in folder.iterdir() if path.suffix.lower() in (".exe", ".dll")]
    have = {path.name.lower() for path in waiting}
    needs = [("The program", name) for name in also]
    while needs or waiting:
        if waiting:
            program = waiting.pop()
            needs += [(program.name, name) for name in imports(program.read_bytes())]
        while needs:
            by, name = needs.pop()
            if name in have or API_SET.fullmatch(name):
                continue
            if RUNTIME.fullmatch(name):
                found = next((place / name for place in own if (place / name).is_file()), None)
                if not found:
                    sys.exit(f"{by} needs {name}, which is in none of: {', '.join(map(str, own))}")
                waiting.append(Path(shutil.copy(found, folder / name)))
                have.add(name)
            elif not system(name):
                sys.exit(f"{by} needs {name}, which Windows doesn't have")


def app_runtime(to):
    """Where ONNX Runtime asks for the libraries of Store apps: out of the
    Windows SDK."""
    sdk = Path(os.environ.get("ProgramFiles(x86)", "")) / "Microsoft SDKs/Windows Kits/10/ExtensionSDKs"
    package = sdk / "Microsoft.VCLibs/14.0/Appx/Retail/x64/Microsoft.VCLibs.x64.14.00.appx"
    to.mkdir(parents=True, exist_ok=True)
    if package.is_file():
        with zipfile.ZipFile(package) as archive:
            for name in archive.namelist():
                if RUNTIME.fullmatch(name.lower()):
                    (to / name.lower()).write_bytes(archive.read(name))
    return to


def preinstalled(system):
    """What preinstalled.json names for this system, as bundle.mjs fetches it."""
    plugins = json.loads((ROOT / "preinstalled.json").read_text("utf-8"))["plugins"]
    return [entry["id"] for entry in plugins if system in entry.get("platforms", [system])]


def add_plugins(source, folder, wanted):
    """Exactly those that preinstalled.json names."""
    found = {path.name for path in source.glob("*.sctplug")}
    if found != {f"{name}.sctplug" for name in wanted}:
        sys.exit(f"{source} has {sorted(found)}, preinstalled.json names {wanted}")
    folder.mkdir(parents=True)
    for name in sorted(found):
        shutil.copy(source / name, folder / name)


def add_texts(folder):
    for name, source in TEXTS.items():
        (folder / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / source, folder / name)


def sdk_tool(name):
    """The newest of the Windows SDK."""
    kits = Path(os.environ.get("ProgramFiles(x86)", "")) / "Windows Kits/10/bin"
    found = sorted(kits.glob(f"10.*/x64/{name}"), key=lambda path: [int(part) for part in path.parts[-3].split(".")])
    if not found:
        sys.exit(f"{name} of the Windows SDK isn't in {kits}")
    return found[-1]


def run(*command, **options):
    print("+", *command, flush=True)
    subprocess.run([str(part) for part in command], check=True, **options)


def manifest(store, number):
    """AppxManifest.xml, filled in."""
    values = {key: escape(value, {'"': "&quot;"}) for key, value in store.items() if isinstance(value, str)}
    values |= {"version": number, "program": WINDOWS_PROGRAM}
    values["resources"] = "".join(f'<Resource Language="{escape(name)}" />' for name in store["languages"])
    rights = ["runFullTrust"] + ["allowElevation"] * store["allow_elevation"]
    values["capabilities"] = '<Capability Name="internetClient" />' + "".join(
        f'<rescap:Capability Name="{name}" />' for name in rights)
    text = (SOURCES / "windows/AppxManifest.xml").read_text("utf-8")
    return re.sub(r"\{(\w+)\}", lambda match: values[match[1]], text)


def msix(folder, work, target, number):
    store = tomllib.loads((SOURCES / "windows/store.toml").read_text("utf-8"))
    shutil.copytree(folder, work)
    shutil.copytree(SOURCES / "windows/images", work / "images")
    (work / "AppxManifest.xml").write_text(manifest(store, number), "utf-8")
    # The list of the pictures' sizes. Without it the taskbar shows none.
    settings = work.with_suffix(".xml")
    makepri = sdk_tool("makepri.exe")
    run(makepri, "createconfig", "/cf", settings, "/dq", store["languages"][0], "/o")
    # It would spread them over packages for each language and size.
    settings.write_bytes(re.sub(rb"<packaging>.*?</packaging>", b"", settings.read_bytes(), flags=re.S))
    run(makepri, "new", "/pr", work, "/cf", settings, "/mn", work / "AppxManifest.xml", "/of", work / "resources.pri", "/o")
    if spread := [path.name for path in work.glob("resources.*.pri")]:
        sys.exit(f"makepri split the pictures: {spread}")
    run(sdk_tool("makeappx.exe"), "pack", "/d", work, "/p", target, "/o")


def setup(folder, work, to, text, number):
    """The installer. Its name is the one v3 looks for in a release."""
    for name in ("ChineseSimplified.isl", "ChineseTraditional.isl"):
        fetch.to(name, work)
    places = [shutil.which("iscc"), Path(os.environ.get("ProgramFiles(x86)", "")) / "Inno Setup 6/ISCC.exe"]
    compiler = next((place for place in places if place and Path(place).is_file()), None)
    if not compiler:
        sys.exit("Inno Setup 6 isn't installed")
    run(compiler, "/Q", f"/DVersion={text}", f"/DNumbers={number}", f"/DFolder={folder}", f"/DLanguages={work}",
        f"/O{to}", SOURCES / "windows/setup.iss")
    return to / f"V{text}_SETUP.exe"


def zipped(folder, target):
    with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for path in sorted(folder.rglob("*")):
            if path.is_file():
                archive.write(path, Path(target.stem) / path.relative_to(folder))
    return target


def windows_folder(program, folder, plugins, wanted, own, system):
    """The folder of all three Windows editions."""
    folder.mkdir(parents=True)
    shutil.copy(program, folder / WINDOWS_PROGRAM)
    shutil.copy(program.with_name(f"{WEB}.exe"), folder)
    fetch.to("DirectML.dll", folder)
    # No file names it. v3 brought it along after reports of systems without.
    add_runtime(folder, own, system, also=["msvcp140_app.dll"])
    add_texts(folder / "licenses")
    if plugins:
        add_plugins(plugins, folder / "plugins", wanted)


def windows(program, to, plugins, wanted):
    text, number = version(), numbers(version())
    folder, work = to / "windows", to / "work"
    library = Path(os.environ["SystemRoot"]) / "System32"
    windows_folder(program, folder, plugins, wanted, [library, app_runtime(work / "vclibs")],
                   lambda name: (library / name).is_file())
    store = to / f"SCToolBox_{text}_store.msix"
    msix(folder, work / "msix", store, number)
    made = [zipped(folder, to / f"SCToolBox_{text}_windows_x64.zip"), setup(folder, work / "setup", to, text, number), store]
    shutil.rmtree(work)
    return made


def linux(program, to, plugins, wanted):
    """To be unpacked anywhere, or over /usr/local."""
    name = f"SCToolBox_{version()}_linux_x64"
    folder = to / name
    (folder / "bin").mkdir(parents=True)
    for source, name_there in ((program, "sctoolbox"), (program.with_name(WEB), WEB)):
        shutil.copy(source, folder / "bin" / name_there)
        (folder / "bin" / name_there).chmod(0o755)
    (folder / "share/applications").mkdir(parents=True)
    shutil.copy(SOURCES / "linux/org.scbox.toolbox.desktop", folder / "share/applications")
    for icon in (SOURCES / "linux/icons/hicolor").glob("*/apps/*.png"):
        place = folder / "share/icons/hicolor" / icon.parent.parent.name / "apps"
        place.mkdir(parents=True)
        shutil.copy(icon, place / "org.scbox.toolbox.png")
    add_texts(folder / "share/doc/sctoolbox")
    if plugins:
        add_plugins(plugins, folder / "share/sctoolbox/plugins", wanted)
    archive = to / f"{name}.tar.gz"

    def nobody(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = "root"
        return entry

    with tarfile.open(archive, "w:gz") as files:
        files.add(folder, name, filter=nobody)
    shutil.rmtree(folder)
    return [archive]


def missing(plugins):
    """What stands against giving this build to users."""
    reasons = []
    if not plugins:
        reasons.append("it lacks the plugins of preinstalled.json")
    if not json.loads((ROOT / "crates/plugins/keys.json").read_text("utf-8")):
        reasons.append("crates/plugins/keys.json has no keys, so it takes no plugin at all")
    if "-" in version():
        reasons.append(f"{version()} is no final version")
    return reasons


def main():
    options = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    options.add_argument("program", type=Path)
    options.add_argument("--to", type=Path, required=True)
    plugins = options.add_mutually_exclusive_group(required=True)
    plugins.add_argument("--plugins", type=Path)
    plugins.add_argument("--no-plugins", action="store_true")
    options.add_argument("--release", action="store_true")
    options = options.parse_args()
    for reason in missing(options.plugins):
        print(f"::{'error' if options.release else 'warning'}::Not for users: {reason}.", flush=True)
    if options.release and missing(options.plugins):
        sys.exit(1)
    to = options.to.resolve()
    if to.exists() and any(to.iterdir()):
        sys.exit(f"{to} isn't empty")
    to.mkdir(parents=True, exist_ok=True)
    # Of the crates for all systems, of which a build fetches only its own.
    subprocess.run(["cargo", "fetch", "--locked"], cwd=ROOT, check=True)
    subprocess.run([sys.executable, ROOT / "scripts/notices.py"], check=True)
    wanted = preinstalled("windows" if sys.platform == "win32" else "linux")
    made = (windows if sys.platform == "win32" else linux)(options.program, to, options.plugins, wanted)
    sums = [f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in made]
    (to / "SHA256SUMS.txt").write_text("".join(sums), "utf-8", newline="\n")
    print("".join(sums), end="")


if __name__ == "__main__":
    main()
