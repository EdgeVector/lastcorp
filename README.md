# LastCorp

Release compatibility and version sources: [VERSIONING.md](VERSIONING.md).

Agent-first autonomous software company over [LastDB](https://github.com/EdgeVector/lastdb).

LastCorp runs persistent agents backed by LastDB. Agents plan, delegate, manage work and shared context, and request native delivery effects. The runtime supplies scope, durable ownership, budgets and evidence; it does not require a fixed leadership sequence. Existing leadership and Guardian views remain available for company observation and advice.

## Install from the LastDB App Registry

```bash
lastdb app install lastcorp
```

## Quick Start

Start the autonomous teammate loops and web workspace on `http://127.0.0.1:3000`:

```bash
lastcorp serve --port 3000
```

Common CLI commands:

```bash
lastcorp status                         # Live LastDB company vitals
lastcorp agents                         # List leadership & domain teammates
lastcorp ask CEO "What is top priority?" --llm
lastcorp hire --domain owner/repo       # Hire a dedicated teammate for a GitHub repo
lastcorp shipped                        # Chronological feed of merged PRs & audits
lastcorp dogfood                        # Headless browser UX & layout check
```

## Project sessions

Open **Projects** in LastCorp and choose a Shipyard project, or use the CLI:

```bash
lastcorp project list
lastcorp project launch main/example "Review the rollout and identify the next decision"
lastcorp project show main/example
lastcorp project resume main/example "Continue from the last handoff"
lastcorp project conflict main/example main/other-project "Both plans require different behavior from the same interface"
lastcorp project resolve main/example
```

A project launch creates an original WorkItem through its native policy template and starts that work's independent coordinator. Resume addresses the same original work and root. Each turn receives project context and current team state. Missing policy blocks explicitly; it does not route execution through the CEO. LastCorp retains the project receipt and conversation. Use ask/chat for read-only advice.

A lead's conflict report and an operator's escalation both reach the CEO inbox and pause project sessions pending a decision. **Ask CEO to resolve** brings both project descriptions, when available, and the conflict into a CEO session. If the CEO needs a Founder decision, supply it in a new resolution turn. A completed CEO decision appears in the projects' conversation history.

LastCorp discovers agent skills from installed LastDB apps for chat and project
turns. When a request matches an app workflow, LastCorp loads the relevant
instructions from that installed release before calling the provider. The
skills guide the reply under the session's existing tool permissions.

## Capable agents

New legacy acting turns are refused before provider accounting or workspace reset. Existing processes and passive PR observation remain active; future legacy model retries/repairs pause and retain their worktree for explicit managed adoption. New project/proposal and automatic work producers now enter the common intake. Missing owner policy blocks work explicitly; it never falls back to legacy execution. Read-only legacy synthesis receives no app/GitHub bindings and only providers with a tool-less mode may run.

The owner supplies an immutable action policy with `agent run --policy-file <JSON>` or `agent policy`. It names the repository, base branch, allowed branch prefix, credential locator, required checks, allowed actions, trusted proof workflow contracts, holds and approved Git metadata directories. Knowledge access is separately scoped by its `knowledge` field. Agents can plan, delegate and request effects; they cannot widen the policy, read credentials or manufacture proof receipts. Policy changes and external-action admission share one native lock and root revision fence.

Native `github_*` tools push exact commits from a fresh credentialed mirror, open ready PRs, read complete reviews/diffs, record independent review findings, dispatch exact-source proof workflows, read correlated results/logs and merge conditionally on the approved head. Findings survive new heads and PRs until an independent full-read review resolves them. An ambiguous external result stays uncertain until reconciled; retrying a stable request ID never blindly repeats it. A successful merge is a release receipt; installed behavior still needs its actual product observation.

Work carries a `completion_scope`: assignment, implementation, review, feature qualification, original symptom verification or delivery. Labels do not turn qualification into defect repair. Existing work can be adopted under its original ID only with exact record revisions, stopped-execution evidence and an atomic ownership transfer; legacy writers reject managed ownership. Active old executions are not stolen or restarted.

Employees orchestrate through native management tools: they plan, spawn worker subagents, manage shared context and Brain, and coordinate review and delivery. Employee roots have read-only workspace/Git access and no generic command executor. Worker subagents implement changes with scoped shell/files and can spawn further workers. Native parent relationships determine these roles; a model cannot promote its own authority. Both roles retain the same work, budget, policy and receipt controls. Start with a new agent ID and an isolated worktree you own:

```bash
lastcorp agent run --agent delivery-lead --workspace /path/to/owned-worktree \
  --goal "Implement the agreed change and report the observed result" \
  --max-turns 6 --timeout-secs 180 --concurrency 1
lastcorp agent inspect delivery-lead
```

To execute against a registered Shipyard project, configure its native intake template and submit the goal:

```bash
lastcorp project launch main/example "Implement the agreed next step"
lastcorp project show main/example
```

Project launch/resume now uses the common intake by default. Use ask/chat for read-only advice. Owner intake templates fix scope, an attested isolated workspace and native policy; each original WorkItem gets one deterministic root and an exclusive workspace lease. The intake server starts an independent coordinator through the supported app launcher. It does not embed the actor into its own process. A workspace is not automatically recycled for another root. Employee management uses Codex's tool-routing host, which remains enabled for the pinned MCP adapter; OS command execution and workspace/Git writes remain disabled. Employee tools use a pinned native stdio MCP adapter over the existing scoped coordinator bridge; worker tools retain the scoped CLI transport. Writable implementation bundles must have native worker producer provenance before employee publication. Every root, delegate and resumed turn receives the full immutable original assignment and acceptance baseline, alongside its delegated task and mutable project context. Explicit owner amendments and current native policy still apply. Native run metadata retains the assignment identity and digest without storing the prompt. Runtime execution requires the installed Codex CLI and its existing authorization. Repository instructions still apply. App-owned Codex disables connected app and plugin tools; authenticated actions use native policy controls. A native provider host executes Codex tools under role-specific deny-by-default filesystem permissions and a public-network proxy; the model shell receives only its scoped tool capability. The native coordinator retains app bindings and release credentials. Install the helper from the registry native binary using `provider-host install --data-dir <private-app-data>` outside the app sandbox; do not run a checkout binary or grant the model access to helper state. Helper rollover waits for active jobs and their native coordinators to finish, including between-turn waits. Running executable identity is captured at startup; the mutable registry link is only the launch bootstrap. Provider admission, spawned process and cleanup outcomes are retained as private metadata keyed by native run ID. `provider-host outcome --run <id>` inspects that evidence without prompts, environment, credentials or reply text. Missing indexed or unfinished outcomes remain unknown and block unsafe replay or rollover. Known-clean provider health failures preserve work and wait on their captured cooldown without a live model slot. Started attempts remain charged and the next turn reconciles existing effects; authentication or unavailable health requires owner attention. Owner `agent pause` requests an audited natural stop only for an exact waiting root with confirmed provider exit and terminal descendants. Observe the coordinator exit before resuming the same root; work and unused allocation remain intact.

During an active run, agents invoke `"$LASTCORP_TOOL_BIN" tool OP --request-id ID` with one JSON arguments object on stdin. The runtime supplies the caller identity over a private authenticated IPC connection. Stable request IDs make repeated mutations return their original receipt; reuse an ID only for the same operation and arguments. `inspect_agent` and `list_work` read current records. Work updates use the current `claim_generation` returned by creation or listing.

Each child receives part of its parent's remaining turn allowance, leaving a turn for the parent to continue. The default root allocation is six turns; `--max-turns` accepts up to 64. Native policy `max_actions` defaults to128 and can allocate at most512 journaled native operations per root; full reads and effects share that explicit allowance. Concurrency bounds active provider processes; `--timeout-secs` bounds each provider turn. Provider admission happens before spending a turn. A known provider cooldown keeps the same agent waiting without a provider slot or turn charge; disabled or indefinitely unavailable execution requires owner attention. Transient CLI backoff is distinct from quota exhaustion or a rate limit. An admission refusal before launch releases only its unspent reservation. The turn context includes its deadline and a fresh snapshot of team work, so an agent can see its remaining work before deciding to finish. These controls do not impose a dollar budget or serialize file writes. Children share their parent's workspace, so the lead must coordinate conflicting edits. The runner supports Codex execution and scoped shared context. Browser control is not integrated. `get_context`/`update_context` manage project briefs, `read_inbox`/`ack_inbox` page and acknowledge exact messages, and scoped work/action readers return full content with revision and truncation metadata. Declared Brain dependency tools support authorized search, retrieval, publication and append with native scope and durable receipts.

Use `wait` for unfinished direct children. For an external operation such as CI, call `yield` with `summary`, `next_action`, `references` and `resume_after_secs` (1–300, default 60). End the native provider turn immediately after the checkpoint reply. The runner releases its slot after exit, waits outside the provider, then continues the same agent and work from fresh context. It does not create a replacement team or repeat external actions on the agent's behalf.

Codex's separate native delegation is disabled in this path so child execution uses LastCorp's recorded scope and allowance. A confirmed provider-turn timeout records the interrupted turn and continues the same actor when allocated turns remain. The continuation receives the saved context and must inspect actual files, PRs and other external results before acting again. Stops and turn deadlines revoke management credentials and attempt to stop the owned provider process group. Independently detached processes are not tracked. An unconfirmed exit remains `reconciliation_required`; it is never swallowed to start another turn.

A root cannot complete while its team still owns unfinished work or pending owner actions. Mark each item done with an observed result and disposition, or keep the lead waiting for the remaining action. A final model reply or completed child alone is not work completion. If execution or turn allocation ends before the goal is achieved, inspect the saved state and use explicit owner recovery; do not start another team to hide the old records.

### Owner actions and recovery

Owner `intake set-policy --scope <domain-or-project> --file <JSON> --request-id <id> --confirm-clean-owned-workspace` installs the native template. `intake inspect` reads it; `intake dispatch <original-work-id>` continues the same blocked work after configuration. Templates and workspace leases are native authority, separate from the agent's project brief and Brain findings. Historical retry paths require explicit ownership transfer and never reset an old WorkerRun.

An owner can require installed delivery with `require_installed_delivery` and an `installed_delivery` target. Native `app_deliver` consumes the actual native merge receipt, optionally triggers the existing trusted signed-channel upgrade, verifies the exact installed source/publisher/version and probe, and starts an owned current app service on an allocated loopback port. `app_delivery_status` observes its durable result. New grants, installer failures, unknown process identity, source mismatches and failed health checks block success. A canonical channel can advance concurrently; the tool reports the observed result instead of claiming an atomic source pin. It preserves foreign servers and the updater's canonical index.

An agent can call `request_owner` with `kind`, `request`, optional `work_id` and an optional `payload` object below 8 KiB, plus `summary`, `next_action` and `references`. This creates a durable pending action and returns its `action_id`, requesting `run_id` and `waiting: true`. End the native provider turn immediately so the same lead can wait for an authorized operator. Native activation, credentials and other operations reserved for the owner keep their existing authorization rules. The request does not grant those permissions to the model shell.

An owner can deliver feedback to an existing managed root without impersonating its model or waking another provider: `lastcorp agent message --agent delivery-lead --expected-run "$run_id" --request-id "$feedback_id" --message "$feedback"`. The message appears in its next turn's inbox. Reusing the same request preserves one delivery. This is work feedback; action approvals and observed privileged results still use `agent resolve`. The command changes no run status, budget or process ownership. For blocking feedback, add `--hold-id <stable-id>`: its message and native policy hold commit atomically. The executor refuses release actions while the hold remains; plain messages do not create a hold. Clear it explicitly with `agent clear-hold --agent <root> --expected-run <run> --request-id <id> --hold-id <hold> --reason <evidence>`. Native actions re-read the current head, checks, discussion, independent review and required proof receipts before merging.

To rename a legacy agent, run `lastcorp agent rename --from <old-id> --to <new-id> [--title <title>] [--mission <text>] [--replace <old=new>]... [--keep <id-prefix>]...`. It copies the agent's registry, state and documents to the new id, applies each replacement to their text (a token that starts with a `--keep` prefix, such as a papercut slug, stays unchanged), and deletes the old records; the ActionLedger keeps its history. A running `serve` ends the old loop at its next cycle and starts the new agent within a minute. Run the same command again a few minutes later to delete anything an in-flight cycle wrote back; a run that was interrupted resumes the same way. `lastcorp agent rename-repo --from <owner/old> --to <owner/new>` updates a renamed repository in every legacy agent's owned repositories.

Read pending actions with `lastcorp agent actions delivery-lead`. `agent inspect` also includes fresh `owner_actions` and `work` snapshots. Use the action's `action_id` and requesting `run_id` from that output; the requesting run may belong to a child. Coordinator ownership uses a native process birth marker, preserving the PID-reuse guard without requiring a `ps` child. Unknown process identity remains a recovery blocker.

After performing or declining the requested operation, the owner resolves the exact action and requesting run with its actual result:

```bash
lastcorp agent resolve --agent delivery-lead --action "$action_id" \
  --expected-run "$requesting_run" --request-id owner-activation-result \
  --outcome completed --result "Observed installed version and original command result" \
  --references-json "$evidence_json"
```

Use `denied` or `failed` when that is the actual outcome. Resolution is a durable management record, not a success flag inferred from a PR. It wakes the waiting lead with the result; files may remain evidence, but are not the owner-request control channel. Newly opened native PRs identify LastCorp as their merge owner so other clients can leave release to it. Native holds govern LastCorp's executor; they do not revoke another client's GitHub credentials.

For an interrupted managed agent, inspect its stored run and confirm that its old coordinator and provider processes have stopped before resuming the same identity:

```bash
lastcorp agent resume --agent delivery-lead --expected-run "$run_id" \
  --request-id owner-resume-1 \
  --confirm-stopped --reason "Confirmed the old execution stopped; inspected its current work"
```

The expected run fences a concurrent claimant. A resume preserves the existing agent, work membership, workspace and unused allocation; its stored goal does not need to be retyped. An owner may explicitly grant up to 12 additional turns with `--additional-turns`; a retry does not imply that grant. Each owner mutation requires a stable `--request-id`: repeat it only for the same intended action and arguments. A repeated receipt does not allocate another budget or launch another coordinator. If a prepared resume loses its coordinator before execution, inspect that state and recover with a new request ID and `--additional-turns 0`. Live or uncertain ownership is refused. A saved wait can be resumed only after the old coordinator is proved gone, provider exit is confirmed and descendants are terminal. Resolve an owner action normally while its coordinator is still waiting. For a ready agent that never launched execution, the expected-run value is `none`.

If the actual goal is already satisfied, an owner can reconcile a specific work item without asking a model to redo it:

```bash
lastcorp agent reconcile --agent delivery-lead --expected-run "$run_id" \
  --work "$work_id" --claim-generation "$generation" \
  --request-id owner-work-result --confirm-stopped \
  --reason "Reviewed stopped execution and the delivered result" \
  --result "Observed the original operation on the identified installed release" \
  --disposition already_satisfied --references-json '[]'
```

Use the current generation from work inspection and supply the real evidence references. Supported dispositions are `completed`, `already_satisfied`, `cancelled` and `superseded`. Children must be terminal before owner recovery or reconciliation; parked ready children must first be explicitly stopped. These controls do not turn an unconfirmed process exit into proof of death or mutate legacy work.

`lastcorp agent manage --agent ID --workspace /path/to/owned-worktree` opens a management-only session. It reads newline-delimited JSON requests with `request_id`, `operation` and `arguments`, sends them through the same authenticated transport and returns their replies. It does not invoke Codex, and spawning through this command creates a ready child without executing it. CI captures native management creation, retries, reads, checkpoints, a stop of a ready child and owner reconciliation of the actual created work. That capture establishes the operations it records; same-actor deadline recovery, real delegation, owner-action wake-up and delivered product outcomes require their actual observed execution paths.

Runtime agent/work metadata uses the existing `AgentDoc` schema; the registry schemas are unchanged. Runtime agents remain paused for legacy company loops, and legacy workers, schedulers and reconciliation leave managed work to the new runner. Once managed records have been created, do not roll back below **0.5.34**, whose isolation guards protect those records.

## Choosing models

Each provider has three tiers: `fast`, `normal` and `hard`. A tier set to `auto` uses the newest model the provider offers. For Codex that is read from `codex debug models`: the newest listed model of the `luna` (fast), `terra` (normal) and `sol` (hard) families, so a new `gpt-6.2-sol` is used without a LastCorp update. Hidden models are never chosen. If the catalog cannot be read, LastCorp falls back to built-in defaults. Claude's `haiku`, `sonnet` and `opus` already follow the latest release.

```bash
lastcorp router models                      # each tier's model, and what Codex offers
lastcorp router model codex hard gpt-6.1-sol   # pin one tier
lastcorp router model codex all auto            # back to the newest available
```

The web workspace has a **Model** button on each provider for the default tier. Any model you name is used as typed. Codex models that the catalog does not list are refused by the command.

Codex records written before 0.5.13 hold `gpt-5.6-luna`, `gpt-5.6-terra` and `gpt-5.6-sol`. Without an explicit mode these retain the legacy `auto` interpretation. Choosing one again with `lastcorp router model` stores its plain name with a separate `pinned` mode; choosing `auto` stores automatic intent. Probes, both dispatch paths and CLI/web labels use that same mode.

## Interrupted work

Ordinary commands such as `status`, `agents` and `inspect` do not requeue executing work. Legacy server startup has a separate `worktree_coding` recovery path that returns those legacy records to `active`/`queued`; other executing stages are left for their existing reconciliation. Managed records are excluded from that path and use the explicit runtime continuation and owner controls above. A saved stage or a service restart alone is not evidence that every old process has stopped.

## Papercut qualification

Green post-merge CI is a prerequisite and a source fact. It does not verify an app's original symptom. Generic workflow observers record CI outcomes and leave Papercuts state, existing pending qualification and work execution state unchanged. Cached upstream-fix claims cannot reclose a newer or reopened papercut.

`VERIFY_PAPERCUT` directives are advisory qualification requests, including directives from older saved prompts. They record a request without closing a record. Qualification requires the original app command in its original environment, the exact installed/source version and the actual result. An authorized operator can then use the native `papercut close --state verified` command explicitly. Fresh source fixes may still be recorded as `fixed`; that state does not claim original-symptom verification.

## Environment Variables (Optional)

- `LASTDB_HOME`: Custom LastDB home directory (defaults to `~/.lastdb`).
- `LASTCORP_PORT` / `LAST_CORP_PORT`: Web UI TCP port (defaults to `3000`).
- `LASTCORP_WORKSPACE`: Local parent folder containing git checkouts for coding workers (defaults to `~/code`).
- `LASTCORP_GITHUB_ORG`: Default GitHub organization when hiring teammates by short repo name.

## Keys in 0.2.0

Version 0.2.0 moved three schemas from named alternate keys that the app filled to fields that the schema marks as alternate keys (`field_keys` in `lastdb-app.json`). LastDB computes the entries from each record; the app sends no key value.

| Schema | Marked field | Read |
|---|---|---|
| `ActionLedger` | `actor_id` | one actor's entries, newest first |
| `CommMessage` | `thread_id`, ordered by `sent_at` (newest first) | one thread's messages |
| `WorkItem` | `finished` (ordered by `owner_agent`), `finished_at` (sorted, newest first) | open items (`finished` = false), finished items |

The install removes the named keys and marks the fields in one update, and LastDB fills the `actor_id` key from the existing records. `CommMessage` and `WorkItem` records written before 0.2.0 have no `sent_at`, `finished` or `finished_at`, so they have no entry under the new keys until the records are written again. This version needs a LastDB build that has marked fields and a key change on a schema with records (`main` at `cf41afc71` or later).

The CI app-operation matrix bootstraps the signed released self app only when its dependency map exactly matches the candidate. It reviews and approves one exact native dependency plan on a fresh DEV owner, then prepares and exercises the candidate. Changed dependency contracts or an unpublished self app fail explicitly; this is not a generic candidate dependency resolver.
