# LastCorp

Release compatibility and version sources: [VERSIONING.md](VERSIONING.md).

Agent-first autonomous software company over [LastDB](https://github.com/EdgeVector/lastdb).

LastCorp runs a team of persistent AI teammates (`CEO`, `CTO`, `COO`, and domain Guardians) backed by your local LastDB Unix socket (the app socket the launcher gives it), paired with a minimal Grok-style Agent-First web workspace.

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

A project session runs the registered project lead, with the CEO handling projects that have no registered LastCorp lead. Each turn receives the current project outcome and recent conversation. These sessions use the existing read-only agent router. LastCorp stores the session receipt and conversation under the project key.

A lead's conflict report and an operator's escalation both reach the CEO inbox and pause project sessions pending a decision. **Ask CEO to resolve** brings both project descriptions, when available, and the conflict into a CEO session. If the CEO needs a Founder decision, supply it in a new resolution turn. A completed CEO decision appears in the projects' conversation history.

LastCorp discovers agent skills from installed LastDB apps for chat and project
turns. When a request matches an app workflow, LastCorp loads the relevant
instructions from that installed release before calling the provider. The
skills guide the reply under the session's existing tool permissions.

## Choosing models

Each provider has three tiers: `fast`, `normal` and `hard`. A tier set to `auto` uses the newest model the provider offers. For Codex that is read from `codex debug models`: the newest listed model of the `luna` (fast), `terra` (normal) and `sol` (hard) families, so a new `gpt-6.2-sol` is used without a LastCorp update. Hidden models are never chosen. If the catalog cannot be read, LastCorp falls back to built-in defaults. Claude's `haiku`, `sonnet` and `opus` already follow the latest release.

```bash
lastcorp router models                      # each tier's model, and what Codex offers
lastcorp router model codex hard gpt-6.1-sol   # pin one tier
lastcorp router model codex all auto            # back to the newest available
```

The web workspace has a **Model** button on each provider for the default tier. Any model you name is used as typed. Codex models that the catalog does not list are refused by the command.

Codex records written before 0.5.13 hold `gpt-5.6-luna`, `gpt-5.6-terra` and `gpt-5.6-sol`. These were seeded defaults, so they are treated as `auto`; to keep one, choose it again with `lastcorp router model`.

## Interrupted work

Ordinary commands such as `status`, `agents` and `inspect` do not requeue executing work. Server startup requeues only an interrupted `worktree_coding` attempt: its provider process belongs to the prior daemon task and is killed when that task drops. Other executing stages remain unchanged because they do not have that ownership proof.

The recovered WorkItem returns to `active` and its WorkerRun returns to `queued`, so the owning Guardian can dispatch a fresh isolated worker. This also lets papercut reconciliation inspect a previously blocked work item again.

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
