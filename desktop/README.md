# LastCorp desktop

LastCorp in a window, for a person who double-clicks an app and has never used a terminal.

The registry app in the root of this repository is unchanged. This program is a small
[Tauri](https://tauri.app) shell around it. It makes sure LastDB and the LastCorp listing are on
the Mac, starts `lastcorp serve` through the LastDB launcher, and shows the owner's page.

## Download

[LastCorp.dmg](https://github.com/EdgeVector/lastcorp/releases/download/desktop/LastCorp.dmg),
for a Mac with Apple Silicon. Open it and drag LastCorp to Applications. The app is signed with
the Developer ID and notarized by Apple, and so is the disk image.

The address does not change. Every build of `main` that touches the app replaces the file
after it has passed the first-run proof below. The same release also holds `LastCorp.app.zip`
(the same bundle, for a program that installs it), `SHA256SUMS` and `latest.json`, which names
the build.

## Updates

The app keeps itself current. Fifteen seconds after it starts, and every hour while it
runs, it reads `latest.json` from the release (ten minutes after a check that could not finish). When that names a build with a higher number,
the app downloads `LastCorp.app.zip` and checks it:

| Check | Why |
|---|---|
| The archive has the checksum that `latest.json` names | The two files belong together. |
| The bundle meets the running app's own signing requirement | Same Developer ID team, same app. |
| Apple notarized it | Gatekeeper accepts it. |
| Its build number is the one named, and higher than the running one | Never an older build. |

A build that passes is ready, and the app restarts itself with it as soon as the owner is
not at its window: the window is put away, minimized or behind another app. The updater looks
every 15 seconds. The app that starts again stays behind the other apps, and a window that was
put away stays put away. While the owner is at the window the build waits; the menu bar item
then offers **Restart to update**, and one notification says so. Nothing is replaced while the
app runs. The new build takes the old one's place when the app quits: on a plain quit, on
**Restart to update**, which quits, swaps and starts the app again in front, and on the app's
own restart. When the swap fails on the app's own restart, the old build starts again and
does not restart by itself for that build a second time. Unsent text in the page is lost on a
restart. Both restarts read `latest.json` once more before the quit, with a short timeout: a
build that was published after the download is fetched and installed in its place, so one
restart ends on the newest build. A plain quit never waits for the network; it installs what
is ready, and the next start fetches anything newer. A server that this app started stops with the app, as on every quit; a LastCorp that
was already running is left alone. If the swap fails, the old build stays and the reason is in
`~/Library/Logs/com.edgevector.lastcorp.desktop/update.log`.

The build number is the time of the commit (`CFBundleVersion`), so a later commit of `main` is
a higher build. A copy does not update itself when it is not signed with a Developer ID, when
macOS runs it from a temporary place (a download that was never moved), or when its folder
cannot be written; the status file says which. `lastcorp open` installs the app when it is
missing and never replaces one; the app's own updater does that.

The menu bar item has three more lines for the owner:

| Line | What it does |
|---|---|
| **What's new** | Shows the notes of the running version on the app's window. While a build is ready it reads **What's new in the update** and shows what that build brings: the notes of every version above the running one. |
| **Skip this update** | Drops the build that is ready. It is not installed at quit and not downloaded again. A later build is offered again. While the newest build is the skipped one, the line reads **Get the skipped update**, which fetches it after all. |
| **Update automatically** | Ticked on a new copy. Without the tick the app reads nothing and downloads nothing, and a build that was ready is dropped. |

The notes are [`CHANGES.md`](CHANGES.md), one section for each version, and they ship inside
the bundle. The app reads them from the bundle that passed the checks above and never from
the address, so the notes it shows are signed with the rest of the app. The two choices are
kept in `~/Library/Application Support/com.edgevector.lastcorp.desktop/update.json`
(`automatic`, `skipped`).

## First run

The app looks at the Mac, takes the one step its state needs, and looks again.

| State of the Mac | What the app does |
|---|---|
| LastDB is not installed | Shows "LastCorp keeps your data in LastDB on this Mac" and an **Install LastDB** button. The button fetches the installer from `https://lastdb.com/install.sh` and runs it. The installer downloads the newest active stable LastDB, checks it, and runs its `lastdb setup --non-interactive --json`. |
| LastDB is installed and stopped, or the LastCorp listing is not installed | Gets what the install needs (see the next section), then runs `lastdb setup --app lastcorp --non-interactive --json`. LastDB installs the listing and the apps it depends on. |
| Ready | Starts `lastdb app run lastcorp lastcorp serve --port <free port>`, makes sure the helper that runs model turns is installed, and loads `http://127.0.0.1:<port>/`. Quitting the app stops that server. LastDB and the helper keep running. When LastCorp already serves on this Mac (`lastcorp serve` refuses a second server), the app shows that server's page, starts nothing, leaves that owner's helper alone and stops nothing when it quits. |

After an install that the app started, it shows four notices once, before the page: the
recovery phrase exists and how to see it (`lastdb identity recovery-phrase`; the app never reads
it), anonymous usage counts are on by default, LastDB keeps running as a background service,
and what else the app put on the Mac (Bun and the helper).

## What the install needs, and the helper

Three things besides LastDB stand between a new Mac and an employee that works. The app takes
care of each (`src-tauri/src/tools.rs`).

| Piece | Why | What the app does |
|---|---|---|
| Apple's developer tools | LastDB fetches each app's source with `git`, and on a Mac `git` comes with these tools. | When `xcode-select -p` finds none, the window says so and shows **Install Apple's tools**. The button runs `xcode-select --install`, which opens Apple's own installer. The app waits, up to two hours, and goes on when the tools are there. |
| Bun | The install steps of the apps LastCorp depends on call `bun`. | When no `bun` is in the folders the app searches, it downloads Bun 1.3.10 for Apple Silicon from Bun's releases on GitHub, checks the file against the SHA-256 that Bun published for it (the value is in the source), and puts `bun` in `~/.bun/bin`, the folder Bun's own installer uses. It edits no shell file. A Mac that has Bun keeps its own. |
| The helper | LastCorp runs inside LastDB's sandbox and cannot start a program from there. Each turn of an employee is run by a supported AI program on the Mac. The helper is a small login service outside the sandbox: LastCorp hands it a turn, it starts the AI program and hands the answer back. | After the app has started the server, it runs the installed LastCorp's own `provider-host status`. When the helper is missing, or runs an older LastCorp than the one installed, the app runs `provider-host install`. That happens at every start of the server, because LastDB replaces LastCorp with newer versions by itself. |

The helper is the login service `com.lastdb.lastcorp.provider-host`
(`~/Library/LaunchAgents`). It keeps running when the app quits.

## The sign-in to an AI program

Since app 0.6.0 the window offers one button for each AI program that the installed LastCorp
can run turns with: ChatGPT (Codex) always, and Claude (Claude Code), Google (Antigravity) and
Grok (Grok Build) when LastCorp is 0.14.0 or newer. Each button works as the ChatGPT button
described below: the maker's own installer when the Mac does not have the program
(`https://claude.ai/install.sh`, `https://antigravity.google/cli/install.sh`,
`https://x.ai/cli/install.sh`), a check that the installed file carries the maker's Developer ID
signature, then the program's own sign-in command (`claude auth login`, `agy login`,
`grok login`). The page shows when one of the offered programs has a sign-in. Grok Build works
only after `lastcorp access full`; the window says so next to its button.

The app runs these installers with `SHELL=/bin/sh`, so that they find no shell startup file
to edit. Google's installer still adds one line, `export PATH="$HOME/.local/bin:$PATH"`, to
`~/.bash_profile`. The other three change no shell file.

### ChatGPT

LastCorp runs every turn of an employee with Codex, OpenAI's program, under the owner's
ChatGPT account. After the app has started the server and the helper, it looks for Codex where
LastCorp looks for it and runs `codex login status`. With a sign-in the page shows. Without
one, or without Codex, the window shows **Sign in with ChatGPT** and **Not now**
(`src-tauri/src/ai.rs`).

| Button | What it does |
|---|---|
| **Sign in with ChatGPT** | When the Mac has no Codex, the app runs OpenAI's installer, the `install.sh` of the newest Codex release on GitHub, with `CODEX_NON_INTERACTIVE=1`. The installer checks its download against the checksum OpenAI published and links `codex` in `~/.local/bin`; that folder is on the `PATH` it gets, so it edits no shell file. The app then checks that the file carries the Developer ID signature of OpenAI's team and uses no other. Then it runs `codex login`. Codex opens ChatGPT's sign-in page in the browser and keeps the result in its own files. The app waits up to 15 minutes and asks `codex login status` every two seconds. After a sign-in it starts the server again, so that LastCorp reads it. |
| **Not now** | Ends a sign-in that waits, and shows the page. The company is there and nobody in it can work. The app asks again at its next start. |

The app has no sign-in code. It never sees a password or a token. What Codex prints during the
sign-in is in `~/Library/Logs/com.edgevector.lastcorp.desktop/codex-login.log`. When LastCorp
was already running, the app shows no sign-in screen.

## Around the page

The page in the window is the same page a browser shows. The app adds four things around it
(`src-tauri/src/native.rs`). One loop reads `/api/company` from the page's server every five
seconds, and all four follow from that answer.

| Piece | What it shows |
|---|---|
| Menu bar item | The number of employees in a turn, and `· N new` when the owner has unread mail. Its menu has the same two facts in words, **Open LastCorp**, four lines about updates (see Updates above), and **Quit LastCorp**. The inbox line opens the page's inbox. `--` means the server does not answer. |
| Dock badge | The owner's unread mail count. No badge when there is none. |
| Notification | One when the unread count goes up while the app runs: the sender and subject for one new message, the count for more. Mail that was already unread when the app started sends none. |
| Download | A file's **Download** link opens a Save dialog on the window, and the app writes the file to the place the owner chooses. The app needs no access to the Downloads folder. A message on the window says when a file was not saved, and why. An update waits until the save ends. |
| Reload | When the server stops answering for ten seconds and answers again, the window loads the page again. If the app started the server and it has stopped, the app starts it again, once; if that fails the window shows the error and **Try again**. A server the app did not start is never started by the app. |

Closing the window does not quit the app. The window is put away, and the menu bar item, the
badge, notifications and a server that the app started all keep running. **Open LastCorp** in the
menu, the inbox line, a click on the Dock icon, or opening the app again brings the window back.
**Quit LastCorp** (in the menu bar item or the app menu, or Command-Q) ends the app, and stops
the server if the app started it.

## How LastDB gets installed

The app holds no download or verification code. It runs the installer that LastDB publishes
(`src-tauri/src/installer.rs`), the same script as

```sh
curl -fsSL https://lastdb.com/install.sh | sh
```

The app gives the installer the system `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`), which is what a
program started from the Finder has. The installer finds no Homebrew there, so on every Mac it
downloads the stable release itself and leaves the owner's Homebrew alone. Before it runs
anything it checks the archive and both programs against the hashes in LastDB's stable release
list, the Apple Developer ID signature of LastDB's team, and Apple's notarization.

What the app trusts is `https://lastdb.com` over TLS: it runs the script that address returns.
It pins no key and no hash of the script.

## What a Mac still needs

- Apple Silicon. LastDB has no Intel build.
- An account that can use at least one supported AI program: ChatGPT (Codex), Claude (Claude
  Code), Google (Antigravity) or Grok (Grok Build). The app installs the program the owner
  chooses and opens its own sign-in.

A program started from the Finder gets a short `PATH`, so the app adds `~/.bun/bin`,
`~/.local/bin`, `~/.cargo/bin` and the Homebrew folders for the commands it runs.

## Build

```sh
cd desktop/src-tauri
APPLE_SIGNING_IDENTITY=- npx --yes @tauri-apps/cli@2.13.1 build --bundles app
```

The bundle is `target/release/bundle/macos/LastCorp.app`. Starting it changes the LastDB on that
Mac, so start it only where that is what you want.

## CI

`.github/workflows/desktop.yml` builds the bundle and the disk image. A GitHub macOS runner
that has no LastDB then opens the image, copies the app out of it as a drag to Applications
does, and starts it (`scripts/desktop-first-run-proof.sh`). The job checks, from outside the app,
that `lastdb status --json` reports a running database, that `lastdb app status lastcorp` shows
the listing installed, that the page answers, and that `lastdb ops --json` has a caller row for
`lastcorp`.

The runner has no Bun, and the workflow sets none up. The job fails when it finds one before
the run, and checks afterwards that `~/.bun/bin/bun` is the version the app names, that no
shell file changed, and that the helper is a running login service of the installed LastCorp.
A second start of the server must leave that helper process as it is, and a quit must leave
it running. The runner has Xcode, so the step that asks for Apple's developer tools does not
run there. The runner has no Codex either: the job checks that the app installs it with
OpenAI's installer, that the file is signed by OpenAI, and that the app's own sign-in button
starts Codex's sign-in without a terminal and that it offers a page. Nobody can sign in to
ChatGPT on a runner, so the app then says not now, and no employee takes a turn.

The build gives the bundle an ad-hoc signature. When the run can read `APPLE_CERTIFICATE`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_TEAM_ID`, `APPLE_ID` and
`APPLE_PASSWORD`, `scripts/desktop-sign.sh` signs it with the Developer ID and the hardened
runtime from a temporary keychain, notarizes it, staples the ticket and asks Gatekeeper. It
then builds the disk image from the stapled bundle (`scripts/desktop-dmg.sh`) and signs,
notarizes and staples the image too. A run that cannot read them, such as a pull request from a
fork, says so in its summary, keeps the ad-hoc signature and publishes nothing.

With the Developer ID the signing script also writes an older build: the same bundle with
build number 1, version 0.0.1 and the same signature. It is never published and not notarized. The first-run
job serves the zip and its `latest.json` on a local address, starts the older build there, and
checks that it reports the notes of the bundle under test, that it keeps running for 40
seconds while its window is in front, and that a quit installs that bundle. It starts the older
build twice more for the app's own restart: with Finder brought in front the app must restart
as the bundle under test, stay behind Finder and show its window; with its window closed it
must restart and show no window. For **Restart to update** the signing script writes a second older build (build
number 2, notarized, never published). The proof's address offers that middle build first and
the bundle under test from the second read on: the older build downloads the middle one, and
the restart must install the bundle under test without the middle build ever being
installed. It then starts the older build with
updates turned off, and with the bundle under test skipped, and checks that it stays the
older build both times and reads nothing in the first case. The choices are written to
`update.json` for that; the proof does not click the menu.

The build step refuses a bundle whose notes do not start with its own version.

On `main`, after the first-run proof has passed, `desktop-publish` replaces the files of the
release `desktop` (`scripts/desktop-release.sh`) and then downloads them from the public address
with no token and compares them with what it uploaded. `latest.json` goes last. A build that is
older than the published one replaces nothing.

## Three environment variables, for the proof

- `LASTCORP_DESKTOP_AUTORUN=1` presses Install, Continue and Restart to update without a
  person. It calls the same functions as the buttons. It also presses **Sign in with
  ChatGPT**, lets Codex's sign-in wait for ten seconds, and then presses **Not now**.
- `LASTCORP_DESKTOP_STATUS_FILE=<path>` also writes every status change to that file as JSON.
- `LASTCORP_DESKTOP_UPDATE_URL=<address>` reads `latest.json` and the archive from another
  address. The checks on the download stay the same.

The app that a restart starts keeps the environment of the app it replaces, so a
status file set for the old build goes on with the reports of the new one. A restart also sets
`LASTCORP_DESKTOP_WINDOW` (`away` keeps the window put away) and
`LASTCORP_DESKTOP_UPDATE_HELD` (the build that could not be installed, else `0`) for the app
it starts.

## Icon

Nine seats. The dark seats are an L, and with the two teal seats they are a C. The sources are
`src-tauri/icons/logo.svg` (the app icon) and `src-tauri/icons/tray.svg` (the one-colour menu
bar mark, where the two C seats are rings). The PNG and `icon.icns` files beside them are
drawn from the same shapes; change the sources and the drawn files together.
