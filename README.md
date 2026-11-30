# LastCorp

Agent-first autonomous software company over [LastDB](https://github.com/EdgeVector/lastdb).

LastCorp runs a team of persistent AI teammates (`CEO`, `CTO`, `COO`, and domain Guardians) backed by your local LastDB Unix socket (`~/.lastdb/data/folddb.sock`), paired with a minimal Grok-style Agent-First web workspace.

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

## Environment Variables (Optional)

- `LASTDB_HOME`: Custom LastDB home directory (defaults to `~/.lastdb`).
- `LASTCORP_PORT` / `LAST_CORP_PORT`: Web UI TCP port (defaults to `3000`).
- `LASTCORP_WORKSPACE`: Local parent folder containing git checkouts for coding workers (defaults to `~/code`).
- `LASTCORP_GITHUB_ORG`: Default GitHub organization when hiring teammates by short repo name.
