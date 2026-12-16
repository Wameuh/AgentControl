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

- **trust file**: inside the config base dir —
  `${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json`, BUT if a sibling
  `.config.json` exists it takes PRECEDENCE (verified on 2.1.348: a
  `.config.json` with `hasTrustDialogAccepted:false` overrides a
  `.claude.json` with `true` — writing only `.claude.json` would leave
  `--bg` refused). The helper below resolves this for you.
- **transcripts dir**: `${CLAUDE_CONFIG_DIR:-$HOME/.claude}` —
  projects live under `<dir>/projects/`.

`CLAUDE_CONFIG_DIR` matters: AgentControl agent profiles can inject it
(multi-account setups) and the bg session inherits it — using `~`
blindly writes consent into the wrong account and the transcript
lookup fails.

Then create the sandbox the bg session will live in — BEFORE any
consent step, so the trust request names the right directory. State is
**per session**, never a fixed `/tmp` name: AgentControl runs several
agents in parallel under the same account and a shared state file
would let one invocation clobber another's scratch:

```bash
SID="${AGENTCONTROL_SESSION:-ac-manual}"   # always set inside AC sessions
STATE="/tmp/ac-artifacts-state-$SID"
# absolute template: ignores $TMPDIR; canonicalize with pwd -P because
# /tmp may be a symlink (macOS /tmp -> /private/tmp) and the trust key
# must match the physical cwd Claude sees:
SCRATCH_RAW="$(mktemp -d /tmp/ac-artifacts-XXXXXX)"
SCRATCH="$(cd "$SCRATCH_RAW" && pwd -P)"
printf '%s' "$SCRATCH" > "$STATE"
mkdir -p "$SCRATCH/inputs"
# copy the input files the artifact needs INTO the scratch dir:
cp -r <needed files/dirs> "$SCRATCH/inputs/"
```

Every later step starts with `STATE="/tmp/ac-artifacts-state-
${AGENTCONTROL_SESSION:-ac-manual}"` then `SCRATCH="$(cat "$STATE")"`
— and MUST validate before trusting it:

```bash
case "$SCRATCH" in
  */ac-artifacts-*) [ -d "$SCRATCH" ] || { echo "bad scratch: $SCRATCH"; exit 1; } ;;
  *) echo "state file does not point at an ac-artifacts scratch"; exit 1 ;;
esac
```

(`*/ac-artifacts-*`, not `/tmp/…` — the canonical path may live under
`/private/tmp` or another TMPDIR root.) Outside AgentControl
`$AGENTCONTROL_SESSION` is unset — export a fixed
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
the canonical `$SCRATCH`. With inputs copied in (the default), NOTHING
else needs to be trusted: the session cwd is never touched by the bg
session, and an `--add-dir` is not used at all.

The trust flag is `projects[<key>].hasTrustDialogAccepted` inside the
effective config file; for a non-repo directory the key is the
directory path itself → **the only key needed is `"$SCRATCH"`** (the
canonical form — the same string `pwd -P` printed).

Do NOT pre-trust the session cwd or repo roots: that would durably
mark the user's repo trusted (activating its `permissions.allow`,
hooks, MCP config for FUTURE sessions) for no benefit — the whole
point of the scratch dir is containment. The single exception is the
`--add-dir` fallback below, which DOES require its target to be
trusted.

### 3. Consent — ASK THE USER FIRST, then write under the config lock

**Writing the trust flag reproduces a security consent on the user's
behalf**: it tells Claude Code a directory is trusted. Here the
directory is `$SCRATCH` — an empty temp dir you just created, so the
trust risk is minimal, BUT the write still lands in the user's global
Claude config (`.claude.json`/`.config.json`) which holds account
state, MCP servers, preferences. Before writing you MUST:

1. Save ONE helper into the scratch (handles file resolution,
   `.config.json` precedence, locking, backup — do not improvise
   variants):

   ```python
#!/usr/bin/env python3
# ac_trust.py check|write — trust keys on stdin, one per line.
import json, os, sys, tempfile, time, shutil, fcntl

mode = sys.argv[1]
keys = [k for k in sys.stdin.read().splitlines() if k]
base = os.environ.get('CLAUDE_CONFIG_DIR') or os.path.expanduser('~')
# .config.json takes precedence over .claude.json when present
# (verified on CLI 2.1.348 — a FALSE there beats a TRUE here).
cands = [os.path.join(base, '.config.json'),
         os.path.join(base, '.claude.json')]
cj = next((c for c in cands if os.path.exists(c)), cands[1])

def load():
    try:
        return json.load(open(cj))
    except FileNotFoundError:
        return {}
    except (OSError, json.JSONDecodeError) as e:
        sys.exit(f'stop: {cj} unreadable/corrupt ({e}) — '
                 'repair or restore a backup first, never overwrite')

if mode == 'check':
    projs = load().get('projects', {})
    for k in keys:
        print(repr(k), projs.get(k, {}).get('hasTrustDialogAccepted'))
    sys.exit(0)

# write mode: sibling .lock file, same convention the CLI's own
# saveConfigWithLock uses; re-read+merge INSIDE the lock so a
# concurrent claude write is never clobbered by a stale copy.
os.makedirs(os.path.dirname(cj), exist_ok=True)
lf = open(cj + '.lock', 'a+')
deadline = time.time() + 10
while True:
    try:
        fcntl.flock(lf, fcntl.LOCK_EX | fcntl.LOCK_NB)
        break
    except BlockingIOError:
        if time.time() > deadline:
            sys.exit(f'stop: {cj}.lock held by another claude '
                     'process — retry in a moment')
        time.sleep(0.5)
try:
    d = load()                      # fresh read under the lock
    projs = d.setdefault('projects', {})
    for k in keys:
        projs.setdefault(k, {})['hasTrustDialogAccepted'] = True
    if os.path.exists(cj):
        shutil.copy2(cj, cj + '.ac-artifacts-bak')
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(cj))
    with os.fdopen(fd, 'w') as f:
        json.dump(d, f)
    os.replace(tmp, cj)
finally:
    fcntl.flock(lf, fcntl.LOCK_UN)
    lf.close()
print(f'trusted {len(keys)} key(s) in {cj}')
   ```

   Save it as `"$SCRATCH/ac_trust.py"`.

2. Check current state (fresh scratch is never trusted, but run it —
   it also surfaces a corrupt config file, which is a STOP):

   ```bash
   STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
   SCRATCH="$(cat "$STATE")"
   printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust.py" check
   ```

   `True` → skip to step 4. Anything else → untrusted, consent flow.

3. **Ask the user explicitly**, naming BOTH consequences: "`claude
   --bg` needs a trusted working directory; I will mark the empty temp
   dir `$SCRATCH` as trusted in `<resolved trust file>` (same flag the
   interactive dialog writes, under the config lock with a backup).
   This writes to your global Claude config — a concurrent claude
   process could in theory still lose an unrelated write in a tiny
   window. OK?" — proceed only on a clear yes. If declined: they run
   `claude` once interactively inside `$SCRATCH` and accept the trust
   prompt, or you stop and report.

4. With consent, write — keys on stdin, one per line:

   ```bash
   STATE="/tmp/ac-artifacts-state-${AGENTCONTROL_SESSION:-ac-manual}"
   SCRATCH="$(cat "$STATE")"
   printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust.py" write
   ```

- The lock + re-read-under-lock + tmp/rename + `.ac-artifacts-bak`
  backup is best-effort cooperation with the CLI's own
  `saveConfigWithLock`: it eliminates the stale-read clobber for
  well-behaved writers, but the CLI's internal "storage interface"
  lock is not a public protocol — hence the explicit consent wording
  above and the post-write verification (the `--bg` retry in step 5
  proves the flag landed).
- The trust entry for `$SCRATCH` is **persistent**: after cleanup it
  points at a deleted directory — harmless dead weight. Optional
  removal: delete `projects["$SCRATCH"]` with the same locked pattern
  after `claude rm`.
- If the lock cannot be taken or the file is unwritable, the
  interactive-trust fallback is the only path — report it and stop.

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
  `072a83e5`). If the output says `Workspace not trusted`, run the
  step-3 write (with consent) and retry **once**.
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
