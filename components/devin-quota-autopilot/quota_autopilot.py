#!/usr/bin/env python3
"""devin-quota-autopilot — per-session Devin model chains.

Watches the Devin account quota and drives `set_model`/`sleep_session`
on the AgentControl daemon so a session burns its premium model while
quota remains and either falls back to a free model or goes to sleep
before the wall — the per-chain `action` picks which.

Runs as a daemon-managed `process` component (AGENTCONTROL_TCP /
AGENTCONTROL_SOCK / AGENTCONTROL_HOME are injected by the supervisor).
Stdlib only — no dependencies.

Quota source, best available first:
  1. the daemon's own `rate_limit` snapshot on devin sessions
     (`session_info` — daemon ≥ the GetUserStatus milestone, the
     upstream poll is already mutualized daemon-side);
  2. a direct `GetUserStatus` Connect call with the local devin
     `credentials.toml` — same endpoint/headers/parsing rules as the
     daemon's `devin_quota.rs` (the `windsurf_api_key` never leaves
     the machine and is never logged).

Chain state machine (per session, persisted in the config file —
the file is re-read EVERY poll so `chain set/rm/arm/disarm` from the
CLI take effect without restarting `serve`):

    armed  ──consumed >= at_pct──▶ fired ──user changed model──▶ manual
      ▲         (action=fallback)      │                            │
      │                                └──reset AND headroom────▶ armed│
      │ armed  ──consumed >= at_pct──▶ stopped (action=stop)         │
      │         sleep + notice           │                            │
      │                                  └──reset AND headroom────▶ armed
      └────────────── set_model(premium) ◀───────────────────────────┘
                  (only when the session still sits on a chain model)

`manual` = the user moved the model by hand after an automatic switch —
the chain never fights the user; it re-arms only on quota reset, and
only if the session is still on a chain model. `stopped` (action=stop)
is the same doctrine applied to the session STATE: a stopped chain
expects the session asleep — any sign of life (send/peer wake, manual
model change, dead/error/interrupted) disarms it rather than
re-sleeping over the user's choice. Live ac-wait waiters are
cancelled at stop time (`sleep_session cancel_waiters`) — their ping
would otherwise wake the session and resume the premium burn the
stop exists to prevent. On quota reset the chain re-arms and a notice invites the
user to resume — NO auto-resume in v1 (an automatic "continue" would
re-burn premium quota without consent); the premium model was never
switched away, so there is nothing to restore.

Automatic switches are DEFERRED unless the session sits in a known-safe
state (`idle`/`asleep`/`dead`/`error`/`interrupted`/`wait*`): a
catalogue `set_model` recycles the agent process and would kill a
live turn (working, waiting_input, compacting…). The autopilot
protects the quota, it never cuts work.
"""

from __future__ import annotations

import argparse
import json
import logging
import os
import socket
import sys
import time
import urllib.request
from pathlib import Path

log = logging.getLogger("quota-autopilot")

# Sonde `--version` lue par le démon (#544) : le mode `stop` de la
# protection quota exige ≥ 0.2.0 (action `stop` + session_notice).
VERSION = "0.2.0"

DEFAULT_INTERVAL_SEC = 300
DEFAULT_THRESHOLD_PCT = 90
ARM_GRACE_SEC = 120  # leave room for a just-issued set_model to land
GETUSERSTATUS_PATH = "/exa.seat_management_pb.SeatManagementService/GetUserStatus"
DEFAULT_API_SERVER = "https://server.codeium.com"
HTTP_TIMEOUT = 20
# Session states where an automatic set_model is SAFE — everything else
# (working, running, waiting_input, starting, spawning, compacting,
# waking, unknown) defers the switch: a catalogue model switch recycles
# the agent process and would interrupt the live turn. Mirrors the
# daemon's own busy list in server/sessions.rs, inverted to an
# allowlist so new busy states fail safe.
SAFE_STATES = {"idle", "asleep", "dead", "error", "interrupted",
               "wait", "wait-asleep"}
# States a `stop` chain still considers "asleep": genuinely sleeping
# only — `asleep` or `wait-asleep` (asleep + a waiter armed AFTER the
# stop, an explicit user act whose ping waking the session is a sign
# of life → manual on the next tick anyway). `idle`/`wait` mean the
# session ran a turn (wait = idle + live ac-wait waiter), and
# `dead`/`error`/`interrupted` are lifecycle events, not a confirmed
# sleep — all of them are signs of life → manual. Live waiters are
# cancelled by `sleep_session(cancel_waiters=True)` at stop time, so
# a surviving `wait-asleep` here can only come from a waiter armed
# later (or an old daemon ignoring the flag — its ping still wakes
# the session → manual, the documented fail-safe).
STOPPED_STATES = {"asleep", "wait-asleep"}


# ---------------------------------------------------------------------------
# Config — JSON file, atomic rewrite, 0600 (holds session→model mapping,
# never secrets — the API key stays in the devin credentials file).
# Re-read on EVERY tick: the CLI (`chain set`…) is a separate process.
# ---------------------------------------------------------------------------

def default_config_path() -> Path:
    env = os.environ.get("QUOTA_AUTOPILOT_CONFIG")
    if env:
        return Path(env).expanduser()
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg).expanduser() if xdg else Path.home() / ".config"
    return base / "devin-quota-autopilot" / "config.json"


def credentials_path() -> Path:
    """Same resolution as the devin CLI / daemon devin_quota.rs."""
    env = os.environ.get("DEVIN_CREDENTIALS")
    if env:
        return Path(env).expanduser()
    base = os.environ.get("XDG_DATA_HOME")
    if base:
        return Path(base) / "devin" / "credentials.toml"
    return Path.home() / ".local" / "share" / "devin" / "credentials.toml"


def load_config(path: Path) -> dict:
    try:
        cfg = json.loads(path.read_text())
    except FileNotFoundError:
        cfg = {}
    except json.JSONDecodeError as e:
        raise SystemExit(f"invalid config {path}: {e}")
    cfg.setdefault("interval_sec", DEFAULT_INTERVAL_SEC)
    cfg.setdefault("threshold_pct", DEFAULT_THRESHOLD_PCT)
    cfg.setdefault("credentials", None)
    cfg.setdefault("api_base", None)
    cfg.setdefault("chains", {})
    state = cfg.setdefault("state", {})
    state.setdefault("window_resets", {})
    state.setdefault("last_remaining", None)
    return cfg


def save_config(path: Path, cfg: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".json.part")
    tmp.write_text(json.dumps(cfg, indent=2, sort_keys=True) + "\n")
    os.chmod(tmp, 0o600)
    tmp.replace(path)


# ---------------------------------------------------------------------------
# Field access tolerant to proto3-JSON naming — same normalization as
# crates/daemon/src/devin_quota.rs (`_` and case ignored): the endpoint
# emits camelCase, some implementations snake_case.
# ---------------------------------------------------------------------------

def _norm(s: str) -> str:
    return "".join(c for c in s.lower() if c != "_")


def field(obj, name: str):
    if not isinstance(obj, dict):
        return None
    want = _norm(name)
    for k, v in obj.items():
        if _norm(k) == want:
            return v
    return None


def _num(v) -> float | None:
    if v is None or isinstance(v, bool):
        return None
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def _int(v):
    n = _num(v)
    return int(n) if n is not None else None


def _epoch(v):
    return _int(v)


def _rfc3339(v):
    if not isinstance(v, str):
        return None
    try:
        from datetime import datetime, timezone
        return int(datetime.fromisoformat(v.replace("Z", "+00:00"))
                   .astimezone(timezone.utc).timestamp())
    except ValueError:
        return None


# ---------------------------------------------------------------------------
# Devin credentials + GetUserStatus (Connect JSON over HTTPS) — parity with
# devin_quota.rs: snake_case metadata + X-Api-Key header, https required,
# no userinfo, redirects disabled (a redirect must never replay the key).
# The windsurf_api_key never leaves the machine and is never logged.
# ---------------------------------------------------------------------------

def _toml_scalar(v: str):
    v = v.strip()
    if v.startswith('"') and v.endswith('"'):
        return v[1:-1]
    if v in ("true", "false"):
        return v == "true"
    try:
        return int(v)
    except ValueError:
        try:
            return float(v)
        except ValueError:
            return v


def read_credentials(path: Path) -> dict:
    """Minimal flat TOML reader — credentials.toml is `key = "value"`.
    Missing/unreadable file → {} (caller treats as quota unavailable,
    never crashes the serve loop)."""
    out = {}
    try:
        for line in path.read_text().splitlines():
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, _, v = line.partition("=")
            out[k.strip()] = _toml_scalar(v)
    except OSError:
        pass
    return out


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)


def fetch_quota(cfg: dict) -> dict | None:
    """Direct GetUserStatus → {"windows": {name: {remaining%, reset}},
    "billing": ...} or None when unavailable — the autopilot must
    NEVER switch on missing data."""
    cred_path = Path(cfg["credentials"]).expanduser() if cfg["credentials"] \
        else credentials_path()
    cred = read_credentials(cred_path)
    api_key = cred.get("windsurf_api_key")
    base = (cfg["api_base"] or cred.get("api_server_url")
            or DEFAULT_API_SERVER).rstrip("/")
    if not api_key:
        log.warning("quota: no windsurf_api_key in %s", cred_path)
        return None
    authority = base.split("://", 1)[-1].split("/", 1)[0]
    if not base.startswith("https://") or "@" in authority:
        log.warning("quota: api base must be https without userinfo")
        return None
    url = base + GETUSERSTATUS_PATH
    body = json.dumps({"metadata": {
        "api_key": api_key,
        "ide_name": "devin-quota-autopilot",
        "ide_version": "1.0.0",
        "extension_name": "devin-quota-autopilot",
        "extension_version": "1.0.0",
    }}).encode()
    req = urllib.request.Request(url, data=body, method="POST", headers={
        "Content-Type": "application/json",
        "Connect-Protocol-Version": "1",
        "X-Api-Key": api_key,
    })
    try:
        with _OPENER.open(req, timeout=HTTP_TIMEOUT) as r:
            data = json.loads(r.read())
    except Exception as e:
        log.warning("quota: GetUserStatus failed: %s", e)
        return None
    windows = parse_user_status(data)
    if not windows:
        log.debug("quota: no usable quota windows — plan without quota")
        return None
    return {"windows": windows, "billing": windows.pop("_billing", "")}


def parse_user_status(resp: dict) -> dict | None:
    """GetUserStatusResponse → {window_name: {remaining%, reset}} —
    same mapping rules as crates/daemon/src/devin_quota.rs
    (billing strategies, hidden windows, proto3 absent=0)."""
    user = field(resp, "user_status")
    if user is None:
        return None
    ps = field(user, "plan_status")
    if ps is None:
        return None
    nested_pi = field(ps, "plan_info")
    top_plan = field(resp, "plan_info") or field(user, "plan_info")

    def plan_field(key):
        # Same fallback as devin_quota.rs: nested planStatus.planInfo
        # first, then the response/user-level planInfo — per key, so a
        # nested plan_info lacking the field still consults top-level.
        return field(nested_pi, key) or field(top_plan, key)

    strategy = (plan_field("billing_strategy") or "")
    strategy = strategy if isinstance(strategy, str) else ""
    strategy = strategy.upper()
    hidden = lambda key: _is_true(plan_field(key))

    def quota_window(name, rem_key, reset_key):
        reset = field(ps, reset_key)
        reset = _epoch(reset) or 0
        rem_v = field(ps, rem_key)
        rem = _num(rem_v)
        # proto3-JSON omits default scalars: absent remaining WITH a
        # reset present = 0 remaining (saturated), not absent window.
        if rem is None and reset:
            rem = 0.0
        if rem is None:
            return None
        return {"remaining": max(0.0, min(100.0, rem)), "reset": reset}

    windows = {}

    def push_quota():
        # Plan « weekly-only » (hideDailyQuota): dailyQuotaRemainingPercent
        # carries the visible weekly share and weeklyQuotaRemainingPercent
        # is absent — reinterpret, exactly like devin_quota.rs.
        if hidden("hide_daily_quota") \
                and field(ps, "weekly_quota_remaining_percent") is None:
            w = quota_window("weekly", "daily_quota_remaining_percent",
                             "weekly_quota_reset_at_unix")
            if w:
                windows["weekly"] = w
            return
        for name, rem, reset, hide in (
            ("daily", "daily_quota_remaining_percent",
             "daily_quota_reset_at_unix", "hide_daily_quota"),
            ("weekly", "weekly_quota_remaining_percent",
             "weekly_quota_reset_at_unix", "hide_weekly_quota"),
        ):
            if hidden(hide):
                continue
            w = quota_window(name, rem, reset)
            if w:
                windows[name] = w

    def push_credits():
        for name, used_k, avail_k in (
            ("prompt_credits", "used_prompt_credits",
             "available_prompt_credits"),
            ("flex_credits", "used_flex_credits",
             "available_flex_credits"),
        ):
            used_v, avail_v = field(ps, used_k), field(ps, avail_k)
            if used_v is None and avail_v is None:
                continue
            used, avail = _num(used_v) or 0.0, _num(avail_v) or 0.0
            if avail < 0 or used < 0:
                continue  # negative = unlimited at the provider
            total = used + avail
            if total <= 0:
                continue
            util = used / total
            windows[name] = {"remaining": max(0.0, 100.0 * (1.0 - util)),
                             "reset": 0}

    def acu():
        limit = _num(field(ps, "acu_limit")) \
            or _num(field(ps, "primary_acu_limit"))
        if not limit or limit <= 0:
            return None
        consumed = _num(field(ps, "acu_consumed")) or 0.0
        return {"remaining": max(0.0, 100.0 * (1.0 - consumed / limit)),
                "reset": _rfc3339(field(ps, "plan_end")) or 0}

    if "ACU" in strategy:
        w = acu()
        if w:
            windows["acu_cycle"] = w
    elif "QUOTA" in strategy:
        push_quota()
    elif "CREDIT" in strategy:
        push_credits()
    else:
        # billingStrategy absent/unknown: inference, most specific first.
        w = acu()
        if w:
            windows["acu_cycle"] = w
        else:
            push_quota()
            if not windows:
                push_credits()

    if not windows:
        return None
    windows["_billing"] = strategy
    return windows


def _is_true(v) -> bool:
    return v is True or (isinstance(v, str) and v.lower() in ("true", "1", "yes"))


def worst_remaining(quota: dict) -> float | None:
    "`windows` → lowest remaining % across all quota windows."
    return worst_window(quota)[1]


# ---------------------------------------------------------------------------
# Daemon NDJSON client — TCP (auth via daemon.token) or unix socket.
# ---------------------------------------------------------------------------

class Daemon:
    def __init__(self):
        self.tcp = os.environ.get("AGENTCONTROL_TCP")
        home = os.environ.get("AGENTCONTROL_HOME") or str(Path.home() / ".agentcontrol")
        self.sock_path = os.environ.get("AGENTCONTROL_SOCK") or str(Path(home) / "daemon.sock")
        self._sock = None
        self._fh = None
        self._next_id = 0

    def _token(self) -> str | None:
        tok = os.environ.get("AGENTCONTROL_TOKEN")
        if tok:
            return tok
        home = os.environ.get("AGENTCONTROL_HOME") or str(Path.home() / ".agentcontrol")
        try:
            t = (Path(home) / "daemon.token").read_text().strip()
            return t or None
        except OSError:
            return None

    def _connect(self):
        self.close()
        if self.tcp:
            # host:port — handles "127.0.0.1:7331" and "[::1]:7331".
            host, _, port = self.tcp.rpartition(":")
            if host.startswith("[") and host.endswith("]"):
                host = host[1:-1]
            self._sock = socket.create_connection((host, int(port)), timeout=15)
        else:
            self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self._sock.settimeout(15)
            self._sock.connect(self.sock_path)
        self._fh = self._sock.makefile("rw")
        if self.tcp:
            tok = self._token()
            if tok:
                resp = self._request({"req": "auth", "token": tok})
                if not resp.get("ok"):
                    raise RuntimeError(f"daemon auth refused: {resp.get('error')}")

    def _request(self, req: dict) -> dict:
        self._next_id += 1
        req = {"id": self._next_id, **req}
        self._fh.write(json.dumps(req) + "\n")
        self._fh.flush()
        line = self._fh.readline()
        if not line:
            raise ConnectionError("daemon closed the connection")
        resp = json.loads(line)
        if resp.get("id") != req["id"]:
            raise RuntimeError(f"daemon response id mismatch: {resp.get('id')} != {req['id']}")
        return resp

    def call(self, req: dict):
        if self._fh is None:
            self._connect()
        try:
            resp = self._request(req)
        except (OSError, ConnectionError, json.JSONDecodeError):
            self._connect()
            resp = self._request(req)
        if not resp.get("ok"):
            raise RuntimeError(f"{req.get('req')}: {resp.get('error')}")
        return resp.get("result")

    def list_sessions(self) -> list[dict]:
        return self.call({"req": "list_sessions"}) or []

    def set_model(self, session: str, model: str):
        return self.call({"req": "set_model", "session": session, "model": model})

    def sleep_session(self, session: str, cancel_waiters: bool = False):
        # `cancel_waiters` : l'arrêt quota tue les waiters ac-wait
        # vivants — leur ping réveillerait la session endormie et
        # relancerait la dépense premium. Additif : un vieux démon
        # ignore le champ (le réveil par waiter reste alors possible
        # → la chaîne passe `manual` au prochain tick, fail-safe).
        return self.call({"req": "sleep_session", "session": session,
                          "cancel_waiters": cancel_waiters})

    def session_notice(self, session: str, code: str, text: str,
                       params: dict | None = None):
        return self.call({"req": "session_notice", "session": session,
                          "code": code, "text": text, "params": params or {}})

    def close(self):
        for obj in (self._fh, self._sock):
            try:
                if obj:
                    obj.close()
            except OSError:
                pass
        self._fh = self._sock = None


# ---------------------------------------------------------------------------
# Engine — one poll cycle: sessions → quota → per-chain decision → set_model.
# The config file is re-read every tick (CLI edits apply live) and the
# engine's own mutations are merged onto a FRESH read at save time, so a
# concurrent `chain set/rm` is never clobbered.
# ---------------------------------------------------------------------------

def worst_window(quota: dict) -> tuple[str | None, float | None]:
    """`windows` → (name, remaining%) of the most consumed window."""
    best = (None, None)
    for name, w in quota.get("windows", {}).items():
        if name.startswith("_") or not isinstance(w, dict):
            continue
        rem = w.get("remaining")
        if rem is None:
            continue
        if best[1] is None or rem < best[1]:
            best = (name, rem)
    return best


def decide(chain: dict, model: str | None, ctx: dict, now: float) -> str | None:
    """Pure decision — returns the action to take or None.

    ctx keys: consumed_pct (0-100, None = unknown → never act),
    reset (bool), now, session_state (for `stopped` chains). Actions:
    'to_fallback' | 'to_premium' | 'to_stop' | 'resume' | 'manual' |
    'rearm'. Restore-to-premium requires headroom: the worst window
    must be back under the chain threshold, otherwise a partial reset
    (daily rolled while weekly stays saturated) would yo-yo the model.
    """
    state = chain.get("state", "armed")
    premium = chain["premium"]
    fallback = chain.get("fallback")
    action_kind = chain.get("action", "fallback")
    chain_models = {m for m in (premium, fallback) if m}
    at = float(chain.get("at_pct", DEFAULT_THRESHOLD_PCT))
    consumed = ctx.get("consumed_pct")
    headroom = consumed is not None and consumed < at

    if state == "armed":
        if model != premium:
            # Grace window: a set_model issued moments ago may not be
            # visible in list_sessions yet.
            if now - float(chain.get("since", 0)) < ARM_GRACE_SEC:
                return None
            return "manual"
        if consumed is not None and consumed >= at:
            return "to_fallback" if action_kind == "fallback" else "to_stop"
        return None

    if state == "stopped":
        # Stop mode: the session must stay asleep until the quota
        # resets. Sign of life = resumed by a send/peer or model moved
        # by hand → user/peer override, disarm rather than re-sleep.
        if model != premium \
                or ctx.get("session_state") not in STOPPED_STATES:
            return "manual"
        if ctx.get("reset") and headroom:
            return "resume"
        return None

    if state == "fired":
        if model != fallback:
            return "manual"
        if ctx.get("reset") and headroom:
            return "to_premium"
        return None

    if state == "manual":
        # Re-arm only on reset, and only if the session still sits on
        # a chain model — a third model chosen by hand stays untouched.
        if ctx.get("reset") and model and model in chain_models:
            if fallback is not None and model == fallback:
                return "to_premium" if headroom else None
            return "rearm"
        return None

    return None


class Engine:
    def __init__(self, cfg_path: Path, daemon: Daemon | None = None,
                 quota_fn=None, now_fn=None):
        self.cfg_path = cfg_path
        self.daemon = daemon or Daemon()
        # quota_fn(cfg) -> quota dict | None — injectable for tests;
        # default = direct GetUserStatus on the freshly loaded config.
        self.quota_fn = quota_fn
        self.now = now_fn or time.time

    def quota_from_daemon(self, devin_sessions: list[dict]) -> dict | None:
        """Quota already polled by the daemon (devin_quota.rs distributes
        GetUserStatus onto each devin session's `rate_limit` snapshot) —
        preferred source: single upstream poll, defensive parsing done
        daemon-side. Returns None when no devin session exposes a
        snapshot (old daemon, not yet populated) → direct fetch."""
        for s in devin_sessions:
            try:
                info = self.daemon.call({"req": "session_info",
                                         "session": s["id"]})
            except Exception:
                continue
            rl = ((info or {}).get("meta") or {}).get("rate_limit") or {}
            windows = {}
            for w in rl.get("windows") or []:
                util = _num(w.get("utilization"))
                if util is None:
                    continue
                windows[w.get("name") or "window"] = {
                    "remaining": max(0.0, 100.0 * (1.0 - util)),
                    "reset": int(w.get("resets_at") or 0),
                }
            if windows:
                return {"windows": windows,
                        "billing": rl.get("billing_strategy") or "daemon"}
        return None

    # -- one cycle ------------------------------------------------------

    def tick(self) -> None:
        cfg = load_config(self.cfg_path)  # fresh every tick — CLI edits live
        try:
            sessions = {s.get("id"): s for s in self.daemon.list_sessions()}
        except Exception as e:
            log.warning("daemon list_sessions failed: %s", e)
            return
        devins = [s for s in sessions.values() if s.get("agent") == "devin"]
        quota = self.quota_from_daemon(devins) \
            or (self.quota_fn(cfg) if self.quota_fn else fetch_quota(cfg))
        if quota is None:
            return  # never switch on missing data

        st = cfg["state"]
        # A window reset only counts when its timestamp CHANGES from a
        # known previous value — the first poll establishes the
        # baseline, it must not look like a rollover.
        wresets = st["window_resets"]
        reset = False
        for name, w in quota["windows"].items():
            if not isinstance(w, dict) or name.startswith("_"):
                continue
            r = int(w.get("reset") or 0)
            prev = int(wresets.get(name) or 0)
            if prev and r and r != prev:
                reset = True
            if r:
                wresets[name] = r
        # A jump back up in remaining also means a window rolled over
        # (or the plan changed) — treat as reset.
        remaining = worst_remaining(quota)
        if not reset and st["last_remaining"] is not None \
                and remaining is not None \
                and remaining > st["last_remaining"] + 5:
            reset = True
        if remaining is not None:
            st["last_remaining"] = remaining

        chains = cfg["chains"]
        if not chains:
            # Still persist the state markers — via the merged save so a
            # `chain set` landing mid-tick is never clobbered.
            self._save_merged(cfg, st, {})
            return
        win_name, _ = worst_window(quota)
        ctx = {"consumed_pct": None if remaining is None else 100.0 - remaining,
               "reset": reset, "now": self.now(), "window": win_name}

        # sid -> mutation to merge onto the FRESH file at save time
        # (None = drop the chain — session gone).
        mutations: dict[str, dict | None] = {}
        for sid, chain in list(chains.items()):
            meta = sessions.get(sid)
            if meta is None:
                log.info("chain %s: session gone — dropping", sid)
                mutations[sid] = None
                continue
            if meta.get("agent") != "devin":
                continue
            model = meta.get("model")
            chain_ctx = {**ctx, "session_state": meta.get("state")}
            action = decide(chain, model, chain_ctx, self.now())
            if action in ("to_fallback", "to_premium", "to_stop", "resume") \
                    and meta.get("state") not in SAFE_STATES:
                log.info("%s: %s deferred — session state %s unsafe",
                         sid, action, meta.get("state"))
                continue
            if action is not None:
                self._apply(sid, chain, action, model, ctx, mutations)

        self._save_merged(cfg, st, mutations)

    def _notice(self, sid: str, code: str, text: str,
                params: dict | None = None) -> None:
        """Best-effort sysline via `session_notice` — an old daemon
        lacks the RPC: degrade to a log line, never block the chain."""
        try:
            self.daemon.session_notice(sid, code, text, params)
        except Exception as e:
            log.info("%s: session_notice failed (%s) — %s", sid, e, text)

    def _apply(self, sid: str, chain: dict, action: str,
               model: str | None, ctx: dict, mutations: dict) -> None:
        premium = chain["premium"]
        fallback = chain.get("fallback")
        now = self.now()
        try:
            if action == "to_fallback":
                self.daemon.set_model(sid, fallback)
                mutations[sid] = {"state": "fired", "since": now}
                log.info("%s: quota %.0f%% consumed ≥ %s%% — %s → %s",
                         sid, ctx["consumed_pct"], chain.get("at_pct"),
                         model, fallback)
            elif action == "to_stop":
                # Sleep FIRST, notice second: if the sleep fails the
                # tick retries silently — no notice spam per poll.
                # cancel_waiters: an ac-wait ping would wake the
                # session and resume premium burn — a real stop kills
                # them (daemon ≥ cancel_waiters; older daemons ignore
                # the field and the chain disarms on the wake).
                self.daemon.sleep_session(sid, cancel_waiters=True)
                consumed = ctx.get("consumed_pct")
                at = float(chain.get("at_pct", DEFAULT_THRESHOLD_PCT))
                win = ctx.get("window") or "quota"
                self._notice(
                    sid, "quota_autopilot_stop",
                    f"quota autopilot: {consumed:.0f}% of quota consumed "
                    f"(≥ {at:g}%, {win}) — session put to sleep by the "
                    f"autopilot, send a message after the reset to resume",
                    {"consumed": consumed, "at": at, "window": win})
                mutations[sid] = {"state": "stopped", "since": now}
                log.info("%s: quota %.0f%% consumed ≥ %s%% — %s put to sleep",
                         sid, consumed or -1, chain.get("at_pct"), sid)
            elif action == "resume":
                # Quota reset + headroom: the session never left the
                # premium model (stop mode switches nothing) — notify
                # and re-arm for the MANUAL resume. NO auto-resume:
                # an automatic "continue" would re-burn premium quota
                # without consent.
                self._notice(
                    sid, "quota_autopilot_reset",
                    "quota autopilot: quota window reset — premium model "
                    "still active, send a message to resume the session")
                mutations[sid] = {"state": "armed", "since": now}
                log.info("%s: quota reset + headroom — stopped chain "
                         "re-armed, premium unchanged (%s)", sid, model)
            elif action == "to_premium":
                self.daemon.set_model(sid, premium)
                mutations[sid] = {"state": "armed", "since": now}
                log.info("%s: quota reset + headroom — %s → %s",
                         sid, model, premium)
            elif action == "rearm":
                mutations[sid] = {"state": "armed", "since": now}
                log.info("%s: quota reset — chain re-armed (already on %s)",
                         sid, model)
            elif action == "manual":
                mutations[sid] = {"state": "manual"}
                log.info("%s: model is %s (chain wants %s/%s) — disarmed",
                         sid, model, premium, fallback)
        except Exception as e:
            log.warning("%s: set_model failed: %s", sid, e)

    def _save_merged(self, cfg: dict, st: dict, mutations: dict) -> None:
        """Persist engine mutations onto a FRESH read of the file — a
        `chain set/rm` issued by the CLI between our read and this save
        is preserved (we only touch the chains we mutated, and the
        engine-owned state keys)."""
        try:
            fresh = load_config(self.cfg_path)
        except SystemExit:
            fresh = cfg
        for sid, mut in mutations.items():
            if mut is None:
                fresh["chains"].pop(sid, None)
                continue
            c = fresh["chains"].get(sid)
            if c is None:
                continue  # CLI removed the chain mid-tick — respect it
            c.update(mut)
        fresh["state"]["window_resets"] = st["window_resets"]
        fresh["state"]["last_remaining"] = st["last_remaining"]
        save_config(self.cfg_path, fresh)

    def serve(self, interval: float | None = None) -> None:
        if interval is None:
            interval = float(load_config(self.cfg_path)["interval_sec"]
                             or DEFAULT_INTERVAL_SEC)
        log.info("serving — poll every %ss, config %s", interval, self.cfg_path)
        while True:
            try:
                self.tick()
            except Exception:
                log.exception("poll cycle failed")
            time.sleep(interval)


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def _chain_set(cfg_path: Path, args) -> int:
    cfg = load_config(cfg_path)
    at = args.at if args.at is not None else float(cfg["threshold_pct"])
    if not (0 < at <= 100):
        print(f"--at must be in (0, 100], got {at}", file=sys.stderr)
        return 2
    action = args.action
    fallback = args.fallback
    if action == "fallback" and not fallback:
        print("fallback model required — or use --action stop",
              file=sys.stderr)
        return 2
    chain = {
        "premium": args.premium,
        "fallback": fallback,
        "action": action,
        "at_pct": at,
        "state": "armed",
        "since": time.time(),
    }
    cfg["chains"][args.session] = chain
    save_config(cfg_path, cfg)
    target = fallback if action == "fallback" else "SLEEP"
    print(f"chain set: {args.session}  {args.premium} --{chain['at_pct']:g}%--> "
          f"{target}  (action={action})")

    # Warn early when the session id is unknown — the chain would sit
    # armed forever otherwise. set_model below still runs (staging is
    # legitimate for a session that exists but is asleep).
    try:
        d = Daemon()
        known = {s.get("id") for s in d.list_sessions()}
        if args.session not in known:
            print(f"warning: session {args.session} not in list_sessions "
                  f"(typo? chain still recorded)", file=sys.stderr)
        # Explicit user request: put the session on the premium model
        # now. Best effort — a sleeping session stages it for resume.
        d.set_model(args.session, args.premium)
        print(f"set_model → {args.premium} (applied live or staged on resume)")
    except Exception as e:
        print(f"warning: daemon call failed: {e}", file=sys.stderr)
    return 0


def _chain_list(cfg_path: Path, _args) -> int:
    cfg = load_config(cfg_path)
    chains = cfg["chains"]
    if not chains:
        print("no chains configured")
        return 0
    for sid, c in sorted(chains.items()):
        action = c.get("action", "fallback")
        fb = c.get("fallback") or ("SLEEP" if action == "stop" else "?")
        print(f"{sid}  [{c.get('state','armed')}]  {c['premium']} "
              f"--{float(c.get('at_pct', 0)):g}%--> {fb}  action={action}")
    return 0


def _chain_rm(cfg_path: Path, args) -> int:
    cfg = load_config(cfg_path)
    if cfg["chains"].pop(args.session, None) is None:
        print(f"no chain for {args.session}", file=sys.stderr)
        return 1
    save_config(cfg_path, cfg)
    print(f"chain removed: {args.session}")
    return 0


def _chain_state(cfg_path: Path, args, state: str) -> int:
    cfg = load_config(cfg_path)
    c = cfg["chains"].get(args.session)
    if c is None:
        print(f"no chain for {args.session}", file=sys.stderr)
        return 1
    c["state"] = state
    c["since"] = time.time()
    save_config(cfg_path, cfg)
    print(f"{args.session}: chain {state}")
    return 0


def _status(cfg_path: Path, _args) -> int:
    cfg = load_config(cfg_path)
    e = Engine(cfg_path)
    try:
        devins = [s for s in e.daemon.list_sessions()
                  if s.get("agent") == "devin"]
        quota = e.quota_from_daemon(devins)
        src = "daemon"
        if quota is None:
            quota = fetch_quota(cfg)
            src = "direct GetUserStatus"
    except Exception as ex:
        quota, src = None, f"unavailable ({ex})"
    if quota is None:
        print(f"quota: unavailable ({src})")
    else:
        rem = worst_remaining(quota)
        print(f"quota [{src}]: worst remaining {rem:.0f}%" if rem is not None
              else f"quota [{src}]: no usable windows")
        for name, w in sorted(quota["windows"].items()):
            if name.startswith("_") or not isinstance(w, dict):
                continue
            print(f"  {name}: {w['remaining']:.0f}% remaining, reset @{w['reset']}")
    for sid, c in sorted(cfg["chains"].items()):
        action = c.get("action", "fallback")
        fb = c.get("fallback") or ("SLEEP" if action == "stop" else "?")
        print(f"  {sid}  [{c.get('state','armed')}]  {c['premium']} -> {fb} "
              f"@ {float(c.get('at_pct', 0)):g}%  action={action}")
    return 0


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        prog="devin-quota-autopilot",
        description="Per-session Devin model chains: premium while quota "
                    "lasts, automatic fallback before the wall.")
    ap.add_argument("--config", type=Path, default=None,
                    help="config file (default %(default)s)")
    ap.add_argument("--version", action="version",
                    version=f"%(prog)s {VERSION}")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("serve", help="run the polling loop (component command)")
    p.add_argument("--interval", type=float, default=None,
                   help="poll interval seconds (default: config interval_sec)")

    sub.add_parser("once", help="run a single poll cycle and exit")
    sub.add_parser("status", help="show quota + configured chains")

    ch = sub.add_parser("chain", help="manage per-session model chains")
    chsub = ch.add_subparsers(dest="chain_cmd", required=True)
    ps = chsub.add_parser("set", help="arm a chain for a session")
    ps.add_argument("session")
    ps.add_argument("premium", help="model uid while quota lasts")
    ps.add_argument("fallback", nargs="?", default=None,
                    help="model uid past the threshold (required unless "
                         "--action stop)")
    ps.add_argument("--at", type=float, default=None,
                    help="consumed %% triggering the action (default 90)")
    ps.add_argument("--action", choices=["fallback", "stop"],
                    default="fallback",
                    help="threshold action: switch to the fallback model "
                         "(default) or put the session to sleep until the "
                         "quota reset")
    chsub.add_parser("list", help="list chains")
    pr = chsub.add_parser("rm", help="remove a chain")
    pr.add_argument("session")
    pa = chsub.add_parser("arm", help="re-arm a disarmed chain")
    pa.add_argument("session")
    pd = chsub.add_parser("disarm", help="disarm a chain (state=manual)")
    pd.add_argument("session")

    args = ap.parse_args(argv)
    cfg_path = args.config or default_config_path()

    logging.basicConfig(level=logging.INFO,
                        format="%(asctime)s %(levelname)s %(message)s")
    if os.environ.get("QUOTA_AUTOPILOT_DEBUG"):
        logging.getLogger().setLevel(logging.DEBUG)

    if args.cmd == "serve":
        Engine(cfg_path).serve(args.interval)
        return 0
    if args.cmd == "once":
        Engine(cfg_path).tick()
        return 0
    if args.cmd == "status":
        return _status(cfg_path, args)
    if args.cmd == "chain":
        if args.chain_cmd == "set":
            return _chain_set(cfg_path, args)
        if args.chain_cmd == "list":
            return _chain_list(cfg_path, args)
        if args.chain_cmd == "rm":
            return _chain_rm(cfg_path, args)
        if args.chain_cmd == "arm":
            return _chain_state(cfg_path, args, "armed")
        if args.chain_cmd == "disarm":
            return _chain_state(cfg_path, args, "manual")
    return 2


if __name__ == "__main__":
    sys.exit(main())
