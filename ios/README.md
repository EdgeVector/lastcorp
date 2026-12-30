# LastCorp for iPhone

A chat client for the owner: read and write the owner's conversations with the company's agents. The company itself (the agents, their turns and their desks) runs on the Mac.

The app is built for iPhone and iPad. On Apple Vision Pro it runs as the iPad app, so it opens in a wide iPad window with the chat list beside the conversation, not in a tall iPhone window. An app on Vision Pro cannot see the room, so there the first screen has no Scan the code: it offers Paste a code, for the code that Copy code on the Mac puts in the clipboard.

The phone holds its own LastDB node, embedded through the [LastDB Swift SDK](https://github.com/EdgeVector/lastdb) (version 0.1.19 or later, via Swift Package Manager). It is a separate node from the Mac, with its own node key, and it fetches one database: the chat database, which it names `lastcorp-chat`.

## Connect

One scan connects the phone. The Mac makes the phone's key and grants it; the phone only reads the code.

1. On the Mac, open LastCorp and choose Connect a phone. It shows a QR code for five minutes.
2. Open the app and choose Scan the code. Without a camera, or without permission to use it, choose Paste a code instead.
3. The app shows three steps: Found your company, Downloading your conversations, Telling your Mac. The step in progress shows how much is on the phone and why it waits, and the screen stays on. Then it opens the chat list. The list is empty until the Mac's roster record arrives.

The code is `lastcorp-connect-v1.` and the base64url (no padding) of a JSON object with two fields: `seed`, the 32 bytes of the phone's node key seed as 64 lowercase hex characters, and `link`, the share link of the chat database. The code is a secret. The app never logs it and never writes it to a file.

What the app does with it:

- It stores the seed in the Keychain (this device only, not synced, readable after the first unlock) and opens its node with that seed on every start. It never creates an identity of its own, and the seed is not written to the node's home.
- It accepts the link under the name `lastcorp-chat` and syncs until its role is `write`.
- It writes the hello record, a `lastcorp/ChatThread` record with hash `company`, the phone's side as the range, `count` `0` and `last_at` the time of the hello, and syncs so the record uploads. The Mac reads it to learn that the phone connected.

A new scan replaces what the phone had: the app deletes its node home, stores the new seed and starts clean. If connecting stops right after a scan, before the Mac's grant arrives, Try again discards the seed and the node home and returns to the first screen. A phone that has a seed but no chat database (the Keychain can outlive the app's data) shows the first screen again.

A phone that has been connected is never discarded without a question. The app remembers the id of the chat database it connected to (in its preferences; the id is not a secret) and opens the conversations it holds at once, with or without the Mac. The Mac renews the phone's access a day at a time, so after the Mac was off for longer the phone has no access until the Mac is back: the chats then say "Waiting for your Mac", the phone keeps syncing, and a message written meanwhile waits on the phone. After two minutes without access the chats also offer Connect again, which asks first, then removes the seed, the node home and the conversations and returns to the first screen. The screen for a start that failed offers Try again and the same Connect again.

Removed: the recovery phrase screen and the screen that showed the phone's key and took a share link. A build that has data from that older first run asks for a scan and then replaces that data.

## Screens

- **Opening**: the logo on charcoal, first as the launch screen (`LastCorp-Info.plist`), then as a view that adds a line of text at the same place.
- **Welcome**, **Scan**, **Paste a code** and **Connecting**: the first run, described above.
- **Chats**: one row per agent of the roster, in the roster's order (the CEO first, then the others as they were hired), with the newest message, its time and an unread count. Filters: All, Needs you (unread), Working. An agent has the same shape and color as on the Mac; the shape of a working agent moves slowly, unless Reduce Motion is on. The system's split view shows the list beside the open conversation where there is room, such as the open screen of an iPhone Duo, and one of them where there is not. On an open iPhone Duo held upright the list closes when a conversation opens and an arrow brings it back, and the headers sit beside the clock. What is open stays open when the phone is folded or opened. Build with Xcode 27.1 or later: an app built with an older SDK does not fill the open screen.
- **Conversation**: the messages of every side, a "Working" bubble while the agent works, and a composer.
- **About the agent**: its state, when that was updated, what it is doing now, and a button to its files.
- **Files**: the files the agents created, newest first, with a search by name. Opened from the folder button in Chats, or for one agent from About. A message that names a listed file (`lastcorp-file:<id>`, or the bare id) shows it as an attachment under the bubble.
- **A file**: Markdown and text are read by the app; PDF, images, HTML and everything else by QuickLook. The share button saves it or sends it on.

## Records

LastDB on the phone reads one record by exact key and writes one record. It has no range read, so every key is computable and every record has one writer. All fields are strings.

A side names one writer of a conversation: `a` is the agent, `m` is the owner at the Mac, and `p-<first 8 hex characters of the phone's node key>` is the owner on one phone.

| Record | Key | Writer | Holds |
| --- | --- | --- | --- |
| `lastcorp/ChatRoster` | hash `company`, range `roster` | Mac | the agents and the owner sides |
| `lastcorp/ChatThread` | hash the agent's id, range the side | that side | `count`, `last_at`, `last_preview`; side `a` also `state`, `summary`, `delivered_json` |
| `lastcorp/ChatMessage` | hash the agent's id, range `<side>#<n as 8 digits>` | that side | `msg_id`, `subject`, `body`, `sent_at` |

### Files

The Mac writes the agents' files to the same database, in `lastcorp/ChatFile`: an index at hash `company`, range `index` (`files_json`, newest first, at most 200 entries, and `total`), and one record per file at hash `file`, range the file's 64 hex id, with `size`, `sha256` and the bytes as its attached original. The phone only reads. Opening a file fetches the original, checks its size and SHA-256 against the file record, and keeps it in `Caches/files/<id>/`. A file that fails the check is not shown or saved. A download runs on the same worker as every other LastDB call, so syncing and sending wait for it.

The phone reads the roster, then each agent's thread record for side `a` and every owner side, then the newest 40 messages of each side by number, and merges them by `sent_at`. When a side has more than 40, the conversation starts at the latest first-read message of such a side, so the part that is shown has no holes.

To send, the phone writes the message at its side's `count + 1`, then its thread record with the new count. A message that already sits above the count was left by a write that stopped between the two; the phone adds it to the count and does not overwrite it. It does that on every read of the chats, and when the newest such message has the text being sent, the send finishes that message and writes no second one. The Mac puts the message in the agent's inbox and raises `delivered_json` for the phone's side; the app then shows "Delivered".

## Connect time

The About sheet of a conversation shows how long the last scan took and how long each step of it took. The phone keeps that one line locally and writes it to the system log. It is not synced.

## What it does not do

- No attaching or editing of files from the phone, and messages show basic inline markdown only.
- The Markdown reader does not handle footnotes, reference-style links, HTML, math or diagrams; they show as written.
- Owner and agent only: it does not show mail between agents, the digest, or work items.
- A conversation shows the newest 40 messages of each side, not the whole history.
- Read state is local: the unread count is the agent's message count minus the count this phone last showed. What is there when the phone connects counts as shown; an agent that joins later starts with nothing shown.
- A link in an agent's message opens only when it is a web link (`http` or `https`), and only after the app asked with the host's name. Nothing about it is written to the database, so another device does not see it.
- No notifications. The app syncs while it is open, every 15 seconds and on pull to refresh.

## Build

CI resolves the LastDB Swift package and builds the app (`.github/workflows/ios.yml`), then keeps the simulator app as the artifact `lastcorp-ios-simulator`. No Rust toolchain is required locally or in CI: the SDK ships a prebuilt `LastDBFFI.xcframework`. The Xcode project asks for `https://github.com/EdgeVector/lastdb` 0.1.19 or a later 0.1 release; raise that minimum when the app needs a newer Swift SDK.

## TestFlight

`.github/workflows/testflight.yml` archives the app for a device (linking the same Swift SDK binary), signs it through an App Store Connect API key and uploads it for internal testers. It runs after a green `iOS simulator` run of a push to main, and by hand. The build number is the workflow run number; the version is `MARKETING_VERSION` in the project.

### Set up once

1. In the Apple Developer account, register the explicit bundle id `com.edgevector.lastcorp` under Identifiers, and accept any pending agreements.
2. In App Store Connect, create the app record (iOS) for that bundle id.
3. In App Store Connect, under Users and Access, Integrations, create a team API key with the App Manager role. Download the `.p8` file (Apple offers it once) and note the key id and the issuer id. If the export step fails with a cloud signing permission error, replace the key with one that has the Admin role.
4. Add three GitHub Actions secrets to the repository or the organization: `ASC_KEY_ID`, `ASC_ISSUER_ID` and `ASC_PRIVATE_KEY` (the whole text of the `.p8` file). Set the variable `APPLE_TEAM_ID` only if the team differs from the workflow's default.
5. In the app record, under TestFlight, create an internal testing group and add the testers.

Until the secrets exist, the workflow ends green with a "TestFlight skipped" notice.

### Run a release

- A merge to main that changes `ios/` releases by itself.
- By hand: Actions, TestFlight, Run workflow, on `main`.
- To check the device build without a key, run it with `upload` off: it archives unsigned and uploads nothing.

The project sets `ITSAppUsesNonExemptEncryption` to `NO`, so App Store Connect does not ask the export compliance question for each build. In Apple's terms this says the app needs no encryption documents, not that it has no encryption: the embedded LastDB uses standard algorithms only. The owner's answers in App Store Connect on 2026-12-26 were standard algorithms and no distribution in France. Answer the question again, and change this value if documents are needed, before the app is offered in France or uses an algorithm that is not a published standard.

## Launch variables

| Variable | Meaning |
| --- | --- |
| `LASTCORP_RELAY_URL` | the relay; default `https://api.lastdb.com` |
| `LASTCORP_ENV` | `dev` registers with the DEV relay named by `LASTCORP_RELAY_URL` |
| `LASTCORP_CONNECT_CODE` | the whole connect code: a phone that is not connected connects with it at start, without the first-run screens |
| `LASTCORP_PROOF` | `1`: write `Documents/stage.json` and print `LASTCORP_STAGE <json>` when the app stops at the first screen (`{"stage":"welcome","database_name":"lastcorp-chat"}`) or cannot connect (`"stage":"connect_failed"` with an `error` text); after the first read that finds a roster write `Documents/proof.json` and print `LASTCORP_PROOF <json>`, which includes `hello_written` |
| `LASTCORP_PROOF_MESSAGE_AGENT` | with the proof: send one message to this agent id, the way the composer sends it |

With `LASTCORP_PROOF=1` the app also writes `Documents/node-key.txt` and prints `LASTCORP_NODE_KEY <key>` when its node is open. A phone that is not connected has no node and writes no such file. Without the variable the app writes none of these. With `xcrun simctl launch`, prefix a variable with `SIMCTL_CHILD_`. The reports never hold the connect code, the seed or the share link.
