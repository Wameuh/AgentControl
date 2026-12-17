# Steer vs queue — message routing semantics

Every inbound message (user send, agent→agent peer message, service
prompt) is routed to one of two paths:

- **Queue** — FIFO `prompt_queue`, delivered by the drain runner: at
  end of turn, or immediately when the session is idle. This is the
  default for almost every source.
- **Steer** — a concurrent `session/prompt` written to the agent's
  stdin *while a turn is running*; the agent injects it at its next
  safe point. Never cancels the turn (unlike `force`, which cancels
  and jumps the queue head).

## Who steers by default

| Source | Default | Notes |
|---|---|---|
| Client composer | **queue** | `sendPref` setting (`ac-sendmode`) = `queue` by default; `steer` pref or Alt+Enter sends with `--steer` |
| `acctl send` | **queue** | `--steer` opts in, `--force` jumps the queue head |
| `acctl msg` (agent→agent) | **steer** | `--queue` opts out |
| `ac-wait` ping | **steer** | `tools/ac-wait` → `acctl send --steer` |
| Orchestrator nudge | **queue** | `h_send(…, steer=false)` — deliberately behind the turn |
| Watchdog « continue » nudge | **queue** | `PromptSrc::Auto`, behind the turn by design |
| Review-queue result | **steer** | envelope steered back to the requester |
| `/compact` | **never steer** | agents can't compact mid-turn (#461) — always queued, `compact_deferred` |

## When `--steer` actually steers

`send_prompt`/`send_peer_message` attempt a steer **only if all** of
these hold (`crates/daemon/src/session/prompt.rs`):

1. session `busy` — a turn (or another steer) is in flight;
2. no **compact hold** (`compacting`) — else `queued_compact`;
3. no **error hold** (`error_held`) — user path: `queued_rate_limit`
   (kind `rate_limit`, auto-retry armed); other kinds clear the hold
   and deliver immediately (an explicit send is the unblock action).
   Peer path never lifts the hold: `queued_rate_limit` for
   `rate_limit`, `queued_error` otherwise (#535);
4. `accepting_prompts()` — agent alive and not mid spawn/load —
   else queued for the wake; the user path journals `queued_starting`
   when a spawn is in flight, the peer path enqueues silently;
5. text is not a `/compact` command.

If the session is **idle**, `--steer` degrades to a normal immediate
turn — same effect, no injection needed.

## Steer attempted → outcomes

Once attempted, the concurrent `session/prompt` resolves as:

- **delivered** — request written to stdin → `user_message
  steer=true` (user) or `peer_message` journaled at write time
  (#498); the RPC itself returns at end of turn;
- **refused** — send-path RPC error → sysline `steer_refused` +
  message requeued. `params.src` attributes the attempt (`user` /
  `peer` / `auto`, added by #535 — absent from older journals) and
  `params.err` carries the **raw** error string — cause
  classification (`agent_down`, `rate_limit`, …) is a heuristic of
  the audit tool, not a journaled field;
- **requeued** — `steer_requeued` covers two cases: a superseded
  steer resolved after kill/respawn (`resolve_superseded_queued_steer`)
  and **any RPC error from a manual `queue_steer` promotion**
  (prompt.rs `steer_refused`-equivalent path for the promotion RPC);
- **superseded (send path)** — kill/respawn mid-flight →
  `steer_requeued` for manual `queue_steer`, `steer_refused`
  ("agent replaced") for send-path steers; a `/clear` abandons the
  message silently (it belonged to the old context).

A subtlety for auditing: when the stdin write succeeded, the
`user_message steer=true` bubble is journaled **before** the RPC
verdict — a later refusal emits `steer_refused` too, so one attempt
can produce both events (the message was injected AND requeued).
`PeerMessage` carries no delivery-mode marker either: a delivered
peer steer is indistinguishable from a drained peer message in the
journal.

## Non-injectable states (everything falls back to queue)

| State | User `--steer` | Peer `--steer` | Journal trace |
|---|---|---|---|
| compacting | queued | queued | `queued_compact` |
| error hold `rate_limit` | queued, auto-retry | queued | `queued_rate_limit` (both paths) |
| error hold `quota`/`other` | hold cleared, delivered (retry likely re-fails) | queued | `queued_error` (peer only) |
| asleep / waking | queued + wake | queued + wake | — (wake path, no dedicated sysline) |
| spawning / not ready | queued (+ wake or post-spawn drain) | queued | `queued_starting` (user `h_send` only) |
| agent dead | queued + respawn wake | queued + wake | — |
| busy, healthy | **steer attempted** | **steer attempted** | `user_message steer=true` / `peer_message` |
| idle | normal turn | normal turn | `user_message` / `peer_message` |

During long rate-limit windows (hours — `rate_limited` sysline carries
`secs` until reset) **everything** arriving is structurally queued:
steers are never attempted because the error hold is checked first.
This — not missing `--steer` flags — is the dominant source of
"too many messages in queue".

## Manual promotion

`queue_steer` (client button / RPC) pops a queued entry and attempts
the same steer path **without** cancelling the turn — outcome
`steer | sent | requeued | held(reason) | gone`. `queue_promote`
(meanwhile) cancels the turn and jumps the queue head instead.

## Auditing

`tools/steer-queue-audit.py [sessions_dir]` scans
`~/.agentcontrol/sessions/*/events.jsonl` and reports, per session and
globally: delivered steer bubbles (`user_message steer=true`), steer
issues by source and cause (`steer_refused`/`steer_requeued` —
`src`-attributed only in journals written after #535), arrival-time
`queued_*` syslines, `promoted_steer` promotions counted separately,
approximate error-hold windows (`err_transient`/`err_rate_limit`/
`err_quota`/`err_other` → `rate_limit_cleared` or journal end), and
queue-fallback syslines landing inside them.

The counters are **non-additive observations, not an exact rate**:
a delivered-then-refused steer emits both a bubble and an issue, peer
steer deliveries are unmarked, wake-path enqueues leave no sysline,
hold windows are upper bounds (the retry timer or a user send can
lift the hold before `rate_limit_cleared`), and pre-#535 issues carry
no `src`. The script therefore reports **attribution bounds**: the
lower bound counts only confirmed `src=user` issues, the upper bound
additionally attributes every `unknown` issue to the user population
— on the current corpus that spans roughly **0–7 %**, i.e. the
queueing impression is dominated by structural holds and the
queue-by-default composer preference, not by steer refusals.
