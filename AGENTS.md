# AgentControl — contributor guide

> Working rules for contributing a PR to this repository (humans and
> agents alike). The full **maintainer** workflow — orchestrated-agent
> internals, release mechanics, deployment, hook configuration — lives
> in [docs/maintainer.md](docs/maintainer.md); it documents the
> maintainer's own automation and does not apply to your clone.

## Project layout

- `crates/daemon` — `agentcontrol-daemon`: session manager, ACP
  server, backlog orchestrator, embedded web UI.
- `crates/acctl` — CLI client; `crates/proto` — shared protocol
  types; `crates/forgesync` — forge sync; `crates/acp-claude`,
  `acp-core` — ACP adapters; `crates/client-core` — shared client
  logic.
- `client/` — desktop & Android app: `src` web UI (TypeScript),
  `src-tauri` Tauri shell; `client/tools` — release & versioning
  scripts.
- `skills/` — agent skills shipped inside the daemon binary
  (`skills/<name>/SKILL.md`).
- `packaging/`, `docs/`, `.devin/hooks/` — install assets,
  internals docs, repo-local policy hook examples.

## Build & test

- `cargo build --release` — daemon + CLI; `cargo test --workspace`
  (the `rust` CI job gates merges on it).
- Touched `client/`? `cd client && npm run build` (tsc + vite);
  `client/src-tauri/` → also `cd client && npm run check`.
- Full app bundle: `cd client && npm install && npx tauri build`.
- Touched the UI (`client/src`, `client/index.html`)? `cd client &&
  npm run visual-check` before opening the PR: it captures the key
  screens before/after your change and has a vision model review what
  changed. Exit 0 = pass; 1 = fix what `visual-check/report.md` lists
  and re-run, or justify it in the PR; 2 = incomplete coverage, never
  a pass: fix the cause or state the gap in the PR. Options, findings
  format, cost: [docs/visual-check.md](docs/visual-check.md).
- UI screenshot gallery (manual review tool, no CI): `cd client &&
  npm run gallery` — matrix scenario × agent × viewport × theme,
  per-cell failure tolerant, navigable index in `ui-gallery/`
  (gitignored). See `client/tests/ui-gallery.mjs` header for flags.

## Pull requests

- **Every feature/fix PR targets `next_release`** (`gh pr create
  --base next_release`) — `main` is only fed by releases.
- Conventional-commit subjects (`feat:`, `fix:`, `chore:`…); PRs are
  squash-merged.
- A user-visible `feat`/`fix`/`perf` PR adds one line to
  `client/tools/release_notes_en.txt`: `<PR number>: <english note>`
  (`<PR>: [skip] <reason>` for internal changes).
- A UI PR carries its `visual-check/report.md` in the body (verdict,
  findings, what changed on each screen).
- CI builds all artifacts on PRs; the required checks are the
  `daemon-linux` ×2, `client` ×2, `client-android`, `client-macos`
  build jobs plus `rust` (test.yml) — `js`/`audit` stay advisory.
- **Never merge into a red pipeline** — advisory checks count too:
  before `gh pr merge`, every check on the PR head must be green
  (no failure, none pending) AND the `next_release` tip must not be
  red. `tools/pr-ci-status` now reports advisory failures as `FAIL`
  for exactly this reason. The `.devin/hooks/block-merge.py` gate
  enforces this mechanically for agent sessions (fail-open when CI
  data is unreadable). Two deliberate exceptions, both via the
  **`ci-override` label** on the PR (break-glass, auditable on the
  PR itself — it bypasses the WHOLE CI gate, head checks included;
  the approval requirement still applies):
  - **fix-forward** — the PR repairing the red labels itself
    `ci-override`: its own head checks must still be green, and its
    merge is what turns the base green again;
  - **exogenous red** that can't be fixed promptly (advisory DB
    update, registry outage) — label, merge, and let the
    orchestrator's `ci_watch` item track the real fix.
- If `next_release` goes red, the orchestrator's `ci_watch` probes
  the integration branch every `ci_watch_secs` (default 300) and
  auto-creates a prioritized backlog fix item — don't wait for a
  human report; if you see one, it's already queued.
- If `next_release` moves and the PR turns `CONFLICTING` while you
  wait on CI, the wait ends with an explicit rebase-required verdict
  (`tools/pr-ci-status`) — don't keep waiting: rebase onto
  `origin/next_release`, push, re-run the review, then re-arm the CI
  wait (procedure: docs/maintainer.md § Rebase before review).

## Automatic versioning

- **No per-PR version bump** — versions move at release only. The
  bump level comes from **parenthesized keywords in commit
  subjects**: `(sync)` → minor (blocking client↔daemon protocol
  breakage — the *only* minor trigger), `(major)` → major
  (exceptional), nothing → patch. `(minor)` is deprecated and
  treated as patch.
- The keyword rides in the **squash commit subject** — keep it in
  the commit subject itself; a keyword only in the PR title never
  reaches the cycle. Source of truth: `client/tools/bump_version.py`
  (`detect_level`; `--bound` picks the scan bound — last tagged bump
  or newest `(reset`/`revert bump` marker, covered by
  `client/tests/bump-bound-test.sh`).

## Code conventions

- Quality and evolvability first — clear abstractions and readable
  code over quick hacks.
- Files ≤ ~1000 lines — split coherent modules past that.
- Tests: favor integration coverage of real flows (daemon ↔ client,
  ACP, SSH); no mandatory unit-test quota.

## Known pitfalls

- `anyhow::bail!` in a `Result<_, String>` function → E0308.
- `ureq` needs its `tls` feature (rustls) for https — `native-tls`
  is a custom connector, never the default backend.
- `gen/android` is NOT committed — generated by the `client-android`
  CI job.
- Tauri 2: `set_var` is `unsafe`; `get_webview_window` requires
  `use tauri::Manager`.
- Never stop/restart/replace a running `agentcontrol-daemon` — it
  hosts live agent sessions; redeployment is the maintainer's job.
- Never invoke the `agentcontrol-daemon` binary casually from an agent
  shell either: no long-lived foreground process, and no
  `agentcontrol-daemon --help`/`-h` "just to see" — the binary has no
  safe help probe. Disposable test instances belong to the cargo
  integration-test harness; when a manual instance is truly required,
  apply `AGENTCONTROL_HOME` outside `~/.agentcontrol` to the daemon
  command itself, start it detached (`setsid … >log 2>&1 &`), note the
  exact pid, and kill that pid only — never a broad `pkill`/`killall`
  on daemon/devin/claude patterns.

Deeper internals (orchestrator pipeline, agent profiles, review
service, release runbook): [docs/maintainer.md](docs/maintainer.md).
