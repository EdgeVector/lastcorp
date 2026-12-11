---
name: lastcorp-run-project
description: "Launch authorized work through the common LastCorp runner, configure native scope, and inspect the actual delivered result."
---

# Run project

1. Resolve the user's exact project with `lastcorp project list` and `project show`, or the repository/domain for `lastcorp propose`. Project launch/resume creates or continues work through the common intake. Use `lastcorp ask` or `chat` for advice. Never treat an unknown project, missing policy or old conversation as authorization to create a replacement team.

2. The owner registers a native intake template for one scope and an existing clean, isolated DEV workspace:

   ```bash
   lastcorp intake set-policy --scope "$scope" --file "$template_json" \
     --request-id "$receipt_id" --confirm-clean-owned-workspace
   lastcorp intake inspect --scope "$scope"
   ```

   The template supplies `workspace`, its owner-approved parent, bounded allocation and action policy. Inspect the actual clean/owned workspace before attesting. Its lease is exclusive and single-use for that root; another work item cannot take it merely because an earlier root looks terminal. Use a fresh approved workspace for another root. Missing policy produces explicit blocked managed work under the paused intake owner, not a legacy coding fallback. `intake dispatch WORK_ID` addresses the same original ID after configuration. Model context and Brain records cannot install or widen these policies.

3. Use the native provider host for acting turns. Resolve the registry-installed LastCorp binary and app-data directory. From an owner context outside the app sandbox, run its `provider-host install --data-dir "$native_app_data"`, then inspect `provider-host status`. Do not use a checkout binary, unrestricted model process or owner socket. The helper runs Codex with existing authorization and a restricted tool profile. Native dependency bindings, helper authentication and release credentials stay outside model tools. Independent per-root coordinator processes retain their app bindings across intake-server rollover; the long-lived server is intake/observation, not the actor coordinator. Unknown process identity blocks restart or takeover. Inspect lost replies with `provider-host outcome --run ID`; absent or unfinished evidence stays unknown.

4. Launch through `project launch "$project" "$brief"` or `propose` for the configured scope. New work retains its original WorkItem ID, ready root, policy snapshot and workspace lease in one conditional transaction. Inspect the returned root/work IDs. Explicit foreground `agent run --agent "$lead_id" --project "$scope" --workspace "$owned_worktree" --goal "$brief" --policy-file "$policy_json" --max-turns 24 --timeout-secs 300` remains available with the same workspace ownership rules. Native GitHub tools own authenticated push, ready PR creation, full review reads, proof dispatch/status and conditional merge. Models own planning, delegation and source work. Children share workspace and turn allocation; coordinate edits. Browser control is separate.

5. For paused historical work, inspect exact WorkItem/WorkerRun revisions and establish stopped or reconciled execution before explicit adoption. Add `--work "$work_id" --expected-work-revision "$work_revision" --expected-worker-revision "$worker_revision" --confirm-legacy-stopped --legacy-stop-evidence "$evidence"` to a new ready root; use `absent` only for an actually absent worker. Adoption preserves original identity/brief and fences both records. Legacy retry/reset paths refuse; passive PR observation may drain existing work. Never steal active work or create a duplicate to evade refusal.

6. Native owner policy fixes repository, branch prefix, checks, trusted workflow contracts, Git metadata grants and allowed effects. It also allocates `max_actions` (default128, at most512); inspect native used/remaining counts before planning release work. Prepare a self-contained Git bundle inside the provider sandbox before native push; the broker never reads model-controlled repository metadata. Reviews require the complete immutable base/head diff and discussion; known push actors cannot approve their own branch. Native findings survive new heads/PRs. Stable request IDs describe identical intent; uncertain effects require observation, not blind retry. A client timeout does not establish that a native effect stopped.

7. Shared facts use `get_context` and conditional `update_project_brief`. Read inbox pages and explicitly acknowledge exact delivered keys/revisions. Use paged `get_work`, `get_owner_action` and context/knowledge readers until `next_offset` is null, retaining their digest. Previews and truncated pages are incomplete. Scoped `knowledge_*` tools use native `knowledge` permissions: search allowance, read scope and typed seed references. Brief links do not grant access. Publish durable findings with exact typed readback; search is a sample and `stored_index_unconfirmed` is not search readiness.

8. Ordinary `agent message` feedback arrives in the next-turn inbox. Add `--hold-id "$hold_id"` for blocking feedback: native message and policy hold commit atomically. `agent hold` also blocks native release eligibility. Plain messages/acknowledgements do not create or clear holds. Use `agent clear-hold` with the expected run and observed resolution. Native denials record their policy/actor/run and no effect. Current PR comments, reviews and native findings remain actionable even when CI is green.

9. Use `wait` for children and `yield` for external progress, with summary, next action, references and a 1–300-second wake interval. End the provider turn after waiting/yielding. Confirmed timeouts retain the actor; unknown stops require reconciliation. `request_owner` is for authorized operations outside available native tools. The owner records the actual completed/denied/failed result through `agent resolve` for the exact action/requesting run; read the full result on continuation. A file is not approval.

10. When owner policy requires installed delivery, call `app_deliver` with your owned work claim and completed native merge action ID, then observe through `app_delivery_status`. Target, canonical signed channel, publisher/version, probe and owned service launch come only from native policy. A channel upgrade requires explicit policy allowance and cannot accept new grants. Exact observed installed source, successful probe and the owned current service are required; a channel race or unknown result blocks completion. Preserve foreign servers and normal updater configuration. Neither a merged PR nor an arbitrary URL proves activation.

11. Inspect `agent inspect` and actual product results before finishing. Assignment, implementation, review, feature qualification, original-symptom verification and delivery are different completion scopes. Keep an unknown original defect open. Finish all team work and owner requests honestly; native holds/findings/proofs and required installed observation govern root completion. Roots default to six turns, allow at most64, and owner recovery can grant at most12 more through `--additional-turns`. Native `agent resume` retains identity/work with exact run, stopped-process evidence and stable request ID. `agent reconcile` closes only the specified stopped work/generation with the actual disposition; it cannot rename a replacement team's success as the original result.

Owner maintenance can request `agent pause` for an exact waiting root/run/coordinator after provider exit and terminal descendants. Observe its natural stop and coordinator exit before upgrade/resume. The request preserves work and budget; it does not claim exit or stop an active turn. Resume the same root through native owner recovery.

`agent manage` records native management operations without a model. CI context paging, inbox acknowledgement and reconciliation captures do not prove provider isolation, Brain publication or feature delivery. Qualify each outcome on its actual authorized path.

Keep full acceptance and owner amendments separate from plans. Health failures wait; started turns stay charged.
