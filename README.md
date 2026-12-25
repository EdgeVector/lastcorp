# LastCorp

The proposed 0.10.0 release requires LastDB app API 6. See [VERSIONING.md](VERSIONING.md) for dependency ranges and release compatibility.

A company of AI agents that runs on [LastDB](https://github.com/EdgeVector/lastdb).

A new company has one agent, the CEO. You tell the CEO your goal in plain words. The CEO saves it, decides which roles it needs, hires employees with lasting responsibilities, changes or pauses roles as the work changes, and reports to you. There is nothing else to set up. Every agent is a LastDB record with instructions, a desk (a directory), mail, notes, alarms and watches. Agents run themselves: they work, rest until something needs them and leave when their job is done.

## Install and run

```bash
lastdb app install lastcorp
lastcorp provider-host install   # the native helper that runs model turns, outside the app sandbox
lastcorp router status           # which AI programs are installed, signed in and ready
lastcorp serve --port 3000       # the company and the owner's page on http://127.0.0.1:3000
```

An agent's turn runs on an AI program that you have installed and signed in to: Codex, Claude
Code, Antigravity or Grok Build. LastCorp takes the first one in your order that is ready.
`lastcorp router order claude codex` puts Claude Code first, then Codex, then the others.
Grok Build takes turns only after `lastcorp access full`, because it cannot keep an agent
inside limits; an agent on Antigravity is always limited. [VERSIONING.md](VERSIONING.md) has
the limits of each program under 0.14.0.

On a Mac, `lastcorp open` shows the same page in the LastCorp app, with a menu bar item, a Dock
badge and notifications for new mail. The first time, it downloads the app, checks that it is
signed by this publisher and notarized by Apple, and puts it in `~/Applications`. Without
LastDB, start from the app instead:
[LastCorp.dmg](https://github.com/EdgeVector/lastcorp/releases/download/desktop/LastCorp.dmg)
sets up LastDB and LastCorp on its first run ([desktop/](desktop/README.md)).

## Talk to the company

```bash
lastcorp send ceo "Our goal is a developer alpha. Done means a new developer can install it and build an app. Ask me before anything goes public."
lastcorp send ceo "Pause everyone except engineering until Monday."
lastcorp agents                  # everyone, with their state (--active, --json)
lastcorp inspect <id>            # one agent: notes, mail, alarms, watches
lastcorp mail                    # your inbox: what agents write to you
lastcorp stop <id>               # stop an agent and everyone under it
lastcorp charter --set file.md   # the rules every agent reads at each turn
lastcorp access full             # let agents use this computer the way you do (desk goes back)
```

`lastcorp <command> --help` describes one command and runs nothing.

The page has no login, so it answers only on `127.0.0.1` or `localhost` at its own port and refuses requests that come from another site. To reach it through a tunnel, forward the same port number.

The page lists the agents. Click one to open your conversation with it: what you wrote to each other and, in between, how long it worked; click such a line to see the steps. The last line is what it does right now. A message interrupts its work. Its responsibilities and the button that stops it are under **…**. When agents cannot work, for example because the model provider is unavailable, the page says so and why. The page also has your inbox, the charter and **Phone**. In **Inbox**, choose **Reply** under a message to answer the sender in place. A runtime notice routes to the agent it concerns. If an older notice has no unique match, choose the recipient before sending. Replying to an agent who has left brings that agent back to work.

**Phone** connects LastCorp on your iPhone. Choose **Show a code** and scan the code with the phone; it works for 5 minutes. The phone then holds your conversations with the agents and nothing else from this computer, and what you write on it reaches the agents like a message from this page. The page lists the connected phones and removes one on request; a removed phone stops getting your conversations within a day. The code is a secret while it works: whoever scans it gets the conversations. This needs a LastDB Cloud account and a database of their own for the conversations (`LASTCORP_CHAT_DATABASE` below).

## Files

Click a filename in a message, note or summary to open it, or **Download** to save a copy. **Files** lists the deliverables for the current database. Text, Markdown, PDFs and common images open in the browser. Active markup is shown as text. Other formats download.

Agents use `save_file {name, text}` for text and `publish_file {path}` for binary or longer output. Another agent checks a text deliverable with `read_file {id}`. Include the returned link verbatim in a message. Newly created or changed standalone files in the desk root and its `deliverables/` directory are also collected after a successful run. Treat these locations as shared. Keep private inputs, scratch work and repositories in other subdirectories. LastCorp skips hidden files, symlinks, hard links and common credential filenames. It does not scan historical files on startup.

An owner can use `lastcorp publish-file report.md < report.md`. On another device with access to the same database, run `lastdb --db <database> app run lastcorp lastcorp files` and open [Files](http://127.0.0.1:3001/files). This read-only viewer runs without agents. Links resolve against the local LastCorp instance and confer no access by themselves. The database must have synced the file and the app needs read access to AgentDoc. Publication requires direct write and attachment permission.

LastCorp keeps an immutable AgentDoc entry for each author, filename and content digest under the company file/ prefix. Separate AgentDoc records carry up to 64 KiB each as LastDB inline files, up to 32 MiB per deliverable. The file is listed only after all bytes have been read back and checked against SHA-256. Working copies are never required for viewing or downloading. Retrying the same publication reuses its parts.

## How an agent works

- **Turns.** An agent that is working, or resting with new mail, gets a turn: one model run with its instructions, the charter, its notes, the company and its new mail. Between turns only its notes, mail and desk remain.
- **Wake-ups are mail.** Mail from you or another agent, a child's result, one of its own alarms, and a change in LastDB data it watches all arrive in its inbox.
- **The secretary.** Each agent has a secretary that sorts mail arriving during a turn. Mail from you, the agent's boss (its parent), an alarm or a watch interrupts at once, and so does mail from agents it names. Other mail is read by the secretary, one short call to the provider's fast model, with the agent's job and its instructions to the secretary: the model either interrupts, or queues the message as `high`, `normal` or `low`. Queued mail arrives together when the turn ends, highest first, tagged with the verdict and reason. Senders can mark a message `urgent` or `low` as a hint. If the model cannot answer, the mail waits as `normal`. Queued mail never waits longer than 5 minutes. A resting agent woken by agent mail waits 3 seconds, so a burst lands in one turn. Agents configure their secretary with the `secretary` tool (instructions, senders that always interrupt, the hold limit).
- **Interrupts.** An interrupted turn stops; the next turn shows the old and the new mail. A turn that answers a message from you is interrupted only by you or the agent's boss; all other mail waits for its end. Mail is marked read only when a turn finishes, together with any unread mail the agent read itself with `mail`.
- **Rest and leave.** An agent calls `rest` when it waits for something and `leave` when its job is done; its parent gets the result, which is its report. Otherwise it keeps working.
- **Blocked turns.** Every turn should record progress through a company tool such as `note`, `rest` or `leave`. If a model finishes without any successful company tool call, the agent rests with a visible error and the runtime notifies its parent or the owner. Check its summary and any external effects before sending new mail.
- **Responsibilities.** An employee has lasting responsibilities instead of a task list. It wakes up regularly (every 4 hours unless its boss changes that) and asks what it can do next: finish open work, else pick the most useful thing, check earlier decisions, delegate it and check the result. When nothing useful is left it tells its boss and rests. Its boss changes responsibilities and wake-ups with `assign`, or sets the wake-up to `off` for a break. The CEO reviews every wake-up as the work changes: more often for urgent work, less often for steady work, and off in a holding pattern, when nothing is left to do before an outside event and only mail wakes someone. A wake-up never interrupts an employee that is already working; it waits a few minutes and asks again.
- **Decide, do not wait.** Agents look for what is settled in Brain and in what is already built or documented in the company's repositories. What nobody settled they decide themselves, record as theirs and report. Only an act that spends money, is public, commits the company, cannot be undone, changes a live service, goes against your decision or changes the goal needs your yes.
- **Questions to you.** An agent can only ask you through `ask_owner`. The first call sends nothing: LastCorp itself searches Brain and the repositories and hands the agent what it found. The question reaches you only when the agent repeats it and says what it read and why that does not settle it; you see that, a recommendation and what goes on until you answer. If a search failed, the message says so. An open question stops only the act it is about, and nobody takes a break because of it. When you settle something, the agent saves it in Brain.
- **News from Brain.** Every 10 minutes LastCorp looks in Brain for new and changed decisions and preferences and mails them to the CEO, which acts on those that concern the company. So a decision you make elsewhere reaches the company without a message from you. The first look covers the last 7 days. Records that the company's own agents wrote are left out, and a CEO on a break is left alone until it is back.
- **Every message of yours gets an answer.** When an agent read your mail and rests without writing back, LastCorp sends you the last words of its turn as its answer.
- **Employees and workers.** An agent starts others with `spawn`. With `employee: true` it hires a permanent employee; otherwise it starts a worker for one job, which leaves when done. The CEO is always an employee. The page lists all employees side by side, each with its workers under it.
- **No permissions between agents.** Any agent can start agents under it, write to anyone and stop agents under it. You can stop any agent.

## Tools

Agents call the native `manage` MCP tool with an operation and its JSON arguments. Only the adapter receives the turn token and control socket. The available operations are `spawn`, `assign`, `send`, `ask_owner`, `mail`, `note`, `notes`, `alarm`, `alarm_cancel`, `watch`, `unwatch`, `rest`, `leave`, `stop`, `secretary`, `agents`, `inspect`, `whoami`, `charter`, `app` (an installed dependency app's command line), `work`, `claim`, `release` and the GitHub tools.

By default an agent's shell reaches its desk, the developer tools of the system and the internet, and nothing else on your computer. `lastcorp access full` gives every agent what your own terminal has: all files, your sign-ins and local services. They work much more like an employee at your desk then, and a mistake, or a text from the internet that misleads an agent, can reach everything you can. `lastcorp access desk` goes back, and `lastcorp access` prints the choice. The next turn of every agent uses it.

Without full access, an agent's shell has no GitHub credential. `github_clone`, `github_push`, `github_open_pr`, `github_pr`, `github_merge`, `github_comment`, `github_search` and `github_read` run natively with the token from LastSecrets (`github-token`, or the key named in `LASTCORP_GITHUB_SECRET`). A push never goes to the default branch. A merge happens only when GitHub reports the pull request mergeable and its required checks are green; a branch behind its base is updated instead.

Agents share the repositories with you and your other agents. `work` shows an agent who else is busy in a repository: your notes in the Situations app, claims, unfinished worktrees on this machine and open pull requests, and whether any of them touches the files it wants to change. Then it uses `claim`, which your other agents see too, and starts. A claim covers everyone under the agent that made it. An open pull request that nobody touched for two days does not hold its files.

LastCorp does not know where your machine keeps claims and worktrees. `LASTCORP_WORK_COMMAND` names a program that does:

- `<program> work owner/name` prints `{"claims": [{"owner", "topic", "paths", "until"}], "worktrees": [{"name", "branch", "touched", "files", "more_files"}], "unreadable": []}`; the times are Unix seconds.
- `<program> claim <session> owner/name <topic> <path>...` and `<program> release <session> owner/name <topic>` change a claim, and fail with a message when it belongs to someone else.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `LASTCORP_MAX_ACTIVE` | 4 | agents in a turn at the same time; one more slot is kept for an agent you wrote to |
| `LASTCORP_TURN_TIMEOUT_SECS` | 1800 | the longest turn |
| `LASTCORP_WORKTREE_ROOT` | `$XDG_STATE_HOME/lastcorp/worktrees` | the agents' desks are under `desks/` |
| `LASTCORP_BRAIN_CHECK_SECS` | 600 | seconds between two looks at what is new in Brain |
| `LASTCORP_WORKSPACE` | unset | your working folder, which agents with full access are told about |
| `LASTCORP_WORK_COMMAND` | unset | the absolute path of the program that knows the claims and worktrees on this machine; without it, `work` shows situation notes and pull requests |
| `SITUATIONS_PROJECT` | `default` | the project in the Situations app that is about this company |
| `LASTCORP_DATABASE` | unset | the name or id of the database that holds the company's records; without it, the one line of `company-database` in the app data folder, and without that, the default database |
| `LASTCORP_CHAT_DATABASE` | unset | the name or id of the database that holds your conversations with the agents as chat records, for example one that is shared with a phone; without it, the one line of `chat-database` in the app data folder, and without that, the database of the company's records |
| `LASTCORP_GITHUB_SECRET` | `github-token` | the LastSecrets key for GitHub |
| `LASTCORP_GITHUB_ORG` | none | the company's GitHub organization, which `github_search` and `ask_owner` search; without it they search only Brain |
| `LASTCORP_GITHUB_TOKEN` | unset | a GitHub token for development and CI, used before LastSecrets; agents never see it |

## Development

CI (`scripts/ci.sh`) checks syntax, the manifest, clippy and a release build; `scripts/app-check.sh` runs the installed app on a LastDB dev node. The repository has no tests by policy.
