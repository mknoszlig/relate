#!/usr/bin/env python3
"""The dev-tools table (ADR-1052): the reader, the tools gate, and the rule
that a declared tool's version has one home.

The drift scan reads every installer, workflow, action, script and makefile
and fails a literal version of a declared tool anywhere but the table.
"""
import glob
import os
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPTS = os.path.dirname(HERE)
ROOT = os.path.dirname(SCRIPTS)
sys.path.insert(0, SCRIPTS)

import dev_tools  # noqa: E402

RULE = ("a declared tool's version lives in [workspace.metadata.dev-tools] only (ADR-1052). "
        "Fix: read it with `python3 scripts/dev_tools.py get NAME`; never pin it here. "
        "Escalate to the maintainers instead of adding an exemption.")


def scanned_files():
    pats = [".github/workflows/*.yml", ".github/actions/*/action.yml", "scripts/*.sh",
            "scripts/*.py", "scripts/lib/*.sh", "Makefile", "mk/*.mk"]
    skip = {os.path.join(ROOT, "scripts", "dev_tools.py")}
    for pat in pats:
        for path in sorted(glob.glob(os.path.join(ROOT, pat))):
            if path not in skip:
                yield path


def literal_pins(name, spec):
    """Lines that pin a declared, versioned tool by a literal."""
    version = spec["version"]
    ver = r"(?<![\d.])v?" + re.escape(version) + r"(?![\d.])"
    env = name.upper().replace("-", "_").removeprefix("CARGO_") + r"_?VERSION"
    shapes = [
        re.compile(re.escape(name) + r"[^\n]{0,40}?" + ver),
        re.compile(r"\b(?:CARGO_)?" + env + r"\b\s*[:=]\s*[\"']?" + ver),
    ]
    for path in scanned_files():
        with open(path, encoding="utf-8") as fh:
            for no, line in enumerate(fh, 1):
                if line.lstrip().startswith("#"):
                    continue
                if any(p.search(line) for p in shapes):
                    yield f"{os.path.relpath(path, ROOT)}:{no}: {line.strip()}"


class Table(unittest.TestCase):
    def test_every_entry_is_well_formed(self):
        table = dev_tools.load()
        for name, spec in table.items():
            self.assertIn(spec.get("method"), ("release-binary", "cargo-install", "pipx-run", "runner"), name)
            if spec["method"] == "runner":
                self.assertNotIn("version", spec, f"{name}: a runner-provided tool carries no version")
            else:
                self.assertRegex(spec["version"], r"^\d+(\.\d+)*$", name)
            if spec["method"] == "release-binary":
                self.assertTrue(os.path.isfile(os.path.join(ROOT, spec["script"])), f"{name}: {spec['script']}")

    def test_installers_read_the_table(self):
        table = dev_tools.load()
        for name, spec in table.items():
            if spec["method"] != "release-binary":
                continue
            text = open(os.path.join(ROOT, spec["script"]), encoding="utf-8").read()
            self.assertIn(f"dev_tools.py\" get {name})", text, f"{spec['script']} must read {name} from the table. {RULE}")

    def test_every_installer_script_is_declared(self):
        table = dev_tools.load()
        declared = {s["script"] for s in table.values() if "script" in s}
        for path in glob.glob(os.path.join(ROOT, "scripts", "install-*.sh")):
            text = open(path, encoding="utf-8").read()
            if re.search(r"^\w*VERSION=", text, re.M) or "dev_tools.py" in text:
                self.assertIn(os.path.relpath(path, ROOT), declared,
                              f"{path} pins or reads a tool version but no table entry names it as `script`. {RULE}")

    def test_no_second_literal_of_a_declared_version(self):
        offenders = []
        for name, spec in dev_tools.load().items():
            if "version" in spec:
                offenders += [f"{name}: {hit}" for hit in literal_pins(name, spec)]
        self.assertEqual(offenders, [], "\n" + RULE + "\n" + "\n".join(offenders))

    def test_declared_cargo_installs_read_the_table(self):
        table = dev_tools.load()
        for path in scanned_files():
            for no, line in enumerate(open(path, encoding="utf-8"), 1):
                m = re.search(r"cargo(?:\s+\+\w+)?\s+install\s+(?:--locked\s+)?([\w-]+)", line)
                if not m or line.lstrip().startswith("#") or m.group(1) not in table:
                    continue
                var = m.group(1).upper().replace("-", "_") + "_VERSION"
                self.assertTrue("dev_tools.py" in line or "--print-cargo-ndk-version" in line
                                or "$" + var in line or "${" + var + "}" in line,
                                f"{path}:{no}: `cargo install {m.group(1)}` needs its version from the table. {RULE}")


class Reader(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def root(self, body):
        with open(os.path.join(self.tmp.name, "Cargo.toml"), "w", encoding="utf-8") as fh:
            fh.write("[workspace.metadata.dev-tools]\n" + textwrap.dedent(body))
        return self.tmp.name

    def run_cli(self, root, *args):
        return subprocess.run([sys.executable, os.path.join(SCRIPTS, "dev_tools.py"), "--root", root, *args],
                              capture_output=True, text=True, check=False)

    def test_get_reads_version_and_fields(self):
        root = self.root('foo = { version = "1.2.3", method = "cargo-install" }\n')
        self.assertEqual(self.run_cli(root, "get", "foo").stdout, "1.2.3\n")
        self.assertEqual(self.run_cli(root, "get", "foo", "--field", "method").stdout, "cargo-install\n")
        self.assertEqual(self.run_cli(root, "install-line", "foo").stdout.strip(),
                         "cargo install foo --version 1.2.3 --locked")
        feat = self.root('bar = { version = "1.0.0", method = "cargo-install", features = "cli" }\n')
        self.assertEqual(self.run_cli(feat, "install-line", "bar").stdout.strip(),
                         "cargo install bar --version 1.0.0 --locked --features cli")

    def test_unknown_tool_and_missing_field_fail_with_the_rule(self):
        root = self.root('foo = { method = "runner" }\n')
        unknown = self.run_cli(root, "get", "bar")
        self.assertNotEqual(unknown.returncode, 0)
        self.assertIn("Declare a new tool in [workspace.metadata.dev-tools]", unknown.stderr)
        self.assertNotEqual(self.run_cli(root, "get", "foo").returncode, 0)

    def test_missing_table_fails(self):
        with open(os.path.join(self.tmp.name, "Cargo.toml"), "w", encoding="utf-8") as fh:
            fh.write("[workspace]\n")
        self.assertNotEqual(self.run_cli(self.tmp.name, "get", "foo").returncode, 0)

    def test_check_fails_on_absent_and_on_wrong_version_and_skips_where_declared(self):
        shim = os.path.join(self.tmp.name, "fake-tool")
        with open(shim, "w", encoding="utf-8") as fh:
            fh.write("#!/bin/sh\necho fake-tool 1.0.0\n")
        os.chmod(shim, 0o755)
        env_probe = f"{shim} --version"
        ok = self.root(f'a = {{ version = "1.0.0", method = "cargo-install", local = true, probe = "{env_probe}" }}\n')
        self.assertEqual(self.run_cli(ok, "check").returncode, 0)
        wrong = self.root(f'a = {{ version = "2.0.0", method = "cargo-install", local = true, probe = "{env_probe}" }}\n')
        res = self.run_cli(wrong, "check")
        self.assertEqual(res.returncode, 1)
        self.assertIn("want 2.0.0", res.stdout)
        self.assertIn("cargo install a --version 2.0.0 --locked", res.stdout)
        absent = self.root('a = { version = "1.0.0", method = "cargo-install", local = true, probe = "no-such-tool-xyz --version" }\n')
        res = self.run_cli(absent, "check")
        self.assertEqual(res.returncode, 1)
        self.assertIn("not found", res.stdout)
        skip = self.root('a = { version = "1.0.0", method = "cargo-install", local = true, absent_skips = true, probe = "no-such-tool-xyz --version" }\n')
        res = self.run_cli(skip, "check")
        self.assertEqual(res.returncode, 0)
        self.assertIn("SKIP", res.stdout)
        non_local = self.root('a = { version = "1.0.0", method = "cargo-install", probe = "no-such-tool-xyz --version" }\n')
        self.assertEqual(self.run_cli(non_local, "check").returncode, 0)
        self.assertEqual(self.run_cli(non_local, "check", "--all").returncode, 1)

    def test_version_match_is_not_a_substring(self):
        self.assertTrue(dev_tools.has_version("tool 0.9.151 (abc)", "0.9.151"))
        self.assertFalse(dev_tools.has_version("tool 10.9.1512", "0.9.151"))
        self.assertFalse(dev_tools.has_version("tool 0.9.1510", "0.9.151"))


if __name__ == "__main__":
    unittest.main()
