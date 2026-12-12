// ---------------------------------------------------------------------------
// Prefetch borné des queues de sessions (#419) : toutes les ~intervalle
// (réglage client, 0 = off), on relit les ~5 derniers events des sessions
// actives — et des sessions venues de le devenir — pour que le premier
// switch rende la queue instantanément au lieu d'attendre le journal.
// Jamais de scan complet : `events` limit=5, `last_event_ts`/`state_since`
// de list_sessions bornent le scope (sessions dormantes de longue date
// exclues), TAIL_MAX sessions max par tick et 3 requêtes en vol max.
// ---------------------------------------------------------------------------

import { callBg, isConnLost } from "../core/rpc";
import { app } from "../core/state";
import { logUi } from "../core/dom";
import type { AcEvent, SessionMeta } from "../core/types";
import { TAIL_MAX, type TailCache } from "./tail-cache";

export const PREFETCH_KEY = "ac-prefetch-ms";
export const DEFAULT_PREFETCH_MS = 60_000;
const MAX_PREFETCH_MS = 15 * 60_000;
const TICK_MS = 5_000;
const PREFETCH_EVENTS = 5;
const MAX_INFLIGHT = 3;
// Une session inactive n'est amorcée qu'une fois si sa dernière
// activité est récente — passé cette fenêtre elle est « dormante » et
// ne coûte plus rien (son prochain événement la rendra candidate).
const INACTIVE_WINDOW_MS = 15 * 60_000;

const ACTIVE_STATES = new Set([
  "working",
  "waiting_input",
  "compacting",
  "starting",
  "running",
]);

/** Intervalle de prefetch en ms (0 = désactivé). Défaut ~1 min ;
 *  borné à 15 min pour rester une histoire de cache, pas un poll. */
export function prefetchIntervalMs(): number {
  const raw = localStorage.getItem(PREFETCH_KEY);
  if (raw == null) return DEFAULT_PREFETCH_MS;
  const n = Number(raw);
  if (!Number.isFinite(n) || n < 0) return DEFAULT_PREFETCH_MS;
  return Math.min(n, MAX_PREFETCH_MS);
}

interface Seen {
  active: boolean;
  key: string;
}

const connOf = (s: SessionMeta) => s.conn || "default";
const keyOf = (s: SessionMeta) => `${connOf(s)}:${s.id}`;

function activityKey(s: SessionMeta): string {
  return (
    s.last_event_ts ??
    `${s.state}:${s.state_since ?? s.created_at}`
  );
}

function lastActivityMs(s: SessionMeta): number {
  const iso = s.last_event_ts ? Date.parse(s.last_event_ts) : NaN;
  if (Number.isFinite(iso)) return iso;
  if (s.state_since != null) return s.state_since * 1000;
  const created = Date.parse(s.created_at);
  return Number.isFinite(created) ? created : 0;
}

export class SessionPrefetch {
  private timer: number | undefined;
  private lastRun = 0;
  private inflight = new Set<string>();
  /** État de la passe précédente : une session inactive n'est refetchée
   *  qu'au moment de sa transition (ou d'une nouvelle activité), pas à
   *  chaque tick — c'est ce qui garde le coût marginal. */
  private prev = new Map<string, Seen>();

  constructor(private tails: TailCache) {}

  start() {
    if (this.timer !== undefined) return;
    this.timer = window.setInterval(() => void this.tick(), TICK_MS);
  }

  private async tick() {
    const ms = prefetchIntervalMs();
    if (!ms) {
      this.lastRun = 0;
      return;
    }
    const now = Date.now();
    if (now - this.lastRun < ms) return;
    this.lastRun = now;
    await this.run(now);
  }

  private async run(now: number) {
    const currentId = app.current?.id;
    const next = new Map<string, Seen>();
    const candidates: { s: SessionMeta; score: number }[] = [];
    for (const s of app.lastSessions) {
      // Sentinelles conn_error / entrées hors-ligne : pas de journal
      // joignable — le repli cache sidebar suffit.
      if (!s.id || s.offline || (s as { conn_error?: boolean }).conn_error) continue;
      const k = keyOf(s);
      const active = ACTIVE_STATES.has(s.state);
      const akey = activityKey(s);
      const seen = this.prev.get(k);
      const recentInactive =
        !active && now - lastActivityMs(s) <= INACTIVE_WINDOW_MS;
      const include =
        active ||
        seen?.active === true ||
        (recentInactive && seen?.key !== akey);
      next.set(k, { active, key: akey });
      if (!include || s.id === currentId) continue;
      candidates.push({ s, score: lastActivityMs(s) });
    }
    this.prev = next;
    // Les plus récemment actives d'abord, bornées au LRU des queues :
    // préfetcher au-delà de TAIL_MAX serait évincé avant usage.
    candidates.sort((a, b) => b.score - a.score);
    let launched = 0;
    for (const { s } of candidates.slice(0, TAIL_MAX)) {
      if (this.inflight.size >= MAX_INFLIGHT) break;
      const k = keyOf(s);
      if (this.inflight.has(k)) continue;
      this.inflight.add(k);
      launched++;
      void this.fetch(s, k).finally(() => this.inflight.delete(k));
    }
    void launched;
  }

  private async fetch(s: SessionMeta, k: string) {
    const conn = connOf(s);
    try {
      const page = await callBg<{ events: AcEvent[] }>("events", {
        session: s.id,
        conn,
        limit: PREFETCH_EVENTS,
      });
      if (page.events.length) {
        this.tails.merge(s.id, connOf(s), page.events, s.native_session_id);
      }
    } catch (e) {
      // Prefetch = optimisation : jamais de toast pour une entrée de
      // cache — transitoire silencieux, erreur applicative loguée.
      if (!isConnLost(e, conn)) logUi("warn", `prefetch ${k}: ${e}`);
    }
  }
}
