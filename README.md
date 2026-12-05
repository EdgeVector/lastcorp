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

Ordinary commands such as `status`, `agents` and `inspect` do not requeue executing work. Server startup reports existing executing items and preserves their WorkItem and WorkerRun records. The current records cannot prove that an older process or its agent children stopped, so automatic interrupted-run recovery is disabled. A stale timestamp, a PID check or an empty new process is not proof of abandonment.

Inspect the work and establish that its original owner and children have stopped before choosing an existing explicit work action. Automatic recovery requires durable attempt ownership, child liveness evidence and one conditional write of the original WorkItem and WorkerRun revisions; this release does not claim that evidence or rewrite legacy attempts.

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
