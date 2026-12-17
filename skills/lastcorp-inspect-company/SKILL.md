---
name: lastcorp-inspect-company
description: Talk to the LastCorp company of agents, find out what its agents are doing, and stop or redirect them.
---

# Work with the LastCorp company

LastCorp is a company of AI agents. The owner talks to the CEO (agent `ceo`); the CEO and other agents start more agents. Every agent has instructions, a state (working, resting or left), mail, notes, alarms and watches.

- See everyone: `lastcorp agents`.
- See one agent, with its latest notes and mail: `lastcorp inspect <id>` (JSON).
- Write to an agent: `lastcorp send <id> "<text>"`. Mail wakes a resting agent and interrupts a working one. Write to `ceo` for anything new.
- Read what agents wrote to the owner: `lastcorp mail`.
- Stop an agent and everyone under it: `lastcorp stop <id>`.
- Read or replace the rules every agent reads: `lastcorp charter`, `lastcorp charter --set <file>`.

`lastcorp serve` must run for agents to work. A message sent while it is stopped waits in the inbox.

Open **Files** on the owner's page for the current database, or use `lastcorp files` for a read-only browser at `http://127.0.0.1:3001/files` without starting agents. Publish a report with `lastcorp publish-file report.md < report.md` and use its returned Markdown link in the same database. Agents use the managed save_file or publish_file operation. Do not share local paths.
