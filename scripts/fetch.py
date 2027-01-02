"""What the builds need and isn't on every computer, each named by its hash.

    python3 scripts/fetch.py protoc <folder>     # prints PROTOC=<path>

A download that fails is tried again from the same place. Nothing that differs
from its hash is kept.
"""
import hashlib
import io
import sys
import time
import urllib.request
import zipfile
from pathlib import Path

PROTOC = "https://github.com/protocolbuffers/protobuf/releases/download/v37.1/protoc-37.1-"
INNO = "https://raw.githubusercontent.com/jrsoftware/issrc/cfdf48923178df4b4f040e038b423aa555a61ffc/Files/Languages/Unofficial/"
FILES = {
    "protoc-linux": (PROTOC + "linux-x86_64.zip", "46f17ec11a31c78aee697c1e588924b8a3c85d72ffbd10690f6b617a331e4bd8"),
    "protoc-windows": (PROTOC + "win64.zip", "45c8ba4bd45cee831504da9a1bd410e5c50e3a48bf658553de5586071e7640c0"),
    # An empty one, as v3 has: ONNX Runtime asks for it and isn't to get the system's.
    "DirectML.dll": ("https://github.com/StarCitizenToolBox/Empty_DirectMLdll/releases/download/Empty_v1/DirectML.dll",
                     "07766ef81f0057764dcfe9a0eb8f383bfe0420ea3bd35248ac5e1a1ffe3ebe0c"),
    # Inno Setup's own installer leaves these out. Of its version 6.7.1.
    "ChineseSimplified.isl": (INNO + "ChineseSimplified.isl", "7d544b9bb1d142cfa11f2e5d3cc8abe2e55f8e066c5124e3772675aa236e1278"),
    "ChineseTraditional.isl": (INNO + "ChineseTraditional.isl", "ab22b0ebf82969d1c9a7208e0e9f60e5119c0c95b9dacc00eb8e5582c7d3c604"),
}


def content(name):
    url, expected = FILES[name]
    for attempt in range(4):
        try:
            with urllib.request.urlopen(url, timeout=60) as answer:
                data = answer.read()
            break
        except OSError as error:
            if attempt == 3:
                sys.exit(f"{url}: {error}")
            time.sleep(5 * 3**attempt)
    found = hashlib.sha256(data).hexdigest()
    if found != expected:
        sys.exit(f"{url} isn't the file it was: SHA-256 {found} instead of {expected}")
    return data


def to(name, folder):
    path = Path(folder) / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content(name))
    return path


def protoc(folder):
    windows = sys.platform == "win32"
    with zipfile.ZipFile(io.BytesIO(content("protoc-windows" if windows else "protoc-linux"))) as archive:
        path = Path(archive.extract("bin/protoc.exe" if windows else "bin/protoc", folder)).resolve()
    path.chmod(0o755)
    return path


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] != "protoc":
        sys.exit(__doc__)
    print(f"PROTOC={protoc(sys.argv[2])}")
