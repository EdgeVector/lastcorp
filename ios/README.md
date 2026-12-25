# LastCorp for iPhone

A chat client for the owner: read and write the owner's conversations with the company's agents. The company itself (the agents, their turns and their desks) runs on the Mac.

The phone holds its own LastDB node, embedded in the app (`lastdb_ffi` from the LastDB commit in `LASTDB_SHA`). It is not paired with the Mac. It has its own identity, and it fetches one database: the chat database, which it names `lastcorp-chat`.

## Join

1. Open the app. It shows a recovery phrase once, then this phone's key.
2. On the Mac, grant that key `write` on the chat database and make the share link of that database.
3. Paste the link into the app. It adds the database and syncs until the grant arrives. The chat list is empty until the Mac's roster record arrives.

## Screens

- **Chats**: one row per agent of the roster, with the newest message, its time and an unread count. Filters: All, Needs you (unread), Working. On a wide screen the list sits beside the open conversation.
- **Conversation**: the messages of every side, a "Working" bubble while the agent works, and a composer.
- **About the agent**: its state, when that was updated, and what it is doing now.

## Records

LastDB on the phone reads one record by exact key and writes one record. It has no range read, so every key is computable and every record has one writer. All fields are strings.

A side names one writer of a conversation: `a` is the agent, `m` is the owner at the Mac, and `p-<first 8 hex characters of the phone's node key>` is the owner on one phone.

| Record | Key | Writer | Holds |
| --- | --- | --- | --- |
| `lastcorp/ChatRoster` | hash `company`, range `roster` | Mac | the agents and the owner sides |
| `lastcorp/ChatThread` | hash the agent's id, range the side | that side | `count`, `last_at`, `last_preview`; side `a` also `state`, `summary`, `delivered_json` |
| `lastcorp/ChatMessage` | hash the agent's id, range `<side>#<n as 8 digits>` | that side | `msg_id`, `subject`, `body`, `sent_at` |

The phone reads the roster, then each agent's thread record for side `a` and every owner side, then the newest 40 messages of each side by number, and merges them by `sent_at`.

To send, the phone writes the message at its side's `count + 1`, then its thread record with the new count. A message that already sits above the count was left by a write that stopped between the two; the phone adds it to the count and does not overwrite it. The Mac puts the message in the agent's inbox and raises `delivered_json` for the phone's side; the app then shows "Delivered".

## What it does not do

- No attachments, and message text is shown as written (markdown is not rendered).
- Owner and agent only: it does not show mail between agents, the digest, or work items.
- A conversation shows the newest 40 messages of each side, not the whole history.
- Read state is local: the unread count is the agent's message count minus the count this phone last showed. Nothing about it is written to the database, so another device does not see it.
- No notifications. The app syncs while it is open, every 15 seconds and on pull to refresh.

## Build

CI builds LastDB and the app (`.github/workflows/ios.yml`) and keeps the simulator app as the artifact `lastcorp-ios-simulator`. Do not build LastDB on a developer machine.

## Launch variables

| Variable | Meaning |
| --- | --- |
| `LASTCORP_RELAY_URL` | the relay; default `https://api.lastdb.com` |
| `LASTCORP_ENV` | `dev` registers with the DEV relay named by `LASTCORP_RELAY_URL` |
| `LASTCORP_SHARE_LINK` | join with this link at start |
| `LASTCORP_PROOF` | `1`: confirm the phrase unseen; without a share link write `Documents/stage.json` and print `LASTCORP_STAGE <json>` at the join screen; after the first read that finds a roster write `Documents/proof.json` and print `LASTCORP_PROOF <json>` |
| `LASTCORP_PROOF_MESSAGE_AGENT` | with the proof: send one message to this agent id, the way the composer sends it |

The app writes `Documents/node-key.txt` when its node is open. With `xcrun simctl launch`, prefix a variable with `SIMCTL_CHILD_`. The reports never hold the share link or the recovery phrase.
