# AgentControl

[![build](https://github.com/Wameuh/AgentControl/actions/workflows/build.yml/badge.svg)](https://github.com/Wameuh/AgentControl/actions/workflows/build.yml)
[![test](https://github.com/Wameuh/AgentControl/actions/workflows/test.yml/badge.svg?branch=next_release)](https://github.com/Wameuh/AgentControl/actions/workflows/test.yml)

**Mission control for your coding agents — they run on your server, you
drive them from anywhere.**

AgentControl is a desktop & mobile app that pilots AI coding agents
running **detached** on your own Linux server. Close the app, close the
laptop, lose the network: nothing dies — the agents keep working, and
every session is waiting for you on the next screen you open.

- **Nothing dies when you walk away** — agents are detached processes on
  your server, not terminal tabs. Full history, pending questions and
  mid-task state survive every disconnect.
- **One fleet, every screen** — desktop, phone, second machine: same
  sessions, same queues, same pull requests, live.
- **Orchestrate, don't just watch** — a built-in backlog orchestrator
  drains a shared work queue with worker and reviewer sessions, and
  tracks the PRs your agents open.

**[Download the app](https://github.com/Wameuh/AgentControl/releases)** ·
[Quickstart](#quickstart) · [How it works](#how-it-fits-together)

![AgentControl desktop and Android clients side by side](docs/screenshots/hero.png)

## Why AgentControl

A terminal multiplexer or a plain SSH session can *run* an agent. It
can't *supervise* a fleet of them. AgentControl adds the layer a
one-shot CLI doesn't have:

- **Detached, resumable sessions.** Agents live on the server under the
  daemon, not inside your terminal. Kill the app, reboot your machine,
  even let the daemon itself crash — working sessions are resumed
  automatically, context intact.
- **Pick up anywhere.** Pair a phone by QR code, open a second desktop,
  use the browser UI through a tunnel: every device sees the same
  sessions, the same pending permissions, the same prompt queues. An
  approval prompt waits for you across disconnects.
- **Orchestrate the backlog.** The built-in orchestrator drains the
  shared `agentbacklog` queue on its own — one worker session per item,
  an optional plan → review → implementation pipeline, and PR reviews
  that watch your pull requests and post verdicts as comments.
- **Any agent that speaks ACP.** Devin and Cursor ship as built-in
  profiles; Claude, Codex, Gemini and other ACP adapters are
  auto-discovered — install one and its profile appears with no config.
  Custom `[agents.*]` profiles cover anything else.
- **Permissions you actually control.** Approval prompts, permission
  modes and orchestrator triggers are yours to tune — and the security
  model is documented, not implied (see [Security model](#security-model)).

## How it fits together

```mermaid
flowchart LR
    desk["Desktop app"]
    phone["Phone · second machine"]

    subgraph srv["Your Linux server"]
        daemon["agentcontrol-daemon<br/>sessions · event journal<br/>Unix socket + TCP 127.0.0.1:7331"]
        agents["Coding agents — detached<br/>devin · claude · codex · cursor …<br/>(ACP over stdio)"]
        orch["Backlog orchestrator<br/>agentbacklog queue<br/>Backlog-W* workers · PRReview-* reviewers"]
        daemon -- "spawns, journals" --> agents
        orch -- "spawns worker & reviewer sessions" --> daemon
    end

    desk -- "SSH tunnel · QR pairing" --> daemon
    phone -- "SSH tunnel · QR pairing" --> daemon
    agents -- "push branches, open PRs" --> gh["GitHub"]
    gh -- "PRs, /mr review trigger" --> orch
    orch -- "posts review verdicts" --> gh
```

## Screenshots

Markdown chat with expandable tool calls, mid-turn steering, a prompt
queue and pull-request tracking — approve a permission from your phone
while the agent keeps working:

![AgentControl — agent chat](docs/screenshots/desktop-chat.png)

The remote workspace, inside the app: file tree, in-place editing,
image, video and PDF preview — no separate SSH session needed:

![AgentControl — remote file explorer](docs/screenshots/desktop-files.png)

Pair a phone (or a second machine) by QR — a one-shot key on the
server, the device keeps its own:

![AgentControl — pair a device by QR](docs/screenshots/desktop-pair.png)

| Watch the shared backlog drain — queue, in-flight work, throughput | Tune the feel — themes, accents, sounds, notifications |
|:-:|:-:|
| ![AgentControl — backlog panel](docs/screenshots/desktop-backlog.png) | ![AgentControl — settings](docs/screenshots/desktop-settings.png) |

Configure the backlog orchestrator from the app — worker team, plan
and PR reviews — and check every change before it is applied:

![AgentControl — orchestrator configuration](docs/screenshots/desktop-orchestrator.png)

Same sessions, same agents — native mobile UI on Android:

| Chat | Sessions at a glance | Files |
|:-:|:-:|:-:|
| ![Android chat](docs/screenshots/android-chat.png) | ![Android home](docs/screenshots/android-home.png) | ![Android files](docs/screenshots/android-files.png) |

## Three workflows you can run today

- **Run a worker fleet on a shared queue.** Fill `agentbacklog` with
  items, let the orchestrator spawn one session per item, and let PR
  reviews follow the branches your workers push — you supervise the
  whole pipeline instead of babysitting terminals.
- **Supervise from the couch.** The Android app shows the same
  sessions: chat with an agent, answer its permission prompts, watch
  PR and CI badges — while the work itself happens on the server.
- **Resume across devices.** Start a session at your desk, keep it on
  your phone on the train: queue a message, steer the agent mid-turn,
  attach a file — the journal is shared, so nothing is lost between
  screens.

## Quickstart

1. **You need a Linux server and an agent.** A server (x86_64 or
   aarch64) reachable over SSH, on an account you don't share (see
   [Security model](#security-model)), plus at least one coding agent
   that speaks [ACP](https://agentclientprotocol.com) over stdio —
   `devin acp`, `cursor-agent acp`, or an adapter for Claude, Codex,
   Gemini… Pick the app for your machine on the
   [**releases** page](https://github.com/Wameuh/AgentControl/releases).
2. **Connect.** Open the app → **New connection** → type
   `user@your-server`. No daemon there? AgentControl offers to
   **install it for you** over SSH — binaries deployed and auto-started
   in seconds.
3. **First agent.** Hit **New agent**, choose the agent, a working
   directory, a model — send your first prompt. You can close the app
   now: the agent doesn't care, it keeps going.

SSH uses your existing keys and `~/.ssh/config`. No keys on that
server? The built-in SSH transport takes a password, or generates a
dedicated app key for you to authorize.

<details>
<summary><b>Install details</b> — platforms, signatures, first-launch warnings</summary>

### Platforms

| Platform | Download |
|---|---|
| Windows | NSIS installer (`.exe`), `.msi`, or portable `.exe` |
| macOS (Apple Silicon) | `.dmg` |
| Ubuntu / Linux | `.deb`, AppImage, or the standalone binary |
| Android | `.apk` (arm64) — allow installs from this source |

### Unsigned-app warnings (expected on first launch)

The Windows and macOS apps are **not code-signed yet** (no Apple
notarization, no SmartScreen certificate) — the OS warns on first
launch, and that's expected. Verify the download against the signed
checksums below, then bypass the warning:

- **macOS 15+**: open the app once — it is refused — then go to
  **System Settings → Privacy & Security** and click **Open Anyway**
  next to AgentControl (right-click → *Open* no longer bypasses
  Gatekeeper for unnotarized apps). If the app is reported as
  *"damaged"*, remove the quarantine flag instead:
  `xattr -dr com.apple.quarantine /Applications/AgentControl.app`
  (adjust the path if the app lives elsewhere).
- **Windows 11**: on the *"Windows protected your PC"* SmartScreen
  prompt, click **More info → Run anyway**.

### Signed releases

Every release is signed — `SHA256SUMS` + `SHA256SUMS.minisig`
(minisign/Ed25519) plus GitHub build-provenance attestations. The
app and the daemon verify the signature before installing anything;
to check a download by hand:

```bash
minisign -Vm SHA256SUMS -P "$(grep -v '^untrusted' packaging/agentcontrol.pub | head -n1)"
sha256sum -c SHA256SUMS --ignore-missing
```

(`packaging/agentcontrol.pub` ships the public key. Releases older
than signed publishing have no manifest and are refused unless
`AGENTCONTROL_ALLOW_UNSIGNED=1` — troubleshooting only.)

Rather compile it yourself? See [build from source](#for-developers).

</details>

<details>
<summary><b>Pairing a phone (or a second machine) by QR code</b></summary>

On a saved SSH connection, hit the **QR button** to pair a device in
seconds — on the other side, **Scan QR** in the connection form does
the rest:

- The desktop installs a **one-shot, short-lived key** on the server
  (a `restrict`-ed `authorized_keys` line bound to
  `~/.agentcontrol/pair.sh <nonce> <rport>`, ≤ 5 min, self-destructing
  on use) and shows a QR carrying that key plus the server's host-key
  fingerprints.
- The device scans, confirms `user@host`, authenticates with the
  one-shot key — the server's host key is **pinned by the scanned
  fingerprints** (a MITM can't slip in), and `pair.sh` installs the
  device's own key under `restrict,port-forwarding,permitopen`:
  forwarding is bound to `127.0.0.1:<rport>` (the daemon); shell exec
  stays available so the device can still install or upgrade the
  daemon remotely — `restrict` strips PTY, agent and X11 forwarding.
- The server answers `pair-ok:<fingerprint>` — verified against the
  device key — and the one-shot line disappears.
- Afterwards, every connection from that profile keeps **pinning the
  server host keys**: a divergence (rotation, MITM attempt) is flagged
  and requires explicit reconfirmation.

Two fallbacks stay available under *Other methods* in the pairing
dialog: **endpoint-only** (scan the address, install the device's
public key yourself) and **permanent credentials** (the profile's own
key/password — opt-in only, with a warning, for servers where the
hardened pairing can't run).

Housekeeping on the server: `~/.agentcontrol/pair.sh --sweep` removes
expired or orphaned one-shot lines and stale state files (orphans are
kept 24 h). A user `crontab` entry every 15 min is installed
automatically at the first pairing; pairings also trigger a sweep.
`~/.agentcontrol/pair.log` records timestamps, nonces, statuses and
fingerprints — never secrets — and paired devices can be revoked from
the dialog's *Paired devices* list.

</details>

## What you can do

A few concrete setups — every bullet is something you can do today:

- **Run many agents at once**, on one server or several. Every session
  is detached: kill the app, reboot your machine — the agents don't
  notice. If the server-side daemon itself crashes, working sessions are
  automatically resumed.
- **Hand a queue to the orchestrator**: the built-in backlog orchestrator
  drains the shared `agentbacklog` queue on its own — one worker session
  per item, an optional plan → review → implementation pipeline, and
  native PR reviews that watch your PRs, spawn read-only reviewers on the
  exact head and post the verdict as a comment — automatic triggers
  only fire on trusted changes (same-repo branch or
  OWNER/MEMBER/COLLABORATOR author; `auto_review_untrusted` relaxes it).
  Worker and review
  concurrency, per-role agent profiles and repo routing are all tunable
  live — and sessions stalled on a rate-limited provider are
  automatically migrated to another profile when the role's agent is
  switched.
- **Pilot several agent providers side by side**: Devin and Cursor ship
  as built-in profiles; known ACP adapters (Claude via the bundled
  `acp-claude`, Codex via `codex-acp`, Gemini, OpenCode…) are auto-discovered on the
  daemon's PATH — installing one makes its profile appear with no config
  and no restart, and unavailable profiles say why (binary looked for +
  install hint) — the daemon can even run the install itself
  (`install_agent_adapter`: the agents dialog's Install button or
  `acctl agents install <id>`, user npm prefix only, never sudo). Any ACP-speaking agent can also be declared as a
  custom `[agents.*]` profile, which always wins over auto-detection —
  `command` even accepts ordered fallbacks (`[["bin1"], ["bin2", "arg"]]`).
  Each orchestrator role — worker, planner, reviewer,
  PR reviewer — can run on a different profile and mode; model and
  reasoning effort are shared pipeline settings (PR reviewers get a
  dedicated model), and sessions can carry an optional advisor model
  declared per profile.
- **Give every agent AgentControl's skills for free**: at each spawn the
  daemon syncs its bundled skills (`acctl`, `ac-wait`, `ac-steps`,
  `ac-artifacts` — the last one a stopgap for interactive-only Claude
  capabilities like artifacts, see "Known limitations") into
  the directories your provider scans (`.claude/skills/`,
  `.agents/skills/`…) inside the session's folder — and adds them to the
  repo's `.git/info/exclude`, so `git status` stays clean without
  touching your `.gitignore` (nothing is excluded if your repo already
  tracks its skills directory). Sync is manifest-managed: your own
  skills are never overwritten. Set `provision_skills = false`
  (globally or per `[agents.*]` profile) to opt out.
- **Let agents wait without burning turns**: agents delegate long waits
  (CI checks, review verdicts, merges) to `ac-wait` — background waiters
  that wake the session the moment the condition fires, surviving even
  sleep. The sidebar shows an instrumented "wait-asleep" gem with the
  waiter's age, name and timeout.
- **Follow the PRs your agents open**: every PR is registered and synced
  automatically — the sidebar badges each session with its PRs, the
  Repos view shows review and CI state per PR (plus orchestrator review
  status), and foreign or merely-cited PRs stay out of the way.
- **Watch the live logs**: a dedicated panel tails the client and daemon
  log streams in near real time — level filters, pause/resume,
  auto-scroll, per-connection daemon selection.
- **Attach files to a prompt**: a button, drag & drop or a clipboard
  paste — files land in a per-session `.ac-uploads/` folder the daemon
  purges when the session is deleted.
- **Extend the app with plugins**: components can ship a rich plugin
  view — a sandboxed iframe with a bounded postMessage bridge that can
  run its declared queries and navigate, but never touch RPCs, sessions,
  files or other components.
- **Organize sessions into groups** — nested, drag & drop — filter them.
- **Drive several servers side by side**: one window per connection, each
  tinted its own color with the host in the title bar. Spawn another
  instance from a connection's context menu or the saved-connection
  picker — under the hood it's just `agentcontrol --conn <conn-key>`.
- **Queue messages** while an agent is busy, or **steer it mid-turn** to
  inject a correction right after the current step.
- **Let agents work together**: an agent can spawn sub-sessions,
  delegate tasks and exchange messages with its peers — you follow the
  whole conversation tree, and can fork a session into a second agent
  yourself.
- **Put sessions to sleep** to free CPU and RAM on the server; they wake
  up by themselves the next time you — or another agent — write to them,
  context intact.
- **Answer permissions and questions wherever you are**: approval
  prompts wait for you across disconnects.
- **Work the remote filesystem**: edit files in place (encoding-aware,
  conflict detection, undo/redo), preview images, stream video, read
  rendered markdown — with a live preview next to the editor for
  markdown files — download anything. The explorer watches the remote
  filesystem, so files written by an agent appear without a manual
  refresh, and its width is resizable.
- **Open a remote terminal** next to the chat when you need a shell.
- **Search and replay everything**: the daemon journals every event, so
  history is never lost.
- **Tune the feel**: dark & light themes, accent colors, animated
  background, sound alerts, UI in English, French, German or Spanish.
- **Stay up to date effortlessly**: the desktop app updates itself in
  place, upgrades the daemon on your server over SSH, and an opt-in
  channel serves release candidates.

Prefer a browser to an app? The daemon can also **serve the same UI over
HTTP** on the server (`bind_http` in `config.toml` — loopback + SSH
tunnel, token-protected): zero install on the client side.

### Known limitations

- **Claude sessions can't create artifacts / easel docs.** The bundled
  `acp-claude` adapter drives `claude` in print mode
  (`-p --output-format stream-json`), which deliberately strips the
  artifacts/easel integrations — an upstream limitation, not a bug
  ([anthropics/claude-code#80606](https://github.com/anthropics/claude-code/issues/80606),
  feature request
  [#93796](https://github.com/anthropics/claude-code/issues/93796)).
  `claude --bg` keeps them but exposes no programmatic input channel,
  so there is no *supported* workaround yet. An unofficial stopgap
  exists: the embedded `ac-artifacts` skill delegates the task to a
  `claude --bg` background session and extracts the artifact link from
  its transcript (double token cost, artifacts stay private, workspace
  trust must be consented). Ordinary claude.ai connectors (e.g.
  Claude Docs) do work: the adapter now waits for them to finish
  connecting before sending the first prompt.

## Security model

AgentControl assumes **one trusted user per server account**.

- **Who can drive the daemon.** It listens on a Unix socket
  (`~/.agentcontrol/daemon.sock`, mode `0600`) and on loopback TCP for
  the SSH tunnel — a non-loopback bind needs the explicit
  `allow_non_loopback_tcp` opt-in. Every TCP connection must present
  the per-install token (`~/.agentcontrol/daemon.token`, mode `0600`),
  which the app reads over the already-authenticated SSH channel.
  Loopback alone is not per-user isolation: don't run the daemon on an
  account other people can log into.
- **Server identity.** Every SSH transport verifies the server's host
  key — pinned by QR pairing, matched against your `known_hosts`, or
  confirmed once on first connect — and a later change must be
  explicitly re-confirmed.
- **What agents can do.** Agents run as your user, with your shell,
  files and credentials (`gh`, SSH keys, API tokens). Permission modes
  that skip approvals let an agent run any command — use them only in
  workspaces you'd let a junior engineer work in unsupervised.
- **Untrusted content.** Agents read repositories, issues and pull
  requests — text there can try to steer the agent (prompt injection).
  The orchestrator's PR review is opt-in: a trigger comment only fires
  from a repository member, and the automatic modes only fire on
  trusted changes — a same-repo source branch or an
  owner/member/collaborator author (`auto_review_untrusted` relaxes the
  filter if you really mean it).
- **Agents talking to agents.** The built-in MCP server lets an agent
  create sessions and message its peers on the same daemon.
- **Updates.** Releases ship `SHA256SUMS` signed with minisign
  (Ed25519) plus GitHub build-provenance attestations; the app, the
  daemon self-update and the remote install all verify the signature
  and checksums before installing.
- **Reporting a vulnerability.** See [SECURITY.md](SECURITY.md).

## For developers

AgentControl is a Rust workspace (daemon, protocol, client core, CLI)
plus a Tauri 2 front end (vanilla TypeScript).

- Architecture, protocol and design rationale: [docs/internal/ANALYSE.md](docs/internal/ANALYSE.md)
- Managed components model:
  [docs/components-integration.md](docs/components-integration.md)
- Review registry across forges (GitHub/GitLab/Gerrit):
  [docs/forges.md](docs/forges.md)
- Manual server setup & systemd unit:
  [packaging/INSTALL.md](packaging/INSTALL.md)
- Contributor guide: [AGENTS.md](AGENTS.md) — maintainer workflow:
  [docs/maintainer.md](docs/maintainer.md)

Build from source:

```bash
cargo build --release                          # daemon + CLI
cd client && npm install && npx tauri build    # desktop app
```

## License

[MIT](LICENSE)
