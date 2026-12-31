---
name: lastcorp-inspect-company
description: Talk to the LastCorp company of agents, find out what its agents are doing, and stop or redirect them.
---

# Work with the LastCorp company

LastCorp is a company of AI agents. The owner talks to the CEO (agent `ceo`); the CEO and other agents start more agents. Every agent has instructions, a state (working, resting or left), mail, notes, alarms and watches.

- See everyone: `lastcorp agents`. Agents that left stay in the list; add `--active` to see only the ones working or resting, and `--json` for every field.
- See one agent, with its latest notes and mail: `lastcorp inspect <id>` (JSON).
- Write to an agent: `lastcorp send <id> "<text>"`. Mail wakes a resting agent and interrupts a working one. Write to `ceo` for anything new.
- See what every employee works on: `lastcorp board`, or `lastcorp board <id>` for one employee's board (columns next, doing, waiting, done).
- Ask an employee for a piece of work: `lastcorp card <id> "<title>"`. The card lands in Next on its board and it gets mail. Only the employee moves, finishes or drops its cards.
- See the projects each employee drives: `lastcorp projects`, or `lastcorp projects <id>` (states review, active, complete, dropped). The boss of the driver decides whether a submitted project is complete. The owner decides only on the projects of the CEO: use `lastcorp project-review <project> complete|back|drop "<why>"` and `lastcorp project ceo "<title>" "<done when>"` only when the owner asked for that.
- Read what agents wrote to the owner: `lastcorp mail`.
- Stop an agent and everyone under it: `lastcorp stop <id>`.
- Read or replace the rules every agent reads: `lastcorp charter`, `lastcorp charter --set <file>`.
- Read or choose the company's culture, which every agent reads after the charter: `lastcorp culture`, `lastcorp culture list`, `lastcorp culture <name>`, `lastcorp culture --set <file>`.

- See the model providers: `lastcorp router status`. Check that they answer: `lastcorp router probe`, which calls each enabled provider's model and uses its quota.
- Show the owner the Mac app: `lastcorp open`. The first time, it downloads the app into `~/Applications`, so run it when the owner asks.

`lastcorp <command> --help` describes one command and runs nothing.

## Output

- `agents` prints a table, or `{"agents": [...]}` with `--json`.
- `board` prints one line for each card, or `{"cards": [...]}` with `--json`; `projects` does the same with `{"projects": [...]}`.
- `inspect`, `send`, `card`, `project`, `project-review`, `mail`, `stop`, `router` and `publish-file` print JSON.
- `charter` prints the charter text; `culture` prints the culture's name and text.
- Errors are one line on standard error, `lastcorp: <code>: <message>`, with a non-zero exit.

## Which commands write

- Read only: `agents`, `inspect`, `board`, `projects`, `mail` (marks nothing read), `charter` without `--set`, `culture` without a name or `--set`, `files`, `schemas`.
- Change the company: `send` (brings back an agent that left), `card`, `project`, `project-review`, `stop`, `charter --set`, `culture <name>`, `culture --set`, `publish-file`, `serve`.
- `router probe` writes provider health and a route log. `router status` adds missing default providers and updates their saved sign-in state without calling a model. If a sign-in check times out, the provider keeps its last known state.
- `open` writes no database records; it may install the Mac app.

`lastcorp serve` must run for agents to work. A message sent while it is stopped waits in the inbox.

Open **Files** on the owner's page for the current database, or use `lastcorp files` for a read-only browser at `http://127.0.0.1:3001/files` without starting agents. Publish a report with `lastcorp publish-file report.md < report.md` and use its returned Markdown link in the same database. Agents use the managed save_file or publish_file operation. Do not share local paths.
