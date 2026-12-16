---
name: ac-artifacts
description: Create a Claude artifact (or any interactive-only Claude capability) by delegating to `claude --bg` — the background session gets the full interactive toolset (claude-artifacts MCP) that ACP sessions lack. Use when the user asks for an artifact, an easel/canvas, or anything only available in interactive Claude Code.
argument-hint: "<what artifact to create>"
allowed-tools:
  - exec
---

# ac-artifacts — artifacts via `claude --bg`

ACP sessions (this one included) cannot reach interactive-only Claude
capabilities such as the `claude-artifacts` MCP (guide/publish_version).
The workaround shipped with AgentControl: delegate the task to a real
`claude --bg` background session, which runs the full interactive
entrypoint, then extract the resulting `https://claude.ai/artifact/…`
link from its transcript.

This is a stopgap until a proper upstream path exists — expect double
token cost (your turn + the bg turn) and no streaming.

## Workflow

### 1. Compose a self-contained prompt

The background session starts with **zero** of this conversation's
context. Put EVERYTHING it needs in the prompt:

- the full task description, audience, tone, content to include
- absolute paths to any input files (the bg session can read them)
- the expected deliverable: "publish a Claude artifact and reply with
  its URL"

For long prompts, write the prompt to a temp file and pass it via
`"$(cat /path/to/prompt.txt)"` — inline quoting of multi-line prompts
breaks easily.

### 2. Ensure the cwd is trusted — ASK THE USER FIRST

`claude --bg` refuses untrusted directories:

```
Workspace not trusted. Run `claude` in <dir> once and accept the trust
prompt, then retry.
```

ACP-spawned session cwds never went through the interactive trust
dialog, so most are NOT trusted. The trust flag lives in
`~/.claude.json` under `projects[<abs cwd>].hasTrustDialogAccepted` —
the same key the interactive dialog writes.

**Writing that flag reproduces a security consent on the user's
behalf**: it tells Claude Code the workspace is trusted (project
settings, hooks, MCP servers, `.claude/` contents all become active).
A request to "make an artifact" is NOT authorization for that. Before
writing it you MUST:

1. Check whether the cwd is already trusted (read the key — see below).
2. If untrusted, **ask the user explicitly**: name the directory, say
   that `claude --bg` needs it marked trusted (same consent as the
   interactive dialog) and that you will write
   `hasTrustDialogAccepted` into `~/.claude.json`. Proceed only on a
   clear yes.
3. If the user declines or does not answer, offer the honest
   alternative: they run `claude` once interactively in that directory
   and accept the trust prompt, then you retry — or they accept a
   different already-trusted cwd.

Check the current state first:

```python
import json, os
d = json.load(open(os.path.expanduser('~/.claude.json')))
print(d.get('projects', {}).get('<ABS_CWD>', {})
      .get('hasTrustDialogAccepted'))
```

`True` → already trusted, skip to step 3. `False` or missing → treat
as untrusted, apply the consent flow above.

With consent, write the flag atomically:

```python
import json, os, tempfile
p = os.path.expanduser('~/.claude.json')
d = json.load(open(p))
d.setdefault('projects', {}).setdefault('<ABS_CWD>', {})[
    'hasTrustDialogAccepted'] = True
fd, tmp = tempfile.mkstemp(dir=os.path.dirname(p))
with os.fdopen(fd, 'w') as f:
    json.dump(d, f)
os.replace(tmp, p)
```

- `<ABS_CWD>` is the session's cwd, absolute, no trailing slash.
- The tmp+rename avoids a torn file, but it does NOT protect against
  lost updates: other `claude` processes rewrite `~/.claude.json` on
  exit, and replacing a stale copy can silently drop unrelated changes
  they made. The window is small; keep the read-modify-write tight and
  do not run it while Claude sessions are known to be shutting down.
- If `~/.claude.json` is not writable, the interactive-trust fallback
  above is the only path — report it and stop.

### 3. Launch

```bash
cd <session cwd> && claude --bg "<self-contained prompt>"
```

Parse the short id from the `backgrounded · <id>` line (e.g.
`072a83e5`). If the output says `Workspace not trusted`, do step 2
(with consent) and retry **once**.

Optional flags pass through when needed: `--permission-mode <mode>`,
`--allowedTools`, `--model`. Prefer the narrowest permission grant —
a background session cannot answer permission prompts, so anything
that would prompt stalls or is auto-denied. Ask the user before using
`bypassPermissions`.

### 4. Poll with a bounded timeout

```bash
claude agents --json --all
```

`--all` is REQUIRED: finished background sessions transition to
`state: done`/`stopped` and disappear from the default listing. Match
the entry by its short `id` (exact match — ids can prefix-collide).

Real state machine (CLI ≥ 2.1.x): the entry carries `status`
(`busy`/`idle`, absent once finished) and `state`
(`working`/`blocked`/`done`/`stopped`). Interpret:

- `state: working` (or `status: busy`) → still running, keep polling.
- `state: done`, `stopped`, or the entry vanished → turn over, go to
  step 5.
- `status: idle` / `state: blocked` → the turn ended but the session
  is still alive (blocked often means it is waiting on something —
  quota, a permission it cannot get, or simply done). Go to step 5 and
  let the transcript decide; if the transcript shows a stall, report
  it honestly rather than polling forever.

Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop.

### 5. Extract the result

The full session UUID is the `sessionId` field of that entry. Find the
transcript by filename — do NOT hand-derive the project directory slug
(the sanitization is more than `/`→`-`; dots are dropped too):

```bash
find ~/.claude/projects -name "<sessionId>.jsonl"
```

Each line is JSON; assistant `text` blocks and tool calls are in
`message.content`. Grep for `claude.ai/artifact/`:

```bash
grep -o 'https://claude\.ai/artifact/[A-Za-z0-9_-]*' <transcript> | tail -1
```

Also read the last assistant text — the bg agent usually states the
outcome or the reason it failed (quota, permission stall, refusal…).

### 6. Cleanup — ALWAYS, even on failure

```bash
claude stop <id>     # only if the session is still listed as active — ignore errors
claude rm <id>       # always; the transcript survives
```

The session can stay alive after its turn; without cleanup they
accumulate. `rm` on an already-finished session is fine.

## Failure handling

- **Trust refused/declined**: report it plainly and stop — do not
  retry in a loop, do not write the flag without consent.
- **Timeout**: stop+rm the session, report that the bg turn exceeded
  the budget and include whatever the transcript shows.
- **No artifact URL in transcript**: report the last assistant message
  verbatim so the user sees why.
- **Quota/limits**: the bg session shares the account's limits — a
  "weekly limit" style message in the transcript is the honest answer.

## Cost & privacy notes

- Two full agent turns per request (yours + the bg one) — say so when
  the task is expensive.
- Artifacts are **private** (`claude.ai/artifact/<id>`) by default —
  the link only works for the account owner. Mention this when
  handing the link over.
