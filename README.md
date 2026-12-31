# LastCorp

See [VERSIONING.md](VERSIONING.md) for dependency ranges and release compatibility.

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
inside limits; an agent on Antigravity is always limited.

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
lastcorp board                   # the open cards of every employee (board <id> for one, --json)
lastcorp card <id> "<title>"     # ask an employee for a piece of work
lastcorp projects               # the projects each employee drives (projects <id> for one, --json)
lastcorp project ceo "<title>" "<done when>"   # give the CEO a project
lastcorp project-review <project> complete|back|drop "<why>"   # decide on a project of the CEO
lastcorp mail                    # your inbox: what agents write to you
lastcorp stop <id>               # stop an agent and everyone under it
lastcorp charter --set file.md   # the rules every agent reads at each turn
lastcorp culture ship            # how the company likes to work (culture list shows them all)
lastcorp access full             # let agents use this computer the way you do (desk goes back)
```

`lastcorp <command> --help` describes one command and runs nothing.

The page has no login, so it answers only on `127.0.0.1` or `localhost` at its own port and refuses requests that come from another site. To reach it through a tunnel, forward the same port number.

The sidebar lists the agents, each with its avatar and one line of what it is doing; the bar above the list shows how many are working. Click an agent to open your conversation with it: what you wrote to each other and, in between, how long it worked; click such a line to see the steps. The card with the lime edge is what it does right now. A message interrupts its work. Its responsibilities and the button that stops it are behind the info button at the top of the conversation. When agents cannot work, for example because the model provider is unavailable, the page says so and why. The foot of the sidebar has your inbox, the work of the company, the files, the culture and charter, and **Phone**. In **Inbox**, choose **Reply** under a message to answer the sender in place. A runtime notice routes to the agent it concerns. If an older notice has no unique match, choose the recipient before sending. Replying to an agent who has left brings that agent back to work.

An employee has two tabs: **Chat**, your conversation with it, and **Board**, its work. It opens on the tab you used last; new messages open the chat. The board shows each project that the employee drives, with how many cards are done and its cards in Doing, Waiting, Next and Done, then the cards without a project. A waiting card says who or what it waits for. Open a card to see what proves it done, its result and its link. Each employee plans and moves its own cards, starts its workers on a card and finishes a card only with a result, so nothing on the page drags: to give work, change the order or stop something, tell the employee in the chat. When an employee is stopped, its open cards and projects go to its boss.

**Work** shows the whole company on one page: what needs you at the top, then one line for each project with its employee, its progress and what happens now, then the work without a project. Click a line to open that employee's board.

Employees work in parallel: each time it wakes up, an employee asks what its projects still need, adds those cards, and starts a worker for every card that does not wait for another. Up to 12 agents work at the same time; 3 of these places are kept for employees, and the workers of different employees share the others evenly. Set `LASTCORP_MAX_ACTIVE` to a lower number when the computer or the model subscription cannot take that.

A **project** is an outcome that takes several cards, with a line that says what will prove it is done. When the employee thinks it is done, it submits the project with the result, and its boss decides: complete, or back with what is missing. An employee never completes its own project. You are the boss of the CEO, so its projects come to you: they are at the top of **Work** and of the CEO's board with **Accept** and **Ask for changes**. A project that will not be done is dropped with the reason: by the boss, or by the employee when it started the project itself. Give the CEO a project in the chat, or with `lastcorp project`, with what will prove it is done. For anyone else, ask the CEO.

**Phone** connects LastCorp on your iPhone. The phone is a device of its own on your list of devices, which the Devices app keeps. Choose **Show a code** and scan the code with the phone; the page shows it for 5 minutes. A phone that scanned it can use your conversations at once; it can take some minutes until this page lists it. The phone then holds your conversations with the agents and the files they made (the newest 200), and nothing else from this computer, and what you write on it reaches the agents like a message from this page. The page lists the connected phones and removes one on request; a removed phone stops getting your conversations within a day. The code is a secret while it works: whoever scans it gets the conversations. This needs a LastDB Cloud account and a database of their own for the conversations (`LASTCORP_CHAT_DATABASE` below).

## Development

CI (`scripts/ci.sh`) checks syntax, the manifest, clippy and a release build; `scripts/app-check.sh` runs the installed app on a LastDB dev node. The repository has no tests by policy.
