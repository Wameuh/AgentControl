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
3. no **error hold** (`error_held`) — else `queued_rate_limit`
   (kind `rate_limit`, auto-retry armed) or `queued_error` (peer
   path, other kinds). User sends on a non-`rate_limit` hold
   *clear the hold and deliver immediately* instead of queueing —
   an explicit send is the unblock action;
4. `accepting_prompts()` — agent alive and not mid spawn/load —
   else the message is queued for the wake (`queued_starting` when a
   spawn is in flight);
5. text is not a `/compact` command.

If the session is **idle**, `--steer` degrades to a normal immediate
turn — same effect, no injection needed.

## Steer attempted → outcomes

Once attempted, the concurrent `session/prompt` resolves as:

- **delivered** — request written to stdin → `user_message
  steer=true` (user) or `peer_message` journaled at write time
  (#498); the RPC itself returns at end of turn;
- **refused** — RPC error → sysline `steer_refused` + message
  requeued (`params.err` classifies: `agent_down`, `rate_limit`,
  `agent_replaced`, `other`);
- **superseded** — kill/respawn mid-flight → `steer_requeued`
  (manual `queue_steer`) or `steer_refused` ("agent replaced") for
  send-path steers; a `/clear` abandons the message silently (it
  belonged to the old context).

Observed refusal causes on real journals: agent process killed/exited,
rate-limit 429 surfacing mid-turn, agent replaced. Rate is low
(~7 % of attempts, see `tools/steer-queue-audit.py`).

## Non-injectable states (everything falls back to queue)

| State | User `--steer` | Peer `--steer` | Journal trace |
|---|---|---|---|
| compacting | queued | queued | `queued_compact` |
| error hold `rate_limit` | queued, auto-retry | queued | `queued_rate_limit` |
| error hold `quota`/`other` | hold cleared, delivered (retry likely re-fails) | queued | `queued_error` (peer) |
| asleep / waking / spawning | queued + wake | queued + wake | `queued_starting` (spawn in flight) |
| agent dead | queued + respawn wake | queued + wake | — |
| busy, healthy | **steer attempted** | **steer attempted** | `user_message steer=true` / `peer_message` |
| idle | normal turn | normal turn | `user_message` |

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
globally: delivered/refused/requeued steers (proxy for attempts),
fallback causes, `queued_*` syslines, error-hold windows and inbound
messages arriving during them.
