#!/usr/bin/env python3
"""Check declared app release versions against their source files (no runtime calls).

Canonical source: EdgeVector/lastdb scripts/check-app-versioning.py.
Vendor this file unchanged in app repositories; update its policy version together.
"""

import argparse
import json
from pathlib import Path
import re
import sys
import tomllib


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
        value = json.loads(path.read_text())
    elif path.suffix == ".toml":
        value = tomllib.loads(path.read_text())
    else:
        raise ValueError(f"unsupported version source: {spec['path']}")
    keys = spec["keys"]
    if not isinstance(keys, list) or not keys or any(not isinstance(k, str) for k in keys):
        raise ValueError("version source keys must be a nonempty array of strings")
    for key in keys:
        value = value[key]
    return value


def check(root):
    config = json.loads((root / "app-versioning.json").read_text())
    if config["policy_version"] != 1:
        raise ValueError("unsupported app versioning policy")
    manifest = json.loads((root / "lastdb-app.json").read_text())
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
    if not contract.read_text().strip():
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
