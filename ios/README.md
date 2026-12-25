# LastCorp for iPhone

The owner's seat on a phone: read the company and write to an agent. The company itself (the agents, their turns and their desks) runs on the Mac.

The phone holds its own LastDB node, embedded in the app (`lastdb_ffi` from the LastDB commit in `LASTDB_SHA`). It is not paired with the Mac. It has its own identity, and it fetches one database: the company's.

## Join

1. Open the app. It shows a recovery phrase once, then this phone's key.
2. On the Mac, grant that key `write` on the company's database and make the share link of that database.
3. Paste the link into the app. It adds the database and syncs until the grant and the records arrive.

## What it reads and writes

| Screen | Record |
| --- | --- |
| Agents | `lastcorp/AgentDoc`, hash `company`, range `agent/<id>` |
| Charter | `lastcorp/AgentDoc`, hash `company`, range `charter` |
| Digest | `lastcorp/DailyDigest`, hash `LATEST` |
| Work | `lastcorp/WorkItem` |
| A message to an agent | `lastcorp/CommMessage`, hash the agent's id, written as `send_with_priority` in `src/company.rs` writes the owner's mail |

LastDB on the phone reads one record by key and lists the primary keys of a schema, up to 4096. It has no range read, so the app does not list an inbox or the ledger.

## Build

CI builds LastDB and the app (`.github/workflows/ios.yml`) and keeps the simulator app as the artifact `lastcorp-ios-simulator`. Do not build LastDB on a developer machine.

## Launch variables

| Variable | Meaning |
| --- | --- |
| `LASTCORP_RELAY_URL` | the relay; default `https://api.lastdb.com` |
| `LASTCORP_ENV` | `dev` registers with the DEV relay named by `LASTCORP_RELAY_URL` |
| `LASTCORP_SHARE_LINK` | join with this link at start |
| `LASTCORP_PROOF` | `1`: confirm the phrase unseen, and after the company was read write `Documents/proof.json` and print `LASTCORP_PROOF <json>` |
| `LASTCORP_PROOF_MESSAGE_AGENT` | with the proof: write one message to this agent |

The app writes `Documents/node-key.txt` when its node is open. With `xcrun simctl launch`, prefix a variable with `SIMCTL_CHILD_`.
