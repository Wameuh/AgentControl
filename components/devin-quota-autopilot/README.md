# devin-quota-autopilot

Per-session **Devin model chains** for AgentControl: burn the premium
model while the account quota lasts, switch automatically to a free
model before the wall — never a hard stop.

```
claude-fable-5-2-high  ──≥90% quota consumed──▶  swe-2-1-high
        ▲                                            │
        └──────────── quota reset ───────────────────┘
```

Standalone installable component (`kind = "process"`) — no daemon or
client change required. Stdlib-only Python 3, single file.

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
- **Never interrupts a turn**: automatic switches only fire while the
  session is in a known-safe state (`idle`, `asleep`, `dead`, `error`,
  `interrupted`, `wait`, `wait-asleep`) — everything else
  (`working`, `running`, `waiting_input`, `starting`, `spawning`,
  `compacting`, `waking`, unknown) defers the switch. A catalogue
  model switch recycles the agent process and would kill a live turn,
  so the autopilot waits for a quiet boundary. It protects the quota,
  it never cuts work.
- **Config is re-read every poll** (default 5 min): `chain set/rm/
  arm/disarm` issued while `serve` runs take effect on the next tick —
  no restart needed.

## Install

Any of:

```bash
# 1. from a clone of this repo
git clone https://github.com/Wameuh/AgentControl
install -m755 AgentControl/components/devin-quota-autopilot/quota_autopilot.py \
    ~/.local/bin/devin-quota-autopilot

# 2. uv tool (from the subdirectory)
uv tool install "devin-quota-autopilot @ git+https://github.com/Wameuh/AgentControl#subdirectory=components/devin-quota-autopilot"

# 3. run in place — command = ["python3", "<path>/quota_autopilot.py", "serve"]
```

Then declare the component — `acctl comp add` or a `components.toml`
entry (see `components.toml.example`):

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
`set_model`, or staged for resume when the session sleeps). Model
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
                 "fallback": "swe-2-1-high", "at_pct": 90,
                 "state": "armed", "since": 1765812345.0}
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
