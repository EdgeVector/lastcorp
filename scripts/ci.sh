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
bash -n scripts/desktop-first-run-proof.sh
bash -n scripts/desktop-sign.sh
bash -n scripts/cli-sign.sh

echo "== ui js syntax =="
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
  def marks: .fields | map_values(select(has("key")) | .key);
  .app_api_version == 6
  and (.schemas | all(has("field_keys") == false and (.fields | type == "object" and length > 0
        and all(.type != null and (.description | type == "string")))))
  and .app_id == "lastcorp"
  and .version == $version
  and .audience == "public"
  and (.dependencies == {"brain": "^6.0.0", "devices": ">=0.2.0 <0.3.0", "lastsecrets": "^5.0.0", "papercuts": "^0.8.0", "situations": ">=0.8.0 <0.10.0"})
  and (.schemas | length == 16)
  and (.schemas | all(has("owner_app_id") or has("identity_hash") or has("identity_hash_algo_version") | not))
  and (.schemas | all(.record_keys | has("alternates") | not))
  and ([.schemas[] | select(marks != {}) | {(.name): marks}] | add == {
        "ActionLedger": {"actor_id": {"alternate_key": true}},
        "CommMessage": {"thread_id": {"alternate_key": {"order_by": [{"field": "sent_at", "order": "largest_first"}]}}},
        "Card": {"board": {"alternate_key": {"order_by": ["state", {"field": "moved_at", "order": "largest_first"}]}},
                 "state": {"alternate_key": {"order_by": [{"field": "moved_at", "order": "largest_first"}]}},
                 "waiting_on": {"alternate_key": {"order_by": [{"field": "moved_at", "order": "largest_first"}]}}},
        "Project": {"driver": {"alternate_key": {"order_by": ["state", {"field": "moved_at", "order": "largest_first"}]}},
                    "state": {"alternate_key": {"order_by": [{"field": "moved_at", "order": "largest_first"}]}},
                    "reviewer": {"alternate_key": {"order_by": [{"field": "moved_at", "order": "largest_first"}]}}}})
  and ([.schemas[] | select(.name == "CommMessage") | .fields.sent_at.type] == ["date_time"])
  and ([.schemas[] | select(.name == "Card" or .name == "Project") | .fields.moved_at.type] == ["date_time", "date_time"])
  and (.install.links == [{"source": "dist/lastcorp", "command": "lastcorp"}])
  and ([.install.prepare[], .install.probe[], .install.post_install[]] | all((.timeout_ms | type == "number" and . == floor and . >= 1000 and . <= 600000)))
  and (.install.probe | map(.argv) == [["./dist/lastcorp", "--version"]])
  and (.access.extensions == ["changes", "app_bind", "databases"])
  and (.access.read | length == 16)
  and (.access.write | length == 16)
' lastdb-app.json >/dev/null || {
  echo "lastdb-app.json failed manifest validation (shape, declared dependency versions, app binding, or marked fields)" >&2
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
./target/release/lastcorp schemas | jq -e 'length == 16' >/dev/null

echo "ci gate PASSED"
