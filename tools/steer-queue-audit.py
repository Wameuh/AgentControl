#!/usr/bin/env python3
"""Audit steer-vs-queue à partir des journaux de sessions
(`sessions/<sid>/events.jsonl` du démon AgentControl).

Répond à « pourquoi tant de messages en file ? » en mesurant, sur des
journaux réels, le routage effectif des envois :

  - steers aboutis   = `user_message` avec `steer: true` (journalisé à
                       la remise effective, cf. #498) ;
  - steers refusés   = sysline `steer_refused` / `steer_requeued`
                       (classée par cause via `params.err`) ;
  - tentatives       = aboutis + refusés + requeués (proxy : un steer
                       interrompu par un /clear est abandonné sans
                       event — fenêtre rare, non comptée) ;
  - files « subies » = syslines `queued_*` à l'entrée (compact,
                       rate_limit, turn_end, starting) + messages
                       (user/peer) arrivés PENDANT une fenêtre de
                       hold d'erreur (`rate_limited` → `rate_limit_cleared`
                       ou fin de journal) — structurellement
                       non injectables, tout s'enfile.

Un `--steer` n'est tenté que si la session est `busy` sans retenue
(compact/erreur) et joignable : hors de ces conditions il retombe en
file AVANT tentative (cf. docs/steer-queue.md).

Usage :
  tools/steer-queue-audit.py [sessions_dir] [--since-days N] [--json]

`sessions_dir` défaut : $AGENTCONTROL_HOME/sessions ou
~/.agentcontrol/sessions.
"""

import argparse
import json
import os
import sys
from collections import Counter, defaultdict
from datetime import datetime, timezone
from pathlib import Path

# Sys codes « file » pertinents pour l'audit.
QUEUE_CODES = (
    "queued_turn_end",
    "queued_compact",
    "queued_rate_limit",
    "queued_starting",
    "promoted_steer",
)
# Holds d'erreur : err_* pose la retenue, rate_limit_cleared la lève
# (err_quota/err_other n'ont pas d'auto-retry — le hold tombe à la
# prochaine action utilisateur, pas à un clear explicite).
HOLD_OPEN = ("err_rate_limit", "err_quota", "err_other")
HOLD_CLOSE = ("rate_limit_cleared",)


def parse_ts(s):
    try:
        return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
    except Exception:
        return None


def classify_err(err):
    e = (err or "").lower()
    if "rate_limit" in e or "429" in e or "usage_limit" in e:
        return "rate_limit"
    if "process killed" in e or "process exited" in e or "not running" in e:
        return "agent_down"
    if "agent replaced" in e or "session not found" in e:
        return "agent_replaced"
    return "other"


def audit_file(path):
    """Retourne les compteurs + fenêtres de hold d'un events.jsonl."""
    c = Counter()
    steer_err = Counter()
    holds = []  # (start_ts, end_ts|None, kind)
    msgs = []   # (ts, kind) kind ∈ user_steer|user|peer
    open_hold = None
    for line in open(path, encoding="utf-8", errors="replace"):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        ts = parse_ts(ev.get("ts", ""))
        t = ev.get("type")
        if t == "user_message":
            c["um_steer" if ev.get("steer") else "um_normal"] += 1
            msgs.append((ts, "user_steer" if ev.get("steer") else "user"))
        elif t == "peer_message":
            c["peer_message"] += 1
            msgs.append((ts, "peer"))
        elif t == "system":
            code = ev.get("code") or "sys"
            c[f"sys_{code}"] += 1
            if code == "steer_refused":
                steer_err[classify_err((ev.get("params") or {}).get("err"))] += 1
            elif code == "steer_requeued":
                steer_err[f"requeued:{classify_err((ev.get('params') or {}).get('err'))}"] += 1
            elif code in HOLD_OPEN:
                if open_hold:
                    holds.append((open_hold[0], ts, open_hold[1]))
                open_hold = (ts, code)
            elif code in HOLD_CLOSE and open_hold:
                holds.append((open_hold[0], ts, open_hold[1]))
                open_hold = None
        elif t == "queue_changed":
            c["queue_changed"] += 1
    if open_hold:
        holds.append((open_hold[0], None, open_hold[1]))
    # Messages arrivés pendant un hold (fenêtre [start, end ou +inf)).
    during = Counter()
    for mts, mk in msgs:
        if mts is None:
            continue
        for hs, he, hk in holds:
            if hs is not None and mts >= hs and (he is None or mts < he):
                during[f"{mk}_during_{hk}"] += 1
                break
    c.update(during)
    return c, steer_err, holds


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("sessions_dir", nargs="?", default=None)
    ap.add_argument("--since-days", type=float, default=None)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    home = os.environ.get("AGENTCONTROL_HOME", os.path.expanduser("~/.agentcontrol"))
    root = Path(args.sessions_dir or os.path.join(home, "sessions"))
    if not root.is_dir():
        sys.exit(f"sessions dir introuvable : {root}")

    cutoff = None
    if args.since_days is not None:
        cutoff = datetime.now(timezone.utc).timestamp() - args.since_days * 86400

    per = {}
    totals = Counter()
    totals_err = Counter()
    total_holds = []
    for f in sorted(root.glob("s-*/events.jsonl")):
        sid = f.parent.name
        if cutoff is not None and f.stat().st_mtime < cutoff:
            continue
        try:
            c, errs, holds = audit_file(f)
        except OSError:
            continue
        if not c:
            continue
        per[sid] = {"counts": dict(c), "steer_err": dict(errs),
                    "holds": [(h[0], h[1], h[2]) for h in holds]}
        totals.update(c)
        totals_err.update(errs)
        total_holds.extend(holds)

    # Agrégats steer.
    delivered = totals["um_steer"]
    refused = sum(v for k, v in totals_err.items() if not k.startswith("requeued"))
    requeued = sum(v for k, v in totals_err.items() if k.startswith("requeued"))
    attempts = delivered + refused + requeued
    queued_sys = {k: totals[f"sys_{k}"] for k in QUEUE_CODES if totals[f"sys_{k}"]}
    during = {k: v for k, v in totals.items() if "_during_" in k}

    report = {
        "sessions": len(per),
        "steer": {
            "delivered": delivered,
            "refused": refused,
            "requeued": requeued,
            "attempts_proxy": attempts,
            "fallback_pct": round(100.0 * (refused + requeued) / attempts, 1) if attempts else None,
            "refused_by_cause": {k: v for k, v in totals_err.items() if not k.startswith("requeued")},
            "requeued_by_cause": {k: v for k, v in totals_err.items() if k.startswith("requeued")},
        },
        "queue_syslines": queued_sys,
        "inbound_during_error_hold": during,
        "holds": len(total_holds),
        "queue_changed_events": totals["queue_changed"],
        "messages": {"user_normal": totals["um_normal"], "user_steer": delivered,
                     "peer": totals["peer_message"]},
    }

    if args.json:
        print(json.dumps({"report": report, "per_session": per}, indent=2, default=str))
        return

    r = report
    print(f"sessions analysées : {r['sessions']}")
    s = r["steer"]
    print(f"steers — livrés {s['delivered']} · refusés {s['refused']} · "
          f"requeués {s['requeued']} · tentatives≈{s['attempts_proxy']} "
          f"(fallback {s['fallback_pct']}%)")
    if s["refused_by_cause"]:
        print("  refus par cause :", s["refused_by_cause"])
    if s["requeued_by_cause"]:
        print("  requeue par cause :", s["requeued_by_cause"])
    print("syslines de file :", r["queue_syslines"] or "{}")
    print(f"holds d'erreur : {r['holds']} · messages pendant un hold : {r['inbound_during_error_hold'] or '{}'}")
    print("messages :", r["messages"], f"· queue_changed events : {r['queue_changed_events']}")
    print()
    print(f"{'session':<14} {'um_n':>5} {'um_s':>5} {'peer':>5} {'ref':>4} {'req':>4} {'qchg':>5}  top holds")
    for sid, d in sorted(per.items(), key=lambda x: -sum(x[1]['counts'].values())):
        c = d['counts']
        ref = sum(v for k, v in d['steer_err'].items() if not k.startswith('requeued'))
        req = sum(v for k, v in d['steer_err'].items() if k.startswith('requeued'))
        holds = Counter(h[2] for h in d['holds'])
        print(f"{sid:<14} {c.get('um_normal',0):>5} {c.get('um_steer',0):>5} "
              f"{c.get('peer_message',0):>5} {ref:>4} {req:>4} {c.get('queue_changed',0):>5}  {dict(holds)}")


if __name__ == "__main__":
    main()
