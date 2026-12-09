#!/usr/bin/env bash
# Required CI gate: shell syntax, UI JS syntax, manifest shape, release build.
# This repository has no tests by policy.
set -euo pipefail
cd "$(dirname "$0")/.."

python3 scripts/check-app-versioning.py

echo "== shell syntax =="
bash -n scripts/ci.sh
bash -n scripts/registry-prepare.sh
bash -n scripts/app-check.sh
bash -n scripts/release-asset.sh
bash -n scripts/run-manifest-steps.sh

echo "== ui & probe js syntax =="
node --check scripts/dogfood_probe.mjs
python3 - <<'PY'
import pathlib, subprocess, sys, tempfile
html = pathlib.Path("src/ui.html").read_text()
s = html.rfind("<script>") + len("<script>")
e = html.rfind("</script>")
assert e > s, "missing <script> block in src/ui.html"
with tempfile.NamedTemporaryFile("w", suffix=".js", delete=False) as f:
    f.write(html[s:e])
    tmp = f.name
res = subprocess.run(["node", "--check", tmp], capture_output=True, text=True)
pathlib.Path(tmp).unlink(missing_ok=True)
if res.returncode != 0:
    sys.stderr.write(res.stderr)
    sys.exit(res.returncode)
PY

echo "== source policy =="
grep -qx 'test = false' Cargo.toml
if grep -qx 'test = true' Cargo.toml; then
  echo "LastCorp does not enable test targets" >&2
  exit 1
fi
if git grep -n -E '^[[:space:]]*#\[(test|tokio::test|cfg\(test\))\]' -- src; then
  echo "Tests are retired; remove the test annotations and modules" >&2
  exit 1
else
  rc=$?
  [ "$rc" -eq 1 ] || exit "$rc"
fi
if git grep -n -i -E '(^|[^[:alpha:]])t[o]m([^[:alpha:]]|$)|t[o]mtang|/Us[e]rs/|/ho[m]e/[a-z][a-z0-9_-]+/' -- src scripts README.md; then
  echo "Hardcoded personal names or machine-specific home paths are not allowed" >&2
  exit 1
else
  rc=$?
  [ "$rc" -eq 1 ] || exit "$rc"
fi

echo "== manifest =="
want_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
jq -e --arg version "$want_version" '
  .app_id == "lastcorp"
  and .version == $version
  and .audience == "public"
  and (.dependencies == {"papercuts": "^0.4.1", "shipyard": "^0.1.2"})
  and (.schemas | length == 11)
  and (.schemas | all(. as $s | $s.owner_app_id == "lastcorp" and ($s.fields | all(. as $f | $s.field_types[$f] != null and $s.field_descriptions[$f] != null))))
  and (.schemas | all(.record_keys.alternates == {}))
  and ([.schemas[] | select(has("field_keys")) | {(.name): .field_keys}] | add == {
        "ActionLedger": {"actor_id": {"alternate_key": true}},
        "CommMessage": {"thread_id": {"alternate_key": {"order_by": [{"field": "sent_at", "order": "largest_first"}]}}},
        "WorkItem": {"finished": {"alternate_key": {"order_by": ["owner_agent"]}}, "finished_at": {"sorted": "largest_first"}}})
  and ([.schemas[] | select(.name == "CommMessage") | .field_types.sent_at] == ["DateTime"])
  and ([.schemas[] | select(.name == "WorkItem") | .field_types | [.finished, .finished_at]] == [["Boolean", {"OneOf": ["DateTime", "Null"]}]])
  and (.install.links == [{"source": "dist/lastcorp", "command": "lastcorp"}])
  and ([.install.prepare[], .install.probe[], .install.post_install[]] | all(.timeout_s >= 1 and .timeout_s <= 600))
  and (.install.probe | map(.argv) == [["./dist/lastcorp", "--version"]])
  and (.access.extensions == ["changes"])
  and (.access.read | length == 11)
  and (.access.write | length == 11)
' lastdb-app.json >/dev/null || {
  echo "lastdb-app.json failed manifest validation (shape, the Papercuts version range, a named alternate key, or the marked fields)" >&2
  exit 1
}

echo "== clippy =="
cargo clippy --locked --bins -- -D warnings

echo "== release build =="
cargo build --locked --release
got_version="$(./target/release/lastcorp --version)"
if [ "$got_version" != "lastcorp $want_version" ]; then
  echo "lastcorp --version printed '$got_version', want 'lastcorp $want_version'" >&2
  exit 1
fi
./target/release/lastcorp schemas | jq -e 'length == 11' >/dev/null

case "$(head -n 1 .last-stack/pr-venue)" in
  github) ;;
  *)
    echo "unrecognized pr-venue value" >&2
    exit 1
    ;;
esac
echo "ci gate PASSED"
