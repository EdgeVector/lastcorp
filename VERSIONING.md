# LastCorp compatibility contract

LastCorp remains experimental at 0.x. Its agent orchestration, schedules, web workspace and work-item interfaces are still evolving and do not yet form a reviewed 1.0 compatibility commitment. Promotion requires the contract and preservation evidence in the [common LastDB app versioning policy](https://github.com/EdgeVector/lastdb/blob/main/docs/app-versioning.md).

A `stable` registry channel is a distribution lane. It does not change the app's declared stability or compatibility promise.

## Supported public surface

The current surface is the documented `lastcorp` command set, options, machine-readable output, web workspace interactions, configuration/environment variables and the manifest's `lastcorp/*` schema identities and keys. Compatible upgrades preserve company, agent, communication, action and work-item records and their key-based access.

The ordinary Papercuts subsystem requires `papercuts: ^0.4.1`; its minimum stays unchanged when a compatible Papercuts patch is released. The optional LastSecrets credential fallback remains optional. Version 0.5.9 removes unsafe automatic interrupted-work requeue from shared bootstrap. Explicit server startup preserves and reports executing work whose owner and children cannot be verified; existing explicit work actions remain available. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.11 separates generic CI observations and advisory verification requests from original-symptom qualification. Those observers no longer close papercuts or overwrite work state from stale evidence. Existing explicit native qualification and fresh source-fix records remain available. Existing stored prompts, records, schedules and cadences are not rewritten.

Version 0.5.13 lets each provider tier use `auto`, the newest model the provider offers, and adds `lastcorp router models` and `lastcorp router model`. Codex's catalog comes from `codex debug models`. Stored `gpt-5.6-*` values from earlier seeding are treated as `auto`. The release changes no schema, key layout, stored data format, SDK or runtime dependency; stored records are not rewritten.

Version 0.5.14 disables shell and desktop tool invocation on non-coding Codex synthesis turns while injecting live repository workflow telemetry into scheduled self-loops, excludes closed/superseded pull requests and retired items from merged delivery counters, and prunes stale worktree branch registrations on retries. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.15 selects accessible `terra` and `sol` models from `codex debug models` when Codex hides them from its TUI list, replaces nonexistent `gpt-6*` offline fallbacks with `gpt-5.6-*`, and strips `#rN` sighting suffixes when closing reopened papercuts on pull request merge. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.16 adds proactive CEO North-Star driving (`north-stars`), isolated `lastdb dev` post-fix qualification dossiers (`qualifications`), log-grounded 2-pass PR shepherding with obsolete/exhausted PR cleanup and ready-PR auto-merge arming, clean-room multi-user ecosystem journey dogfooding (`eco-dogfood`), and cross-repo `DependsOn:` rollout chains plus live production surface anomaly intake (`alerts`). The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.19 updates the public website probe URLs to `https://lastdb.com/` and `https://lastdb.com/apps`. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.20 removes hardcoded sibling app rosters, static repository allowlists, and legacy worktree directory assumptions in favor of dynamic discovery through installed LastDB App Registry receipts (`$LASTDB_APPS_ROOT`), the app's own `lastdb-app.json`, optional runtime topology (`$LASTCORP_TOPOLOGY_FILE` / `~/.config/lastcorp/topology.json`), optional failure-review configuration (`unified-failure-review.toml`), local workspace checkouts, and `AgentState` ownership metadata. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.25 adds project sessions and CEO conflict decisions, accessible in the Projects view and through `lastcorp project`. The new `ProjectRun` schema stores one current execution receipt per project. Project conversations use separate `CommMessage` inbox keys. Existing work-item, worker, and conversation records retain their keys.

Version 0.5.27 avoids nested macOS `sandbox-exec` (`sandbox_apply: Operation not permitted`) on Codex coding turns when LastCorp is already wrapped by LastDB's outer app Seatbelt sandbox (`LASTDB_IN_APP_SANDBOX=1`), preserves supervisor-supplied `GH_TOKEN`/`GITHUB_TOKEN` and configures Keychain-free Git smart HTTP inside Seatbelt, allows `ns-*` slices targeting `lastcorp` through the approved-work dispatcher, and prevents duplicate North-Star slice generation while a goal's latest slice is paused. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.28 hardens `scripts/dogfood_probe.mjs` against slow `/api/overview` hydration and non-agent initial views (such as Projects view) with a `20000ms` sidebar/teammate hydration wait and Teammates nav recovery, increases `run_headless_dogfood_probe` timeout headroom to 35s, and updates `scripts/check-app-versioning.py` with the canonical Python 3.11+ bootstrap. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.29 adds the interactive Studio suite across the web workspace and REST surface: All-Hands War Room roundtable chat and action-plan dispatch (`/api/war-room*`), the keyboard-driven Morning Decision Deck and 24-hour highlight reel (`/api/decision-deck*`), the live Company Floor pulse map and collaboration arcs (`/api/company-floor`), the Over-the-Shoulder Live Coding Spectator drawer with mid-run nudges (`/api/spectator*`), the Project Launch Readiness punchlist and auto-website promotion pipeline (`/api/project-readiness*`), Two-Approach Bake-Off mode (`/api/bakeoff*`), Guardian Scorecards and streaks (`/api/scorecards`), and local-only Chaos Dogfood sprints (`/api/chaos-dogfood*`), plus `/ui-features.css` and `/ui-features.js` assets while keeping `src/ui.html` within the Stage 4 line budget. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

Version 0.5.30 adds the fast teammates roster endpoint (`GET /api/roster`) and progressive initial UI hydration, converts overview GitHub pull-request probing to non-blocking stale-while-revalidate refresh with negative caching for missing repositories and partial GraphQL `NOT_FOUND` response parsing, eliminates redundant per-guardian active-work reads and uncached `git log` subprocess spawns on `GET /api/overview`, and compacts finished work-item log projections in `/api/overview`. The release changes no schema, key layout, stored data format, SDK or runtime dependency.

An incompatible public change increments the experimental minor version after compatibility review. Compatible fixes, documentation and release tooling increment the patch. Experimental status does not permit data loss.

## Version sources and release evidence

`lastdb-app.json` and `Cargo.toml`'s package version produce the release. Runtime version output derives from `CARGO_PKG_VERSION`. `Cargo.lock` repeats the root version as generated resolution metadata; it is updated with the package rather than defining an independent release. Dependencies and internal data-format versions are independently versioned.

The canonical vendored checker runs in the existing source gate. Retain the real native signed Papercuts dependency installation, candidate prepare/probe, keyed work-item operations and reopen path, binary/package checks, accepted-main release asset and asset-install verification. Review actual CI results and owned cleanup before publication. Source alignment alone does not prove those operations or establish 1.0 readiness.
