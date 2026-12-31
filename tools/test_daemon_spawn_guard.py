#!/usr/bin/env python3
"""Tests for `.devin/hooks/daemon-spawn-guard.py` (stdlib unittest)."""
import importlib.util
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HOOK_PATH = ROOT / ".devin" / "hooks" / "daemon-spawn-guard.py"


def load_hook():
    spec = importlib.util.spec_from_file_location("daemon_spawn_guard", HOOK_PATH)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


class DetectionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.hook = load_hook()
        cls.home = os.path.expanduser("~")

    def violation(self, command):
        return self.hook.violation(
            command,
            env={"HOME": self.home, "AGENTCONTROL_HOME": f"{self.home}/.agentcontrol"},
        )

    def assert_blocked(self, command, needle):
        found = self.violation(command)
        self.assertIsNotNone(found, f"expected block: {command}")
        self.assertIn(needle, found, f"{needle!r} missing in {found!r}")

    def assert_allowed(self, command):
        found = self.violation(command)
        self.assertIsNone(found, f"unexpected block for {command}: {found}")

    def test_plain_daemon_invocation_is_blocked_as_foreground(self):
        self.assert_blocked("agentcontrol-daemon", "foreground")
        self.assert_blocked("/opt/agentcontrol/bin/agentcontrol-daemon", "foreground")

    def test_isolated_home_does_not_make_foreground_spawn_safe(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test agentcontrol-daemon",
            "foreground",
        )

    def test_detached_spawn_requires_isolated_home(self):
        self.assert_blocked("setsid agentcontrol-daemon >log 2>&1 &", "AGENTCONTROL_HOME")
        self.assert_blocked(
            "AGENTCONTROL_HOME=$HOME/.agentcontrol setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=$HOME/.agentcontrol/test setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )

    def test_comment_ampersand_is_not_detachment(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon "
            ">log 2>&1 # & arrière-plan",
            "foreground",
        )
        self.assert_allowed("echo agentcontrol-daemon # simple commentaire")

    def test_env_double_dash_and_shell_option_values_do_not_hide_payload(self):
        self.assert_blocked("env -- agentcontrol-daemon", "foreground")
        self.assert_blocked("bash -o pipefail -c 'agentcontrol-daemon'", "foreground")
        self.assert_blocked("bash -O nullglob -c 'agentcontrol-daemon'", "foreground")

    def test_help_is_blocked_even_detached_and_isolated(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test agentcontrol-daemon --help",
            "--help",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon -h >log 2>&1 &",
            "--help",
        )

    def test_nested_shell_payload_is_scanned(self):
        self.assert_blocked("bash -c 'agentcontrol-daemon'", "foreground")
        self.assert_blocked(
            "sh -c 'setsid agentcontrol-daemon >log 2>&1 &'",
            "AGENTCONTROL_HOME",
        )
        self.assert_allowed(
            "sh -c 'AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon >log 2>&1 &'"
        )

    def test_broad_process_kill_patterns_are_blocked(self):
        self.assert_blocked("pkill -f agentcontrol-daemon", "pkill")
        self.assert_blocked("pkill devin", "pkill")
        self.assert_blocked("pkill -f 'daemon|devin'", "pkill")
        self.assert_blocked("killall claude", "killall")

    def test_unverifiable_dynamic_home_is_blocked(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=$AC_TMP_DIR setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )

    def test_relative_home_is_not_statically_verifiable(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=ac-test setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            "cd \"$HOME/.agentcontrol\"; AGENTCONTROL_HOME=ac-test "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )

    def test_mktemp_recognition_only_accepts_simple_safe_forms(self):
        self.assert_allowed(
            "AGENTCONTROL_HOME=$(mktemp --directory) "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=$(mktemp -d /tmp/ac-daemon.XXXXXX) "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=$(mktemp -d foo.XXXXXX) "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=$(mktemp -d >/dev/null; printf '%s/.%s' \"$HOME\" agentcontrol) "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            "export TMPDIR=\"$HOME/.agentcontrol\"; "
            "AGENTCONTROL_HOME=$(mktemp -d) "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            f"export TMPDIR={self.home}/.agentcontrol; "
            "AGENTCONTROL_HOME=$(mktemp -d) "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_allowed(
            "export TMPDIR=/var/tmp; AGENTCONTROL_HOME=$(mktemp -d) "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_setsid_or_nohup_without_background_still_blocks_foreground(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon",
            "foreground",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test nohup agentcontrol-daemon",
            "foreground",
        )

    def test_detached_isolated_spawns_are_allowed(self):
        self.assert_allowed(
            "AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon >log 2>&1 &"
        )
        self.assert_allowed("AGENTCONTROL_HOME=/tmp/ac-test nohup agentcontrol-daemon &")
        self.assert_allowed(
            "AGENTCONTROL_HOME=$(mktemp -d) setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_shell_variable_and_exported_home_are_understood(self):
        self.assert_allowed(
            "tmp=$(mktemp -d); AGENTCONTROL_HOME=\"$tmp\" "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )
        self.assert_allowed(
            "export AGENTCONTROL_HOME=/tmp/ac-test; "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )
        self.assert_allowed(
            "AGENTCONTROL_HOME=/tmp/ac-test; export AGENTCONTROL_HOME; "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_assignment_and_export_values_are_frozen_at_assignment_time(self):
        self.assert_blocked(
            "tmp=\"$HOME/.agentcontrol\"; export AGENTCONTROL_HOME=\"$tmp\"; "
            "tmp=/tmp/ac-test; setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_allowed(
            "tmp=\"$HOME/.agentcontrol\"; export tmp; tmp=/tmp/ac-test; "
            "sh -c 'AGENTCONTROL_HOME=\"$tmp\" setsid agentcontrol-daemon >log 2>&1 &'"
        )
        self.assert_blocked(
            "tmp=/tmp/ac-test; export tmp; tmp=\"$HOME/.agentcontrol\"; "
            "sh -c 'AGENTCONTROL_HOME=\"$tmp\" setsid agentcontrol-daemon >log 2>&1 &'",
            "AGENTCONTROL_HOME",
        )

    def test_single_quoted_variables_and_tilde_stay_literal(self):
        self.assert_blocked(
            "tmp=/tmp/ac-test; AGENTCONTROL_HOME='$tmp' "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME='~/ac-test' "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_allowed(
            "tmp=/tmp/ac-test; AGENTCONTROL_HOME=\"$tmp\" "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_nested_shell_does_not_inherit_unexported_shell_variables(self):
        self.assert_blocked(
            "tmp=/tmp/ac-test; "
            "sh -c 'AGENTCONTROL_HOME=\"$tmp\" setsid agentcontrol-daemon >log 2>&1 &'",
            "non vérifiable",
        )
        self.assert_allowed(
            "tmp=/tmp/ac-test; export tmp; "
            "sh -c 'AGENTCONTROL_HOME=\"$tmp\" setsid agentcontrol-daemon >log 2>&1 &'"
        )
        self.assert_allowed(
            "tmp=/tmp/ac-test; "
            "eval 'AGENTCONTROL_HOME=\"$tmp\" setsid agentcontrol-daemon >log 2>&1 &'"
        )

    def test_mktemp_tmpdir_is_frozen_at_substitution_time(self):
        self.assert_blocked(
            "export TMPDIR=\"$HOME/.agentcontrol\"; home=$(mktemp -d); "
            "export TMPDIR=/tmp; AGENTCONTROL_HOME=\"$home\" "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "non vérifiable",
        )
        self.assert_allowed(
            "export TMPDIR=/tmp; home=$(mktemp -d); "
            "export TMPDIR=\"$HOME/.agentcontrol\"; AGENTCONTROL_HOME=\"$home\" "
            "setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_control_flow_env_mutations_are_not_proof(self):
        forbidden = f"{self.home}/.agentcontrol"
        self.assert_blocked(
            f"export AGENTCONTROL_HOME={forbidden}; "
            "if false; then export AGENTCONTROL_HOME=/tmp/ac-test; fi; "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_blocked(
            f"export AGENTCONTROL_HOME={forbidden}; "
            "false && export AGENTCONTROL_HOME=/tmp/ac-test; "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_blocked(
            f"export AGENTCONTROL_HOME={forbidden}; "
            "(export AGENTCONTROL_HOME=/tmp/ac-test); "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_allowed(
            "if true; then echo ok; fi; "
            "AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_assignment_scoped_to_another_command_does_not_isolate_daemon(self):
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test cd /tmp; "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )
        self.assert_blocked(
            "AGENTCONTROL_HOME=/tmp/ac-test; "
            "setsid agentcontrol-daemon >log 2>&1 &",
            "AGENTCONTROL_HOME",
        )

    def test_command_substitutions_are_scanned_for_side_effects(self):
        self.assert_blocked("x=$(agentcontrol-daemon)", "foreground")
        self.assert_blocked("x=`agentcontrol-daemon`", "foreground")

    def test_env_wrapper_assignment_is_understood(self):
        self.assert_allowed(
            "env AGENTCONTROL_HOME=/tmp/ac-test setsid agentcontrol-daemon >log 2>&1 &"
        )

    def test_mcp_stdio_subcommand_is_not_a_daemon_spawn(self):
        self.assert_allowed("agentcontrol-daemon mcp-serve")
        self.assert_allowed("/opt/agentcontrol/bin/agentcontrol-daemon mcp-serve")

    def test_cargo_run_of_daemon_is_policy_checked(self):
        self.assert_blocked("cargo run -p agentcontrol-daemon", "foreground")
        self.assert_blocked("cargo run --package agentcontrol-daemon", "foreground")
        self.assert_blocked("cargo +stable run --package=agentcontrol-daemon", "foreground")
        self.assert_blocked("cargo --locked run --package=agentcontrol-daemon", "foreground")
        self.assert_blocked("cargo --color never run --package=agentcontrol-daemon", "foreground")
        self.assert_blocked("cargo -Zunstable-options run --package=agentcontrol-daemon", "foreground")
        self.assert_blocked(
            "cargo run --bin agentcontrol-daemon -- --help",
            "--help",
        )
        self.assert_allowed("cargo run -p agentcontrol-daemon --help")
        self.assert_allowed("cargo run -p acctl")
        self.assert_allowed("cargo test --workspace")
        self.assert_allowed(
            "AGENTCONTROL_HOME=/tmp/ac-test "
            "cargo run -p agentcontrol-daemon >log 2>&1 &"
        )

    def test_legitimate_readonly_and_test_commands_are_allowed(self):
        self.assert_allowed("cargo test --workspace")
        self.assert_allowed("grep -R agentcontrol-daemon crates")
        self.assert_allowed("echo agentcontrol-daemon")
        self.assert_allowed("acctl status")
        self.assert_allowed("kill 12345")
        self.assert_allowed("kill $(cat /tmp/daemon.pid)")
        self.assert_allowed("pkill -F /tmp/daemon-pids")


class WiringTests(unittest.TestCase):
    def test_devin_hooks_config_wires_exec_and_write_to_process(self):
        cfg = json.loads((ROOT / ".devin" / "hooks.v1.json").read_text())
        entries = cfg["PreToolUse"]
        hit = [
            e for e in entries
            if any("daemon-spawn-guard.py" in h.get("command", "")
                   for h in e.get("hooks", []))
        ]
        self.assertEqual(len(hit), 1)
        self.assertIn("exec", hit[0]["matcher"])
        self.assertIn("write_to_process", hit[0]["matcher"])

    def test_claude_project_settings_wire_bash(self):
        cfg = json.loads((ROOT / ".claude" / "settings.json").read_text())
        entries = cfg["hooks"]["PreToolUse"]
        hit = [
            e for e in entries
            if any("daemon-spawn-guard.py" in h.get("command", "")
                   for h in e.get("hooks", []))
        ]
        self.assertEqual(len(hit), 1)
        self.assertIn("Bash", hit[0]["matcher"])

    def run_wired_command(self, command, project_var, tool_name):
        payload = json.dumps({
            "hook_event_name": "PreToolUse",
            "tool_name": tool_name,
            "tool_input": {"command": "agentcontrol-daemon"},
        })
        env = dict(os.environ)
        env[project_var] = str(ROOT)
        return subprocess.run(
            command,
            input=payload,
            capture_output=True,
            text=True,
            shell=True,
            cwd=ROOT,
            env=env,
            timeout=5,
        )

    def test_devin_wired_command_resolves_and_blocks(self):
        cfg = json.loads((ROOT / ".devin" / "hooks.v1.json").read_text())
        entry = next(
            e for e in cfg["PreToolUse"]
            if any("daemon-spawn-guard.py" in h.get("command", "")
                   for h in e.get("hooks", []))
        )
        command = entry["hooks"][0]["command"]
        proc = self.run_wired_command(command, "DEVIN_PROJECT_DIR", "exec")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(proc.stdout)["decision"], "block")

    def test_claude_wired_command_resolves_and_blocks(self):
        cfg = json.loads((ROOT / ".claude" / "settings.json").read_text())
        entry = next(
            e for e in cfg["hooks"]["PreToolUse"]
            if any("daemon-spawn-guard.py" in h.get("command", "")
                   for h in e.get("hooks", []))
        )
        command = entry["hooks"][0]["command"]
        proc = self.run_wired_command(command, "CLAUDE_PROJECT_DIR", "Bash")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertEqual(
            out["hookSpecificOutput"]["permissionDecision"],
            "deny",
        )


class HookIoTests(unittest.TestCase):
    def run_hook(self, payload):
        return subprocess.run(
            [sys.executable, str(HOOK_PATH)],
            input=json.dumps(payload),
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_devin_block_shape(self):
        proc = self.run_hook({
            "hook_event_name": "PreToolUse",
            "tool_name": "exec",
            "tool_input": {"command": "agentcontrol-daemon"},
        })
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        self.assertEqual(out["decision"], "block")
        self.assertIn("foreground", out["reason"])

    def test_claude_block_shape(self):
        proc = self.run_hook({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "agentcontrol-daemon"},
        })
        self.assertEqual(proc.returncode, 0, proc.stderr)
        out = json.loads(proc.stdout)
        specific = out["hookSpecificOutput"]
        self.assertEqual(specific["hookEventName"], "PreToolUse")
        self.assertEqual(specific["permissionDecision"], "deny")
        self.assertIn("foreground", specific["permissionDecisionReason"])

    def test_allowed_command_is_silent(self):
        for tool in ("exec", "Bash"):
            proc = self.run_hook({
                "hook_event_name": "PreToolUse",
                "tool_name": tool,
                "tool_input": {
                    "command": "AGENTCONTROL_HOME=/tmp/ac-test "
                               "setsid agentcontrol-daemon >log 2>&1 &"
                },
            })
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(proc.stdout, "")

    def test_invalid_json_is_inert(self):
        proc = subprocess.run(
            [sys.executable, str(HOOK_PATH)],
            input="not json",
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(proc.stdout, "")


if __name__ == "__main__":
    unittest.main()
