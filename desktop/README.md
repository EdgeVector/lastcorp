# LastCorp desktop

LastCorp in a window, for a person who double-clicks an app and has never used a terminal.

The registry app in the root of this repository is unchanged. This program is a small
[Tauri](https://tauri.app) shell around it. It makes sure LastDB and the LastCorp listing are on
the Mac, starts `lastcorp serve` through the LastDB launcher, and shows the owner's page.

## First run

The app looks at the Mac, takes the one step its state needs, and looks again.

| State of the Mac | What the app does |
|---|---|
| LastDB is not installed | Shows "LastCorp keeps your data in LastDB on this Mac" and an **Install LastDB** button. The button downloads the newest active stable LastDB, verifies it, and runs its `lastdb setup --non-interactive --json`. |
| LastDB is installed and stopped, or the LastCorp listing is not installed | Runs `lastdb setup --app lastcorp --non-interactive --json`. LastDB installs the listing and the apps it depends on. |
| Ready | Starts `lastdb app run lastcorp lastcorp serve --port <free port>` and loads `http://127.0.0.1:<port>/`. Quitting the app stops that server. LastDB keeps running. |

After an install that the app started, it shows three notices once, before the page: the
recovery phrase exists and how to see it (`lastdb identity recovery-phrase`; the app never reads
it), anonymous usage counts are on by default, and LastDB keeps running as a background service.

## What is verified about the LastDB download

1. The node release list is signed by a pinned LastDB release key, is the stable list for
   `aarch64-apple-darwin` in production, and has not expired.
2. The archive has the size and SHA-256 that the signed list states.
3. `lastdb` and its daemon are regular files with the size and SHA-256 that the signed list states.
4. Both carry a valid Apple code signature from the LastDB Developer ID team.

Not verified: the list's sequence number against an earlier list, the staged rollout percentage
and the notarization ticket. The index address, the keys and the team id live in
`src-tauri/src/release.rs`. They are what an installer published by LastDB would carry; this
app holds them only until LastDB ships one.

## What a Mac still needs

- Apple Silicon. LastDB has no Intel build.
- `bun` and `git`. The install steps of the registry apps call them, and this app does not
  install them. A program started from the Finder gets a short `PATH`, so the app adds
  `~/.bun/bin`, `~/.local/bin`, `~/.cargo/bin` and the Homebrew folders for the commands it runs.
- Model turns need LastCorp's native helper (`lastcorp provider-host install`). This app does
  not install it.

## Build

```sh
cd desktop/src-tauri
APPLE_SIGNING_IDENTITY=- npx --yes @tauri-apps/cli@2.13.1 build --bundles app
```

The bundle is `target/release/bundle/macos/LastCorp.app`. Starting it changes the LastDB on that
Mac, so start it only where that is what you want.

## CI

`.github/workflows/desktop.yml` builds the bundle and then starts it on a GitHub macOS runner
that has no LastDB (`scripts/desktop-first-run-proof.sh`). The job checks, from outside the app,
that `lastdb status --json` reports a running database, that `lastdb app status lastcorp` shows
the listing installed, that the page answers, and that `lastdb ops --json` has a caller row for
`lastcorp`.

The build gives the bundle an ad-hoc signature. When the run can read `APPLE_CERTIFICATE`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_TEAM_ID`, `APPLE_ID` and
`APPLE_PASSWORD`, `scripts/desktop-sign.sh` signs it with the Developer ID and the hardened
runtime from a temporary keychain, notarizes it, staples the ticket and asks Gatekeeper. A run
that cannot read them, such as a pull request from a fork, says so in its summary and keeps the
ad-hoc signature.

## Two environment variables, for the proof

- `LASTCORP_DESKTOP_AUTORUN=1` presses Install and Continue without a person. It calls the
  same functions as the buttons.
- `LASTCORP_DESKTOP_STATUS_FILE=<path>` also writes every status change to that file as JSON.
