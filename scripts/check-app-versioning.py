#!/usr/bin/env python3
"""Check declared app release versions against their source files (no runtime calls).

Canonical source: EdgeVector/lastdb scripts/check-app-versioning.py.
Vendor this file unchanged in app repositories; update its policy version together.
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys


def _find_python_311():
    candidates = [
        os.environ.get("PYTHON3", ""),
        shutil.which("python3.13") or "",
        shutil.which("python3.12") or "",
        shutil.which("python3.11") or "",
        "/opt/homebrew/bin/python3",
        "/opt/homebrew/bin/python3.13",
        "/opt/homebrew/bin/python3.12",
        "/opt/homebrew/bin/python3.11",
        "/usr/local/bin/python3",
        "/usr/local/bin/python3.13",
        "/usr/local/bin/python3.12",
        "/usr/local/bin/python3.11",
    ]
    seen = set()
    for candidate in candidates:
        if not candidate or candidate in seen or not Path(candidate).is_file():
            continue
        seen.add(candidate)
        try:
            probe = subprocess.run(
                [candidate, "-c", "import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
                check=False,
            )
        except OSError:
            continue
        if probe.returncode == 0:
            return candidate
    return None


def _ensure_python_311():
    if sys.version_info >= (3, 11):
        return
    if os.environ.get("_LASTDB_APP_VER_REEXEC") != "1":
        target = _find_python_311()
        if target is not None:
            env = dict(os.environ, _LASTDB_APP_VER_REEXEC="1")
            os.execve(target, [target, *sys.argv], env)
    raise SystemExit(
        f"app versioning: Python 3.11+ is required (running {sys.version.split()[0]} at {sys.executable})"
    )


SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def source_path(root, relative):
    if not isinstance(relative, str) or not relative:
        raise ValueError("source paths must be nonempty relative strings")
    path = (root / relative).resolve()
    if Path(relative).is_absolute() or not path.is_relative_to(root):
        raise ValueError(f"source path escapes repository: {relative}")
    return path


def read_source(root, spec):
    path = source_path(root, spec["path"])
    if path.suffix == ".json":
        value = json.loads(path.read_text(encoding="utf-8"))
    elif path.suffix == ".toml":
        import tomllib

        value = tomllib.loads(path.read_text(encoding="utf-8"))
    else:
        raise ValueError(f"unsupported version source: {spec['path']}")
    keys = spec["keys"]
    if not isinstance(keys, list) or not keys or any(not isinstance(k, str) for k in keys):
        raise ValueError("version source keys must be a nonempty array of strings")
    for key in keys:
        value = value[key]
    return value


def check(root):
    config = json.loads((root / "app-versioning.json").read_text(encoding="utf-8"))
    if type(config["policy_version"]) is not int or config["policy_version"] != 1:
        raise ValueError("unsupported app versioning policy")
    manifest = json.loads((root / "lastdb-app.json").read_text(encoding="utf-8"))
    version = manifest["version"]
    match = SEMVER.fullmatch(version) if isinstance(version, str) else None
    if not match:
        raise ValueError("manifest version must be valid SemVer")
    stage = config["stability"]
    if stage not in ("stable", "experimental"):
        raise ValueError("stability must be stable or experimental")
    if (int(match[1]) >= 1) != (stage == "stable"):
        raise ValueError("stable apps use major >= 1; experimental apps use major 0")
    contract = source_path(root, config["compatibility_contract"])
    if not contract.read_text(encoding="utf-8").strip():
        raise ValueError("compatibility contract must be documented")
    sources = config["version_sources"]
    if not isinstance(sources, list):
        raise ValueError("version_sources must be an array")
    for spec in sources:
        actual = read_source(root, spec)
        if actual != version:
            raise ValueError(f"{spec['path']}:{'.'.join(spec['keys'])} is {actual!r}, expected {version}")
    dependencies = manifest.get("dependencies", {})
    if not isinstance(dependencies, dict):
        raise ValueError("dependencies must map app IDs to npm-style version ranges")
    for app, requirement in dependencies.items():
        if not isinstance(app, str) or not app.strip() or not isinstance(requirement, str) or not requirement.strip():
            raise ValueError("dependency IDs and ranges must be nonempty strings")
        if requirement.strip() in ("*", "latest"):
            raise ValueError(f"{app}: declare a compatibility bound instead of {requirement}")
    print(f"app version sources aligned: {version} ({stage}); {len(sources)} additional sources")


def main():
    _ensure_python_311()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = parser.parse_args()
    try:
        check(args.root.resolve())
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"app versioning: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
