#!/usr/bin/env python3
"""Audit steer-vs-queue à partir des journaux de sessions
(`sessions/<sid>/events.jsonl` du démon AgentControl).

Répond à « pourquoi tant de messages en file ? » en mesurant, sur des
journaux réels, le routage effectif des envois :

  - steers USER aboutis   = `user_message` avec `steer: true`
                            (journalisé à la remise effective, #498) ;
  - issues de steer       = syslines `steer_refused` / `steer_requeued`
                            avec `params.src` = "user" | "peer" |
                            "auto" (ajouté par #535 — absent des
                            journaux antérieurs, comptés "unknown") ;
  - file « subie »         = syslines `queued_*` à l'ENVOI (compact,
                            rate_limit, error, turn_end, starting) —
                            ce sont les seules traces à l'heure
                            d'arrivée : les events user_message /
                            peer_message sont journalisés à la
                            REMISE, pas à l'arrivée, et ne datent donc
                            pas le queueing.

Limites assumées — les compteurs sont des OBSERVATIONS non additives,
pas un taux exact :
  - un steer dont l'écriture stdin a réussi PUIS dont le RPC échoue
    produit à la fois un `user_message steer=true` et un
    `steer_refused` : la bulle et l'issue se recouvrent, impossible
    à apparier (l'issue ne porte pas le texte) → le taux fallback est
    rendu en BORNE BASSE (issues / (bulles + issues)) et BORNE HAUTE
    (issues / max(bulles, issues)) ;
  - les steers PAIR aboutis sont indistinguables d'un pair drainé —
    `PeerMessage` ne porte pas de marqueur de mode ; seules leurs
    issues (src="peer", journaux ≥ #535) sont mesurables ;
  - un steer interrompu par /clear est abandonné sans event ;
  - la fenêtre de hold est bornée par `err_*` → `rate_limit_cleared`
    (ou fin de journal) : le clear provider n'est pas la sortie exacte
    de la retenue (le timer de retry la lève plus tôt, un envoi user
    non-rate_limit la lève aussi) — borne supérieure, pas durée réelle ;
  - les envois « wake » (session endormie) et les nudges orchestrateur
    ne laissent pas de sysline dédiée — invisibles à l'audit.

Usage :
  tools/steer-queue-audit.py [sessions_dir] [--since-days N] [--json]

`sessions_dir` défaut : $AGENTCONTROL_HOME/sessions ou
~/.agentcontrol/sessions.
"""

import argparse
import json
import os
import sys
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

# Sys codes « file / issue de steer » agrégés pour l'audit.
QUEUE_CODES = (
    "queued_turn_end",
    "queued_compact",
    "queued_rate_limit",
    "queued_error",
    "queued_starting",
    "promoted_steer",
)
STEER_ISSUE_CODES = ("steer_refused", "steer_requeued")
# Holds d'erreur : err_* pose la retenue ; rate_limit_cleared n'est
# qu'une borne approximative de sortie (voir docstring).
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
    """Compteurs + fenêtres de hold d'un events.jsonl.

    Retourne (counts, steer_issues, holds) :
      - counts inclut um_steer/um_normal/peer_message/queue_changed,
        sys_<code> pour tous les codes system, et <code>_during_<kind>
        pour les syslines queued_* arrivées pendant une fenêtre err_*
        (approximation documentée — les messages user/peer ne sont
        PAS comptés : journalisés à la remise, pas à l'arrivée) ;
      - steer_issues = compteur « <code>:<src>:<cause> » des issues.
    """
    c = Counter()
    issues = Counter()
    holds = []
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
        elif t == "peer_message":
            c["peer_message"] += 1
        elif t == "system":
            code = ev.get("code") or "sys"
            c[f"sys_{code}"] += 1
            if code in STEER_ISSUE_CODES:
                p = ev.get("params") or {}
                src = p.get("src") or "unknown"
                cause = classify_err(p.get("err"))
                if code == "steer_requeued":
                    cause = f"requeued:{cause}"
                issues[f"{code}:{src}:{cause}"] += 1
            elif code in HOLD_OPEN:
                if open_hold:
                    holds.append((open_hold[0], ts, open_hold[1]))
                open_hold = (ts, code)
            elif code in HOLD_CLOSE and open_hold:
                holds.append((open_hold[0], ts, open_hold[1]))
                open_hold = None
            elif code in QUEUE_CODES:
                # Sysline d'arrivée pendant une fenêtre de hold ?
                if open_hold and ts is not None and ts >= open_hold[0]:
                    c[f"{code}_during_{open_hold[1]}"] += 1
        elif t == "queue_changed":
            c["queue_changed"] += 1
    if open_hold:
        holds.append((open_hold[0], None, open_hold[1]))
    return c, issues, holds


def pct(num, den):
    return round(100.0 * num / den, 1) if den else None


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
    totals_issues = Counter()
    total_holds = []
    for f in sorted(root.glob("s-*/events.jsonl")):
        sid = f.parent.name
        if cutoff is not None and f.stat().st_mtime < cutoff:
            continue
        try:
            c, issues, holds = audit_file(f)
        except OSError:
            continue
        if not c:
            continue
        per[sid] = {"counts": dict(c), "steer_issues": dict(issues),
                    "holds": [(h[0], h[1], h[2]) for h in holds]}
        totals.update(c)
        totals_issues.update(issues)
        total_holds.extend(holds)

    bubbles = totals["um_steer"]
    user_issues = sum(v for k, v in totals_issues.items()
                      if k.split(":")[1] == "user")
    peer_issues = sum(v for k, v in totals_issues.items()
                      if k.split(":")[1] == "peer")
    other_issues = sum(v for k, v in totals_issues.items()
                       if k.split(":")[1] not in ("user", "peer"))
    # Bornes du taux fallback : `unknown` = journaux d'avant #535 sans
    # params.src — rattachés à la population user pour la borne (les
    # issues pair d'avant #535 sont indiscernables, cf. docstring).
    user_issues_eff = user_issues + other_issues
    lo = pct(user_issues_eff, bubbles + user_issues_eff)
    hi = pct(user_issues_eff, max(bubbles, user_issues_eff))

    queued_sys = {k: totals[f"sys_{k}"] for k in QUEUE_CODES if totals[f"sys_{k}"]}
    during = {k: v for k, v in totals.items() if "_during_" in k}

    report = {
        "sessions": len(per),
        "steer_user": {
            "delivered_bubbles": bubbles,
            "issues_src_user": user_issues,
            "issues_unattributed": other_issues,
            "issues_for_bounds": user_issues_eff,
            "fallback_pct_bounds": [lo, hi],
        },
        "steer_peer_issues": peer_issues,
        "steer_unattributed_issues": other_issues,
        "steer_issues_detail": dict(totals_issues),
        "queue_syslines": queued_sys,
        "queue_events_during_hold_window": during,
        "holds_windows": len(total_holds),
        "queue_changed_events": totals["queue_changed"],
        "messages": {"user_normal": totals["um_normal"],
                     "user_steer": bubbles,
                     "peer": totals["peer_message"]},
    }

    if args.json:
        print(json.dumps({"report": report, "per_session": per}, indent=2, default=str))
        return

    r = report
    s = r["steer_user"]
    print(f"sessions analysées : {r['sessions']}")
    print(f"steers USER — bulles livrées {s['delivered_bubbles']} · "
          f"issues {s['issues_for_bounds']} (src=user {s['issues_src_user']} + "
          f"inconnues {s['issues_unattributed']}) · fallback ≈ "
          f"{s['fallback_pct_bounds'][0]}–{s['fallback_pct_bounds'][1]}% "
          f"(bornes, recouvrement bulle/issue)")
    print(f"issues steer pair {r['steer_peer_issues']} · "
          f"non attribuées {r['steer_unattributed_issues']}")
    if r["steer_issues_detail"]:
        print("détail issues :", r["steer_issues_detail"])
    print("syslines de file :", r["queue_syslines"] or "{}")
    print(f"fenêtres de hold (approxe.) : {r['holds_windows']} · "
          f"syslines file pendant hold : {r['queue_events_during_hold_window'] or '{}'}")
    print("messages :", r["messages"], f"· queue_changed events : {r['queue_changed_events']}")
    print()
    print(f"{'session':<14} {'um_n':>5} {'um_s':>5} {'peer':>5} {'issU':>4} {'qchg':>5}  holds")
    for sid, d in sorted(per.items(), key=lambda x: -sum(x[1]['counts'].values())):
        c = d['counts']
        isu = sum(v for k, v in d['steer_issues'].items()
                  if k.split(':')[1] == 'user')
        holds = Counter(h[2] for h in d['holds'])
        print(f"{sid:<14} {c.get('um_normal',0):>5} {c.get('um_steer',0):>5} "
              f"{c.get('peer_message',0):>5} {isu:>4} {c.get('queue_changed',0):>5}  {dict(holds)}")


if __name__ == "__main__":
    main()
