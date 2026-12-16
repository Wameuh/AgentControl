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

### 1. Resolve paths and trust keys

Two different locations, do not confuse them:

```bash
# The global state file (trust flags, projects map):
CLAUDE_JSON="${CLAUDE_CONFIG_DIR:+$CLAUDE_CONFIG_DIR/.claude.json}"
CLAUDE_JSON="${CLAUDE_JSON:-$HOME/.claude.json}"
# The per-project data dir (transcripts under projects/):
CLAUDE_HOME="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
```

`CLAUDE_CONFIG_DIR` matters: AgentControl agent profiles can inject it
(multi-account setups) and the bg session inherits it — using `~`
blindly writes consent into the wrong account and the transcript
lookup fails. (Verified on 2.1.348: with `CLAUDE_CONFIG_DIR` set, the
CLI reads/writes `<dir>/.claude.json`; without it, `~/.claude.json`.)

**Trust keys**: `claude --bg` refuses untrusted workspaces:

```
Workspace not trusted. Run `claude` in <dir> once and accept the trust
prompt, then retry.
```

The trust flag is `projects[<key>].hasTrustDialogAccepted` inside
`$CLAUDE_JSON`. The `<key>` is NOT simply the cwd: inside a git repo
the CLI keys on repo-level paths (repo root; for a linked worktree the
docs say the main checkout root — empirically the worktree path itself
is also accepted). Cover every candidate — compute them in Python
(spaces in paths break shell splitting):

```python
import os, subprocess
keys = [os.getcwd()]
try:
    top = subprocess.run(
        ['git', 'rev-parse', '--show-toplevel'],
        capture_output=True, text=True, check=True).stdout.strip()
    keys.append(top)
    common = subprocess.run(
        ['git', '-C', top, 'rev-parse',
         '--path-format=absolute', '--git-common-dir'],
        capture_output=True, text=True, check=True).stdout.strip()
    keys.append(os.path.dirname(common))   # main checkout root
except subprocess.CalledProcessError:
    pass                                    # not a repo → cwd only
print('\n'.join(dict.fromkeys(keys)))
```

Run it from the SESSION cwd. For a non-repo cwd the list is just the
cwd itself.

### 2. Consent — ASK THE USER FIRST

ACP-spawned session cwds never went through the interactive trust
dialog, so most are NOT trusted. **Writing that flag reproduces a
security consent on the user's behalf**: it tells Claude Code the
workspace is trusted (project settings, hooks, MCP servers,
`.claude/` contents all become active). A request to "make an
artifact" is NOT authorization for that.

Before writing anything you MUST:

1. Check whether the relevant keys are already trusted:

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
   for k in sys.argv[1:]:
       print(k, projs.get(k, {}).get('hasTrustDialogAccepted'))
   ```

   Run it with each candidate key (one per line, spaces preserved).
   All `True` → skip to step 3. Anything else → untrusted, apply the
   consent flow. A corrupt file is a STOP, not an overwrite case.

2. If untrusted, **ask the user explicitly**: name the directory(s),
   say that `claude --bg` needs them marked trusted (same consent as
   the interactive dialog) and that you will write
   `hasTrustDialogAccepted` into the trust file. Proceed only on a
   clear yes.
3. If the user declines or does not answer, offer the honest
   alternative: they run `claude` once interactively in that
   directory and accept the trust prompt, then you retry.

With consent, write the flag for EVERY candidate key, atomically:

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
for k in sys.argv[1:]:
    projs.setdefault(k, {})['hasTrustDialogAccepted'] = True
os.makedirs(os.path.dirname(cj), exist_ok=True)
fd, tmp = tempfile.mkstemp(dir=os.path.dirname(cj))
with os.fdopen(fd, 'w') as f:
    json.dump(d, f)
os.replace(tmp, cj)
```

- The tmp+rename avoids a torn file, but does NOT protect against lost
  updates: other `claude` processes rewrite the file on exit, and
  replacing a stale copy can silently drop unrelated changes. Keep the
  read-modify-write tight; do not run it while Claude sessions are
  known to be shutting down.
- If the file is not writable, the interactive-trust fallback above is
  the only path — report it and stop.

### 3. Compose a self-contained prompt

The background session starts with **zero** of this conversation's
context. Put EVERYTHING it needs in the prompt:

- the full task description, audience, tone, content to include
- the expected deliverable: "publish a Claude artifact and reply with
  its URL"
- input files are COPIED into the scratch dir beforehand (step 4) —
  reference those scratch paths in the prompt
- repo-safety rules, verbatim or close: "Your working directory is a
  scratch dir. Write any source files ONLY there. Do NOT create,
  modify, commit, or push anything in any repository — the session
  directory is read-only context for you."
- the anti-recursion guard: "You are a one-shot background worker. Do
  NOT invoke any skill named ac-artifacts, do NOT start another
  `claude`/`claude --bg` process, and do NOT ask questions — use your
  native artifact/easel tools directly."

For long prompts, write the prompt to a temp file and pass it via
`"$(cat /path/to/prompt.txt)"` — inline quoting of multi-line prompts
breaks easily.

### 4. Launch from a scratch dir — NOT the session cwd

Running the bg session **inside the user's repo is unsafe**: Claude
Code isolates file writes into `.claude/worktrees/`, nudges the agent
to preserve them (commit/push), and uncommitted leftovers make
`claude rm` refuse cleanup. Instead:

```bash
SCRATCH="$(mktemp -d -t ac-artifacts-XXXX)"
# copy the inputs the artifact needs INTO the scratch dir:
cp -r <needed files/dirs> "$SCRATCH/inputs/"   # adjust as needed
(cd "$SCRATCH" && claude --bg --disable-slash-commands \
    "<self-contained prompt>")
```

- The scratch dir is empty and created by you — still mark it trusted
  (step 2, add `"$SCRATCH"` to the keys) so `--bg` accepts it as cwd.
  Mention it in the consent request.
- **Inputs go IN, not via `--add-dir`**: `--add-dir` grants READ *AND
  WRITE* access to the whole session cwd — outside the scratch dir it
  is not worktree-isolated, and the "read-only" instruction is only a
  model-level hint, not enforcement. Copying the few needed inputs
  into `$SCRATCH` keeps the bg session fully contained. Only fall back
  to `--add-dir <session cwd>` (prompt BEFORE the flag — it is
  variadic and swallows trailing args) when inputs are too large or
  too numerous to copy, and say so explicitly in the prompt AND to the
  user: it widens the bg session's write reach to the whole cwd.
- The `(cd …)` subshell keeps YOUR shell out of the scratch dir, which
  step 7 deletes.
- `--disable-slash-commands` strips skills/commands from the bg
  session — including a provisioned copy of THIS skill — so it cannot
  recursively delegate. MCP tools (claude-artifacts) and built-ins are
  unaffected.
- Trade-off: the bg session loses the repo's CLAUDE.md auto-context —
  that is why step 3 demands a fully self-contained prompt.
- Parse the short id from the `backgrounded · <id>` line (e.g.
  `072a83e5`). If the output says `Workspace not trusted`, do step 2
  (with consent) and retry **once**.
- Optional flags pass through when needed: `--permission-mode`,
  `--model`. Prefer the narrowest grant — a bg session cannot answer
  permission prompts. Ask the user before `bypassPermissions`.

### 5. Poll with a bounded timeout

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
- `state: done`, `stopped`, `failed` → turn over, go to step 6.
  `failed` is terminal: the transcript carries the real error.
- `state: blocked` → alive but stuck (quota, permission it cannot
  get, waiting on input). Go to step 6 and let the transcript decide;
  report stalls honestly. `status: waiting` / `waitingFor` says what
  it waits on — relay that.

Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop.

### 6. Extract the result

The full session UUID is the entry's `sessionId`. Find the transcript
by filename — do NOT hand-derive the project slug (sanitization is
more than `/`→`-`; dots are dropped too):

```bash
find "$CLAUDE_HOME/projects" -name "<sessionId>.jsonl"
```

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

### 7. Cleanup — ALWAYS, even on failure

```bash
claude stop <id>     # only if still listed active — ignore errors
claude rm <id>       # always attempt; the transcript survives
rm -rf "$SCRATCH"    # the scratch dir is yours — safe to remove
```

Because the bg ran in a scratch dir with repo writes forbidden, `rm`
should succeed silently. **Still check its output**: `claude rm` can
REFUSE on uncommitted/unpushed work in an isolated worktree. If it
refuses, report the session id honestly ("background session `<id>`
still listed — it has uncommitted work") and let the user decide —
never delete work blindly. Verify with `claude agents --json --all`
that nothing is left under your id.

## Failure handling

- **Trust refused/declined**: report plainly and stop — no retry loop,
  no flag write without consent.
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
