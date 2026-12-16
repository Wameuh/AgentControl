---
name: ac-artifacts
description: Create a Claude artifact (or similar interactive-only deliverable) by delegating to `claude --bg` — the background session gets the full interactive toolset (claude-artifacts MCP) that ACP sessions lack. Use when the user asks for an artifact or anything only available in interactive Claude Code. ACP/print-mode sessions ONLY — never invoke this skill from inside a `claude --bg` session yourself.
argument-hint: "<what artifact to create>"
allowed-tools:
  - exec
---

# ac-artifacts — artifacts via `claude --bg`

ACP sessions (this one included) cannot reach interactive-only Claude
capabilities such as the `claude-artifacts` MCP (guide/publish_version)
or the built-in Artifact tool. The workaround shipped with AgentControl:
delegate the task to a real `claude --bg` background session running the
full interactive entrypoint, then extract the resulting artifact URL
from its transcript.

This is a stopgap until a proper upstream path exists — expect double
token cost (your turn + the bg turn) and no streaming.

**Scope guard — recursion**: the delegated `claude --bg` inherits this
session's environment and can see provisioned skills. Left alone it
could invoke `ac-artifacts` and delegate AGAIN. Defenses applied
below: launch with `--disable-slash-commands` (strips skills/commands
from the bg session — MCP tools are unaffected) AND an explicit "do
not delegate" line in the prompt. If you ever find yourself running
INSIDE a `claude --bg` session, do NOT use this skill — use your
native artifact/easel tools directly.

## Workflow

### 1. Resolve paths, create the scratch dir

Two different locations, do not confuse them:

- **trust file**: `$CLAUDE_CONFIG_DIR/.claude.json` when
  `CLAUDE_CONFIG_DIR` is set, else `~/.claude.json`
- **transcripts dir**: `$CLAUDE_CONFIG_DIR` when set, else
  `~/.claude` (projects live under `<dir>/projects/`)

`CLAUDE_CONFIG_DIR` matters: AgentControl agent profiles can inject it
(multi-account setups) and the bg session inherits it — using `~`
blindly writes consent into the wrong account and the transcript
lookup fails. (Verified on 2.1.348: with `CLAUDE_CONFIG_DIR` set, the
CLI reads/writes `<dir>/.claude.json`; without it, `~/.claude.json`.)

Then create the sandbox the bg session will live in — BEFORE any
consent step, so the trust request names the right directory. State is
**per session**, never a fixed `/tmp` name: AgentControl runs several
agents in parallel under the same account and a shared state file
would let one invocation clobber another's scratch:

```bash
SID="${AGENTCONTROL_SESSION:-ac-manual}"   # always set inside AC sessions
STATE="/tmp/ac-artifacts-state-$SID"
# absolute template: ignores $TMPDIR so the /tmp prefix below always holds
SCRATCH="$(mktemp -d /tmp/ac-artifacts-XXXXXX)"
printf '%s' "$SCRATCH" > "$STATE"
mkdir -p "$SCRATCH/inputs"
# copy the input files the artifact needs INTO the scratch dir:
cp -r <needed files/dirs> "$SCRATCH/inputs/"
```

Every later step starts with `SCRATCH="$(cat "$STATE")"` — and MUST
validate before trusting it:

```bash
SCRATCH="$(cat "$STATE")"
case "$SCRATCH" in
  /tmp/ac-artifacts-*) [ -d "$SCRATCH" ] || { echo "bad scratch: $SCRATCH"; exit 1; } ;;
  *) echo "state file does not point at an ac-artifacts scratch"; exit 1 ;;
esac
```

Outside AgentControl `$AGENTCONTROL_SESSION` is unset — export a fixed
`AGENTCONTROL_SESSION=<run-id>` yourself first or the state file name
will drift between tool calls. NEVER re-run `mktemp`: a second scratch
would be untrusted, empty of your copied inputs, and missed by
cleanup.

Running the bg inside a dedicated scratch dir — NOT the user's repo —
is what contains it: Claude Code isolates file writes into
`.claude/worktrees/` inside repos, nudges the agent to preserve them
(commit/push), and uncommitted leftovers make `claude rm` refuse
cleanup. In an empty scratch dir none of that applies.

### 2. Determine the trust keys — scratch ONLY by default

`claude --bg` refuses untrusted workspaces:

```
Workspace not trusted. Run `claude` in <dir> once and accept the trust
prompt, then retry.
```

The check applies to the directory the bg session STARTS in — i.e.
`$SCRATCH`. With inputs copied in (the default), NOTHING else needs to
be trusted: the session cwd is never touched by the bg session, and an
`--add-dir` is not used at all.

The trust flag is `projects[<key>].hasTrustDialogAccepted` inside
`$CLAUDE_JSON`; for a non-repo directory the key is the directory path
itself → **the only key needed is `"$SCRATCH"`**.

Do NOT pre-trust the session cwd or repo roots: that would durably
mark the user's repo trusted (activating its `permissions.allow`,
hooks, MCP config for FUTURE sessions) for no benefit — the whole
point of the scratch dir is containment. The single exception is the
`--add-dir` fallback below, which DOES require its target to be
trusted.

### 3. Consent — ASK THE USER FIRST

**Writing the trust flag reproduces a security consent on the user's
behalf**: it tells Claude Code a directory is trusted. Here the
directory is `$SCRATCH` — an empty temp dir you just created, so the
real-world risk is minimal, but the write still happens in the user's
Claude config. Before writing you MUST:

1. Check whether `$SCRATCH` is already trusted (it never is — fresh
   dir — but run the check anyway for correctness):

   ```python
   import json, os, sys
   cj = os.environ.get('CLAUDE_CONFIG_DIR')
   cj = os.path.join(cj, '.claude.json') if cj else \
        os.path.expanduser('~/.claude.json')
   try:
       d = json.load(open(cj))
   except FileNotFoundError:
       d = {}                      # absent → nothing trusted yet
   except (OSError, json.JSONDecodeError) as e:
       sys.exit(f'refusing to touch unreadable/corrupt {cj}: {e} — '
                'repair or restore a backup first')
   projs = d.get('projects', {})
   for k in sys.stdin.read().splitlines():
       if k:
           print(repr(k), projs.get(k, {}).get('hasTrustDialogAccepted'))
   ```

   Save the snippet once as `"$SCRATCH/ac_trust_check.py"` (inside the
   per-run scratch — no fixed `/tmp` name to collide), then feed keys
   on stdin — one per line, spaces preserved:

   ```bash
   STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
   SCRATCH="$(cat "$STATE")"
   printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust_check.py"
   ```

   (`True` → skip to step 4. Anything else → untrusted.) A corrupt
   file is a STOP, not an overwrite case.

2. **Ask the user explicitly**: "`claude --bg` needs a trusted working
   directory; I will mark the empty temp dir `$SCRATCH` as trusted in
   `<trust file>` (same flag the interactive dialog writes). OK?" —
   proceed only on a clear yes. If declined: they can run `claude`
   once interactively inside `$SCRATCH` and accept the prompt, or you
   stop and report.

3. With consent, write the flag atomically — same pattern: save the
   snippet as `"$SCRATCH/ac_trust_write.py"`, keys on stdin:

   ```bash
   STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
   SCRATCH="$(cat "$STATE")"
   printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust_write.py"
   ```

   ```python
   import json, os, sys, tempfile
   cj = os.environ.get('CLAUDE_CONFIG_DIR')
   cj = os.path.join(cj, '.claude.json') if cj else \
        os.path.expanduser('~/.claude.json')
   try:
       d = json.load(open(cj))
   except FileNotFoundError:
       d = {}                          # absent → fresh init is fine
   except (OSError, json.JSONDecodeError) as e:
       sys.exit(f'refusing to overwrite {cj}: unreadable/corrupt ({e}) — '
                'restore a backup or repair it first')
   projs = d.setdefault('projects', {})
   for k in sys.stdin.read().splitlines():
       if k:
           projs.setdefault(k, {})['hasTrustDialogAccepted'] = True
   os.makedirs(os.path.dirname(cj), exist_ok=True)
   fd, tmp = tempfile.mkstemp(dir=os.path.dirname(cj))
   with os.fdopen(fd, 'w') as f:
       json.dump(d, f)
   os.replace(tmp, cj)
   ```

- The tmp+rename avoids a torn file but does NOT protect against lost
  updates: other `claude` processes rewrite the file on exit. Keep the
  read-modify-write tight.
- The trust entry for `$SCRATCH` is **persistent**: after cleanup it
  points at a deleted directory — harmless dead weight. If you want it
  gone, remove `projects["$SCRATCH"]` with the same atomic pattern
  after `claude rm` (optional; another small lost-update window).
- If the file is not writable, the interactive-trust fallback is the
  only path — report it and stop.

### 4. Compose a self-contained prompt

The background session starts with **zero** of this conversation's
context AND cannot see the session cwd (no `--add-dir` by default).
Put EVERYTHING it needs in the prompt:

- the full task description, audience, tone, content to include
- the scratch paths of the copied inputs (`$SCRATCH/inputs/…`)
- the expected deliverable: "publish a Claude artifact and reply with
  its URL"
- repo-safety rules, verbatim or close: "Your working directory is a
  scratch dir. Write any source files ONLY there. Do NOT create,
  modify, commit, or push anything in any repository."
- the anti-recursion guard: "You are a one-shot background worker. Do
  NOT invoke any skill named ac-artifacts, do NOT start another
  `claude`/`claude --bg` process, and do NOT ask questions — use your
  native artifact/easel tools directly."

For long prompts, write the prompt to a temp file and pass it via
`"$(cat /path/to/prompt.txt)"` — inline quoting of multi-line prompts
breaks easily.

### 5. Launch

```bash
STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
SCRATCH="$(cat "$STATE")"
# validate before use (see step 1): must match /tmp/ac-artifacts-* and exist
(cd "$SCRATCH" && claude --bg --disable-slash-commands \
    --settings '{"env":{"CLAUDE_CODE_ARTIFACT_AUTO_OPEN":"0"}}' \
    "<self-contained prompt>")
```

- `(cd …)` subshell keeps YOUR shell out of the dir step 8 deletes.
- `--settings '{"env":{…}}'` is the documented way to set env for the
  bg session — an inline `VAR=0 claude …` prefix is NOT reliable here
  (bg sessions are hosted by a long-lived supervisor and may not
  inherit the launching shell's env). It prevents the CLI from popping
  a browser on the daemon host when the artifact publishes; harmless
  if the var is unknown to older CLIs.
- `--disable-slash-commands` strips skills/commands from the bg
  session — including a provisioned copy of THIS skill — so it cannot
  recursively delegate. MCP tools (claude-artifacts) and built-ins are
  unaffected.
- Parse the short id from the `backgrounded · <id>` line (e.g.
  `072a83e5`). If the output says `Workspace not trusted`, do step 3
  (with consent) and retry **once**.
- Optional flags pass through when needed: `--permission-mode`,
  `--model`. Prefer the narrowest grant — a bg session cannot answer
  permission prompts. Ask the user before `bypassPermissions`.

**`--add-dir` fallback** (inputs too large to copy): it grants READ
*AND* WRITE on the target — NOT read-only — and the target must be
trusted. If you use it: compute the session cwd's trust keys like the
CLI does (cwd + `git rev-parse --show-toplevel` + main checkout root
via `git rev-parse --path-format=absolute --git-common-dir`, dedup;
spaces in paths → compute in Python, feed keys on stdin), get consent
for THOSE keys too, and put the prompt BEFORE the flag — `--add-dir`
is variadic and swallows trailing args (verified on 2.1.348). Say
explicitly to the user that the bg session gains write access to the
session cwd.

### 6. Poll with a bounded timeout

```bash
claude agents --json --all
```

`--all` is REQUIRED: finished background sessions reach a terminal
`state` and disappear from the default listing. Match by short `id`
(exact match — ids can prefix-collide).

Verified on Claude Code **2.1.348** — research-preview surface, flags
and states evolve fast. If `agents --json --all` errors or the fields
below are absent, stop and report the CLI is too old/different.

**Startup grace**: a fresh session takes a moment to appear in `--all`
and `sessionId` lands "when set". For the first ~60 s keep polling
while the row or its `sessionId` is missing; only AFTER you captured
`sessionId` once does "absent from `--all`" count as terminal.

`state` is authoritative; `status`/`waitingFor` only refine it (a
`working` session can momentarily report `idle`):

- `state: working` → keep polling.
- `state: done`, `stopped`, `failed` → turn over, go to step 7.
  `failed` is terminal: the transcript carries the real error.
- `state: blocked` → alive but stuck (quota, permission it cannot
  get, waiting on input). Go to step 7 and let the transcript decide;
  report stalls honestly. `status: waiting` / `waitingFor` says what
  it waits on — relay that.

Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop.

### 7. Extract the result

The full session UUID is the entry's `sessionId`. Find the transcript
by filename — do NOT hand-derive the project slug (sanitization is
more than `/`→`-`; dots are dropped too):

```bash
find "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/projects" -name "<sessionId>.jsonl"
```

(Recompute the config dir inline — shell vars do not survive between
tool calls; `${CLAUDE_CONFIG_DIR:-$HOME/.claude}` is the same rule as
step 1.)

Each line is JSON; assistant `text` blocks and tool calls are in
`message.content`. The deliverable depends on the task:

- **Artifact**: grep for the published URL — TWO forms exist in the
  wild (`claude-artifacts` connector → `claude.ai/artifact/<id>`,
  built-in Artifact tool → `claude.ai/code/artifact/<uuid>`):

  ```bash
  grep -oE 'https://claude\.ai/(code/)?artifact/[A-Za-z0-9_-]+' <transcript> | tail -1
  ```

  Several URLs → prefer the one in the LAST assistant message.
- **Other interactive-only capability** (easel, canvas…): collect
  every URL produced plus the last assistant text — it states the
  outcome, link, or failure reason.

Always read the last assistant message: it is the authoritative
summary.

### 8. Cleanup — ALWAYS, even on failure

```bash
STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
SCRATCH="$(cat "$STATE" 2>/dev/null)"
# bg cleanup is UNCONDITIONAL — it must run even if the scratch state
# is gone or invalid:
claude stop <id>          # only if still listed active — ignore errors
claude rm <id>            # always attempt; the transcript survives
# scratch removal is the ONLY part gated on validation:
case "$SCRATCH" in
  /tmp/ac-artifacts-*) [ -d "$SCRATCH" ] && rm -rf "$SCRATCH" ;;
esac
rm -f "$STATE"
```

Because the bg ran contained in the scratch dir, `rm` should succeed
silently. **Still check its output**: `claude rm` can REFUSE on
uncommitted/unpushed work in an isolated worktree (possible only if
the `--add-dir` fallback was used). If it refuses, report the session
id honestly and let the user decide — never delete work blindly.
Verify with `claude agents --json --all` that nothing is left under
your id.

## Failure handling

- **Trust refused/declined**: report plainly and stop — no retry loop,
  no flag write without consent.
- **Corrupt/unreadable trust file**: STOP and tell the user to repair
  or restore a backup — never overwrite it with a fresh `{}`.
- **Timeout**: stop+rm, report the budget was exceeded and include
  whatever the transcript shows.
- **No artifact URL**: report the last assistant message verbatim.
- **Quota/limits**: the bg shares the account's limits — a "weekly
  limit" style transcript message is the honest answer.

## Cost & privacy notes

- Two full agent turns per request — say so when the task is
  expensive.
- Artifacts are **private** (`claude.ai/artifact/<id>` /
  `claude.ai/code/artifact/<uuid>`) by default — the link only works
  for the account owner. Mention this when handing it over.
