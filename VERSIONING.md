# LastCorp compatibility contract

LastCorp remains experimental at 0.x. Its agent orchestration, schedules, web workspace and board interfaces are still evolving and do not yet form a reviewed 1.0 compatibility commitment. Promotion requires the contract and preservation evidence in the [common LastDB app versioning policy](https://github.com/EdgeVector/lastdb/blob/main/docs/app-versioning.md).

A `stable` registry channel is a distribution lane. It does not change the app's declared stability or compatibility promise.

## Supported public surface

The current surface is the documented `lastcorp` command set, options, machine-readable output, web workspace interactions, configuration/environment variables and the manifest's `lastcorp/*` schema identities and keys. Compatible upgrades preserve company, agent, communication, action and card records and their key-based access.

LastCorp 0.5.9 required `papercuts: ^0.4.1` for the ordinary Papercuts subsystem. The optional LastSecrets credential fallback remains optional. Version 0.5.9 removes unsafe automatic interrupted-work requeue from shared bootstrap. Explicit server startup preserves and reports executing work whose owner and children cannot be verified; existing explicit work actions remain available. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.11 separates generic CI observations and advisory verification requests from original-symptom qualification. Those observers no longer close papercuts or overwrite work state from stale evidence. Existing explicit native qualification and fresh source-fix records remain available. Existing stored prompts, records, schedules and cadences are not rewritten.

Version 0.5.13 lets each provider tier use `auto`, the newest model the provider offers, and adds `lastcorp router models` and `lastcorp router model`. Codex's catalog comes from `codex debug models`. Stored `gpt-5.6-*` values from earlier seeding are treated as `auto`. The release changes no schema, key layout, stored data format, SDK or runtime dependency; stored records are not rewritten.

Version 0.5.14 disables shell and desktop tool invocation on non-coding Codex synthesis turns while injecting live repository workflow telemetry into scheduled self-loops, excludes closed/superseded pull requests and retired items from merged delivery counters, and prunes stale worktree branch registrations on retries. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.15 selects accessible `terra` and `sol` models from `codex debug models` when Codex hides them from its TUI list, replaces nonexistent `gpt-6*` offline fallbacks with `gpt-5.6-*`, and strips `#rN` sighting suffixes when closing reopened papercuts on pull request merge. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.16 adds proactive CEO North-Star driving (`north-stars`), isolated `lastdb dev` post-fix qualification dossiers (`qualifications`), log-grounded 2-pass PR shepherding with obsolete/exhausted PR cleanup and ready-PR auto-merge arming, clean-room multi-user ecosystem journey dogfooding (`eco-dogfood`), and cross-repo `DependsOn:` rollout chains plus live production surface anomaly intake (`alerts`). The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.19 updates the public website probe URLs to `https://lastdb.com/` and `https://lastdb.com/apps`. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.20 removes hardcoded sibling app rosters, static repository allowlists, and legacy worktree directory assumptions in favor of dynamic discovery through installed LastDB App Registry receipts (`$LASTDB_APPS_ROOT`), the app's own `lastdb-app.json`, optional runtime topology (`$LASTCORP_TOPOLOGY_FILE` / `~/.config/lastcorp/topology.json`), optional failure-review configuration (`unified-failure-review.toml`), local workspace checkouts, and `AgentState` ownership metadata. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.25 adds project sessions and CEO conflict decisions, accessible in the Projects view and through `lastcorp project`. The new `ProjectRun` schema stores one current execution receipt per project. Project conversations use separate `CommMessage` inbox keys. Existing work-item, worker, and conversation records retain their keys.

Version 0.5.27 avoids nested macOS `sandbox-exec` (`sandbox_apply: Operation not permitted`) on Codex coding turns when LastCorp is already wrapped by LastDB's outer app Seatbelt sandbox (`LASTDB_IN_APP_SANDBOX=1`), preserves supervisor-supplied `GH_TOKEN`/`GITHUB_TOKEN` and configures Keychain-free Git smart HTTP inside Seatbelt, allows `ns-*` slices targeting `lastcorp` through the approved-work dispatcher, and prevents duplicate North-Star slice generation while a goal's latest slice is paused. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.28 hardens `scripts/dogfood_probe.mjs` against slow `/api/overview` hydration and non-agent initial views (such as Projects view) with a `20000ms` sidebar/teammate hydration wait and Teammates nav recovery, increases `run_headless_dogfood_probe` timeout headroom to 35s, and updates `scripts/check-app-versioning.py` with the canonical Python 3.11+ bootstrap. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.29 adds the interactive Studio suite across the web workspace and REST surface: All-Hands War Room roundtable chat and action-plan dispatch (`/api/war-room*`), the keyboard-driven Morning Decision Deck and 24-hour highlight reel (`/api/decision-deck*`), the live Company Floor pulse map and collaboration arcs (`/api/company-floor`), the Over-the-Shoulder Live Coding Spectator drawer with mid-run nudges (`/api/spectator*`), the Project Launch Readiness punchlist and auto-website promotion pipeline (`/api/project-readiness*`), Two-Approach Bake-Off mode (`/api/bakeoff*`), Guardian Scorecards and streaks (`/api/scorecards`), and local-only Chaos Dogfood sprints (`/api/chaos-dogfood*`), plus `/ui-features.css` and `/ui-features.js` assets while keeping `src/ui.html` within the Stage 4 line budget. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.30 adds the fast teammates roster endpoint (`GET /api/roster`) and progressive initial UI hydration, converts overview GitHub pull-request probing to non-blocking stale-while-revalidate refresh with negative caching for missing repositories and partial GraphQL `NOT_FOUND` response parsing, eliminates redundant per-guardian active-work reads and uncached `git log` subprocess spawns on `GET /api/overview`, and compacts finished work-item log projections in `/api/overview`. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.33 repairs the work-repair pipeline: repository existence and reachability are checked before work is queued or a worker starts (confirmed-missing repositories are pruned from Guardian ownership and refused for new work), cross-repo reroutes that contradict the item's own evidence are refused with an explicit owner-decision reason, worker infrastructure, provider and checkout failures carry stable error prefixes instead of being reported as clean no-change exits and are not retried as code attempts, papercut repairs carry the original failing command and environment and are only closed verified after a recorded `QUALIFIED:` re-run, and paused items are re-dispatched only when new evidence changes their evidence key. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

0.6.1 accepts brain 2.x (`brain: ^1.0.6 || ^2.0.0`). Brain 2.0.0 adds a required LastSeek dependency and keeps the brain CLI that LastCorp calls, so either major works. No schema, key layout, stored data format or other dependency changes.

0.7.0 is an incompatible experimental release that rebuilds LastCorp around agents as employees. A new company has one agent, the CEO, which the owner talks to and which starts the rest. An agent is an `AgentDoc` record (hash `company`, range `agent/<id>`) with instructions, a desk, state (working, resting or left), alarms and watches; its mail is `CommMessage` under its ID and its notes are `AgentDoc` records under its ID. Every wake-up is mail, new mail interrupts a running turn, and agents rest and leave by themselves. Removed: the seeded personas and Guardians, hiring and auto-hiring, autonomy loops and schedules, managed intake and owner policy templates, WorkItems as an agent tool, budgets and turn limits, the orchestrator/worker split and the MCP adapter, project sessions, the operations views (shipped, digests, North Stars, KPIs, qualifications, alerts, dogfood, war room, decision deck and the other Studio views), the per-repository merge policy, and every command and web route that served them. The commands are now `serve`, `agents`, `inspect`, `send`, `mail`, `stop`, `charter`, `router`, `tool`, `provider-host` and `schemas`. A merge needs only GitHub's mergeable state and green required checks. The manifest's schemas, keys, access and dependencies are unchanged; records written by earlier versions stay in LastDB as history and are not read or rewritten. No primary-node upgrade is introduced.

0.7.1 moves LastCorp onto the strict LastDB API contract (ported from EdgeVector/lastcorp#97 onto the 0.7.0 code). The manifest declares `app_api_version` 2, drops `field_data_classifications` (never stored by the node) and omits empty `record_keys.alternates`, which the strict publisher refuses. LastCorp reads and writes through `lastdb_app_client` 1.0.0 with the `lastdb_api` 1.0.0 contract types from crates.io; a write takes a JSON object of fields, and a value that is not an object is refused before a request is built. It needs a LastDB that serves app API 2 and requires `papercuts: ^0.5.0`, the Papercuts release on the same contract. No schema, key layout or stored data format changes.

0.7.2 pins those crates to 2.0.0 (`lastdb_api` wire API 62). SDK 1.0.0 speaks API 58 and refuses current LastDB nodes. The manifest stays on app API 2: record keys declare `primary` only, and `record_keys.alternates` and `field_data_classifications` stay omitted. No schema, key layout or stored data format changes. It needs a LastDB that serves app API 2 at wire API 62.

0.7.3 requires `brain: ^3.0.0`, the Brain release on the strict LastDB contract (app API 2). No Brain 2.x release exists at app API 2, so 0.7.2 could not resolve its dependencies on a strict node.

0.7.4 moves to `lastdb_api` and `lastdb_app_client` 2.0.3 (LastDB API 65, home format 17, one schema id per definition). It republishes LastCorp under the new schema ids. No LastCorp behavior or data changes.

0.8.0 moves LastCorp to app API 3. The manifest declares `app_api_version` 3 and its schemas no longer carry `owner_app_id`, which the registry refuses at app API 3. LastCorp builds against `lastdb_api` and `lastdb_app_client` 3.0.0, pinned exactly, and every database command first asks the node for its app API (`GET /v1/version`); a node on another app API gets the plain refusal `app_api_version_mismatch`. The dependencies move to the first releases at app API 3: `brain: ^4.0.0`, `lastsecrets: ^3.0.0`, `papercuts: ^0.6.0` and `shipyard: ^0.3.0`. It needs a LastDB that serves app API 3 and is published on the registry's `api/3` lists only; 0.7.4 stays listed for nodes at app API 2. No schema field, key layout or stored data format changes.

An incompatible public change increments the experimental minor version after compatibility review. Compatible fixes, documentation and release tooling increment the patch. Experimental status does not permit data loss.

Version 0.5.34 adds opt-in agent-owned management and a common Codex runner. The new `agent` and run-scoped `tool` commands use existing AgentDoc/AgentState/AgentRegistry/WorkItem/CommMessage schemas and preserve their primary keys. Management-only native CI captures are separate from actual model delegation evidence. Legacy dispatch, recovery and UI controls refuse managed records; ordinary agents keep the existing execution path. Managed data is never converted back to legacy work automatically. This release is the compatibility floor after managed work is created; do not downgrade that data to 0.5.33. Browser and independently bound Brain execution are not advertised by this initial runner. No engine, SDK, schema, key, primary-data conversion or access grant changes are required.

Version 0.5.35 reports the full unfinished work set from the existing open-item read, with a status-count breakdown that includes paused, pull-request-open and agent-managed work without omitting any other open status. A committed managed-agent wait still cooperates with normal provider teardown, but it now preserves reconciliation when the owned provider process stop is unconfirmed. The release changes no schema, key layout, stored data format, SDK, runtime dependency or access grant; stored records are not rewritten.

Version 0.5.36 adds generic checkpoint/yield and durable owner-action requests, deadline and context for owned work, same-actor continuation after a confirmed provider-turn timeout, and explicit owner resume/reconcile/resolve commands. Root completion requires closed team work; a final reply cannot freeze unfinished ownership. Owner actions use expected-run and work-generation checks with recorded evidence, while live or unconfirmed execution remains protected. Runtime records remain in the existing schemas with their existing keys; no SDK, declared app dependency, access grant, engine or data conversion change is required. Old managed records are preserved for explicit owner reconciliation. A native management capture records stopping a ready child and reconciliation using its actual created work IDs; this does not substitute for a real model deadline, owner handoff or installed delivery result.

Version 0.5.37 reads coordinator birth identity through native process APIs instead of launching `ps`, which the installed app could not execute on an existing native host. Process identifiers still require birth identity to guard against reuse; inaccessible or incompatible identity proof fails closed. It changes no sandbox policy, dependency, schema, key, access grant or engine version.

Version 0.5.38 distinguishes transient CLI backoff from provider quota and checks operational admission before reserving a provider turn. Known cooldowns keep the same agent waiting without consuming a turn or provider slot; unbounded unavailability requires owner attention. A definitive refusal before launch releases only that unspent reservation, while actual started failures retain their execution history and ownership safeguards. It changes no schema, key, dependency, access grant or engine version.

Version 0.5.39 handles `--help` and `-h` for commands before creating a LastDB client or bootstrapping the company. This prevents mutating command help, including `lastcorp hire --help`, from treating help as an operand. The `--` delimiter and values supplied to text options remain literal operands or payloads. The release changes no schema, key layout, stored data format, SDK, runtime dependency, access grant or engine version.

Version 0.5.40 corrects bounds and payload handling in command-help detection and adds native owner feedback through the managed agent's existing inbox. The owner command requires the current run and an idempotent request ID, records sender identity and leaves process ownership, budgets and action approvals unchanged. Managed legacy chat remains disabled. Agents must read owner feedback and PR comments/reviews before merging; a green check does not settle an unresolved review. No schema, key, dependency, access grant or engine change is required. Version0.5.39's accepted-main qualification was stopped after a blocking review finding; it was not used as installed delivery proof.

Version 0.5.43 adds optional `fast_model_mode`, `normal_model_mode` and `hard_model_mode` fields to `ProviderCredit`. Explicit model updates store `auto` or `pinned` beside the unchanged plain model identifier. A named model selected again stays pinned even if its name matches an old Codex seed. Missing-mode records retain the seeded-name compatibility behavior until an explicit update; raw `auto` still requests discovery. Model probing, operational and read-only dispatch, CLI labels and web labels use the same stored-mode interpretation. Existing records, default profiles, keys, SDK and runtime dependencies are not rewritten. Older clients continue to receive plain model names; they need this release to honor the separate pin mode for legacy seeded names.

## Version sources and release evidence

`lastdb-app.json` and `Cargo.toml`'s package version produce the release. Runtime version output derives from `CARGO_PKG_VERSION`. `Cargo.lock` repeats the root version as generated resolution metadata; it is updated with the package rather than defining an independent release. Dependencies and internal data-format versions are independently versioned.

The canonical vendored checker runs in the existing source gate. Retain the real native signed Papercuts dependency installation, candidate prepare/probe, keyed work-item operations and reopen path, binary/package checks, accepted-main release asset and asset-install verification. Review actual CI results and owned cleanup before publication. Source alignment alone does not prove those operations or establish 1.0 readiness.

0.5.44 separates running provider identity from the registry bootstrap path and adds durable native run outcomes. No dependency, external app scope or schema change is introduced beyond 0.5.43.

0.5.46 automatically carries the full immutable root assignment and its content digest to every agent turn. Delegated tasks and mutable plans remain separate. App-owned Codex workers explicitly disable connected app/plugin tools; authenticated release effects use native controls. No dependency or schema change is introduced.

0.5.47 preserves confirmed provider health failures as durable availability waits. The captured cooldown survives unrelated health updates, started turns remain charged, and only unstarted reservations are refunded. Owner stops, committed checkpoints and unknown-cleanup fences retain priority. Work, native effects, model choice and provider isolation remain unchanged. No dependency, schema or host schedule change is introduced.

0.5.48 adds the owner commands `lastcorp agent rename` and `lastcorp agent rename-repo`. A rename copies a legacy agent's registry, state and documents to the new id with the given text replacements and deletes the old records; the ActionLedger keeps its history. `serve` refreshes its roster every minute, so a renamed or newly hired agent starts without a restart, and an agent loop ends when its registry record is gone. No dependency, schema or key layout change.

0.5.49 makes native team roots employee orchestrators and descendants working subagents. Orchestrators use a pinned stdio MCP management adapter, disabled generic execution and read-only workspace/Git permissions; workers retain implementation tools and recursive delegation. Role is derived from immutable native team identity and bound into provider launch/outcome scope. Employee publication requires exact native worker producer provenance. Existing work, claims, budgets, receipts and gates remain; stopped work resumes under the new boundary without rewriting historical implementation. No schema, dependency, access-grant or primary-node upgrade is introduced.

0.5.50 fixes `lastcorp agent rename`: it no longer writes fields that `AgentRegistry` does not declare, and a run interrupted after copying documents resumes by replacing those copies. No dependency, schema or key layout change.

0.5.51 keeps the Codex tool-routing host enabled for employee MCP management while preserving disabled OS execution, read-only workspace/Git grants and native policy. An employee turn that cannot complete work and used no authenticated management operation parks for owner attention rather than spending repeated turns. No reply-text matching, automatic effect replay, schema, dependency or grant change is introduced.

0.6.0 is an incompatible experimental release that removes the retired legacy work pipeline. Removed: the CEO proposal routing and CTO contract-review gate for non-managed WorkItems, the worktree coding worker and its interrupted-run recovery, the PR shepherd, cross-repo re-routing, verify-and-map, the legacy papercut WorkItem reconciliation and human-gate reconciliation, North Star goal-ideation slices that wrote `cto_review` WorkItems, the Decision Deck work and PR cards (with the merge action), the worktree spectator (`/api/spectator*`), the two-approach bake-off (`/api/bakeoff*`), `/api/work/{id}/dismiss`, `/api/diagnostics/work-run-integrity`, `/api/work/diagnostics/failure-concentrations`, the `lastcorp autonomy reconcile` command, the legacy import path of `lastcorp agent run` (`--work`, `--expected-work-revision`, `--expected-worker-revision`, `--confirm-legacy-stopped`, `--legacy-stop-evidence`), the `RETIRE_WORK` schedule directive, the Stage 4 self-change read gate with `lastdb-read-allowlist.txt`, and the matching web controls. The app no longer declares the `lastcorp/WorkerRun` schema or its read and write access; existing WorkerRun records are left untouched in LastDB, and LastCorp no longer reads or writes them. Overview work items no longer carry `worker_run` or `founder_action`, roster agents no longer carry `merged_pr_count`, scorecards no longer report first-try-green or average diff size, and company-floor stations no longer carry `diff_stat` or `pr_url`. Managed agents, managed intake (`propose`, `execute`, `intake`, `/api/work`, `/api/work/{id}/action`, `/api/work/{id}/retry`, `RETRY_WORK`, `DISPATCH_WORK`, autonomous papercut intake and North Star P2 dispatch) and every other schema, key and access grant are unchanged. Finished legacy WorkItems remain readable through the existing keys; a legacy WorkItem accepts no further actions. No dependency or primary-node upgrade is introduced.

## 0.9.0

This release requires LastDB app API 5. Nodes on earlier app APIs must use the previous compatible release. Required app versions are `brain ^5.0.0`, `lastsecrets ^4.0.0`, `papercuts ^0.7.0`, `shipyard ^0.4.0`.

## 0.10.0 (proposed)

This experimental minor release requires LastDB app API 6 and pins both `lastdb_app_client` and `lastdb_api` to 7.8.0. Keep 0.9.4 on nodes that serve app API 5.

The candidate requires signed releases of `brain ^6.0.0`, `lastsecrets ^5.0.0`, `papercuts ^0.8.0` and `shipyard ^0.5.0` on the API 6 registry. LastCorp accepts both legacy string-version receipts and version 1 receipts with `app_version`. The native host still requires pinned registry trust before confirming delivery. Schema fields, primary keys, alternate keys and stored records are unchanged.

## 0.10.1

Clicking an unread message in the owner's inbox marks only that message read. The owner mail response includes the message range key for this action. The existing bulk action, agent mail handling, schemas and stored keys are unchanged.

## 0.10.2

Owners can reply inline to inbox messages. New runtime notices to the owner use the affected agent's ID as the sender and retain the notice kind. Agent inboxes, stored keys, schemas and existing records are unchanged.

## 0.10.3

Adds database-backed agent deliverables, browser preview and download links, and a read-only files viewer. New AgentDoc keys use the company file/ prefix for metadata and a separate per-file hash for inline content. Existing schemas, access grants and stored records stay unchanged. The page labels an active agent Working and one awaiting execution Ready.

## 0.11.0

Employees have lasting responsibilities and find their own work. The new `assign` tool lets a boss replace an employee's responsibilities, change its regular wake-up or give it a break; the first agent assigns its own. New employees wake up every 4 hours by default. An existing employee gets the default wake-up at its first turn on this release; until then nothing about it changes. The new `read_file` tool returns a saved text file so another agent can check it. The `wake` alarm ID is reserved, and an agent cannot cancel its own. Agent records gain the optional `on_break` value. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.11.1

The owner comes first. An agent with new mail from the owner starts its turn even when every slot is taken, and other agents' mail no longer interrupts a turn that answers the owner. The page shows an agent that waits for a free slot. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.11.2

Every agent, workers included, checks Brain before it asks the owner, and saves the owner's answer there. This is part of each turn's instructions, so it also holds for agents that already exist. The `app` tool's description names its `stdin` argument. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.11.3

Agents decide what they can and no longer wait for the owner. `ask_owner` is a new tool and the only way for an agent to ask the owner something: LastCorp first searches Brain and the company's GitHub repositories itself, and sends the question only when the agent repeats it with what it read. `send` to the owner now needs `needs_answer: false`, which marks a report or a reply. `github_search` is a new tool that searches the organization named in `LASTCORP_GITHUB_ORG`. The instructions in each turn say that what is built or documented is decided, that an open question stops only the act it is about, and that nobody takes a break because of one; they also hold for agents that already exist. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.11.4

Every 10 minutes (`LASTCORP_BRAIN_CHECK_SECS`) LastCorp looks in Brain for new and changed decisions and preferences and mails the first agent a list of them. The first look covers 7 days. The first agent's record keeps the time of the newest one in a new optional field, `brain_seen`; older versions ignore it. An agent that read the owner's mail and rests without writing back now has the last words of its turn sent to the owner as its answer. Schemas, keys, access grants and dependencies are unchanged.

## 0.12.0

Agents see who else works on a repository. `work`, `claim` and `release` are new tools. `work` combines the Situations app, a new declared dependency (`situations: ^0.8.0`), open pull requests, and the claims and unfinished worktrees that the program in the new setting `LASTCORP_WORK_COMMAND` reports. Without that setting, those two parts are left out. The instructions in each turn say that a free piece needs no confirmation; they also hold for agents that already exist. Schemas, keys, access grants and stored records are unchanged.

## 0.12.1

A claim covers everyone under the agent that made it. When a worker calls `claim` for a change that someone above it already claimed, LastCorp renews that claim, adds missing paths and lets the worker start. `work` marks such a claim with `covers_you` and does not count it as in the way. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.12.2

The page of an agent shows what it does right now, step by step, and below that the conversation with it; a message interrupts its work, and the page says whether the agent is on it. Responsibilities, mail, notes and the rest are folded away. The list on the left shows running workers under their employee. `GET /api/agents/{id}/live` is new; `/api/company` and `/api/agents/{id}` gained the fields `doing`, `failure` and `talk`.

Two faults that stopped a company without a sign are fixed. Receipts of model runs were kept without end and new runs were refused for good at 1024 of them; the oldest finished receipts are now retired. A turn that could not start was started again at once, which showed as "working"; it now waits, the page says why, and the owner gets one message after three failures in a row. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.12.3

The page of an agent is only the conversation with it. Between the messages it shows how long the agent worked, with the steps on a click, and at the end what it does right now. Responsibilities and the button that stops the agent are behind **…**; run counts, mail, notes and alarms are no longer on the page. The list on the left shows names only. Messages you see in the conversation count as read. `GET /api/agents/{id}/live` now returns the last 30 turns in `turns` instead of one turn; they are kept in memory only, so they start empty after a restart. The messages in `talk` carry their `range`. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.12.4

`lastcorp open` shows the Mac app. When the app is not on the Mac, the command downloads the published bundle from this repository's `desktop` release, checks its checksum, that its signature is this publisher's Developer ID and that Apple notarized it, puts it in `~/Applications` and opens it. An app that is already there is opened and never replaced; something else with its name is refused. On a machine or in a session with no Mac desktop the command prints how to reach the page instead. It needs no database. Schemas, keys, access, stored data and dependencies are unchanged.

## 0.12.5

The owner's page refuses a request whose `Host` is not `127.0.0.1` or `localhost` at the served port, or whose `Origin` is another page's. Unread mail is read a page at a time until read mail is reached, no longer from the newest 200 messages only, and the owner's unread count and **Mark all read** cover all of it. `lastcorp agents` takes `--active` and `--json`, its columns fit the longest id, and `lastcorp <command> --help` prints help without running the command. The running company reads the list of agents again only after an agent record changed. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.12.6

The company's records can live in a database of their own. `LASTCORP_DATABASE`, or the one line of the file `company-database` in the app data folder, names it, and every read, write and changes call of LastCorp then names that database. The app still starts on its ordinary socket, so its dependencies keep their own database. With neither set, LastCorp uses the default database as before. A value that is not a database name stops the command. Place the schemas first with `lastdb --db <name> app prepare lastcorp`. LastCorp copies no records between databases. Schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.12.7

The Situations dependency is `situations: >=0.8.0 <0.10.0` (was `^0.8.0`), so LastCorp runs with Situations 0.8.x, the version on the stable channel, and with 0.9.x. Situations 0.9.0 only adds to what LastCorp reads: the brief's JSON gains fields and the old ones are unchanged. The earlier range kept an installed Situations at 0.8.x. The release changes no schema, key layout or stored record.

## 0.12.8

`lastcorp access full` lets the agents use the computer the way the owner's terminal does: all files, the owner's sign-ins and local services. The choice is one line in the file `agent-access` in the app data folder, and each turn reads it. The default is `desk`, the limits of the versions before. An agent's secretary keeps those limits. The release changes no schema, key layout, access grant, dependency or stored record.

## 0.12.9

The action ledger and the route log keep 30 days. `lastcorp serve` deletes their older rows when it starts and then once a day. Nothing in LastCorp reads the two logs. A LastDB manifest cannot give a schema an expiry, so the app deletes the rows itself, with the write grant it already has on its own schemas. The first start with this release deletes every row of the two logs that is older than 30 days. The release changes no schema, key layout, access grant or dependency.

## 0.14.0

An agent's turn can run on Claude Code, Antigravity or Grok Build as well as on Codex. Before each turn LastCorp takes the first AI program, in the owner's order, that is enabled, signed in and healthy. A turn that has started stays on its program. The route log, the health record and the cooldown of a turn belong to the program that ran it. With no program ready, the refusal names the soonest cooldown, or why the first program in the order cannot be used. While none is ready, LastCorp looks at the sign-ins again at most once a minute, so a sign-in made while it runs is found. `lastcorp router order <program>...` sets the order: the named programs first, the others after them in the order they had.

Each program runs a turn with the owner's own sign-in, the company tool as the only tool server of the turn, and its own sandbox around what the model runs. A limit that the program does not confirm before the model starts stops the turn:

- Claude Code: a limited agent has the shell, web search and the company tool. Its file and fetch tools stay off, because Claude Code's sandbox covers shell commands only. The turn starts only after Claude Code reports that the sandbox is on, cannot be left, hides everything outside the allowed folders and denies local addresses.
- Antigravity: the turn has a configuration folder of its own, and starts only after Antigravity shows that it honors that folder. The shell reaches web addresses only. Antigravity ends a turn at an action it would have to ask a person about; LastCorp reports that action. Full access is not applied to it: an agent on Antigravity is limited whatever the owner chose.
- Grok Build: its sandbox cannot keep its sign-in file or the turn's variables from the model's commands, so it takes turns only when the agents have full access (`lastcorp access full`). The secretary then runs with read tools in Grok Build's sandbox, with no shell and no web. The turn starts only after Grok Build lists no server that comes from the owner's account.

The helper's request names the program. A request without a name is a Codex request, as before, and a Codex run keeps the scope digest of earlier versions. The helper refuses the folders `.gemini`, `.antigravity` and `.grok` as a workspace, as it refuses `.claude`.

The sign-in checks read the sign-in: Codex is no longer taken as signed in when it answers "Not logged in", Antigravity is asked with `agy login --status` and Grok Build with `grok whoami`. Model names that the programs withdrew (`gemini-3.8-flash-medium`, `grok-4.7-build-fast`) count as "automatic" where they were seeded and never chosen. No schema, key, dependency or stored record changes.

## 0.13.0

The owner's conversations with the agents are chat records. Three new schemas hold them: `lastcorp/ChatRoster` (the agents and the sides that have written), `lastcorp/ChatThread` (one record for each side of a conversation) and `lastcorp/ChatMessage` (that side's numbered messages). A side is `a` for the agent, `m` for the owner at this computer, or `p-` and 8 hex characters for the owner on one phone; each record has one writer. `lastcorp serve` copies the mail between the owner and an agent into these records, once for each message. The first start copies the newest 200 messages of the owner's inbox and of the inbox of each agent that has not left; an agent that left gets its history when its page is opened. A message that a phone writes on its side goes into the agent's inbox as mail from the owner, with the same id and time. The owner's page reads a conversation from the chat records. Mail (`CommMessage`) and the agents' work are unchanged.

The chat records can live in a database of their own, so that a phone holds them and nothing else. `LASTCORP_CHAT_DATABASE`, or the one line of the file `chat-database` in the app data folder, names it; with neither set, they are in the database of the company's records. A value that is not a database name stops the command. Place the schemas first with `lastdb --db <name> app prepare lastcorp`. LastCorp copies no chat records between databases; after a change of the chat database, the first start copies the mail again as above.

The manifest declares the three schemas and gives the app read and write access to them. Existing schemas, keys, dependencies and stored records are unchanged.

## 0.15.0

The owner's page connects a phone. **Phone** shows a code, also as a QR code, that LastCorp on an iPhone scans. For each code LastCorp makes a new node key for the phone, lets that key write the chat database and reads the share link of that database; the code holds the key's seed and the link. The phone is a LastDB node of its own. It joins the chat database and writes one `lastcorp/ChatThread` record under the hash `company` with its side as the range; that record is how the page knows the phone is connected. A code works for 5 minutes. The key's first access lasts 10 minutes and is not renewed, so a code that no phone used gives nothing after that; when the phone says hello, LastCorp renews its access for a year. For a phone that the owner removes on the page, LastCorp stops the renewal; LastDB then ends the access at the end of the current grant period, at most a day later. The seed and the code are in no log and no file, and LastCorp keeps neither after the page has them.

The manifest declares the `databases` extension, which LastCorp uses for the grant, the share link, the list of members and the removal, on the chat database only. A phone is connected only when the chat records have a database of their own (`LASTCORP_CHAT_DATABASE` or the file `chat-database`), because a phone gets all of the database it joins. `POST /api/phone/connect`, `GET /api/phone/connect`, `GET /api/phones` and `POST /api/phones/{side}/remove` are new. Schemas, keys, the read and write lists, dependencies and stored records are unchanged.

## 0.15.1

Corrections to the phone connection and to the chat records. No schema, key, read or write list, dependency or route changes; stored records are not rewritten.

A phone is connected when the database says that the phone's own node key created its hello record; a hello that another member wrote does not count. What decides is in the grants: a member of the chat database with a first access (10 minutes, not renewed) and its own hello gets its access renewed whenever LastCorp sees it, which is when the page asks, when the phones are listed and when `lastcorp serve` starts. So a hello that arrives after the 5 minutes of the page, or while LastCorp was stopped, still connects the phone while the first access lasts. The end of the 5 minutes removes nothing. A member that was removed is never renewed again. A new code still removes the code before it.

**Connected phones** lists the members of the chat database other than this computer whose access is or was renewed, with the time from their own hello record. LastCorp does not record which members it made, so a member that another program added to the chat database is listed too. A removed phone leaves the list when LastDB ends its access, at most a day later. `POST /api/phones/{side}/remove` answers 404 when no member has this side and 409 when more than one has; it never removes this computer's own key, which LastCorp takes from the creator of the first agent's record. `GET /api/phone/connect` adds `waits_seconds` to the state `expired`: above 0 while a late hello still connects the phone.

The page drops the code and its QR code when the code is connected or ended and when the owner leaves **Phone**, and then empties the clipboard if the code was copied there. Every answer of the page carries `X-Frame-Options: DENY` and `Content-Security-Policy: frame-ancestors 'none'`.

Chat records: mail that was sent more than 10 minutes before the newest message of its side is history and is not copied into the chat records, so a start no longer copies earlier messages a second time. A phone's message that was written more than 2 minutes before it arrives is filed in the agent's inbox under the time of its arrival, where the agent reads it; its `sent_at` stays the phone's time. That time is first written to the side `a` thread's `delivered_json` under the key `_pending`, which is no side. A phone's message of more than 60000 bytes is passed over like other messages that cannot be mail. A message from a phone brings an agent that left back to work only when the message is valid.

## 0.16.0

Agents have short names for the phone's list. `spawn` takes `short_name` (1 to 18 characters), and `assign` sets it for any agent under the caller, workers included; the first agent also sets its own and is told to name every agent that has none. Agent records gain the optional `short_name` value, and the `agents_json` of `lastcorp/ChatRoster` carries it as `short`; when two agents have the same one, the later agent goes without. An agent without a short name is listed by its full name, as before. Schemas, keys, access grants, dependencies and stored records are unchanged.

Agents write their status line for the phone. The new `headline` tool stores one plain sentence in the optional `headline` value of the agent record, and every turn's instructions ask for it. `lastcorp/ChatThread` gains the fields `headline` and `active_at`, both written on side `a`. This is an additive schema change: an upgrade of the app places it in the default database, and a chat database of its own needs `lastdb --db <name> app prepare lastcorp` again before `lastcorp serve` runs this version, because LastDB refuses a field that the schema there does not declare.

## 0.17.0

The owner can read the company's files on a phone. `lastcorp serve` publishes the newest 200 files into the chat database: one record for each file, with the file attached, and one index record that lists them. A new schema, `lastcorp/ChatFile`, holds both, and the manifest gives the app read and write access to it. It happens only when the chat records have a database of their own. A file of more than 33554403 bytes is too large to attach and is not listed. LastDB links an attached file to its original path, so LastCorp keeps a copy of each published file in the folder `chat-files` beside the agents' desks (`~/.local/state/lastcorp/worktrees` unless `LASTCORP_WORKTREE_ROOT` or `XDG_STATE_HOME` says otherwise). Existing schemas, keys, dependencies and stored records are unchanged.

An upgrade of the app places the new schema in the default database. A chat database of its own needs `lastdb --db <name> app prepare lastcorp` again before `lastcorp serve` runs this version. Until then no file is published and the step is tried again every 30 seconds; mirroring and delivery go on.

## 0.18.0

The owner's page takes the look of LastCorp for iPhone. The list of agents is a dark sidebar: each agent has an avatar with its initials, its short name when it has one, the time of its last change and one status line (working, waiting for a place, resting or cannot work, then the agent's own status line or summary). A bar at the top shows one piece for each agent that is here, lime for the ones that work. Inbox, Files, Charter and Phone moved from the top of the page to the foot of the sidebar. A conversation has a head with the agent's name, its state and for how long; replies are bubbles, days are separated, the message box is a rounded field with a round send button, and the card about the agent opens from an info button. The frame of the page shows before the company has loaded.

`GET /api/company` gains `unread` on each agent: the count of unread mail to the owner that this agent wrote. The page shows it on the agent's row. No other response, route, command, schema, key, access grant, dependency or stored record changes.

In LastCorp's Mac app from 0.7.0 the page asks the window to let it draw the top (`plugin:window|set_title_bar_style`), and marks the head of the sidebar and of a conversation with `data-tauri-drag-region` so the window moves by them. In a browser, and in an older Mac app, the page keeps the window's own top.

## 0.18.1

`GET /api/company` no longer carries `provider`. Reading it ran the sign-in check of every AI program (one command of each program) and an upsert of each program's `lastcorp/ProviderCredit` record on every request, and the owner's page asks for the company every 3 seconds, the Mac app every 5: an answer took 3 seconds or more. The page has not read the value since 0.12.3; `lastcorp router status` gives the provider state. The page also starts no new request for the company while one has not answered. Commands, schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.18.2

macOS no longer asks again about Photos, iCloud Drive or the media library after every update. It keeps the owner's answer to such a question by the path of the program that launchd started, and counts every process below that program, an agent's `find` included, as the program. The provider host was started from the registry install, whose path is new in every version, and the binary carried the linker's ad hoc signature, which names one build.

`lastcorp provider-host install` now keeps a copy of the program at `<app data>/provider-host/launcher/lastcorp` and writes a LaunchAgent that starts `provider-host launch` from there. The launcher starts the installed host (`current/source/dist/lastcorp provider-host serve`) as a child, passes on SIGTERM, SIGINT and SIGHUP, and leaves with the host's exit code. The copy stays as it is until the launcher itself changes, so macOS sees one program at one path across app versions. A host that launchd still starts directly is drained and moved behind the launcher by the next `provider-host install`, under the same rules as an upgrade; the host, its identity checks, its socket and its records are unchanged.

CI signs the darwin-arm64 release binary with the Developer ID (identifier `com.edgevector.lastcorp`, secure timestamp) before the checksum is taken. A run that cannot read the signing secrets, such as a pull request from a fork, leaves the linker's signature and says so in its summary. A source build is not signed.

An agent with full access is told to stay out of iCloud Drive, the Photos library and the media library as well as the folders named before, and not to run `find`, `mdfind` or `mdls` over the home folder. Commands other than the new `provider-host launch`, schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.18.3

A provider host that launchd still starts directly now moves behind the launcher of 0.18.2 by itself. `provider-host install` could not move it while a company was registered with the host, and a company is registered for as long as it runs, so on a Mac with a running company the move never happened. When such a host starts (after an update, a login or a restart) and the LaunchAgent does not yet start the launcher, it starts `provider-host install` in a session of its own and leaves before any company registers; `install` writes the LaunchAgent that starts the launcher and loads it. It tries once for each installed binary (`<app data>/provider-host/launcher-move`); if the move fails, launchd starts the host again and it serves as before. Commands, schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.19.0

Every employee has a board: cards in Next, Doing, Waiting and Done, in the new schema `lastcorp/Card`. A card is one record with its own id; `board` (the employee's id), `state` and `waiting_on` are alternate keys. New agent tools `board`, `card`, `card_update` and `card_drop`; new commands `lastcorp board` and `lastcorp card`; new page **Boards**.

Incompatible for agents: an employee that starts a worker with `spawn` names a `card` on its board, and a call without one is refused with the list of its open cards. The new worker, its first mail and the card's move to Doing are one write. Hiring an employee and a worker's own helpers need none. `ask_owner` takes an optional `card` and moves it to Waiting with the question. `assign` with wake `off` answers with the open cards. When an employee is stopped or leaves, its open cards go to the nearest boss who is here, who gets mail about them.

The agent record gains an optional `card`. An older version ignores it and the card records; an agent record that an older version rewrites loses its `card`.

The manifest no longer declares `lastcorp/WorkItem`, which nothing has read or written since 0.7.0, and the app no longer asks for access to it. Dependencies and the other schemas are unchanged.

An upgrade of the app places the new schema in the default database. A company database of its own (`LASTCORP_DATABASE` or `company-database`) needs `lastdb --db <name> app prepare lastcorp` right after the upgrade. Until then a turn says that its board cannot be read, and an employee cannot start a worker; everything else goes on.

## 0.19.1

`lastcorp serve` places the app's schemas in the company's database when it starts, if that database is not the default one. An upgrade places them in the default database only, so 0.19.0 needed `lastdb --db <name> app prepare lastcorp` before boards worked; that step is no longer needed. It uses the `databases` extension that the app already declares. If a schema cannot be placed, the company works on and the step is tried again every 30 seconds. A separate chat database is unchanged. Commands, schemas, keys, access grants, dependencies and stored records are unchanged.

## 0.20.0

Every employee has a list of projects that it drives, in the new schema `lastcorp/Project`: `driver`, `state` and `reviewer` are alternate keys. The states are active, review, complete and dropped. The driver submits a project with its result once the project's cards are finished; the nearest boss who is here, or the owner for the first agent, completes it or sends it back. A driver changes or drops only the projects that it started itself. New agent tools `projects`, `project`, `project_update`, `project_submit` and `project_review`; new commands `lastcorp projects`, `lastcorp project` and `lastcorp project-review`; the **Boards** page lists the projects and lets the owner decide.

Employees run their boards in parallel. Up to 12 agents work at the same time (4 before); `LASTCORP_MAX_ACTIVE` can only lower that. Workers leave 3 of these places to employees, and share the others evenly between the employees who started them. The native provider host takes 18 model calls at the same time (6 before). The tool `board` takes `state`, `project` and `limit`, counts the cards in each column, and shows the whole company with the id `all`. Each turn asks an employee what its projects still need, and to start a worker for every card that can go now.

`lastcorp/Card` gains the optional field `project`, and the tools `card` and `card_update` take it. An older version ignores projects; a card that an older version rewrites loses its `project`. When an employee is stopped or leaves, its open projects and the reviews that waited for it go to the nearest boss, together with its cards. Dependencies and the other schemas are unchanged. `lastcorp serve` places the schemas in a company database of its own, as since 0.19.1.

## 0.20.1

When a supervisor changes a project, its driver gets mail with what changed, in the same write. Before, a resting driver did not notice, and a working one went on from the old text. Schemas are unchanged.

LastCorp no longer depends on `shipyard`, which is being retired. Nothing in LastCorp called it.

## 0.20.2

A turn asks the provider host again for up to 15 seconds before it gives up, and the reason and the log name the real problem. Before, one slow answer stopped the agent for 30 seconds. The page no longer says that an agent cannot work while its next try is working. A sign-in check that gives no answer in time keeps the program's last known state; before, it counted as signed out and could send the turn to another program. Schemas are unchanged.

## 0.20.3

The provider host reads each finished run receipt once. Before, every check and every turn read all kept receipts again, one after the other, so many agents starting together waited for each other. Schemas and stored files are unchanged.

## 0.20.4

Every saved file opens inside the page. A file is text when its bytes are text, whatever its name, so patches and scripts show; before, only a fixed list of name endings counted. Images and PDFs show in the same dialog, and the link that left the page is gone. Schemas and stored files are unchanged.

## 0.20.5

The existing information panel shows the provider and model for each agent's current active route when the owner opens it, and says that the identity is unknown when no authoritative active route exists. The panel reads only the in-memory admitted route state, refreshes on demand and adds no persistent page clutter. Commands, schemas, keys, dependencies and stored files are unchanged.

## 0.21.0

A phone is connected through the Devices app, a new dependency that LastDB installs with this version. Devices makes the phone's node, grants it the conversations and keeps it on the owner's list of devices; before, LastCorp did this itself and the list did not show the phone. The code on the page keeps its form, so every LastCorp on a phone reads it. Phones that are connected stay connected, and LastCorp still removes them. Schemas and stored files are unchanged.

## 0.22.0

An employee has two tabs on the page, **Chat** and **Board**. **Boards** is now **Work**: what needs the owner, then one line for each project of the company with its progress. The owner gives work in the conversation, so the fields for a project and for a piece of work are gone from the page, with the routes `POST /api/projects` and `POST /api/boards/{id}` that only they used; the commands `lastcorp project` and `lastcorp card` stay. `GET /api/boards` returns open cards only, and each project says how many of its cards are finished (`cards_done`).

`waiting_on` of a card has at most 100 characters when an employee sets it (500 before): who or what the card waits for, with the rest in `detail`. Stored cards with a longer text stay as they are. A finished card can become part of a project only when it was finished after the project started and is on its driver's board. Schemas, dependencies and stored records are unchanged.

## 0.22.1

The repository-generic GitHub merge operation is disabled and always refuses without a merge, update or delete write, routing accepted delivery to the native integration owner. Schemas, dependencies and stored records are unchanged.

## 0.22.2

The provider host finishes a run receipt that its turn left unfinished because the provider's stop could not be confirmed, once that provider's process and process group are provably gone. Before, one such receipt stopped every agent until someone repaired the file by hand. A receipt that a live turn holds, one whose provider never started and one whose provider may still run stay as they are. Schemas, dependencies and stored records are unchanged.

## 0.22.3

When the provider host takes no turns, the notice now gives the host's actual reason: another version is changing over, an earlier turn could not confirm that its model program stopped, an earlier action or the starting LastCorp cannot be accounted for, or it is finishing its turns before it stops. Before, every such case read "draining or changing versions". Schemas, dependencies and stored records are unchanged.

## 0.22.4

Isolated Anti Gravity turns reuse the host's existing authentication while keeping their per-turn Gemini directory. Provider order, model selection, employee responsibilities, ownership, schedules, short names, fallbacks and safety boundaries are unchanged. Schemas, dependencies and stored records are unchanged.

## 0.22.5

Concurrent Anti Gravity routing admissions share one bounded authentication refresh and briefly reuse an unknown result, while final selection still requires the same healthy and eligible provider state. Provider order, model selection, employee responsibilities, ownership, schedules, short names, fallbacks and safety boundaries are unchanged. Schemas, dependencies and stored records are unchanged.

## 0.23.0

The provider host now answers whether an AI program is signed in. LastCorp runs inside LastDB's app sandbox, which cannot read the keychain, so Antigravity always looked signed out there although its turns, which the host starts outside the sandbox, had a working sign-in. Without the host's answer the last known state stays.

The AI Settings page shows the sign-in of each provider. `Sign in` starts the maker's own sign-in command in the provider host, where no page or agent turn can end it early; it stays open for ten minutes. `Use first` moves a provider to the top of the order in one step. A sign-in check that finds nothing new no longer rewrites the provider's record, so a change on the page is no longer refused because of one.

A provider host of an earlier version does not know the new operation; until it has changed over, the last known sign-in state stays. Schemas, dependencies and stored records are unchanged.

## 0.23.1

AI Settings is a page of the main window, in the window's own style, and the sidebar opens it. The address `/settings` opens the window on that page, so the Mac app's existing menu line works unchanged; the separate page is gone. Each change is saved as it is made, so there is no Save button. The `/api/settings/ai` routes, schemas, dependencies and stored records are unchanged.

## 0.23.2

The model lists in AI Settings look the same in the Mac app as in a browser. Nothing else changes.

## 0.23.3

Boxes, avatars, messages and fields in the window have half the corner rounding, and buttons are rounded rectangles instead of pills.

Each agent has a shape (circle, triangle, star or cloud) in place of a square. The shape of a working agent moves slowly and shakes now and then; a resting one stays still, and nothing moves when macOS is set to reduce motion. Routes, schemas and stored records are unchanged.

## 0.23.4

A busy Mac no longer stops turns on Antigravity. LastCorp checks once for each Antigravity binary that a private configuration folder is honored, instead of before every turn, as it does for Grok Build. These checks may take two minutes, and one that gets no answer says so. Routes, schemas and stored records are unchanged.

## 0.23.5

The page has a Bug Report button, which posts what the owner writes, and a state snapshot unless they remove it, as a public GitHub issue from their GitHub account. LastCorp can also post problems it notices by itself; this is off until the owner turns it on in AI Settings. What LastCorp writes in a report names no agent. The choice is one file in the app data folder. Schemas and stored records are unchanged.

## 0.23.6

The buttons at the bottom of the sidebar are one small row of icons; each names itself when the pointer rests on it. At the right of that row is an icon for each AI provider with a light: green is available, a check on the green is the one new work goes to, red is signed out, out of credits or not answering, and a gray ring is not connected. The new route `GET /api/ai/status` gives the page these lights. Schemas and stored records are unchanged.

## 0.24.0

The Mac and web sidebar shows the people still here, including those resting. “Show who left” opens the history on demand. The company reads the roster at startup and keeps it current from LastDB changes. The window keeps the last twelve conversations in memory, checks for changes when opening one, and displays live activity independently. The full inspection endpoint and CLI remain available. No records, keys, or permissions change.

On macOS the local web server requests user-initiated priority on its own threads. Supervised agent work stays at background priority. A launchd job configured with ProcessType Background caps the entire process, including its web threads.

## 0.24.1

The sidebar reuses provider records while the company change feed is current. A provider change, a feed gap or a stale feed causes a fresh batched read. The lights still account for elapsed cooldowns and current access. Routing and edits continue to read the authoritative records.

The owner page labels reads triggered by a selection or retry as `lastcorp.foreground`. Compatible macOS nodes can prioritize those reads. The label changes no permission, and older nodes still serve the same requests. Periodic refreshes and agent work keep the ordinary client label.

## 0.24.2

AI Settings opens at once with what LastCorp already knows. The sign-in checks run behind it, through the new route `GET /api/settings/ai/checked`, and the page fills in their answer. `GET /api/settings/ai` starts no program any more, so its `authentication_fresh` is false.

LastCorp reads how much of the Antigravity plan is left from `agy usage`. When a limit on the models it uses is spent, Antigravity is unavailable until the reset time that Antigravity gives, in the lights, in AI Settings and for new turns. More of Antigravity's own quota messages count as a spent limit instead of a short failure.

The provider host's LaunchAgent has ProcessType Standard instead of Background, under which sign-in checks starved on a busy Mac. Agent turns still run in the background. An installed host rewrites its LaunchAgent once, when it first starts as this version. Schemas and stored records are unchanged.

## 0.24.3

A pinned Codex model that OpenAI has retired no longer stops every Codex turn. When the model is gone from the list of models that the Codex sign-in can use, turns run on the newest one for that tier. The owner's choice stays stored, and AI Settings marks it as retired and names the model in use. A turn that a provider refuses because of its model now says so. Schemas and stored records are unchanged.

## 0.24.4

- `github_merge_plan` and `github_merge` now say what the agent can do next instead of sending it to a "native integration owner" that no agent is. A pull request that fell behind its base waited there while agents looked for that owner; the plan now tells the agent to update its own branch.
- Agents still cannot merge: both calls stay read-only and refuse as before, with the same `code`.
- No schema, key, stored data format, access grant or dependency changes.

## 0.24.5

- When an agent leaves or is stopped, LastCorp ends its claims on files. Before, they kept refusing everyone, also the agent's own boss, until they expired up to two hours later. `work`, `claim` and `release` also end a claim that an agent which left still holds.
- `release` with a topic that the agent does not hold now fails and names the claims it does hold. Before, it answered as if the claim had been released.
- Claims of the owner's other agents and of agents that are still here are not touched. No schema, key, stored data format, access grant or dependency changes.

## 0.24.6

- New tool `github_close_pr`: an agent closes a pull request that it, or an agent under it, opened with `github_open_pr`. That tool now ends the description with a hidden line that says which agent opened it, as a hash. Pull requests without that line are refused, so older ones and those of other people and tools stay as they are. The reason goes on the pull request as a comment, and the branch stays. Before, agents had no way to close one and asked the owner.
- `ask_owner` says that the team's own pull requests, branches, cards and helpers are not questions for the owner, and that a commitment means one to someone outside the company.
- Merging stays refused. No schema, key, stored data format, access grant or dependency changes.

## 0.24.7

- A phone that connected no longer loses its access some minutes later. The first access of a code lasts 60 minutes instead of 10, and LastCorp looks for the phone's hello every 20 seconds until it ends, also after a restart. An idle LastDB looks for new writers of a database every 10 minutes, so a hello could arrive just after a first access of 10 minutes had ended, and the phone was then never kept.
- The page still shows a code for 5 minutes. A code that no phone used gives nothing after 60 minutes, and a new code still ends the one before it.
- No schema, key, stored data format or dependency changes.

## 0.24.8

- `github_merge_plan` and `github_merge` no longer name a "native integration owner" in their `code` and `reason`; the code is now `MERGED_OUTSIDE_COMPANY`. 0.24.4 changed only `next`, and agents went on waiting for that owner. Merging stays refused.
- A pull request whose author has left belongs to the agent above it, and the plan says so. A reviewed one had waited behind its base branch because its lead would not touch another worker's branch.
- After a merge, the plan says that a LastDB app reaches people only with a raised version. It used to say that nothing was left to do. Publishing skips a version that is already listed and still succeeds, so seven merged changes were not published until 0.24.7.
- Those changes are in 0.24.7 and were not listed there: clone targets come from an absolute desk path, so a relative worktree root can no longer lose a clone; `send` and `chat` read their arguments correctly; pushes from shallow clones and with a lease work; the guide says how `send` and `ask_owner` differ for the owner; and the phone chat list marks employees, with the code for Board snapshots in place but not shown yet.
- `github_clone` refuses a target that is a symbolic link or has no real `.git` directory, and a Git command that times out or is cancelled takes its ordinary helper processes with it.
- No schema, key, stored data format, access grant or dependency changes.

## 0.24.9

- `work` no longer counts finished work as someone in the way. A worktree whose last commit is in a merged pull request, with no other files changed, keeps showing, with the number in `merged_in`, but holds no files: after a squash merge Git itself still calls such a branch unmerged. A pull request of a dependency robot (`dependency_bot`) holds no files either; it renews itself after every change to the main branch, so it held the version files for good. Three merged changes had waited for hours while agents looked for the custodians of such work.
- When someone is in the way, `work` now says that work that nobody touched for two days holds no files, and that nobody has to look for a custodian or ask for a handover. When GitHub does not answer, worktrees keep their files as before.
- The manifest declares `ChatBoard`, one read-only Board snapshot for each employee in the database shared with the phone. It is a new schema in the same access grant; existing records are not changed.
- An agent keeps the right to close its own pull request after somebody edits the description: the first description decides who opened it.
- The iPhone app shows Chat and a read-only Board for each employee, and says that the Board is unavailable while the shared database has none. It uses LastDB Swift SDK 0.1.19 and shows how long the last scan took.
- No key, stored data format or dependency changes.

## 0.24.10

- The owner server shuts its runtime down in the background if its serving future is cancelled, avoiding a synchronous runtime drop in an async context. This does not repair control socket cleanup.
- Feature pushes are refused if the default branch does not exist. Publication runs warn when merged changes are missing from the next catalog version and include details in the annotation.
- No schema, key, stored data format, access grant or dependency changes.

## 0.24.11

- `work` no longer counts a team's own pull request as someone in the way. A pull request that the agent opened, or that belongs to it because its author has left, is listed in `own_pull_requests` with `yours`; one that belongs to an agent above it has `covers_you`. The reply says to finish it instead of waiting for it. Before, the card for repairing a pull request waited for that same pull request, and other work of the same team on those files waited with it.
- Other pull requests hold their files as before, and the ones opened in this company now name the agent they belong to. Whose it is comes from the hidden line that `github_open_pr` writes, read from the first description as `github_close_pr` does, so a later edit changes nothing; without that line, or when GitHub does not answer, a pull request counts as someone else's.
- The iOS update workflow reads versioned Swift package pins.
- No schema, key, stored data format, access grant or dependency changes.

## 0.24.12

- The desktop screen-control broker bounds each request frame's header and body by one deadline (five seconds or the remaining lease, whichever is shorter), and each reply by two seconds or the remaining lease. Socket I/O checks for shutdown while waiting. Cancellation or expiry observed before dispatch prevents the request; a cancellation racing dispatch can still leave an action in progress, and a lost reply can leave its outcome uncertain. These bounds do not cover signature verification, native actions, presentation or lease cleanup.
- GitHub issue creation makes one attempt with the preferred labels instead of retrying with fewer labels after a failed or interrupted request, which could create a duplicate. A failure can still leave the outcome unknown; a label refusal is no longer retried without those labels.
- The screen-control wire format and signed-peer requirements are unchanged. Source compatibility does not establish signed runtime interoperability. No schema, key, stored data format, access grant, SDK or dependency changes; existing records are not migrated or rewritten.

## 0.24.13

- A card can no longer wait for nobody. `card_update` refuses a `waiting_on` that names neither the owner, another agent who is here, an open card or project, a pull request or issue number, nor a day that has not passed (`nobody_ends_this_wait`), and says what to do instead. Any words used to pass, and 28 waiting cards of one company named nobody at all: they waited for contracts, maintainers and authorizations that nobody was asked for.
- Cards that already wait for nobody are marked on the board and in the employee's turn. Nothing rewrites them, and other fields of such a card can still be changed.
- The iPhone app has a report form with a local preview and copy. It sends nothing.
- No schema, key, stored data format, access grant or dependency changes.

## 0.25.0

- One set of cards and projects for the Mac and the phone. When the owner's chat has a database of its own, the `Card` and `Project` records now live there, and the page, the agents, the commands and the iPhone app all read them from it. The first start copies them, checks the copy, and then in one write names that database in the company document `boards-database` and takes each old record away at the revision that was copied. When something changed meanwhile, that write is refused and the copy starts again, so no change is lost. A card that an older command still adds in the old place is brought over. Without a separate chat database everything stays where it was.
- The phone's Board is no longer a copy. Each employee's whole board used to be one `ChatBoard` record; a board above the 64 KiB record limit never arrived. The app deletes those records and writes no new ones. The schema stays declared. An iPhone app from before this version shows the Board as unavailable until it is updated.
- A change of a card and the mail that belongs to it are in two databases now. The mail is written beside the card in the same write and then moved to its inbox under the same key, so a stop between the two neither loses nor doubles it.
- Starting a worker moves its card to Doing first and then writes the worker with its first mail. When the second step fails, the board shows that nobody is on the card.
- Going back to an earlier version: it finds no cards and projects, because it looks in the company's database. They are safe in the chat database, and this version shows them again.
- `schemas` are placed in the chat database at every start. No key or stored record format, access grant or dependency changes.

## 0.25.1

- Every agent's turn now says how a design becomes the thing itself: use what the product already does, one page, one review, the employee decides what is open, then build the smallest useful part. The careful, independent review belongs to the exact change in its pull request and is as strict as before.
- An employee whose newest finished cards mostly ended in saved documents within a day is told so in its turn, with the number.
- No schema, key, stored data format, access grant or dependency changes.

## 0.25.2

- The iPhone app uses LastDB SDK 0.2.0 and Devices 0.3.0. It says when it is offline or when LastDB Cloud needs a plan, still shows the chats that did arrive, and reads them again only when a record changed.
- LastCorp accepts Devices 0.3 beside 0.2. The Devices app itself is the same in both.
- No schema, key, stored data format or access grant changes.

## 0.25.3

- `github_pr` and `github_merge_plan` say for a merged pull request which signed release of the app this computer runs, and whether that release includes the change. Before, no tool answered that, and finished work waited for "release evidence" that already existed.
- Every agent's turn now says when a hold ends: one from the owner or from outside the company stays until they lift it; one from inside names its defect and its end, covers only that change, and is lifted when the repair is in.
- No schema, key, stored data format, access grant or dependency changes.

## 0.25.4

- `installed_here` names the release that the running LastCorp was started from, not one that is installed and has not taken over yet.
- For a phone or desktop program, the merge plan asks for the upload or publish step itself: a workflow run can succeed with that step skipped.
- No schema, key, stored data format, access grant or dependency changes.

## 0.26.0

- A company has a culture: one of four ready-made ones (Ship it, Craft workshop, Mad lab, Quiet harbor) or the owner's own words. Every agent reads it at each turn, after the charter. A new company chooses it in its first conversation; later it is on the page under **Culture** and in the new command `lastcorp culture`. Without a choice it is Ship it, also for a company that exists already.
- Every agent is told, whatever the culture, that only the owner makes processes: no new approvals, gates, evidence requirements, trackers or reports, and one that neither the owner nor a repository's required check made is dropped.
- The culture is an `AgentDoc` record (hash `company`, range `culture`). An earlier version ignores it. No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.1

- Urgent boss mail interrupts immediately; other boss mail is sorted by the secretary like other mail. Owner mail, alarms, watches and named senders continue to interrupt.
- No schema, key, stored data format, access grant or dependency changes.

## 0.26.2

- An agent can wait for a pull request: `github_wait` ends when all checks passed, when one failed, or when it was merged or closed, and sends one message. `github_open_pr` sets the wait for the checks by itself. LastCorp looks at GitHub once a minute for all agents together, without a model, and only while somebody waits.
- Agents are told not to set alarms for checks and not to mail that checks are still running.
- An agent's record has a new optional list, `pulls`. An earlier version ignores it and drops it when it saves the agent. No schema, key layout, access grant or dependency changes.

## 0.26.3

- Two more ready-made cultures: Amazon style, with all sixteen leadership principles, and Bridgewater style. Both are retold in LastCorp's own words.
- An earlier version does not know them and uses Ship it instead. No schema, key, stored data format, access grant or dependency changes.

## 0.26.4

- `lastcorp serve` creates its control socket in an owned private `/tmp/lc-...` directory after initial database setup, stops accepting HTTP and control requests on `SIGINT`, `SIGTERM` and release or database-socket rollover, gives active requests a short drain, and removes its verified control socket and directory before exiting. The PID file stays until the process exits.
- `SIGKILL` and crashes, unverified filesystem metadata, same-user replacement between inspection and unlink, already-dispatched blocking database writes, and mixed-version PID or HTTP responder identity are unchanged. No schema, key, stored data format, access grant or dependency changes.

## 0.26.5

- Unifies Mac, Web, Files, Setup, and iOS surfaces on the Cool Slate (`#11141A` / `#171B23` / `#1F242F`) + Electric Lime (`#D3FF68`) theme while preserving animated geometric agent avatars.
- Exposes cached provider quota (`percent_left`, `resets_at`) in `/api/settings/ai` and adds an at-a-glance status bar, status pills, credit percentage bars with low-credit warnings, and formatted reset times in AI Settings. No schema, key, stored data format, access grant or dependency changes.

## 0.26.6

- Makes company startup initialization in `shifts.rs` idempotent across interrupted first-boot runs before binding the control socket by verifying `company`/`agent/ceo` exists (retrying creation once and failing closed if still absent), ensuring the CEO desk directory exists on disk without overwriting an existing CEO record, and conditionally creating `company`/`charter` when absent while ignoring `409` conflicts.
- Adds optional `op_id` idempotency to `POST /api/agents/:id/send` backed by an atomic conditional write batch pairing `CommMessage` creation with an `AgentDoc` (`hash = "owner"`, `range = "owner_send/<op_id>"`) receipt, and snapshots pending owner message sends in Mac and web composers so retries after transient disconnects, card updates or reloads do not duplicate or alter delivered messages. Earlier versions ignore `owner`/`owner_send/<op_id>` records. No schema, key layout, access grant or dependency changes.

## 0.26.7

- An employee's turn lists the cards on other boards that wait for it. `ask_owner` accepts such a card, so the question to the owner and the work that waits for it stay together. An explanation that the owner asked for no longer ends an open question.
- No schema, key, stored data format, access grant or dependency changes.

## 0.26.8

- Desktop startup verifies macOS process birth, executable installation or signature, exclusive TCP listener ownership, and the LastCorp HTTP responder identity (HTML title and foreign-origin `403`) for both newly spawned and attached startup servers, failing closed on foreign or unverified processes (#335).
- When the phone chat bridge passes over an invalid phone message so later valid messages are not blocked, it records the message number under `_skipped` in the side `a` thread's `delivered_json` (keeping up to 512 recent numbers per side) without waking or reviving the agent. The iPhone app shows `Not delivered` instead of `Delivered` for skipped messages, and Mac conversation polling skips delayed-mail inbox fallback scans for them.
- Earlier versions ignore `_skipped` in `delivered_json`. No schema, key layout, access grant or dependency changes.

## 0.26.9

- Provider sign-in checks, Antigravity quota checks, and Codex model catalog reads share per-provider singleflight locks and short caches across local and sandboxed provider-host checks, clearing cached sign-in answers when a login starts or finishes so concurrent requests do not start duplicate CLI checks.
- When a configured native provider host is unreachable or busy, `/api/ai/status` marks acting providers temporarily down instead of available, re-checks host health in the background so status lights recover automatically, and projects a plain-language delayed-reply notice on stalled running turns before the first model step.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.10

- Operational turn completions preserve active unexpired provider health backoffs (`exhausted`, `rate_limited`, `transient_errors`) and hard fences (`disabled`, `missing_binary`, `auth_error`) while still updating call counters and healing expired cooldowns, so concurrent or fast-tier calls cannot clear an active cooldown.
- Live provider probes test the `normal` acting tier while a provider has an active fence and clear that fence only when the pre-probe record revision is unchanged (never clearing `disabled` or `missing_binary`), and failure recording never overwrites manual or missing-binary fences or downgrades or shortens a stronger active authentication or backoff fence.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.11

- `github_comment` and `github_close_pr` append a plain agent-attribution notice (`_Posted by a LastCorp agent, not the repository owner._`) and an anonymous `<!-- lastcorp-comment-by ... -->` marker without exposing internal agent names, and `github_pr` (and `github_merge_plan`) annotates each returned pull request comment with `from_lastcorp_agent`.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.12

- On Antigravity, an agent is told that a command outside the sandbox or a file outside its desk can never be approved and that asking ends its turn. When Antigravity still ends a turn at such an action, the turn's closing words say so, and a note tells the agent's next turn which mail to read again and not to ask again. Before, the half sentence said until then counted as a finished turn, and an agent could repeat the same stop until its limit of turns.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.13

- `ask_owner` accepts `needs: "step"` for something that only the owner can do. It requires a card, which waits for the owner until the step is done; a yes to a question no longer hides a step that the question mentioned.
- "Needs you" shows what is asked first, and then the work that stands still. `ask_owner` keeps that sentence as the first line of the card's `detail` while the card waits for the owner.
- The first agent's turn lists every card that waits for the owner, so an answer to "what is blocked?" starts with what the owner must do.
- Earlier versions show the added line as ordinary detail. No schema, key layout, access grant or dependency changes.

## 0.26.14

- `card_update` no longer lets a card start to wait for `owner`; only `ask_owner` does, together with the question or the step. Before, a card could wait for the owner without the owner being asked. Cards that already wait for `owner` keep that.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.15

- `github_pr` and `github_merge_plan` say in `whose` which agent answers for a pull request. When the agent that opened it has left, that is the nearest agent above it that is still here. Before, a lead could take the draft of its own former worker for the work of an outsider, because everyone shares one GitHub account.
- `github_wait` with `until: merged` is refused for an open draft that the caller answers for, and a wait that already exists ends with a message that says what to do. Nobody else would ever finish such a draft. Waits for checks, and for the pull requests of others, stay as they were.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.16

- `work` names the agent that answers for every listed pull request that an agent opened, also without `paths`, for files that do not overlap and for old ones. Before, `belongs_to` was null there, which read as the work of an outsider and contradicted `github_pr`. What counts as in the way is unchanged.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.17

- `spawn` counts the workers that came back from a card. When there are 5 or more and the card is still open, the first call starts nobody: it returns what the last ones reported and says what else can be done (ship a part as its own card, decide the open point, `ask_owner`, drop it). With `unlike`, one sentence on what is different this time, the worker starts. Before, nothing counted them, and one card could take more than 30 workers that reported the same obstacle.
- A worker's turn shows what the last workers on its card reported, so that it builds on them.
- An employee's turn shows the results of workers that have left on its board, as `board` and the page already did. Before, a result was only in the mail of one turn.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.18

- A worker on a card that 5 or more workers came back from runs on the Deep reasoning model of AI Settings. Every other turn stays on the Standard model. Before, no agent used the Deep reasoning model.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.19

- Splits the bottom-left sidebar toolbar into two stacked rows: company pages and Bug Report on the upper row, and AI provider status lights beside AI Settings on the lower row.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.20

- `github_pr` returns the end of the log of each failed check that ran in GitHub Actions (at most three), as `checks.failed_logs`, and the message about a failed check points to it. Before, an agent saw only the name of the failed check.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.21

- Messaging composers across macOS, web, and iOS support attaching photos by file/photo picker, clipboard paste, or drag-and-drop, with composer thumbnail previews and inline conversation image display.
- Adds `POST /api/files/upload` with image format detection (`image/*`) and automatic staging of attached `/files/<64-hex>` deliverables into each recipient agent's `<desk>/inbox/` folder before a turn runs.
- `LastCorp.app` `0.8.5` passes native macOS Finder and Photos file drops directly to the workspace webview (`dragDropEnabled: false`) and waits to reload while an unsent photo is attached or uploading.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.22

- `github_open_pr` marks an existing draft pull request opened by the caller or an agent under the caller ready for review in place (`markPullRequestReadyForReview`) when called without `draft`, optionally updating `title` without altering `body` ownership history, and updates `YOUR_OWN_DRAFT` and `github_merge_plan` draft guidance. Foreign drafts are refused with `not_your_pull_request`.
- Pins Rust and Clippy `1.96.1` in `rust-toolchain.toml` so local `scripts/ci.sh` and hosted CI run identical Clippy lints.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.23

- Requires `urgent` priority for fixed-rule turn interruptions from senders listed in `secretary.interrupt_from` (`secretary::rule`) and for skipping the resting wake-up settle window (`Secretary::interrupts`, covering both `agent.parent` and `interrupt_from`), so non-urgent status messages from named senders are sorted by the secretary model during active turns and coalesce cleanly while resting.
- Aligns agent system prompt and `secretary` tool documentation with urgent-only fixed-rule interruption for named senders.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.24

- Replaces full-table `company::list_agents` LastDB scans across runtime tool calls (`agents`, `spawn`, `assign`, `board`, `projects`, `send`, `leave`, `stop`, `work`, `github_open_pr`, `github_close_pr`), turn-end rest notifications, and bug-report diagnostics with the cached `Runtime::roster_snapshot()` (`Arc<Vec<Agent>>`), and switches `work::bosses` and `work` claim cleanup to targeted point reads (`read_agent` parent-pointer walk and `changed_agents` for active claim owners).
- Publishes immediate agent writes (`spawn`, `assign`, `alarm`, `alarm_cancel`, `watch`, `unwatch`, `secretary`, `headline`, `rest`, `leave`, `Runtime::stop`, and turn-end rest transitions) into the cached roster via serialized LastDB point-read publication (`roster_write` + `changed_agents`) so snapshots reflect mutations immediately without regressing on out-of-order or same-second completions.
- Bounds `GET /api/company/history` (`?limit=`, default `200`, max `500`) to all departed employees plus the newest `limit` departed workers by `(updated_at, created_at, id)`, and bounds the web workspace `departed` cache, reply recipient selector, and on-demand reply sender lookup so historical one-shot workers do not cause repeated history refetches or oversized dropdowns.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.25

- The first agent's turn lists the known open defects from Papercuts: how many, by repository, and the newest of p0 and p1. It decides who takes a break, and its guide already said that nobody with known open defects does, but no turn showed them. When no card of the company is in Next or Doing, the turn also says to give a defect that needs no yes of the owner to the employee of its area.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.26

- Agents see and answer the review comments on the lines of a pull request. `github_pr` returns those that are not resolved as `open_review_comments`; `github_merge_plan` and the message that the checks passed name them. The new tool `github_answer_review` answers one on a pull request of the agent's own team and resolves it. A comment that a person wrote is answered and stays open.
- `github_open_pr` with `draft: true` makes an open pull request of the agent's team a draft again, which holds it while a finding is repaired. Before, the call changed nothing and did not say so.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.27

- Large changes are delivered in parts. `github_open_pr` refuses a new pull request, also a draft, that adds more than 1500 lines (lock files, snapshots and drawings do not count) and says how to cut it up. `one_piece` opens it anyway and puts the reason in the pull request. `github_push` says when a branch has grown past that size. When GitHub does not say how large the change is, nothing is refused.
- The guide of every agent says to cut larger work into parts before anyone starts.
- No schema, key layout, stored data format, access grant or dependency changes.

## 0.26.28

- `github_open_pr` updates `title` and `body` (and `one_piece`) on an already-open pull request of the caller's team while keeping the original opener attribution mark and existing `one_piece` explanation intact, and checks the 1500-line limit when marking a draft ready. Before, `body` was ignored for an open pull request and `title` was updated only when marking a draft ready, so agents had to close and reopen a pull request to revise its description.
- Updates the `github_open_pr` tool guide so agents know it edits `title` and `body` on an open pull request of their team (with `draft: true` when a draft should stay a draft).
- No schema, key layout, stored data format, access grant or dependency changes.
