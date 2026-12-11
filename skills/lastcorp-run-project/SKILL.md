---
name: lastcorp-run-project
description: "Employees orchestrate worker subagents through the common runner and verify native feature delivery."
---

# Run project

Employees are orchestrators. A native team root plans, delegates, manages shared context and Brain, and coordinates review and release through the LastCorp `manage` MCP tool. Codex tool routing is allowed for MCP, with no OS command or workspace/Git write authority. Worker subagents implement changes using shell/files and can spawn further workers. Native parent relationships determine roles; model instructions cannot change them. A visible editing tool does not grant write permission.

1. Resolve the exact project using `lastcorp project list` and `project show`, or the authorized repository/domain. Use ask/chat for read-only advice. Unknown projects, missing policy and historical conversations do not authorize replacement teams.

2. The owner configures a native intake template for a clean isolated DEV workspace:

   ```bash
   lastcorp intake set-policy --scope "$scope" --file "$template_json" \
     --request-id "$receipt_id" --confirm-clean-owned-workspace
   lastcorp intake inspect --scope "$scope"
   lastcorp project launch "$project" "$brief"
   ```

   The template fixes workspace/parent, budget and native action policy. Inspect actual ownership before attesting. Intake atomically preserves the original WorkItem, deterministic root, policy and exclusive single-use lease. Missing policy blocks explicitly; it never falls back to legacy coding. Use a fresh workspace for another root. Context and Brain cannot widen policy.

3. Acting turns require the registry-installed native provider host. From an owner context outside the app sandbox, use the installed binary's `provider-host install --data-dir "$native_app_data"`, then `provider-host status`. Never use a checkout binary or model access to private helper state. Independent coordinators survive intake-server rollover. Native launch role is authenticated and bound into its outcome scope. Orchestrators use a pinned native MCP adapter; workers retain scoped CLI management. App bindings, release credentials and helper authentication stay outside model tools. Connected app/plugin tools remain disabled. Unknown process identity blocks unsafe replay or rollover. Inspect `provider-host outcome --run ID`; absent or unfinished evidence stays unknown.

4. An employee calls native `manage` with:

   ```json
   {"request_id":"stable-operation-id","operation":"spawn_agent","arguments":{"goal":"Own this delivery with independent review","max_turns":12}}
   ```

   Workers invoke the same operations with their supplied executable:

   ```bash
   printf '%s' '<JSON arguments>' | "$LASTCORP_TOOL_BIN" tool OP --request-id ID
   ```

   Never print credentials. Stable IDs describe identical intent; reuse only to reconcile that operation. Transport failure does not prove no effect. Child allocations come from the existing team budget; leave continuation turns and enough for workers to delegate review and finish release. No mandatory CEO/CTO chain is required.

5. For NEW features, keep the original assignment at the employee and create a worker-owned child work item for implementation through native push, PR, independent review, proofs and merge. The worker may delegate to distinct reviewers. The employee verifies team receipts, performs native installed delivery when required, and closes the original assignment. A PR-owning work item cannot finish without its SAME-work native merge. Do not change its claim to evade that gate. Existing PRs keep their original claim. Delegate any further source work; an employee may broker-publish a worker's bundle only after a completed same-team native worker push for that exact branch/head. Worker producer identities remain implementers for review checks.

6. Native policy fixes repository, branch prefix, checks, trusted proof contracts, holds, Git scopes and allowed effects. Models own planning and source work within their role. Workers commit all intended edits and export a full self-contained HEAD bundle under the approved workspace before native push. The broker does not read model-controlled Git metadata. Refresh the native PR receipt under its exact source/work claim after a new push before trusted dispatch. Independent review requires every immutable diff/discussion page; push actors cannot approve their own implementation. Findings survive new heads/PRs until explicitly resolved by independent review. Every new head needs current review and source-bound proofs. Green CI alone is not release eligibility.

7. Manage the existing work IDs and current claim_generation using create/list/get/assign/update operations. A second item does not finish the first. Once execution started, stop/reconcile the previous owner and block doing work before transfer. For historical adoption, inspect exact WorkItem/WorkerRun revisions and prove old execution stopped before native adoption into a ready root. Preserve original identity, brief and ownership fences; never steal active or uncertain work. Legacy acting retries remain refused.

8. Every turn receives the full immutable original assignment and acceptance separately from its delegated task and mutable plan. Apply explicit owner amendments and current policy. Use get_context/update_project_brief and full paged readers until next_offset is null, retaining their digest. Read and acknowledge relevant inbox pages. Scoped knowledge_* operations use declared native Brain bindings, typed seed references and read/search permissions. Publish durable findings with exact typed readback; stored_index_unconfirmed is not search readiness and search is a sample, not a census.

9. Use wait for children and yield for external progress, with summary, concrete next_action, references and a 1–300-second wake interval. End the provider turn after checkpointing; do not poll inside it. The same agent resumes with work and unused allocation preserved. Confirmed timeouts require reconciliation before another effect. Known-clean provider health failures wait on captured availability; started attempts stay charged, only unstarted reservations are refunded. Owner stops and committed checkpoints retain priority. Unknown cleanup or unavailable authentication requires owner reconciliation, not silent provider failover. Request authorized operations outside native scope through request_owner; the exact native owner result is the control channel, not a file.

10. Owner feedback becomes blocking only through an atomic native hold. Plain messages are context. Clear a hold explicitly with expected run and observed resolution. Native merge rechecks current head/checks/discussion/review/proofs. For installed delivery, use app_deliver with a completed same-root native merge action, then app_delivery_status. Target, signed channel, publisher, version, probe and owned launch come from policy. Require exact installed source and healthy current owned service; a channel race, failed probe or unknown result blocks success. Preserve foreign servers/data and normal updater behavior. A merged PR, operator install or arbitrary URL is insufficient.

11. Complete only with observed results and explicit dispositions for every team work item and no pending owner requests. Distinguish assignment, implementation, review, qualification, original-symptom verification and delivery. A replacement success does not close an unknown original defect. Roots allow at most64 turns; owner recovery may explicitly grant at most12 more. Owner pause requires an exact waiting root/run/coordinator, confirmed provider exit, terminal descendants and reconciled native effects. Observe natural coordinator exit before same-ID resume. Never signal a foreign process, reset work, restart the primary or alter shared host automations.

Management captures and source checks do not prove the installed provider boundary, Brain integration or feature delivery. Qualify those on the actual authorized path. Tests and fixtures remain retired; keep non-test format, build, security and real operational gates.
