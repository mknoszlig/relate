#!/usr/bin/env python3
"""The one reader of the dev-tools table (ADR-1052).

`[workspace.metadata.dev-tools]` in the root Cargo.toml declares every
external tool a local gate or a CI lane installs or requires. Installers,
workflow steps and `scripts/verify-local.sh` read it through this script and
keep no second literal.

  dev_tools.py get NAME [--field version|method|script|probe|hint]
  dev_tools.py list [--local]
  dev_tools.py install-line NAME
  dev_tools.py check [--all]

`check` is the `tools` gate of `make verify-local`: every `local = true`
tool must be present, and a pinned one at its pinned version. A tool whose
own gate already skips when it is absent (`absent_skips = true`) reports a
SKIP naming its install line instead of failing; a version that does not
match always fails. `--all` checks every probe-able tool, not only local
ones.
"""
import argparse
import os
import re
import shlex
import shutil
import subprocess
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FIELDS = ("version", "method", "script", "probe", "hint", "features")


def load(root=ROOT):
    """The declared table, or a SystemExit naming the missing table."""
    path = os.path.join(root, "Cargo.toml")
    with open(path, "rb") as fh:
        doc = tomllib.load(fh)
    table = doc.get("workspace", {}).get("metadata", {}).get("dev-tools")
    if not isinstance(table, dict) or not table:
        raise SystemExit(f"dev_tools: no [workspace.metadata.dev-tools] table in {path}")
    return table


def entry(table, name):
    if name not in table:
        raise SystemExit(f"dev_tools: {name!r} is not declared; declared: {', '.join(sorted(table))}. "
                         "Declare a new tool in [workspace.metadata.dev-tools] (ADR-1052)")
    return table[name]


def install_line(name, spec):
    method = spec["method"]
    version = spec.get("version")
    if method == "release-binary":
        return f"bash {spec['script']}"
    if method == "cargo-install":
        features = f" --features {spec['features']}" if "features" in spec else ""
        return f"cargo install {name} --version {version} --locked{features}"
    if method == "pipx-run":
        return f"pipx run {name}=={version}"
    if method == "runner":
        return spec.get("hint", "provided by the runner image")
    raise SystemExit(f"dev_tools: {name}: unknown method {method!r}")


def probe_output(spec):
    """(present, output): run the probe, or (None, '') for a tool with none."""
    probe = spec.get("probe")
    if not probe:
        return None, ""
    argv = shlex.split(probe)
    if argv[0] == "python3":  # the interpreter running this script, so the probe sees its modules
        argv[0] = sys.executable
    if shutil.which(argv[0]) is None:
        return False, ""
    run = subprocess.run(argv, capture_output=True, text=True, timeout=60, check=False)
    return run.returncode == 0, run.stdout + run.stderr


def has_version(output, version):
    pattern = r"(?<![\d.])v?" + re.escape(version) + r"(?![\d.])"
    return re.search(pattern, output) is not None


def check_tool(name, spec):
    """('ok'|'skip'|'fail', message) for one declared tool."""
    present, out = probe_output(spec)
    if present is None:
        return "ok", "declared (no probe: installed on demand)"
    line = install_line(name, spec)
    if not present:
        status = "skip" if spec.get("absent_skips") else "fail"
        return status, f"not found; install: {line}"
    version = spec.get("version")
    if version and not has_version(out, version):
        got = out.strip().splitlines()[0] if out.strip() else "no output"
        return "fail", f"want {version}, found {got!r}; install: {line}"
    return "ok", f"present{' at ' + version if version else ''}"


def cmd_check(table, every):
    failed = 0
    for name in sorted(table):
        spec = table[name]
        if not every and not spec.get("local"):
            continue
        status, msg = check_tool(name, spec)
        print(f"{status.upper():<4}  {name:<20} {msg}")
        failed += status == "fail"
    if failed:
        print("dev-tools: a required tool is missing or at the wrong version. The table is "
              "[workspace.metadata.dev-tools] in Cargo.toml (ADR-1052); install the tool with the "
              "line above, never edit the table to match a machine.", file=sys.stderr)
    return 1 if failed else 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=ROOT, help="repository root (tests)")
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("get")
    g.add_argument("name")
    g.add_argument("--field", default="version", choices=FIELDS)
    ls = sub.add_parser("list")
    ls.add_argument("--local", action="store_true")
    il = sub.add_parser("install-line")
    il.add_argument("name")
    ck = sub.add_parser("check")
    ck.add_argument("--all", action="store_true")
    args = ap.parse_args(argv)
    table = load(args.root)
    if args.cmd == "get":
        spec = entry(table, args.name)
        if args.field not in spec:
            raise SystemExit(f"dev_tools: {args.name} declares no {args.field!r} (method {spec['method']})")
        print(spec[args.field])
        return 0
    if args.cmd == "list":
        for name in sorted(table):
            if not args.local or table[name].get("local"):
                print(name)
        return 0
    if args.cmd == "install-line":
        print(install_line(args.name, entry(table, args.name)))
        return 0
    return cmd_check(table, args.all)


if __name__ == "__main__":
    sys.exit(main())
