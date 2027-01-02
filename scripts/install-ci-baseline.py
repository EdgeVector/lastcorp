#!/usr/bin/env python3
"""Install a released self baseline only when its dependency contract is unchanged.

This CI-only route lets the native signed-registry resolver select dependencies
from the released parent. It is not a resolver for an unpublished candidate.
When the candidate changes its dependency map, the released self cannot
resolve it. Then the baseline installs the candidate's declared dependencies
directly (`changed_dependency_baseline`), with the same exact-plan review.
The same route applies when the registry lists no released self for the node's
app API, which is the case for the first release at a new app API.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

APP_ID = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
SHA40 = re.compile(r"^[0-9a-f]{40}$")
SHA64 = re.compile(r"^[0-9a-f]{64}$")
MAX_APPS = 64
MAX_JSON_BYTES = 8 * 1024 * 1024
MAX_REVIEW_BYTES = 256 * 1024
PREFIX = ["lastdb", "dev", "exec", "owner", "--", "lastdb"]
# Read-only catalog lookup: first attempt, then three retries with a short backoff.
LOOKUP_RETRY_DELAYS = (2, 5, 10)
TRANSIENT_HTTP = re.compile(r"\breturned (?:429|500|502|503|504)\b")
REQUEST_TO_FAILED = re.compile(r"request to \S+ failed", re.IGNORECASE)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def unique_object(pairs: list[tuple[str, object]]) -> dict:
    result: dict = {}
    for key, value in pairs:
        require(key not in result, "duplicate JSON object key")
        result[key] = value
    return result


def read_json(path: Path) -> object:
    require(path.stat().st_size <= MAX_JSON_BYTES, "native JSON exceeds the review bound")
    return json.loads(path.read_text(), object_pairs_hook=unique_object)


def read_items(path: Path) -> list:
    document = read_json(path)
    require(isinstance(document, dict) and isinstance(document.get("items"), list),
            "native CLI list output has no items")
    return document["items"]


def native_error(document: object) -> str:
    if not isinstance(document, dict) or document.get("kind") != "error":
        return "unexpected native response"
    error = document.get("error")
    if not isinstance(error, dict):
        return "invalid native error"
    message = str(error.get("message", ""))
    message = re.sub(r"https?://\S+", "[URL omitted]", message)
    message = re.sub(r"[A-Za-z0-9_-]{32,}", "[identifier omitted]", message)
    return f"{error.get('code', 'unknown')}: {message[:400]}"


def native_error_message(document: object) -> str:
    if not isinstance(document, dict) or document.get("kind") != "error":
        return ""
    error = document.get("error")
    if not isinstance(error, dict):
        return ""
    return str(error.get("message", ""))


def missing_released_self(app: str, code: int, failure: object) -> bool:
    return (code == 3 and isinstance(failure, dict) and failure.get("kind") == "error"
            and isinstance(failure.get("error"), dict)
            and failure["error"].get("code") == "not_found"
            and failure["error"].get("message", "").startswith(f"No app named '{app}' "))


def transient_lookup_failure(message: str) -> bool:
    text = message.lower()
    if TRANSIENT_HTTP.search(message) or REQUEST_TO_FAILED.search(message):
        return True
    return any(token in text for token in (
        "dns lookup failed", "dns error", "failed to lookup address",
        "name or service not known", "nodename nor servname", "no such host",
        "temporary failure in name resolution", "connection refused",
        "connect failed", "connection failed", "timed out", "timeout",
    ))


def lookup_failure_detail(stdout: Path) -> tuple[object, str]:
    try:
        failure = read_json(stdout)
    except (OSError, ValueError, KeyError):
        return None, "unexpected native response"
    return failure, native_error(failure)


def dependencies(listing: dict) -> dict[str, str]:
    value = listing.get("dependencies")
    if value is None:
        return {}
    require(isinstance(value, dict), "this baseline requires versioned dependency maps")
    require(len(value) <= MAX_APPS, "too many declared dependencies")
    for app, version_range in value.items():
        require(isinstance(app, str) and APP_ID.fullmatch(app), "invalid dependency app ID")
        require(isinstance(version_range, str) and 0 < len(version_range) <= 256,
                "invalid dependency version range")
    return value


def run_native(args: list[str], directory: Path, phase: str) -> tuple[int, Path]:
    stdout = directory / f"{phase}.stdout"
    stderr = directory / f"{phase}.stderr"
    with stdout.open("xb") as out, stderr.open("xb") as err:
        os.chmod(stdout, 0o600)
        os.chmod(stderr, 0o600)
        result = subprocess.run(
            [*PREFIX, *args], stdin=subprocess.DEVNULL, stdout=out, stderr=err,
            timeout=600, check=False,
        )
    return result.returncode, stdout


def selected_listings(plan: dict) -> dict[str, dict]:
    selected = plan.get("selected")
    require(isinstance(selected, list) and 0 < len(selected) <= MAX_APPS,
            "missing or oversized native selection")
    listings: dict[str, dict] = {}
    for row in selected:
        require(isinstance(row, dict), "invalid native selection entry")
        listing = row.get("listing")
        require(isinstance(listing, dict), "native selection has no signed listing")
        app = listing.get("app_id")
        require(isinstance(app, str) and APP_ID.fullmatch(app), "invalid selected app ID")
        require(app not in listings, "duplicate selected app")
        require(isinstance(row.get("trust"), str) and row["trust"].startswith("pinned:"),
                "selection is not from the native pinned registry")
        require(isinstance(row.get("index_hash"), str) and SHA64.fullmatch(row["index_hash"]),
                "selection has no registry index identity")
        require(isinstance(listing.get("sha"), str) and SHA40.fullmatch(listing["sha"]),
                "selection has no exact source revision")
        require(isinstance(listing.get("app_version"), str) and listing["app_version"],
                "selection has no release version")
        dependencies(listing)
        listings[app] = listing
    return listings


def validate_closure(candidate: dict, listings: dict[str, dict], roots: list[str]) -> None:
    app = candidate["app_id"]
    if roots == [app]:
        require(app in listings, "released self app is missing from the native plan")
        require(dependencies(candidate) == dependencies(listings[app]),
                "candidate dependencies differ from released self; this baseline cannot resolve them")
    else:
        require(app not in listings, "changed-dependency baseline must not install the released self")
    reachable: set[str] = set()
    pending = list(roots)
    while pending:
        current = pending.pop()
        if current in reachable:
            continue
        require(current in listings, "native selection omits a reachable dependency")
        reachable.add(current)
        pending.extend(dependencies(listings[current]))
    require(reachable == set(listings), "native selection contains unrelated apps")
    require(all(row.get("api_version") == candidate["app_api_version"] for row in listings.values()),
            "native selection uses a different app API from the candidate")
    if roots != [app]:
        # Bare roots have no incoming constraint from an unpublished candidate.
        # Check the native plan against that manifest before granting consent.
        direct = [{"app": dep, "range": constraint, "version": listings[dep]["app_version"]}
                  for dep, constraint in dependencies(candidate).items()]
        subprocess.run(
            ["bun", str(Path(__file__).with_name("validate-dependency-versions.ts"))],
            input=json.dumps(direct), text=True, check=True, timeout=10,
        )


def validate_changes(plan: dict, roots: list[str], listings: dict[str, dict]) -> list[dict]:
    changes = plan.get("changes")
    require(isinstance(changes, list) and len(changes) == len(listings),
            "fresh baseline must install the complete selected closure")
    seen: set[str] = set()
    for change in changes:
        require(isinstance(change, dict), "invalid native change entry")
        current = change.get("app")
        require(isinstance(current, str) and current in listings and current not in seen,
                "unexpected or duplicate native change")
        seen.add(current)
        require(change.get("from") is None and change.get("inactive") is False,
                "baseline must contain only active first installs")
        require(change.get("dependency") is (current not in roots), "unexpected native root")
        require(change.get("listing") == listings[current], "change and selection disagree")
        listing = listings[current]
        for field, selected_field in [("to", "app_version"), ("sha", "sha"),
                                      ("publisher", "publisher_key"), ("channel", "channel")]:
            require(change.get(field) == listing.get(selected_field), "change identity disagrees")
        access_diff = change.get("access_diff")
        require(isinstance(access_diff, dict) and access_diff.get("first_install") is True,
                "native grant change is not a first install")
        require(isinstance(change.get("install"), dict), "native install instructions are missing")
    require(seen == set(listings), "change membership differs from the selected closure")
    return changes


def review_plan(pending: object, candidate: dict,
                roots: list[str]) -> tuple[str, dict[str, dict], list[dict]]:
    # Since the LastDB release of 2026-12-11 the installer applies dependencies without an
    # approval hash: a first install asks only for --accept-install on the named roots. The
    # plan is still reviewed here, and the receipts are checked against it after install.
    require(isinstance(pending, dict), "native installer returned no consent document")
    require(pending.get("state") == "needs_install_consent",
            "native installer did not ask for first-install consent")
    require(pending.get("accept_install_required") is True, "root install consent is missing")
    plan = pending.get("plan")
    require(isinstance(plan, dict), "native install plan is missing")
    approval = hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()
    require(plan.get("installed") == {}, "baseline requires a fresh installed-app set")
    require(plan.get("excluded_apps") == [], "unexpected native dependency exclusions")
    listings = selected_listings(plan)
    validate_closure(candidate, listings, roots)
    changes = validate_changes(plan, roots, listings)
    return approval, listings, changes


def present_review(approval: str, listings: dict[str, dict], changes: list[dict]) -> None:
    review = {
        "plan_hash": approval,
        "selected": [{"app": app, "version": row["app_version"], "sha": row["sha"]}
                     for app, row in sorted(listings.items())],
        "changes": [{key: change[key] for key in
                     ("app", "from", "to", "dependency", "access_diff", "install")}
                    for change in changes],
    }
    rendered = json.dumps(review, ensure_ascii=True, sort_keys=True)
    require(len(rendered.encode()) <= MAX_REVIEW_BYTES, "dependency review exceeds the display bound")
    # One JSON line escapes newlines in publisher instructions and cannot emit a
    # standalone GitHub workflow command. It contains no process environment.
    print(f"Reviewed released-self baseline: {rendered}", flush=True)


def validate_receipts(receipts: object, listings: dict[str, dict]) -> None:
    require(isinstance(receipts, list) and len(receipts) == len(listings),
            "native installer did not return the complete approved closure")
    seen: set[str] = set()
    for receipt in receipts:
        require(isinstance(receipt, dict), "invalid installed receipt")
        app = receipt.get("app_id")
        require(isinstance(app, str) and app in listings and app not in seen,
                "unexpected or duplicate installed receipt")
        seen.add(app)
        version = receipt.get("version")
        if type(version) is int and version == 1:
            version = receipt.get("app_version")
        require(isinstance(version, str) and version and receipt.get("sha") == listings[app]["sha"]
                and version == listings[app]["app_version"]
                and receipt.get("channel") == listings[app]["channel"]
                and receipt.get("inactive") is False,
                "installed release differs from the approved active source")


def released_self_or_dependencies(candidate: dict, directory: Path, channel: str) -> list[str]:
    """The released self when its dependency map is the candidate's; else the declared dependencies."""
    app = candidate["app_id"]
    # The registry lists releases per app API. On the first release at a new app API this node
    # finds no released self: the command exits 3 with a not-found envelope. Then the
    # declared dependencies are the baseline. A registry that cannot be read fails the install
    # that follows, so this route does not hide an outage. A transient catalog read is retried;
    # signature, verification, incompatible-format, and other errors still fail immediately.
    lookup = ["app", "list", app, "--catalog-entry", "--env", "prod", "--channel", channel, "--json"]
    reason = "Candidate changes its dependency map"
    last_code = 1
    last_detail = "unexpected native response"
    resolved = False
    for attempt in range(len(LOOKUP_RETRY_DELAYS) + 1):
        phase = "released" if attempt == 0 else f"released-{attempt + 1}"
        try:
            code, stdout = run_native(lookup, directory, phase)
        except subprocess.TimeoutExpired:
            last_code, last_detail = 1, "timeout"
            print(f"released self lookup failed (exit {last_code}: {last_detail})",
                  file=sys.stderr, flush=True)
            if attempt < len(LOOKUP_RETRY_DELAYS):
                time.sleep(LOOKUP_RETRY_DELAYS[attempt])
                continue
            break
        if code == 0:
            released = read_json(stdout)
            require(isinstance(released, dict), "released self listing is not an object")
            require(released.get("app_id") == app, "released self listing names another app")
            require(released.get("channel") == channel, "released self uses another registry channel")
            if dependencies(released) == dependencies(candidate):
                return [app]
            resolved = True
            break
        failure, detail = lookup_failure_detail(stdout)
        if missing_released_self(app, code, failure):
            reason = "No released self is listed for this node's app API"
            resolved = True
            break
        last_code, last_detail = code, detail
        print(f"released self lookup failed (exit {code}: {detail})", file=sys.stderr, flush=True)
        if (attempt < len(LOOKUP_RETRY_DELAYS)
                and transient_lookup_failure(native_error_message(failure) or detail)):
            time.sleep(LOOKUP_RETRY_DELAYS[attempt])
            continue
        require(False, "released self lookup failed for a reason other than a missing app "
                f"(exit {code}: {detail})")
    require(resolved, "released self lookup failed for a reason other than a missing app "
            f"(exit {last_code}: {last_detail})")
    roots = sorted(dependencies(candidate))
    require(roots, "a changed dependency map with no dependencies needs no baseline")
    print(f"{reason}; installing the candidate's declared dependencies {roots}", flush=True)
    return roots


def main() -> None:
    require(os.environ.get("GITHUB_ACTIONS") == "true", "released-self baseline runs only in CI")
    require(not os.environ.get("LASTDB_APP_REGISTRY_POLL"), "registry polling is not CI consent")
    runner_temp = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    require(runner_temp.is_dir(), "runner temporary directory is missing")
    candidate = read_json(Path("lastdb-app.json"))
    require(isinstance(candidate, dict), "candidate manifest is not an object")
    app = candidate.get("app_id")
    require(isinstance(app, str) and APP_ID.fullmatch(app), "candidate app ID is invalid")
    require(isinstance(candidate.get("dependencies"), dict), "candidate dependency map is missing")
    dependencies(candidate)
    directory = Path(tempfile.mkdtemp(prefix="app-ci-baseline-", dir=runner_temp))
    print(f"Native baseline stdout/stderr retained separately in {directory}", flush=True)
    code, stdout = run_native(["app", "status", "--json"], directory, "before")
    require(code == 0 and read_items(stdout) == [], "baseline requires an empty dev-owner app set")
    lane = os.environ.get("LASTDB_CHANNEL")
    require(lane in ("stable", "nightly"), "expected the stable or nightly LastDB channel")
    channel = "stable" if lane == "stable" else "next"
    print(f"Reviewing the signed baseline from PROD {channel}", flush=True)
    roots = released_self_or_dependencies(candidate, directory, channel)
    command = ["app", "install", *roots, "--env", "prod", "--channel", channel, "--json"]
    code, stdout = run_native(command, directory, "proposed")
    require(code != 0, "native install unexpectedly ran without fresh-root consent")
    proposal = read_json(stdout)
    require(isinstance(proposal, dict) and proposal.get("state") == "needs_install_consent",
            f"native installer did not ask for first-install consent ({native_error(proposal)})")
    approval, listings, changes = review_plan(proposal, candidate, roots)
    require(all(row.get("channel") == channel for row in listings.values()),
            "the native dependency plan selected a different registry channel")
    present_review(approval, listings, changes)
    # The receipts must match the reviewed listings exactly; a plan that changed between
    # the review and the install fails below. Never chase it with another install.
    code, stdout = run_native(
        [*command, "--accept-install"], directory, "accepted",
    )
    if code != 0:
        raise ValueError(f"approved native baseline failed or changed ({native_error(read_json(stdout))})")
    validate_receipts(read_items(stdout), listings)
    print("Installed the approved signed released-self dependency baseline; candidate proof follows.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"install-ci-baseline: {error}", file=sys.stderr)
        sys.exit(1)
