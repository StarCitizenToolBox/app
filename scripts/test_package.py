"""python3 -m unittest discover scripts"""
import json
import struct
import tempfile
import unittest
from pathlib import Path
from unittest import mock
from xml.etree import ElementTree

import checks
import package

STORE = {"identity": "1.A", "publisher": 'CN="X & Y"', "application": "a", "name": "n", "publisher_name": "p",
         "description": "d", "languages": ["zh-cn", "en"], "allow_elevation": False}


def program(*libraries):
    """A Windows program of nothing but its list of libraries."""
    names, table, place = b"", b"", 0x1000 + 20 * (len(libraries) + 1)
    for library in libraries:
        table += struct.pack("<IIIII", 0, 0, 0, place + len(names), 0)
        names += library.encode() + b"\0"
    section = table + bytes(20) + names
    head = b"MZ".ljust(0x3C, b"\0") + struct.pack("<I", 0x40) + b"PE\0\0"
    head += struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 240, 0)
    head += struct.pack("<H", 0x20B).ljust(112, b"\0") + struct.pack("<IIII", 0, 0, 0x1000, len(section)).ljust(128, b"\0")
    head += b".idata\0\0" + struct.pack("<IIII", len(section), 0x1000, len(section), 0x400).ljust(32, b"\0")
    return head.ljust(0x400, b"\0") + section


class Packages(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)

    def test_a_version_as_windows_writes_it(self):
        self.assertEqual(package.numbers("4.1.0-beta.2"), "4.1.0.0")
        self.assertEqual(package.numbers("4.1.3"), "4.1.3.0")

    def test_only_the_switch_asks_for_elevation(self):
        text = package.manifest(STORE, "4.0.0.0")
        root = ElementTree.fromstring(text)
        self.assertEqual(root[0].get("Publisher"), 'CN="X & Y"')
        self.assertEqual(text.count("<Resource "), 2)
        self.assertNotIn("allowElevation", text)
        self.assertIn('<rescap:Capability Name="allowElevation" />', package.manifest({**STORE, "allow_elevation": True}, "4.0.0.0"))

    def test_the_runtime_comes_along_with_what_it_needs(self):
        own, to = self.folder / "own", self.folder / "to"
        own.mkdir()
        to.mkdir()
        (to / "a.exe").write_bytes(program("KERNEL32.dll", "MSVCP140.dll", "api-ms-win-core-path-l1-1-0.dll"))
        (own / "msvcp140.dll").write_bytes(program("VCRUNTIME140_1.dll", "kernel32.dll"))
        (own / "vcruntime140_1.dll").write_bytes(program("kernel32.dll"))
        (own / "vcruntime140.dll").write_bytes(program())
        package.add_runtime(to, [own], lambda name: name == "kernel32.dll")
        self.assertEqual({path.name for path in to.iterdir()}, {"a.exe", "msvcp140.dll", "vcruntime140_1.dll"})

    def test_a_library_that_windows_lacks_is_named(self):
        (self.folder / "a.exe").write_bytes(program("other.dll"))
        with self.assertRaisesRegex(SystemExit, "a.exe needs other.dll"):
            package.add_runtime(self.folder, [], lambda _: False)
        (self.folder / "a.exe").write_bytes(program("vcruntime140.dll"))
        with self.assertRaisesRegex(SystemExit, "needs vcruntime140.dll"):
            package.add_runtime(self.folder, [], lambda _: True)

    def test_the_plugins_are_those_of_the_list(self):
        source = self.folder / "plugins"
        source.mkdir()
        (source / "a.sctplug").touch()
        with self.assertRaises(SystemExit):
            package.add_plugins(source, self.folder / "x", ["a", "b"])
        package.add_plugins(source, self.folder / "y", ["a"])
        self.assertTrue((self.folder / "y/a.sctplug").is_file())

    def test_a_plugin_for_one_system_comes_with_that_one_only(self):
        plugins = [{"id": "a"}, {"id": "b", "platforms": ["windows"]}]
        (self.folder / "preinstalled.json").write_text(json.dumps({"plugins": plugins}), "utf-8")
        with mock.patch.object(package, "ROOT", self.folder):
            self.assertEqual(package.preinstalled("windows"), ["a", "b"])
            self.assertEqual(package.preinstalled("linux"), ["a"])

    def test_nothing_unfinished_goes_to_users(self):
        with mock.patch.object(package, "version", lambda: "4.0.0-beta.1"):
            self.assertIn("4.0.0-beta.1 is no final version", package.missing(Path("plugins")))


class Checks(unittest.TestCase):
    def test_what_a_test_said(self):
        output = ("test a::b ... FAILED\ntest c ... ok\n\nfailures:\n\n---- a::b stdout ----\n\nthread 'a::b' panicked\n\nleft: 1\n"
                  "\n\nfailures:\n    a::b\n\ntest result: FAILED\n\nerror: test failed, to rerun pass `-p x`\n")
        names, parts = checks.what_failed(output)
        self.assertEqual(names, ["a::b"])
        self.assertEqual(parts[0], "---- a::b stdout ----\n\nthread 'a::b' panicked\n\nleft: 1")

    def test_what_the_compiler_said(self):
        output = "   Compiling a\nerror[E0425]: no `x`\n --> a.rs:1:1\n\nerror: could not compile `a`\n"
        self.assertEqual(checks.what_failed(output), ([], ["error[E0425]: no `x`\n --> a.rs:1:1", "error: could not compile `a`"]))

    def test_each_program_with_tests_is_listed(self):
        result = "test result: {}. {} passed; {} failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.50s"
        output = "\n".join([
            "     Running unittests src/lib.rs (target/debug/deps/a_b-0123abcd)", result.format("ok", 3, 0),
            "     Running tests\\big.rs (target\\debug\\deps\\big-0123abcd.exe)", result.format("FAILED", 0, 1),
            "     Running tests/none.rs (target/debug/deps/none-0123abcd)", result.format("ok", 0, 0),
            "     Running tests/crash.rs (target/debug/deps/crash-0123abcd)", "running 1 test",
            "   Doc-tests a_b", result.format("ok", 1, 0),
        ])
        self.assertEqual(checks.programs(output), [
            ("a_b (src/lib.rs)", True, 1.5), ("big (tests/big.rs)", False, 1.5),
            ("crash (tests/crash.rs)", False, 0), ("a_b (documentation)", True, 1.5)])

    def test_programs_with_tests_are_found_in_what_cargo_tells(self):
        folder = Path("/a/crates/b").absolute()

        def built(name, kind, source, program, test=True):
            return json.dumps({"reason": "compiler-artifact", "manifest_path": str(folder / "Cargo.toml"), "executable": program,
                               "profile": {"test": test}, "target": {"name": name, "kind": [kind], "src_path": str(folder / source)}})

        output = "\n".join([
            built("b", "lib", "src/lib.rs", "/t/b-1"), built("big", "test", "tests/big.rs", "/t/big-1"),
            built("b", "bin", "src/main.rs", "/t/b", test=False), built("b", "lib", "src/lib.rs", None),
            json.dumps({"reason": "build-finished", "success": True}), "words of something else"])
        self.assertEqual(checks.built_tests(output), [
            ("b", "unittests src/lib.rs", "/t/b-1", folder), ("big", "tests/big.rs", "/t/big-1", folder)])


if __name__ == "__main__":
    unittest.main()
