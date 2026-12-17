#!/usr/bin/env python3
"""Unit tests for quota_autopilot — run: python3 -m unittest -v"""

import json
import os
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import quota_autopilot as qa


class FakeDaemon:
    def __init__(self, sessions, infos=None):
        self.sessions = sessions
        self.infos = infos or {}
        self.calls = []
        self.sleeps = []
        self.sleep_cancel_waiters = []
        self.notices = []

    def list_sessions(self):
        return self.sessions

    def set_model(self, session, model):
        self.calls.append((session, model))
        for s in self.sessions:
            if s["id"] == session:
                s["model"] = model

    def sleep_session(self, session, cancel_waiters=False):
        self.sleeps.append(session)
        self.sleep_cancel_waiters.append(cancel_waiters)
        for s in self.sessions:
            if s["id"] == session:
                s["state"] = "asleep"

    def session_notice(self, session, code, text, params=None):
        self.notices.append((session, code, text, params or {}))

    def call(self, req):
        if req.get("req") == "session_info":
            return self.infos.get(req["session"], {})
        raise RuntimeError(f"unexpected req {req}")


def Q(daily=50.0, weekly=50.0, dr=1000, wr=2000):
    return {"windows": {
                "daily": {"remaining": daily, "reset": dr},
                "weekly": {"remaining": weekly, "reset": wr}},
            "billing": "BILLING_STRATEGY_QUOTA"}


QUOTA_MID = Q()
QUOTA_LOW = Q(daily=5.0, weekly=80.0)      # worst remaining 5% → 95% consumed
QUOTA_RESET = Q(daily=100.0, weekly=100.0, dr=3000, wr=4000)


def session(sid="s-1", model="claude-fable-5-2-high", state="idle"):
    return {"id": sid, "agent": "devin", "model": model, "state": state}


def rl_info(util_daily=0.5, util_weekly=0.5, reset_daily=1000, reset_weekly=2000):
    """session_info meta.rate_limit shape (daemon devin_quota snapshot)."""
    return {"meta": {"rate_limit": {"windows": [
        {"name": "daily", "status": "allowed", "utilization": util_daily,
         "resets_at": reset_daily},
        {"name": "weekly", "status": "allowed", "utilization": util_weekly,
         "resets_at": reset_weekly},
    ]}}}


class EngineCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cfg_path = Path(self.tmp.name) / "config.json"
        self.quota = [QUOTA_MID]
        self.now = [1000.0]

    def tearDown(self):
        self.tmp.cleanup()

    def engine(self, sessions, chains, daemon=None):
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": chains,
               "state": {"window_resets": {}, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path,
                      daemon=daemon or FakeDaemon(sessions),
                      quota_fn=lambda cfg: self.quota[0],
                      now_fn=lambda: self.now[0])
        return e

    def chains(self, **kw):
        c = {"premium": "claude-fable-5-2-high", "fallback": "swe-2-1-high",
             "at_pct": 90, "state": "armed", "since": 0.0}
        c.update(kw)
        return {"s-1": c}

    def stop_chains(self, **kw):
        c = {"premium": "claude-fable-5-2-high", "fallback": None,
             "action": "stop", "at_pct": 90, "state": "armed",
             "since": 0.0}
        c.update(kw)
        return {"s-1": c}

    def saved_chain(self):
        return json.loads(self.cfg_path.read_text())["chains"]["s-1"]

    # -- trigger ---------------------------------------------------------

    def test_armed_below_threshold_noop(self):
        e = self.engine([session()], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_armed_at_threshold_switches_to_fallback(self):
        self.quota[0] = QUOTA_LOW  # worst remaining 5% → consumed 95% ≥ 90
        e = self.engine([session()], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_weekly_worst_wins(self):
        self.quota[0] = Q(daily=80.0, weekly=8.0)
        e = self.engine([session()], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])

    def test_quota_unavailable_never_switches(self):
        self.quota[0] = None
        e = self.engine([session()], self.chains(since=0.0))
        e.tick()
        self.assertEqual(e.daemon.calls, [])

    # -- hysteresis / manual ----------------------------------------------

    def test_fired_does_not_refire(self):
        self.quota[0] = QUOTA_LOW
        e = self.engine([session(model="swe-2-1-high")],
                        self.chains(state="fired", since=0.0))
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_fired_user_change_disarms(self):
        self.quota[0] = QUOTA_LOW
        e = self.engine([session(model="claude-fable-5-2-high")],
                        self.chains(state="fired", since=0.0))
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_armed_user_change_disarms_after_grace(self):
        self.now[0] = 1000.0 + qa.ARM_GRACE_SEC + 1
        e = self.engine([session(model="swe-2-1-high")],
                        self.chains(since=0.0))
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_armed_grace_window_waits(self):
        e = self.engine([session(model="swe-2-1-high")],
                        self.chains(since=self.now[0]))
        e.tick()
        self.assertEqual(self.saved_chain()["state"], "armed")

    # -- reset / restore ---------------------------------------------------

    def _primed_engine(self, sessions, chains, daemon=None):
        """Engine after one baseline poll — reset markers are only
        meaningful once observed (first tick establishes them)."""
        e = self.engine(sessions, chains, daemon=daemon)
        e.tick()
        e.daemon.calls.clear()
        return e

    def test_fired_reset_restores_premium(self):
        e = self._primed_engine([session(model="swe-2-1-high")],
                                self.chains(state="fired", since=0.0))
        self.quota[0] = QUOTA_RESET
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "claude-fable-5-2-high")])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_manual_reset_on_fallback_restores(self):
        e = self._primed_engine([session(model="swe-2-1-high")],
                                self.chains(state="manual", since=0.0))
        self.quota[0] = QUOTA_RESET
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "claude-fable-5-2-high")])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_manual_reset_on_third_model_stays_manual(self):
        e = self._primed_engine([session(model="gpt-5")],
                                self.chains(state="manual", since=0.0))
        self.quota[0] = QUOTA_RESET
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_manual_reset_on_premium_rearms_without_call(self):
        e = self._primed_engine([session(model="claude-fable-5-2-high")],
                                self.chains(state="manual", since=0.0))
        self.quota[0] = QUOTA_RESET
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_remaining_jump_counts_as_reset(self):
        # same reset timestamps but remaining jumped 5→80: window rolled.
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": self.chains(state="fired", since=0.0),
               "state": {"window_resets": {"daily": 1000, "weekly": 2000},
                         "last_remaining": 5.0}}
        self.cfg_path.write_text(json.dumps(cfg))
        self.quota[0] = Q(daily=80.0, weekly=80.0)
        e = qa.Engine(self.cfg_path, daemon=FakeDaemon([session(model="swe-2-1-high")]),
                      quota_fn=lambda cfg: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "claude-fable-5-2-high")])

    def test_partial_reset_without_headroom_stays_fired(self):
        # Daily window rolls over but weekly is still saturated: a
        # restore-to-premium here would yo-yo the model — the chain
        # stays fired until quota actually has headroom.
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": self.chains(state="fired", since=0.0),
               "state": {"window_resets": {"daily": 1000, "weekly": 2000},
                         "last_remaining": 5.0}}
        self.cfg_path.write_text(json.dumps(cfg))
        # daily reset to a new timestamp with 100% remaining; weekly
        # unchanged at 5% remaining → worst remaining 5% → consumed 95%.
        self.quota[0] = Q(daily=100.0, weekly=5.0, dr=3000, wr=2000)
        e = qa.Engine(self.cfg_path, daemon=FakeDaemon([session(model="swe-2-1-high")]),
                      quota_fn=lambda cfg: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_partial_reset_with_headroom_restores(self):
        # Same partial reset, but weekly also rolled back under the
        # threshold → consumed < at_pct → restore is legitimate.
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": self.chains(state="fired", since=0.0),
               "state": {"window_resets": {"daily": 1000, "weekly": 2000},
                         "last_remaining": 5.0}}
        self.cfg_path.write_text(json.dumps(cfg))
        self.quota[0] = Q(daily=100.0, weekly=50.0, dr=3000, wr=4000)
        e = qa.Engine(self.cfg_path, daemon=FakeDaemon([session(model="swe-2-1-high")]),
                      quota_fn=lambda cfg: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "claude-fable-5-2-high")])
        self.assertEqual(self.saved_chain()["state"], "armed")

    # -- action=stop ---------------------------------------------------------

    def test_stop_at_threshold_sleeps_without_model_switch(self):
        self.quota[0] = QUOTA_LOW
        s = session(state="idle")
        e = self.engine([s], self.stop_chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [], "stop must not switch model")
        self.assertEqual(e.daemon.sleeps, ["s-1"])
        self.assertEqual(s["state"], "asleep")
        self.assertEqual(self.saved_chain()["state"], "stopped")
        codes = [n[1] for n in e.daemon.notices]
        self.assertIn("quota_autopilot_stop", codes)

    def test_stop_cancels_live_waiters(self):
        # An ac-wait ping would wake the session and resume the
        # premium burn — the stop must ask the daemon to kill them.
        self.quota[0] = QUOTA_LOW
        e = self.engine([session(state="wait")], self.stop_chains())
        e.tick()
        self.assertEqual(e.daemon.sleeps, ["s-1"])
        self.assertEqual(e.daemon.sleep_cancel_waiters, [True])
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_stop_notice_carries_threshold_params(self):
        self.quota[0] = QUOTA_LOW  # worst window = daily at 5% remaining
        e = self.engine([session(state="idle")], self.stop_chains())
        e.tick()
        notice = [n for n in e.daemon.notices
                  if n[1] == "quota_autopilot_stop"]
        self.assertEqual(len(notice), 1)
        self.assertEqual(notice[0][3]["window"], "daily")
        self.assertGreaterEqual(notice[0][3]["consumed"], 90)

    def test_stop_defers_while_working(self):
        s = session(state="working")
        self.quota[0] = QUOTA_LOW
        e = self.engine([s], self.stop_chains())
        e.tick()
        self.assertEqual(e.daemon.sleeps, [])
        self.assertEqual(self.saved_chain()["state"], "armed")
        s["state"] = "idle"
        e.tick()
        self.assertEqual(e.daemon.sleeps, ["s-1"])
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_stopped_stays_put_no_retry(self):
        e = self._primed_engine(
            [session(state="asleep")],
            self.stop_chains(state="stopped", since=0.0))
        self.quota[0] = QUOTA_LOW
        e.tick()
        self.assertEqual(e.daemon.sleeps, [])
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(e.daemon.notices, [])
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_stopped_resumed_session_disarms(self):
        # User/peer woke the session (idle = a turn already ran) — the
        # chain must not re-sleep over the override.
        e = self._primed_engine(
            [session(state="idle")],
            self.stop_chains(state="stopped", since=0.0))
        self.assertEqual(e.daemon.sleeps, [])
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_stopped_working_session_disarms(self):
        e = self._primed_engine(
            [session(state="working")],
            self.stop_chains(state="stopped", since=0.0))
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_stopped_wait_session_disarms(self):
        # `wait` = idle + live ac-wait waiter — the serialized form of
        # a RESUMED session that finished its turn, not a sleeping one
        # (`wait-asleep` is the asleep variant and stays stopped).
        e = self._primed_engine(
            [session(state="wait")],
            self.stop_chains(state="stopped", since=0.0))
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_stopped_wait_asleep_stays_stopped(self):
        e = self._primed_engine(
            [session(state="wait-asleep")],
            self.stop_chains(state="stopped", since=0.0))
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_stopped_lifecycle_states_disarm(self):
        # dead/error/interrupted are lifecycle events, not a confirmed
        # sleep — a stopped chain must not claim them (and must not
        # post "send a message to resume" for a dead session).
        for st in ("dead", "error", "interrupted", "idle"):
            with self.subTest(state=st):
                e = self._primed_engine(
                    [session(state=st)],
                    self.stop_chains(state="stopped", since=0.0))
                self.assertEqual(self.saved_chain()["state"], "manual")

    def test_stopped_model_change_disarms(self):
        e = self._primed_engine(
            [session(model="gpt-5", state="asleep")],
            self.stop_chains(state="stopped", since=0.0))
        self.assertEqual(self.saved_chain()["state"], "manual")

    def test_stopped_reset_resumes_with_notice(self):
        e = self._primed_engine(
            [session(state="asleep")],
            self.stop_chains(state="stopped", since=0.0))
        self.quota[0] = QUOTA_RESET
        e.tick()
        # Premium already in place → no set_model, just notice + rearm.
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(e.daemon.sleeps, [])
        codes = [n[1] for n in e.daemon.notices]
        self.assertIn("quota_autopilot_reset", codes)
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_stopped_partial_reset_stays_stopped(self):
        # Daily rolled but weekly still saturated → no headroom → the
        # session stays asleep (same hysteresis as the fallback mode).
        cfg = {"interval_sec": 300, "threshold_pct": 90,
               "credentials": None, "api_base": None,
               "chains": self.stop_chains(state="stopped", since=0.0),
               "state": {"window_resets": {"daily": 1000, "weekly": 2000},
                         "last_remaining": 5.0}}
        self.cfg_path.write_text(json.dumps(cfg))
        self.quota[0] = Q(daily=100.0, weekly=5.0, dr=3000, wr=2000)
        e = qa.Engine(self.cfg_path,
                      daemon=FakeDaemon([session(state="asleep")]),
                      quota_fn=lambda cfg: self.quota[0],
                      now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.notices, [])
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_stopped_on_fallback_disarms_then_reset_restores(self):
        # Edge: a stop chain CAN carry a fallback (chain set accepts
        # one) — the autopilot never applies it, so finding the
        # session on it means an outside actor moved the model →
        # manual; the manual path still restores premium at reset.
        e = self._primed_engine(
            [session(model="swe-2-1-high", state="asleep")],
            self.stop_chains(fallback="swe-2-1-high",
                             state="stopped", since=0.0))
        self.assertEqual(self.saved_chain()["state"], "manual")
        self.quota[0] = QUOTA_RESET
        e.tick()
        self.assertEqual(e.daemon.calls,
                         [("s-1", "claude-fable-5-2-high")])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_notice_failure_does_not_block_stop(self):
        class NoNoticeDaemon(FakeDaemon):
            def session_notice(self, *a, **k):
                raise RuntimeError("unknown variant session_notice")
        self.quota[0] = QUOTA_LOW
        cfg = {"interval_sec": 300, "threshold_pct": 90,
               "credentials": None, "api_base": None,
               "chains": self.stop_chains(),
               "state": {"window_resets": {}, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path,
                      daemon=NoNoticeDaemon([session(state="idle")]),
                      quota_fn=lambda cfg: self.quota[0],
                      now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.sleeps, ["s-1"])
        self.assertEqual(self.saved_chain()["state"], "stopped")

    def test_sleep_failure_keeps_armed_for_retry(self):
        class NoSleepDaemon(FakeDaemon):
            def sleep_session(self, session, cancel_waiters=False):
                raise RuntimeError("agent not running")
        self.quota[0] = QUOTA_LOW
        cfg = {"interval_sec": 300, "threshold_pct": 90,
               "credentials": None, "api_base": None,
               "chains": self.stop_chains(),
               "state": {"window_resets": {}, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path,
                      daemon=NoSleepDaemon([session(state="idle")]),
                      quota_fn=lambda cfg: self.quota[0],
                      now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_fallback_mode_unchanged_without_action_key(self):
        # Chains written before `action` existed default to fallback.
        self.quota[0] = QUOTA_LOW
        e = self.engine([session()], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])
        self.assertEqual(e.daemon.sleeps, [])
        self.assertEqual(self.saved_chain()["state"], "fired")

    # -- mid-turn deferral ---------------------------------------------------

    def test_working_session_defers_auto_switch(self):
        s = session(model="claude-fable-5-2-high")
        s["state"] = "working"
        self.quota[0] = QUOTA_LOW
        e = self.engine([s], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_idle_session_switches(self):
        s = session(model="claude-fable-5-2-high")
        s["state"] = "idle"
        self.quota[0] = QUOTA_LOW
        e = self.engine([s], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])

    def test_deferred_switch_fires_once_idle(self):
        s = session(model="claude-fable-5-2-high")
        s["state"] = "working"
        self.quota[0] = QUOTA_LOW
        e = self._primed_engine([s], self.chains())
        self.assertEqual(e.daemon.calls, [])
        s["state"] = "idle"
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_all_busy_states_defer(self):
        # The daemon's busy list is wider than working/starting —
        # waiting_input is a pending permission, compacting a live
        # process, waking/spawning transitional. Only the SAFE_STATES
        # allowlist may switch.
        for st in ("running", "working", "waiting_input", "starting",
                   "spawning", "compacting", "waking", "mystery-state"):
            s = session(model="claude-fable-5-2-high", state=st)
            self.quota[0] = QUOTA_LOW
            e = self.engine([s], self.chains())
            e.tick()
            self.assertEqual(e.daemon.calls, [], f"state {st} must defer")
            self.assertEqual(self.saved_chain()["state"], "armed",
                             f"state {st} must stay armed")

    def test_safe_states_switch(self):
        for st in sorted(qa.SAFE_STATES):
            s = session(model="claude-fable-5-2-high", state=st)
            self.quota[0] = QUOTA_LOW
            e = self.engine([s], self.chains())
            e.tick()
            self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")],
                             f"state {st} must allow the switch")

    # -- live config reload ---------------------------------------------------

    def test_chain_set_after_engine_start_is_picked_up(self):
        # The serve loop re-reads the config file every tick — a chain
        # added by `chain set` (separate process) must be honored.
        self.quota[0] = QUOTA_LOW
        e = self.engine([session()], {})  # no chains at first
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        # Simulate `quota-autopilot chain set` landing mid-run.
        cfg = json.loads(self.cfg_path.read_text())
        cfg["chains"] = self.chains()
        self.cfg_path.write_text(json.dumps(cfg))
        s = session()
        s["state"] = "idle"
        e.daemon.sessions = [s]
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_chain_added_during_empty_tick_is_preserved(self):
        # `chain set` landing WHILE a no-chains tick runs (the quota
        # fetch is the slow part) must survive the state-marker save.
        def quota_fn_with_side_effect(cfg):
            # Simulate the CLI writing a chain mid-tick.
            c = json.loads(self.cfg_path.read_text())
            c["chains"] = self.chains()
            self.cfg_path.write_text(json.dumps(c))
            return QUOTA_MID
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": {},
               "state": {"window_resets": {}, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path, daemon=FakeDaemon([session()]),
                      quota_fn=quota_fn_with_side_effect,
                      now_fn=lambda: self.now[0])
        e.tick()
        saved = json.loads(self.cfg_path.read_text())
        self.assertIn("s-1", saved["chains"],
                      "chain added mid-tick was clobbered by the save")

    def test_chain_rm_mid_run_is_not_clobbered(self):
        # Engine mutations are merged onto a fresh read — a concurrent
        # `chain rm` is never resurrected by a stale save.
        self.quota[0] = QUOTA_MID
        e = self.engine([session()], self.chains())
        e.tick()  # baseline poll establishes reset markers
        cfg = json.loads(self.cfg_path.read_text())
        cfg["chains"] = {}  # CLI removed the chain between ticks
        self.cfg_path.write_text(json.dumps(cfg))
        e.tick()
        self.assertEqual(json.loads(self.cfg_path.read_text())["chains"], {})

    # -- daemon quota source (#519) ----------------------------------------

    def test_daemon_snapshot_preferred_over_direct(self):
        # Daemon says 50% remaining (fine), direct fetch would say 5%
        # (would trigger) — the daemon source must win.
        d = FakeDaemon([session()], infos={"s-1": rl_info()})
        self.quota[0] = QUOTA_LOW
        e = self.engine([session()], self.chains(), daemon=d)
        e.tick()
        self.assertEqual(e.daemon.calls, [])
        self.assertEqual(self.saved_chain()["state"], "armed")

    def test_daemon_snapshot_triggers_fallback(self):
        # utilization 0.95 → 5% remaining → 95% consumed ≥ 90.
        d = FakeDaemon([session()], infos={"s-1": rl_info(util_daily=0.95)})
        self.quota[0] = QUOTA_MID
        e = self.engine([session()], self.chains(), daemon=d)
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])
        self.assertEqual(self.saved_chain()["state"], "fired")

    def test_daemon_source_absent_falls_back_to_direct(self):
        d = FakeDaemon([session()], infos={})  # no rate_limit snapshot
        self.quota[0] = QUOTA_LOW
        e = self.engine([session()], self.chains(), daemon=d)
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "swe-2-1-high")])

    # -- misc ---------------------------------------------------------------

    def test_non_devin_session_untouched(self):
        s = session()
        s["agent"] = "claude"
        self.quota[0] = QUOTA_LOW
        e = self.engine([s], self.chains())
        e.tick()
        self.assertEqual(e.daemon.calls, [])

    def test_gone_session_drops_chain(self):
        e = self.engine([], self.chains())
        e.tick()
        self.assertEqual(json.loads(self.cfg_path.read_text())["chains"], {})

    def test_set_model_failure_keeps_state(self):
        class BadDaemon(FakeDaemon):
            def set_model(self, session, model):
                raise RuntimeError("daemon down")
        self.quota[0] = QUOTA_LOW
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": self.chains(),
               "state": {"window_resets": {}, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path, daemon=BadDaemon([session()]),
                      quota_fn=lambda cfg: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(self.saved_chain()["state"], "armed")


class CliCase(unittest.TestCase):
    def setUp(self):
        # `chain set` probes the daemon (list_sessions + set_model) —
        # point it at a dead port so tests never touch a real daemon.
        self._env = unittest.mock.patch.dict(
            os.environ, {"AGENTCONTROL_TCP": "127.0.0.1:1"})
        self._env.start()

    def tearDown(self):
        self._env.stop()

    def _cfg(self, d):
        return Path(d) / "config.json"

    def test_chain_set_stop_accepts_missing_fallback(self):
        with tempfile.TemporaryDirectory() as d:
            cfg = self._cfg(d)
            rc = qa.main(["--config", str(cfg), "chain", "set", "s-9",
                          "premium-x", "--action", "stop"])
            self.assertEqual(rc, 0)
            c = json.loads(cfg.read_text())["chains"]["s-9"]
            self.assertEqual(c["action"], "stop")
            self.assertIsNone(c["fallback"])
            self.assertEqual(c["premium"], "premium-x")

    def test_chain_set_fallback_requires_fallback_model(self):
        with tempfile.TemporaryDirectory() as d:
            cfg = self._cfg(d)
            rc = qa.main(["--config", str(cfg), "chain", "set", "s-9",
                          "premium-x"])
            self.assertEqual(rc, 2)
            self.assertFalse(cfg.exists() and "s-9" in
                             json.loads(cfg.read_text()).get("chains", {}))

    def test_chain_set_default_action_is_fallback(self):
        with tempfile.TemporaryDirectory() as d:
            cfg = self._cfg(d)
            rc = qa.main(["--config", str(cfg), "chain", "set", "s-9",
                          "premium-x", "free-x"])
            self.assertEqual(rc, 0)
            c = json.loads(cfg.read_text())["chains"]["s-9"]
            self.assertEqual(c["action"], "fallback")
            self.assertEqual(c["fallback"], "free-x")


class DecideCase(unittest.TestCase):
    def test_decide_table(self):
        chain = {"premium": "P", "fallback": "F", "at_pct": 90,
                 "state": "armed", "since": 0.0}
        ctx = {"consumed_pct": 50.0, "reset": False, "now": 1000.0}
        self.assertIsNone(qa.decide(chain, "P", ctx, 1000.0))
        self.assertEqual(qa.decide(chain, "X", ctx, 1000.0 + qa.ARM_GRACE_SEC + 1), "manual")
        ctx["consumed_pct"] = 95.0
        self.assertEqual(qa.decide(chain, "P", ctx, 1000.0), "to_fallback")
        ctx["consumed_pct"] = None
        self.assertIsNone(qa.decide(chain, "P", ctx, 1000.0))


class FetchCase(unittest.TestCase):
    """GetUserStatus parsing — fixtures shaped like the real response."""

    def _fetch(self, payload):
        class R:
            def __enter__(self): return self
            def __exit__(self, *a): return False
            def read(self): return json.dumps(payload).encode()
        orig_opener = qa._OPENER
        orig_creds = qa.read_credentials
        qa._OPENER = type("O", (), {"open": staticmethod(lambda *a, **k: R())})()
        qa.read_credentials = lambda p: {"windsurf_api_key": "k",
                                         "api_server_url": "https://x"}
        try:
            return qa.fetch_quota({"credentials": None, "api_base": None})
        finally:
            qa._OPENER = orig_opener
            qa.read_credentials = orig_creds

    def test_parse_quota_windows(self):
        q = self._fetch({"userStatus": {"planStatus": {
            "planInfo": {"billingStrategy": "BILLING_STRATEGY_QUOTA"},
            "dailyQuotaRemainingPercent": 100,
            "weeklyQuotaRemainingPercent": 89,
            "dailyQuotaResetAtUnix": "1797408000",
            "weeklyQuotaResetAtUnix": 1797753600,
            "overageBalanceMicros": "272122972",
        }}, "planInfo": {"billingStrategy": "BILLING_STRATEGY_QUOTA"}})
        self.assertEqual(q["windows"]["daily"]["remaining"], 100.0)
        self.assertEqual(q["windows"]["daily"]["reset"], 1797408000)
        self.assertEqual(q["windows"]["weekly"]["remaining"], 89.0)
        self.assertEqual(qa.worst_remaining(q), 89.0)

    def test_missing_remaining_with_reset_means_zero(self):
        q = self._fetch({"userStatus": {"planStatus": {
            "dailyQuotaResetAtUnix": 1797408000,   # no remaining field
        }}})
        self.assertEqual(q["windows"]["daily"]["remaining"], 0.0)

    def test_no_quota_fields_returns_none(self):
        self.assertIsNone(self._fetch({"userStatus": {"planStatus": {}}}))

    def test_http_error_returns_none(self):
        orig_opener = qa._OPENER
        orig_creds = qa.read_credentials
        qa._OPENER = type("O", (), {"open": staticmethod(
            lambda *a, **k: (_ for _ in ()).throw(OSError("boom")))})()
        qa.read_credentials = lambda p: {"windsurf_api_key": "k",
                                         "api_server_url": "https://x"}
        try:
            self.assertIsNone(qa.fetch_quota({"credentials": None,
                                              "api_base": None}))
        finally:
            qa._OPENER = orig_opener
            qa.read_credentials = orig_creds

    def test_no_credentials_returns_none(self):
        orig_creds = qa.read_credentials
        qa.read_credentials = lambda p: {}
        try:
            self.assertIsNone(qa.fetch_quota({"credentials": None,
                                              "api_base": None}))
        finally:
            qa.read_credentials = orig_creds

    def test_http_base_rejected(self):
        orig_creds = qa.read_credentials
        qa.read_credentials = lambda p: {"windsurf_api_key": "k",
                                         "api_server_url": "http://insecure"}
        try:
            self.assertIsNone(qa.fetch_quota({"credentials": None,
                                              "api_base": None}))
        finally:
            qa.read_credentials = orig_creds

    def test_hide_daily_quota_weekly_only_plan(self):
        # hideDailyQuota plan (Max): dailyQuotaRemainingPercent carries the
        # visible weekly share, weeklyQuotaRemainingPercent is absent —
        # same reinterpretation as crates/daemon/src/devin_quota.rs.
        q = self._fetch({"userStatus": {"planStatus": {
            "planInfo": {"billingStrategy": "BILLING_STRATEGY_QUOTA",
                         "hideDailyQuota": True},
            "dailyQuotaRemainingPercent": 37,
            "dailyQuotaResetAtUnix": 1797408000,
            "weeklyQuotaResetAtUnix": 1797753600,
        }}, "planInfo": {"billingStrategy": "BILLING_STRATEGY_QUOTA",
                         "hideDailyQuota": True}})
        self.assertIn("weekly", q["windows"])
        self.assertNotIn("daily", q["windows"])
        self.assertEqual(q["windows"]["weekly"]["remaining"], 37.0)
        self.assertEqual(q["windows"]["weekly"]["reset"], 1797753600)

    def test_hide_daily_quota_with_weekly_present_hides_daily(self):
        # hideDailyQuota always hides the daily window (provider masks
        # it in its client); when weeklyQuotaRemainingPercent IS present
        # the weekly window is reported normally — same as the daemon.
        q = self._fetch({"userStatus": {"planStatus": {
            "planInfo": {"billingStrategy": "BILLING_STRATEGY_QUOTA",
                         "hideDailyQuota": True},
            "dailyQuotaRemainingPercent": 100,
            "weeklyQuotaRemainingPercent": 89,
            "dailyQuotaResetAtUnix": 1797408000,
            "weeklyQuotaResetAtUnix": 1797753600,
        }}})
        self.assertNotIn("daily", q["windows"])
        self.assertEqual(q["windows"]["weekly"]["remaining"], 89.0)


if __name__ == "__main__":
    unittest.main()
