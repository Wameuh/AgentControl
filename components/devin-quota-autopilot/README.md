# devin-quota-autopilot

Per-session **Devin model chains** for AgentControl: burn the premium
model while the account quota lasts, then either switch automatically
to a free model (`action = "fallback"`, the default) or put the session
to sleep (`action = "stop"`) before the wall.

```
fallback:  claude-fable-5-2-high  ──≥90%──▶  swe-2-1-high
                ▲                              │
                └────────── quota reset ───────┘

stop:      claude-fable-5-2-high  ──≥90%──▶  [asleep]
                ▲                              │
                └── quota reset: notice ────────┘
                   (premium kept, manual resume)
```

Standalone installable component (`kind = "process"`) — stdlib-only
Python 3, single file. The `stop` action additionally uses the daemon
`session_notice`/`sleep_session` RPCs (daemon ≥ the `session_notice`
milestone): on an older daemon the notice degrades to a log line and
the sleep still happens; `fallback` needs nothing beyond `set_model`.

## How it works

- Reads the account quota every `interval_sec` (default 300 s) from
  the **best available source**:
  1. the daemon's own `rate_limit` snapshot on devin sessions
     (`session_info` — daemon ≥ the GetUserStatus milestone, single
     upstream poll already done for you);
  2. otherwise a direct `GetUserStatus` Connect call using the local
     `credentials.toml` — the `windsurf_api_key` never leaves the
     machine and is never logged.
- Triggers on the **worst** quota window (daily, weekly, ACU cycle —
  lowest remaining %): when `100 - remaining ≥ at_pct` (default 90 %)
  the session's model is
  switched via the daemon `set_model` RPC — applied live, context
  preserved (visible in the session timeline as a `config_changed`
  sysline).
- **Hysteresis**: once fired, the chain never oscillates — no switch
  back until the quota window resets.
- **Reset restore**: when the daily/weekly reset timestamp rolls (or
  the remaining percentage jumps back up), sessions still on the
  fallback are returned to the premium model **only if the worst
  window is back under the chain threshold** — a partial reset (daily
  rolls while weekly stays saturated) keeps the chain fired instead of
  yo-yoing the model. The chain re-arms on restore.
- **Never fights the user**: if the session's model diverges from what
  the chain expects (manual `/model` or picker change), the chain
  disarms (`manual`). It re-arms only on quota reset, and only if the
  session still sits on a chain model — a third model chosen by hand
  is left alone.
- Non-`devin` sessions and sessions without a chain are ignored.
- **Never interrupts a turn**: automatic actions only fire while the
  session is in a known-safe state (`idle`, `asleep`, `dead`, `error`,
  `interrupted`, `wait`, `wait-asleep`) — everything else
  (`working`, `running`, `waiting_input`, `starting`, `spawning`,
  `compacting`, `waking`, unknown) defers the action. A catalogue
  model switch recycles the agent process and would kill a live turn,
  so the autopilot waits for a quiet boundary. It protects the quota,
  it never cuts work.
- **`action = "stop"`** (`chain set … --action stop`, fallback model
  optional): at the threshold the session is put to `sleep` via
  `sleep_session` — same safe-state discipline, never mid-turn — with
  an explicit `quota_autopilot_stop` sysline ("quota 90% consumed —
  session put to sleep by the autopilot, resume after the reset").
  The chain enters `stopped`: it expects the session asleep and
  consumes nothing. Live `ac-wait` waiters are **cancelled** at stop
  time (`sleep_session` `cancel_waiters`) — their ping would wake the
  session and resume the premium burn. **Any sign of life disarms
  it** — a send/peer wake, a manual model change, or a lifecycle
  event (`dead`/`error`/`interrupted`, `idle`/`wait` = a resumed
  turn) moves the chain to `manual` rather than re-sleeping over the
  user's choice; only `asleep`/`wait-asleep` count as still stopped.
  On daemon versions predating `cancel_waiters` the flag is ignored:
  a surviving waiter can still wake the session, which then disarms
  the chain — degraded, never silent. On quota reset + headroom the
  chain re-arms and posts a `quota_autopilot_reset` notice inviting a
  manual resume — **no auto-resume** (an automatic "continue" would
  re-burn premium quota without consent). The premium model is never
  switched away in stop mode, so there is nothing to restore.
- **Config is re-read every poll** (default 5 min): `chain set/rm/
  arm/disarm` issued while `serve` runs take effect on the next tick —
  no restart needed.

## Install

Any of:

```bash
# 0. simplest — the daemon embeds this script: Components panel →
#    catalog → devin-quota-autopilot → Install (no clone, no network)

# 1. from a clone of this repo
git clone https://github.com/Wameuh/AgentControl
install -m755 AgentControl/components/devin-quota-autopilot/quota_autopilot.py \
    ~/.local/bin/devin-quota-autopilot

# 2. uv tool (from the subdirectory)
uv tool install "devin-quota-autopilot @ git+https://github.com/Wameuh/AgentControl#subdirectory=components/devin-quota-autopilot"

# 3. run in place — command = ["python3", "<path>/quota_autopilot.py", "serve"]
```

Then declare the component — `acctl comp add` or a `components.toml`
entry (see `components.toml.example`). The per-session "Quota
protection" toggle in the session settings (agent options panel /
mobile sheet) installs, starts and enrolls chains through the catalog
entry itself — no manual step needed for that usage; hand-declared
chains (`chain set` CLI, `components.toml`) are never touched by it.

```toml
[[components]]
name = "devin-quota-autopilot"
kind = "process"
command = ["~/.local/bin/devin-quota-autopilot", "serve"]
autostart = true
restart = "on-failure"
healthcheck = { kind = "process" }
description = "Devin model chains — premium while quota lasts, auto fallback at threshold"
```

The daemon injects `AGENTCONTROL_TCP`/`AGENTCONTROL_SOCK`/
`AGENTCONTROL_HOME`, so no daemon address configuration is needed.
Logs: `acctl comp logs devin-quota-autopilot`.

## Configure a chain

```bash
devin-quota-autopilot chain set s-abc123 claude-fable-5-2-high swe-2-1-high --at 90
devin-quota-autopilot chain set s-def456 claude-fable-5-2-high --at 90 --action stop
devin-quota-autopilot chain list
devin-quota-autopilot chain rm s-abc123
devin-quota-autopilot chain arm|disarm s-abc123
devin-quota-autopilot status     # live quota + chains
devin-quota-autopilot once       # single poll cycle (debug)
```

`disarm` marks the chain `manual` — it stops acting but **re-arms on
the next quota reset** if the session still sits on a chain model. For
a permanent removal use `chain rm`.

`chain set` immediately puts the session on the premium model (live
`set_model`, or staged for resume when the session sleeps). With
`--action stop` the fallback positional may be omitted — a stopped
session keeps its premium model, so no fallback is needed (a fusion
model works too: `chain set s-x fusion-model --action stop`). Model
uids come from `devin models list` — e.g. `swe-2-1-high`,
`claude-fable-5-2-high`, `swe-2-flash-medium`.

Chains and state persist in
`~/.config/devin-quota-autopilot/config.json` (`$XDG_CONFIG_HOME` or
`--config`/`QUOTA_AUTOPILOT_CONFIG` override) — restart-safe.

```json
{
  "interval_sec": 300,
  "threshold_pct": 90,
  "credentials": null,
  "api_base": null,
  "chains": {
    "s-abc123": {"premium": "claude-fable-5-2-high",
                 "fallback": "swe-2-1-high", "action": "fallback",
                 "at_pct": 90, "state": "armed", "since": 1765812345.0}
  }
}
```

- `credentials` — path to `credentials.toml` (default
  `~/.local/share/devin/credentials.toml`, env `DEVIN_CREDENTIALS`).
- `api_base` — Connect base URL override (default: `api_server_url`
  from the credentials file).
- `threshold_pct` — global default for `at_pct`.

## `set_model` semantics mid-session

`set_model` goes through the daemon's normal path (`session/set_model`
or `session/set_config_option` for Devin): applied to the live agent
without losing context, journaled as a `config_changed` sysline.

⚠️ **Caveat**: switching to a *catalogue* model can recycle the agent
process — on a session mid-turn that interrupts the running turn. The
autopilot therefore only issues automatic switches while the session
is in a known-safe state (deferred to the next quiet boundary); the
manual `chain set` command still applies immediately, as an explicit
user request.

## Tests

```bash
cd components/devin-quota-autopilot
python3 -m unittest -v
```
