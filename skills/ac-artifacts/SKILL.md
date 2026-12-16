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

### 2. Ensure the cwd is trusted

`claude --bg` refuses untrusted directories:

```
Workspace not trusted. Run `claude` in <dir> once and accept the trust
prompt, then retry.
```

ACP-spawned session cwds never went through the interactive trust
dialog, so most are NOT trusted. Fix: set the trust flag in
`~/.claude.json` — the same key the interactive dialog writes:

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
- Atomic write (tmp + rename) avoids a torn file; a read-modify-write
  can still race a concurrently exiting `claude` process — acceptable:
  worst case the flag is lost and you retry.
- If `~/.claude.json` is not writable, tell the user to run `claude`
  once interactively in that directory and accept the trust prompt —
  then retry. Never loop silently.

### 3. Launch

```bash
cd <session cwd> && claude --bg "<self-contained prompt>"
```

Parse the short id from the `backgrounded · <id>` line (e.g.
`072a83e5`). If the output says `Workspace not trusted`, do step 2 and
retry **once**.

Optional flags pass through when needed: `--permission-mode <mode>`,
`--allowedTools`, `--model`. Prefer the narrowest permission grant —
a background session cannot answer permission prompts, so anything
that would prompt stalls or is auto-denied. Ask the user before using
`bypassPermissions`.

### 4. Poll with a bounded timeout

```bash
claude agents --json        # state machine-readable
```

Find the entry whose `id` matches (or `cwd` + `kind: "background"`).
Wait for `status` to leave `busy`/`working` (`idle` = turn finished).
Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop.

### 5. Extract the result

The full session UUID is the `sessionId` field of that entry. The
transcript is:

```
~/.claude/projects/<cwd-slug>/<sessionId>.jsonl
```

`<cwd-slug>` = the absolute cwd with `/` replaced by `-` (e.g.
`/tmp/x` → `-tmp-x`). If unsure, locate it directly:

```bash
find ~/.claude/projects -name "<sessionId>.jsonl"
```

Each line is JSON; assistant `text` blocks and tool calls are in
`message.content`. Grep for `claude.ai/artifact/`:

```bash
grep -o 'https://claude\.ai/artifact/[A-Za-z0-9_-]*' <transcript> | tail -1
```

Also read the last assistant text — the bg agent usually states the
outcome or the reason it failed.

### 6. Cleanup — ALWAYS, even on failure

```bash
claude stop <id>
claude rm <id>
```

The session stays alive (idle) after its turn; without cleanup they
accumulate. The transcript survives `rm`.

## Failure handling

- **Trust impossible** (no writable `~/.claude.json`, user declines):
  report it plainly and stop — do not retry in a loop.
- **Timeout**: stop+rm the session, report that the bg turn exceeded
  the budget and include whatever the transcript shows.
- **No artifact URL in transcript**: report the last assistant message
  verbatim so the user sees why (quota, permission stall, model
  refusal…).
- **Quota/limits**: the bg session shares the account's limits — a
  "weekly limit" style message in the transcript is the honest answer.

## Cost & privacy notes

- Two full agent turns per request (yours + the bg one) — say so when
  the task is expensive.
- Artifacts are **private** (`claude.ai/artifact/<id>`) by default —
  the link only works for the account owner. Mention this when
  handing the link over.
