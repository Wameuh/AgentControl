---
name: ac-artifacts
description: Create a Claude artifact (or similar interactive-only deliverable) by delegating to `claude --bg` — the background session gets the full interactive toolset (claude-artifacts MCP) that ACP sessions lack. Use when the user asks for an artifact or anything only available in interactive Claude Code. ACP/print-mode sessions ONLY — never invoke this skill from inside a `claude --bg` session yourself.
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

**Scope guard — recursion**: the delegated `claude --bg` runs in the
same cwd, where the daemon has provisioned `.claude/skills/` —
including this very skill. Left alone it could invoke `ac-artifacts`
and delegate AGAIN. Two defenses, both applied below: launch with
`--disable-slash-commands` (strips skills/commands from the bg
session — MCP tools like claude-artifacts are unaffected) AND put an
explicit "do not delegate" line in the prompt. If you ever find
yourself running INSIDE a `claude --bg` session, do NOT use this
skill — use your native artifact/easel tools directly.

## Workflow

### 1. Compose a self-contained prompt

The background session starts with **zero** of this conversation's
context. Put EVERYTHING it needs in the prompt:

- the full task description, audience, tone, content to include
- absolute paths to any input files (the bg session can read them)
- the expected deliverable: "publish a Claude artifact and reply with
  its URL"
- an anti-recursion guard, verbatim or close: "You are a one-shot
  background worker. Do NOT invoke any skill named ac-artifacts, do
  NOT start another `claude`/`claude --bg` process, and do NOT ask
  questions — use your native artifact/easel tools directly."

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
`<config-dir>/.claude.json` under `projects[<abs cwd>].hasTrustDialogAccepted`
— the same key the interactive dialog writes.

Resolve `<config-dir>` exactly like the CLI does:

```bash
CD="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"   # AgentControl profiles may set CLAUDE_CONFIG_DIR
```

**Writing that flag reproduces a security consent on the user's
behalf**: it tells Claude Code the workspace is trusted (project
settings, hooks, MCP servers, `.claude/` contents all become active).
A request to "make an artifact" is NOT authorization for that. Before
writing it you MUST:

1. Check whether the cwd is already trusted (read the key — see below).
2. If untrusted, **ask the user explicitly**: name the directory, say
   that `claude --bg` needs it marked trusted (same consent as the
   interactive dialog) and that you will write
   `hasTrustDialogAccepted` into `<config-dir>/.claude.json`. Proceed only on a
   clear yes.
3. If the user declines or does not answer, offer the honest
   alternative: they run `claude` once interactively in that directory
   and accept the trust prompt, then you retry — or they accept a
   different already-trusted cwd.

Check the current state first:

```python
import json, os
cd = os.environ.get('CLAUDE_CONFIG_DIR') or os.path.expanduser('~/.claude')
d = json.load(open(os.path.join(cd, '.claude.json')))
print(d.get('projects', {}).get('<ABS_CWD>', {})
      .get('hasTrustDialogAccepted'))
```

`True` → already trusted, skip to step 3. `False` or missing → treat
as untrusted, apply the consent flow above.

With consent, write the flag atomically:

```python
import json, os, tempfile
cd = os.environ.get('CLAUDE_CONFIG_DIR') or os.path.expanduser('~/.claude')
p = os.path.join(cd, '.claude.json')
d = json.load(open(p))
d.setdefault('projects', {}).setdefault('<ABS_CWD>', {})[
    'hasTrustDialogAccepted'] = True
fd, tmp = tempfile.mkstemp(dir=cd)
with os.fdopen(fd, 'w') as f:
    json.dump(d, f)
os.replace(tmp, p)
```

- `<ABS_CWD>` is the session's cwd, absolute, no trailing slash.
- `CLAUDE_CONFIG_DIR` matters: AgentControl agent profiles can inject
  it (multi-account setups) — the bg session inherits it, so trust and
  transcripts live under THAT dir, not `~/.claude`. Using `~` blindly
  writes consent into the wrong account's config and the lookup fails.
- The tmp+rename avoids a torn file, but it does NOT protect against
  lost updates: other `claude` processes rewrite the config file on
  exit, and replacing a stale copy can silently drop unrelated changes
  they made. The window is small; keep the read-modify-write tight and
  do not run it while Claude sessions are known to be shutting down.
- If the config file is not writable, the interactive-trust fallback
  above is the only path — report it and stop.

### 3. Launch

```bash
cd <session cwd> && claude --bg --disable-slash-commands "<self-contained prompt>"
```

Always pass `--disable-slash-commands`: it strips skills and slash
commands from the bg session — including a provisioned copy of THIS
skill — so it cannot recursively delegate. The claude-artifacts MCP
and built-in tools are unaffected.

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

`--all` is REQUIRED: finished background sessions transition to a
terminal `state` and disappear from the default listing. Match the
entry by its short `id` (exact match — ids can prefix-collide).

**Startup grace**: a freshly launched session takes a moment to
appear in `--all`, and `sessionId` is populated "when set" — a row can
exist before the field lands. For the first ~60 s, keep polling while
the row or its `sessionId` is missing; only AFTER you have captured
the `sessionId` once does "absent from `--all`" count as terminal
(step 5 needs that id to find the transcript anyway).

Verified on Claude Code **2.1.348** — this is a research-preview
surface whose flags and state machine evolve fast. If `agents --json
--all` errors or the fields below are absent, stop and report that the
installed CLI is too old/different rather than guessing.

`state` is the authoritative field; `status`/`waitingFor` only refine
it (a `working` session can momentarily report `idle` between internal
steps — do NOT treat `status: idle` alone as "turn over"):

- `state: working` → still running, keep polling (whatever `status`
  says).
- `state: done`, `stopped`, `failed` → turn over, go to step 5.
  `failed` is terminal: extract the transcript immediately — it
  carries the real error. (Entry absent from `--all` is only terminal
  per the startup-grace rule above.)
- `state: blocked` → the session is alive but stuck (quota, a
  permission it cannot get, waiting on input). Go to step 5 and let
  the transcript decide; if it shows a stall, report it honestly
  rather than polling forever. `status: waiting` / a `waitingFor`
  field tells you what it waits on — relay that to the user.

Poll every ~15–30 s, hard timeout ~5 min. Do NOT tight-loop.

### 5. Extract the result

The full session UUID is the `sessionId` field of that entry. Find the
transcript by filename under the SAME config dir the CLI uses — do
NOT hand-derive the project directory slug (the sanitization is more
than `/`→`-`; dots are dropped too):

```bash
CD="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
find "$CD/projects" -name "<sessionId>.jsonl"
```

Each line is JSON; assistant `text` blocks and tool calls are in
`message.content`. The deliverable depends on the task:

- **Artifact**: grep for the published URL and return it. TWO URL
  forms exist in the wild — the `claude-artifacts` connector produces
  `claude.ai/artifact/<id>` while the built-in Artifact tool produces
  `claude.ai/code/artifact/<uuid>`; accept both:

  ```bash
  grep -oE 'https://claude\.ai/(code/)?artifact/[A-Za-z0-9_-]+' <transcript> | tail -1
  ```

  If several URLs appear, prefer the one in the LAST assistant
  message — earlier ones may be drafts or failures.

- **Any other interactive-only capability** (easel doc, canvas…):
  collect every URL the bg session produced plus its last assistant
  text — that text normally states the outcome, the link, or the
  reason it failed (quota, permission stall, refusal…).

Always read the last assistant message too: it is the authoritative
summary of what happened.

### 6. Cleanup — ALWAYS, even on failure

```bash
claude stop <id>     # only if the session is still listed as active — ignore errors
claude rm <id>       # always attempt; the transcript survives
```

The session can stay alive after its turn; without cleanup they
accumulate.

**Check the `rm` output.** `claude rm` can REFUSE to remove a session
whose isolated worktree holds uncommitted or unpushed changes — the
session then stays listed. For a pure artifact task (no repo edits) it
succeeds silently; if it refuses:

- report the session id to the user honestly ("background session
  `<id>` is still listed — it has uncommitted work"), and
- only retry after the work is preserved or pushed — never delete
  work blindly.

If `stop`/`rm` themselves error because the session already reached a
terminal state, that is fine — verify with `claude agents --json
--all` that nothing is left under your id.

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
