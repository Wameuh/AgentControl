#!/usr/bin/env python3
"""devin-quota-autopilot — per-session Devin model chains.

Watches the Devin account quota (SeatManagementService/GetUserStatus,
same endpoint the `devin` CLI polls) and drives `set_model` on the
AgentControl daemon so a session burns its premium model while quota
remains and falls back to a free model before the wall — never a hard
stop.

Runs as a daemon-managed `process` component (AGENTCONTROL_TCP /
AGENTCONTROL_SOCK / AGENTCONTROL_HOME are injected by the supervisor).
Stdlib only — no dependencies.

Chain state machine (per session, persisted in the config file):

    armed  ──consumed >= at_pct──▶ fired ──user changed model──▶ manual
      ▲                              │                            │
      │                              └──quota reset───────────▶ armed│
      └────────────── set_model(premium) ◀───────────────────────┘
                  (only when the session still sits on a chain model)

`manual` = the user moved the model by hand after an automatic switch —
the chain never fights the user; it re-arms only on quota reset, and
only if the session is still on a chain model.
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

DEFAULT_INTERVAL_SEC = 300
DEFAULT_THRESHOLD_PCT = 90
ARM_GRACE_SEC = 120  # leave room for a just-issued set_model to land
GETUSERSTATUS_PATH = "/exa.seat_management_pb.SeatManagementService/GetUserStatus"


# ---------------------------------------------------------------------------
# Config — JSON file, atomic rewrite, 0600 (holds session→model mapping,
# never secrets — the API key stays in the devin credentials file).
# ---------------------------------------------------------------------------

def default_config_path() -> Path:
    env = os.environ.get("QUOTA_AUTOPILOT_CONFIG")
    if env:
        return Path(env).expanduser()
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg).expanduser() if xdg else Path.home() / ".config"
    return base / "devin-quota-autopilot" / "config.json"


def default_credentials_path() -> Path:
    env = os.environ.get("DEVIN_CREDENTIALS")
    if env:
        return Path(env).expanduser()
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
# Devin credentials + GetUserStatus (Connect JSON over HTTPS).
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
    """Minimal flat TOML reader — credentials.toml is `key = "value"`."""
    out = {}
    try:
        for line in path.read_text().splitlines():
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, _, v = line.partition("=")
            out[k.strip()] = _toml_scalar(v)
    except FileNotFoundError:
        raise SystemExit(f"devin credentials not found: {path}")
    return out


def fetch_quota(cfg: dict) -> dict | None:
    """Return quota info or None when unavailable — the autopilot must
    NEVER switch on missing data."""
    cred_path = Path(cfg["credentials"]).expanduser() if cfg["credentials"] \
        else default_credentials_path()
    cred = read_credentials(cred_path)
    api_key = cred.get("windsurf_api_key")
    base = cfg["api_base"] or cred.get("api_server_url")
    if not api_key or not base:
        log.warning("quota: credentials incomplete (api key / api_server_url missing)")
        return None
    url = base.rstrip("/") + GETUSERSTATUS_PATH
    # The seat endpoint validates the client metadata — apiKey plus
    # ide/extension names and semver-shaped versions are all required
    # (bare "1" is rejected). Values are identifiers only, no secrets.
    body = json.dumps({"metadata": {
        "apiKey": api_key,
        "ideName": "devin-quota-autopilot",
        "ideVersion": "1.0.0",
        "extensionName": "devin-quota-autopilot",
        "extensionVersion": "1.0.0",
    }}).encode()
    req = urllib.request.Request(url, data=body, method="POST", headers={
        "Content-Type": "application/json",
        "Connect-Protocol-Version": "1",
    })
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            data = json.loads(r.read())
    except Exception as e:
        log.warning("quota: GetUserStatus failed: %s", e)
        return None
    try:
        us = data["userStatus"]
        ps = us["planStatus"]
        plan = ps.get("planInfo") or data.get("planInfo") or {}
        windows = {}
        # proto3-JSON omits default scalars: a missing remaining field
        # WITH a reset present means 0 remaining (saturated window),
        # not an absent window — same rule as the daemon's parser.
        for name, rem_key, reset_key in (
            ("daily", "dailyQuotaRemainingPercent", "dailyQuotaResetAtUnix"),
            ("weekly", "weeklyQuotaRemainingPercent", "weeklyQuotaResetAtUnix"),
        ):
            reset = _epoch(ps.get(reset_key))
            rem = _pct(ps.get(rem_key))
            if rem is None and reset is not None:
                rem = 0.0
            if rem is not None:
                windows[name] = {"remaining": rem, "reset": reset or 0}
        # ACU plans: consumed/limit → cycle window (reset = planEnd).
        acu_limit = _num(ps.get("acuLimit") or ps.get("primaryAcuLimit"))
        if acu_limit and acu_limit > 0:
            consumed = _num(ps.get("acuConsumed")) or 0.0
            windows["acu_cycle"] = {
                "remaining": max(0.0, 100.0 * (1.0 - consumed / acu_limit)),
                "reset": _rfc3339(ps.get("planEnd")) or 0,
            }
    except (KeyError, TypeError, ValueError) as e:
        log.warning("quota: unexpected GetUserStatus shape: %s", e)
        return None
    if not windows:
        log.debug("quota: no usable quota windows — plan without quota")
        return None
    return {"windows": windows,
            "billing": plan.get("billingStrategy", "")}


def _num(v) -> float | None:
    if v is None:
        return None
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def _pct(v) -> float | None:
    return _num(v)


def _epoch(v) -> int | None:
    n = _num(v)
    return int(n) if n is not None else None


def _rfc3339(v) -> int | None:
    if not isinstance(v, str):
        return None
    try:
        from datetime import datetime, timezone
        return int(datetime.fromisoformat(v.replace("Z", "+00:00"))
                   .astimezone(timezone.utc).timestamp())
    except ValueError:
        return None


def worst_remaining(quota: dict) -> float | None:
    "`windows` → lowest remaining % across all quota windows."
    vals = [w["remaining"] for w in quota.get("windows", {}).values()
            if w.get("remaining") is not None]
    return min(vals) if vals else None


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
            return (Path(home) / "daemon.token").read_text().strip() or None
        except OSError:
            return None

    def _connect(self):
        self.close()
        if self.tcp:
            host, _, port = self.tcp.rpartition(":")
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

    def close(self):
        for obj in (self._fh, self._sock):
            try:
                if obj:
                    obj.close()
            except OSError:
                pass
        self._fh = self._sock = None


# ---------------------------------------------------------------------------
# Engine — one poll cycle: quota → per-chain decision → set_model.
# ---------------------------------------------------------------------------

def decide(chain: dict, model: str | None, ctx: dict, now: float) -> str | None:
    """Pure decision — returns the action to take or None.

    ctx keys: consumed_pct (0-100, None = unknown → never act),
    reset (bool), now. Actions: 'to_fallback' | 'to_premium' | 'manual'.
    """
    state = chain.get("state", "armed")
    premium, fallback = chain["premium"], chain["fallback"]
    at = float(chain.get("at_pct", DEFAULT_THRESHOLD_PCT))
    consumed = ctx.get("consumed_pct")

    if state == "armed":
        if model != premium:
            # Grace window: a set_model issued moments ago may not be
            # visible in list_sessions yet.
            if now - float(chain.get("since", 0)) < ARM_GRACE_SEC:
                return None
            return "manual"
        if consumed is not None and consumed >= at:
            return "to_fallback"
        return None

    if state == "fired":
        if model != fallback:
            return "manual"
        if ctx.get("reset"):
            return "to_premium"
        return None

    if state == "manual":
        # Re-arm only on reset, and only if the session still sits on
        # a chain model — a third model chosen by hand stays untouched.
        if ctx.get("reset") and model in (premium, fallback):
            return "to_premium" if model == fallback else "rearm"
        return None

    return None


class Engine:
    def __init__(self, cfg_path: Path, daemon: Daemon | None = None,
                 quota_fn=None, now_fn=None):
        self.cfg_path = cfg_path
        self.cfg = load_config(cfg_path)
        self.daemon = daemon or Daemon()
        self.quota_fn = quota_fn or (lambda: fetch_quota(self.cfg))
        self.now = now_fn or time.time

    def quota_from_daemon(self, devin_sessions: list[dict]) -> dict | None:
        """Quota already polled by the daemon (devin_quota.rs distributes
        GetUserStatus onto each devin session's `rate_limit` snapshot) —
        preferred source: single upstream poll, defensive parsing done
        daemon-side, works on daemon ≥ the #519 milestone. Returns None
        when no devin session exposes a snapshot (old daemon, snapshot
        not yet populated) → caller falls back to a direct fetch."""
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
                return {"windows": windows, "billing": "daemon"}
        return None

    # -- one cycle ------------------------------------------------------

    def tick(self) -> None:
        cfg = self.cfg
        try:
            sessions = {s.get("id"): s for s in self.daemon.list_sessions()}
        except Exception as e:
            log.warning("daemon list_sessions failed: %s", e)
            return
        devins = [s for s in sessions.values() if s.get("agent") == "devin"]
        quota = self.quota_from_daemon(devins) or self.quota_fn()
        if quota is None:
            return  # never switch on missing data

        st = cfg["state"]
        # A window reset only counts when its timestamp CHANGES from a
        # known previous value — the first poll establishes the
        # baseline, it must not look like a rollover (else every chain
        # would "restore" premium on the first cycle after install).
        wresets = st["window_resets"]
        reset = False
        for name, w in quota["windows"].items():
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
            return
        ctx = {"consumed_pct": None if remaining is None else 100.0 - remaining,
               "reset": reset, "now": self.now()}

        for sid, chain in list(chains.items()):
            meta = sessions.get(sid)
            if meta is None:
                log.info("chain %s: session gone — dropping", sid)
                del chains[sid]
                continue
            if meta.get("agent") != "devin":
                continue
            model = meta.get("model")
            action = decide(chain, model, ctx, self.now())
            if action is None:
                continue
            self._apply(sid, chain, action, model, ctx)

        save_config(self.cfg_path, cfg)

    def _apply(self, sid: str, chain: dict, action: str,
               model: str | None, ctx: dict) -> None:
        premium, fallback = chain["premium"], chain["fallback"]
        now = self.now()
        try:
            if action == "to_fallback":
                self.daemon.set_model(sid, fallback)
                chain["state"] = "fired"
                chain["since"] = now
                log.info("%s: quota %.0f%% consumed ≥ %s%% — %s → %s",
                         sid, ctx["consumed_pct"], chain.get("at_pct"),
                         model, fallback)
            elif action == "to_premium":
                self.daemon.set_model(sid, premium)
                chain["state"] = "armed"
                chain["since"] = now
                log.info("%s: quota reset — %s → %s", sid, model, premium)
            elif action == "rearm":
                chain["state"] = "armed"
                chain["since"] = now
                log.info("%s: quota reset — chain re-armed (already on %s)",
                         sid, model)
            elif action == "manual":
                chain["state"] = "manual"
                log.info("%s: model is %s (chain wants %s/%s) — disarmed",
                         sid, model, premium, fallback)
        except Exception as e:
            log.warning("%s: set_model failed: %s", sid, e)

    def serve(self, interval: float | None = None) -> None:
        interval = interval or float(self.cfg.get("interval_sec") or DEFAULT_INTERVAL_SEC)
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
    chain = {
        "premium": args.premium,
        "fallback": args.fallback,
        "at_pct": at,
        "state": "armed",
        "since": time.time(),
    }
    cfg["chains"][args.session] = chain
    save_config(cfg_path, cfg)
    print(f"chain set: {args.session}  {args.premium} --{chain['at_pct']:g}%--> {args.fallback}")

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
        print(f"{sid}  [{c.get('state','armed')}]  {c['premium']} "
              f"--{float(c.get('at_pct', 0)):g}%--> {c['fallback']}")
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
            print(f"  {name}: {w['remaining']:.0f}% remaining, reset @{w['reset']}")
    for sid, c in sorted(cfg["chains"].items()):
        print(f"  {sid}  [{c.get('state','armed')}]  {c['premium']} -> {c['fallback']} @ {float(c.get('at_pct', 0)):g}%")
    return 0


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        prog="devin-quota-autopilot",
        description="Per-session Devin model chains: premium while quota "
                    "lasts, automatic fallback before the wall.")
    ap.add_argument("--config", type=Path, default=None,
                    help="config file (default %(default)s)",
                    )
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
    ps.add_argument("fallback", help="model uid past the threshold")
    ps.add_argument("--at", type=float, default=None,
                    help="consumed %% triggering the fallback (default 90)")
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
