#!/usr/bin/env python3
"""Unit tests for quota_autopilot — run: python3 -m unittest -v"""

import json
import tempfile
import unittest
from pathlib import Path

import quota_autopilot as qa


class FakeDaemon:
    def __init__(self, sessions):
        self.sessions = sessions
        self.calls = []

    def list_sessions(self):
        return self.sessions

    def set_model(self, session, model):
        self.calls.append((session, model))
        for s in self.sessions:
            if s["id"] == session:
                s["model"] = model


QUOTA_MID = {"daily_remaining": 50.0, "weekly_remaining": 50.0,
             "daily_reset": 1000, "weekly_reset": 2000, "billing": "BILLING_STRATEGY_QUOTA"}
QUOTA_LOW = {"daily_remaining": 5.0, "weekly_remaining": 80.0,
             "daily_reset": 1000, "weekly_reset": 2000, "billing": "BILLING_STRATEGY_QUOTA"}
QUOTA_RESET = {"daily_remaining": 100.0, "weekly_remaining": 100.0,
               "daily_reset": 3000, "weekly_reset": 4000, "billing": "BILLING_STRATEGY_QUOTA"}


def session(sid="s-1", model="claude-fable-5-2-high"):
    return {"id": sid, "agent": "devin", "model": model, "state": "working"}


class EngineCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cfg_path = Path(self.tmp.name) / "config.json"
        self.quota = [QUOTA_MID]
        self.now = [1000.0]

    def tearDown(self):
        self.tmp.cleanup()

    def engine(self, sessions, chains):
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": chains,
               "state": {"daily_reset": 0, "weekly_reset": 0, "last_remaining": None}}
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path,
                      daemon=FakeDaemon(sessions),
                      quota_fn=lambda: self.quota[0],
                      now_fn=lambda: self.now[0])
        return e

    def chains(self, **kw):
        c = {"premium": "claude-fable-5-2-high", "fallback": "swe-2-1-high",
             "at_pct": 90, "state": "armed", "since": 0.0}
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
        q = dict(QUOTA_MID, daily_remaining=80.0, weekly_remaining=8.0)
        self.quota[0] = q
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

    def _primed_engine(self, sessions, chains):
        """Engine after one baseline poll — reset markers are only
        meaningful once observed (first tick establishes them)."""
        e = self.engine(sessions, chains)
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
        q = dict(QUOTA_MID, daily_remaining=80.0, weekly_remaining=80.0,
                 daily_reset=1000, weekly_reset=2000)
        cfg = {"interval_sec": 300, "threshold_pct": 90, "credentials": None,
               "api_base": None, "chains": self.chains(state="fired", since=0.0),
               "state": {"daily_reset": 1000, "weekly_reset": 2000,
                         "last_remaining": 5.0}}
        self.cfg_path.write_text(json.dumps(cfg))
        self.quota[0] = q
        e = qa.Engine(self.cfg_path, daemon=FakeDaemon([session(model="swe-2-1-high")]),
                      quota_fn=lambda: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(e.daemon.calls, [("s-1", "claude-fable-5-2-high")])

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
        cfg = json.loads(json.dumps({"interval_sec": 300, "threshold_pct": 90,
                                     "credentials": None, "api_base": None,
                                     "chains": self.chains(),
                                     "state": {"daily_reset": 0, "weekly_reset": 0,
                                               "last_remaining": None}}))
        self.cfg_path.write_text(json.dumps(cfg))
        e = qa.Engine(self.cfg_path, daemon=BadDaemon([session()]),
                      quota_fn=lambda: self.quota[0], now_fn=lambda: self.now[0])
        e.tick()
        self.assertEqual(self.saved_chain()["state"], "armed")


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


if __name__ == "__main__":
    unittest.main()
