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

**Scope guard — recursion**: a `claude --bg` session is hosted by the
long-lived background supervisor and sees the skills provisioned on
disk — it could invoke `ac-artifacts` and delegate AGAIN (exact env
inheritance from the launching shell is NOT guaranteed; what it
reliably sees is the on-disk skill set). Defenses applied
below: launch with `--disable-slash-commands` (strips skills/commands
from the bg session — MCP tools are unaffected) AND an explicit "do
not delegate" line in the prompt. If you ever find yourself running
INSIDE a `claude --bg` session, do NOT use this skill — use your
native artifact/easel tools directly.

## Workflow

### 1. Resolve paths, create the scratch dir

Two different locations, do not confuse them:

- **trust file**: TWO candidates, resolved in this order (verified on
  2.1.348 in both directions):
  1. **legacy**: `<config dir>/.config.json` where the config dir is
     `${CLAUDE_CONFIG_DIR:-$HOME/.claude}` — i.e. `~/.claude/.config.json`
     by default. When present it takes PRECEDENCE over the modern file
     (a `false` there beats a `true` in `.claude.json` — writing only
     `.claude.json` would leave `--bg` refused).
  2. **modern**: `${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json` — note the
     base differs: `$CLAUDE_CONFIG_DIR` itself when set, else `$HOME`
     (NOT `~/.claude`).
- **transcripts dir**: `${CLAUDE_CONFIG_DIR:-$HOME/.claude}` —
  projects live under `<dir>/projects/`.

`CLAUDE_CONFIG_DIR` matters: it selects which supervisor/account the
bg session joins (AgentControl agent profiles can inject it for
multi-account setups), and the bg reads trust/transcripts from that
config dir — using `~` blindly writes consent into the wrong account
and the transcript lookup fails. Do NOT assume other env vars propagate
to the bg — pass one-off variables via `--settings '{"env":{…}}'`.

Then create the sandbox the bg session will live in — BEFORE any
consent step, so the trust request names the right directory. State is
**per invocation**, never a fixed `/tmp` name: AgentControl runs
several agents — and several artifact requests — in parallel under the
same account, and a shared state file would let one run clobber
another's scratch:

```bash
SID="${AGENTCONTROL_SESSION:-ac-manual}"   # always set inside AC sessions
# absolute template: ignores $TMPDIR; canonicalize with pwd -P because
# /tmp may be a symlink (macOS /tmp -> /private/tmp) and the trust key
# must match the physical cwd Claude sees:
SCRATCH_RAW="$(mktemp -d /tmp/ac-artifacts-XXXXXX)"
SCRATCH="$(cd "$SCRATCH_RAW" && pwd -P)"
# state file is PER-INVOCATION (suffix = scratch basename): two parallel
# artifact requests in the same session must not clobber each other
STATE="/tmp/ac-artifacts-state-$SID-$(basename "$SCRATCH")"
printf '%s' "$SCRATCH" > "$STATE"
touch "$SCRATCH/.ac-artifacts-run"   # sentinel: proves later that $SCRATCH is ours
mkdir -p "$SCRATCH/inputs"
# copy the input files the artifact needs INTO the scratch dir:
cp -r <needed files/dirs> "$SCRATCH/inputs/"
echo "STATE=$STATE"
echo "SCRATCH=$SCRATCH"
```

**Bind this run by LITERAL paths — never rediscover.** The two `echo`
lines above are this run's identity: copy the `STATE=` value verbatim
into EVERY later snippet (like the bg `<id>`). Two artifact requests
can overlap in one session and a `ls -t`/glob "newest" pick would bind
the first run to the second run's scratch — trust writes, launches and
cleanup would all cross. Each snippet below therefore starts with the
literal `STATE=` line; `SCRATCH` is always re-read from that file and
guarded by the `.ac-artifacts-run` sentinel (the sentinel — not the
directory name — is what proves the dir is ours, whatever TMPDIR or
canonicalization surprises occur).

Template for every later step:

```bash
STATE="<paste the literal STATE=… printed at step 1 for THIS run>"
SCRATCH="$(cat "$STATE")"
[ -f "$SCRATCH/.ac-artifacts-run" ] || { echo "scratch state invalid"; exit 1; }
```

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
# ac_trust.py check|write|clean — trust keys on stdin, one per line.
import json, os, sys, tempfile, time, shutil

mode = sys.argv[1]
keys = [k for k in sys.stdin.read().splitlines() if k]

# Config layout (verified on CLI 2.1.348, both directions):
#   config dir  = $CLAUDE_CONFIG_DIR or ~/.claude
#   legacy file = <config dir>/.config.json      (PRIME quand present)
#   modern file = ($CLAUDE_CONFIG_DIR or ~)/.claude.json
cd_env = os.environ.get('CLAUDE_CONFIG_DIR')
config_dir = cd_env or os.path.expanduser('~/.claude')
modern_dir = cd_env or os.path.expanduser('~')
legacy = os.path.join(config_dir, '.config.json')
modern = os.path.join(modern_dir, '.claude.json')
cj = legacy if os.path.exists(legacy) else modern
# canonicalize: ~/.claude.json is often a symlink (dotfiles/Nix/home-
# manager). proper-lockfile resolves the real path before deriving
# <file>.lock, and os.replace on a symlink would replace the LINK with
# a regular file — so lock/backup/temp/rename all use the real target.
cj = os.path.realpath(cj)
lockdir = cj + '.lock'   # proper-lockfile: <file>.lock is a DIRECTORY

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
if mode == 'clean' and not os.path.exists(cj):
    print('no trust file — nothing to clean')
    sys.exit(0)

# write/clean: mkdir-based lock — the SAME protocol the CLI uses
# (proper-lockfile creates <file>.lock as a directory and rmdir's it).
# NEVER leave a regular file at <file>.lock: the CLI's mkdir would fail
# forever and every later config write would break. If a crashed run
# left the DIR behind this aborts after ~10 s — remove it manually with
# `rmdir <file>.lock` once you are sure no claude process is writing.
os.makedirs(os.path.dirname(cj), exist_ok=True)
deadline = time.time() + 10
while True:
    try:
        os.mkdir(lockdir)
        break
    except FileExistsError:
        if time.time() > deadline:
            sys.exit(f'stop: {lockdir} held — another claude process '
                     'is writing config; retry in a moment')
        time.sleep(0.5)
    except OSError as e:
        sys.exit(f'stop: cannot create {lockdir}: {e}')
try:
    d = load()                      # fresh read under the lock
    projs = d.setdefault('projects', {})
    if mode == 'clean':
        n = sum(projs.pop(k, None) is not None for k in keys)
    else:
        for k in keys:
            projs.setdefault(k, {})['hasTrustDialogAccepted'] = True
        n = len(keys)
    if os.path.exists(cj):
        shutil.copy2(cj, cj + '.ac-artifacts-bak')
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(cj))
    with os.fdopen(fd, 'w') as f:
        json.dump(d, f)
    os.replace(tmp, cj)
finally:
    try:
        os.rmdir(lockdir)
    except OSError as e:
        print(f'warn: could not remove {lockdir}: {e}', file=sys.stderr)
print(f'{mode}: {n} key(s) updated in {cj}')
   ```

   Save it as `"$SCRATCH/ac_trust.py"`.

2. Check current state (fresh scratch is never trusted, but run it —
   it also surfaces a corrupt config file, which is a STOP):

   ```bash
   STATE="<literal STATE=… from step 1>"
   SCRATCH="$(cat "$STATE")"
   [ -f "$SCRATCH/.ac-artifacts-run" ] || { echo "scratch state invalid"; exit 1; }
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
   STATE="<literal STATE=… from step 1>"
   SCRATCH="$(cat "$STATE")"
   [ -f "$SCRATCH/.ac-artifacts-run" ] || { echo "scratch state invalid"; exit 1; }
   printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust.py" write
   ```

- The `mkdir`/`rmdir` lock dir is the same mechanism the CLI's
  `saveConfigWithLock` uses (proper-lockfile): mutual exclusion works
  both ways and no stray regular file is ever left at `<config>.lock`.
  Re-read-under-lock + tmp/rename + `.ac-artifacts-bak` backup remain
  best-effort — the internal lock is not a public protocol, hence the
  explicit consent wording above and the post-write verification (the
  `--bg` retry in step 5 proves the flag landed). If the lock dir
  cannot be created or is held >10 s, the write aborts — report it.
- The trust entry for `$SCRATCH` is **persistent**: after cleanup it
  points at a deleted directory — harmless dead weight that accumulates
  per run. Optional hygiene once `claude rm` succeeded:
  `printf '%s\n' "$SCRATCH" | python3 "$SCRATCH/ac_trust.py" clean`
  (helper is inside the scratch — run it BEFORE deleting the scratch,
  or re-create the helper path first).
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
STATE="<literal STATE=… from step 1>"
SCRATCH="$(cat "$STATE")"
[ -f "$SCRATCH/.ac-artifacts-run" ] || { echo "scratch state invalid"; exit 1; }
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
  permission prompts. Ask the user before `bypassPermissions`. If the
  account runs Manual permission mode, the bg's first
  Write/publish call may stall waiting for input — say so upfront or
  pass `--permission-mode acceptEdits`/`auto` with consent.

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
STATE="<literal STATE=… from step 1>"
SCRATCH="$(cat "$STATE")"
# --cwd filters to sessions started under the scratch dir (its
# canonical path — the bg was launched there):
claude agents --json --all --cwd "$SCRATCH"
```

`--all` is REQUIRED: finished background sessions reach a terminal
`state` and disappear from the default listing. `--cwd` narrows the
listing to YOUR scratch dir so parallel runs don't cross-match. Match
by short `id` (exact match — ids can prefix-collide).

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
  `failed` is terminal: the transcript carries the real error. `state`
  and `status` are independent axes — before extracting, re-read the
  entry once and prefer a stable terminal read (no `status: busy`)
  over a single snapshot.
- `state: blocked` → alive but stuck (quota, permission it cannot
  get, waiting on input). Go to step 7 and let the transcript decide;
  report stalls honestly. `status: waiting` / `waitingFor` says what
  it waits on — relay that.

Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop. On
AgentControl sessions you may delegate the wait to the `ac-wait`
skill/waiter instead of sleeping in-turn; outside AC, plain `sleep`
between polls is fine.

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
STATE="<literal STATE=… from step 1>"
SCRATCH="$(cat "$STATE" 2>/dev/null)"
# bg cleanup is UNCONDITIONAL — it must run even if the scratch state
# is gone or invalid:
claude stop <id>          # only if still listed active — ignore errors
claude rm <id>            # always attempt; the transcript survives
# scratch removal is gated on the sentinel — proof the dir is ours:
if [ -n "$SCRATCH" ] && [ -f "$SCRATCH/.ac-artifacts-run" ]; then
  rm -rf "$SCRATCH"
fi
rm -f "$STATE"
```

If the literal `STATE=` path was lost before cleanup, do NOT go
hunting with `ls -t`/globs — with parallel runs that could delete
another run's live scratch. The bg session is still stopped/removed
(the `<id>` is the binding that matters); report the orphaned scratch
path so the user can remove it by hand.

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
