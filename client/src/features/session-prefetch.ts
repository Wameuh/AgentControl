// ---------------------------------------------------------------------------
// Prefetch borné des queues de sessions (#419) : toutes les ~intervalle
// (réglage client, 0 = off), on relit les ~5 derniers events des sessions
// actives — et des sessions venues de le devenir — pour que le premier
// switch rende la queue instantanément au lieu d'attendre le journal.
// Jamais de scan complet : `events` limit=5, éligibilité/priorités et
// budget d'octets dans prefetch-budget.ts (module pur), TAIL_MAX sessions
// max par tick (plafond du planner) et 3 requêtes en vol max.
//
// #565 : budget adaptatif — par connexion, plafond par tick + fenêtre
// glissante (PrefetchPlanner/ConnMeter), suspension tant que la session
// visible charge ou rejoue (isBusy), réduction/suspension sur lien
// congestionné (latence EWMA des RPC légères, core/linkq) et skip des
// conns non « ok ». Le préchargement cède toujours la place à la session
// affichée : mieux vaut un switch un peu plus lent qu'une session
// visible ralentie.
// ---------------------------------------------------------------------------

import { callBg, connLiveState, isConnLost } from "../core/rpc";
import { linkLatencyMs } from "../core/linkq";
import { wireBytes } from "../core/probe";
import { app } from "../core/state";
import { logUi } from "../core/dom";
import type { AcEvent, SessionMeta } from "../core/types";
import type { TailCache } from "./tail-cache";
import {
  PrefetchPlanner,
  PrefetchScheduler,
  type Launch,
  type PlanSession,
} from "./prefetch-budget";

export const PREFETCH_KEY = "ac-prefetch-ms";
export const DEFAULT_PREFETCH_MS = 60_000;
const MAX_PREFETCH_MS = 15 * 60_000;
const TICK_MS = 5_000;
const PREFETCH_EVENTS = 5;
const MAX_INFLIGHT = 3;

/** Intervalle de prefetch en ms (0 = désactivé). Défaut ~1 min ;
 *  borné à 15 min pour rester une histoire de cache, pas un poll. */
export function prefetchIntervalMs(): number {
  const raw = localStorage.getItem(PREFETCH_KEY);
  if (raw == null) return DEFAULT_PREFETCH_MS;
  const n = Number(raw);
  if (!Number.isFinite(n) || n < 0) return DEFAULT_PREFETCH_MS;
  return Math.min(n, MAX_PREFETCH_MS);
}

export class SessionPrefetch {
  private timer: number | undefined;
  private lastRun = 0;
  private planner: PrefetchPlanner;
  private scheduler: PrefetchScheduler;
  private tails: TailCache;
  /** Session visible en chargement/replay (injecté par chat-view) :
   *  tant qu'elle est vraie aucune requête de prefetch ne part — le
   *  lien sert d'abord la conversation affichée (#565). */
  private isBusy: () => boolean;

  constructor(tails: TailCache, isBusy: () => boolean = () => false) {
    this.tails = tails;
    this.isBusy = isBusy;
    this.planner = new PrefetchPlanner({
      connState: connLiveState,
      linkLatency: linkLatencyMs,
      // Présence dans la LRU des queues = session récemment rendue ou
      // préfetchée — « proche du switch » (bonus de score, #565).
      inTail: (id) => tails.peek(id) != null,
      // Coût estimé du prochain fetch = octets de la dernière page
      // fusionnée — les grosses sessions réserve leur vraie taille.
      tailEstimate: (id) => tails.peek(id)?.rxBytes,
    });
    // File de lancement (#565 revue) : MAX_INFLIGHT borne les vols, les
    // candidates en attente sont tentées dès qu'un slot se libère —
    // chacune reçoit son reserve() (budget, streak anti-starvation,
    // télémétrie) au lieu d'être invisible jusqu'à la passe suivante.
    this.scheduler = new PrefetchScheduler(
      (c, now) => this.planner.reserve(c, now),
      (c, l) => void this.fetch(c.session as SessionMeta, c.key, c.conn, l),
      {
        maxInflight: MAX_INFLIGHT,
        isBusy: () => this.isBusy(),
        // Télémétrie bornée (#565) : une ligne par passe au plus, et
        // seulement quand quelque chose a été reporté — de quoi vérifier
        // les octets économisés sans noyer client.log.
        onDrain: (s) => {
          const dn =
            s.deferredBudget + s.deferredLink + s.deferredCongested;
          if (dn === 0) return;
          logUi(
            "debug",
            `prefetch: ${s.launched} lancés, ${dn} reportés ` +
              `(budget ${s.deferredBudget}, lien ${s.deferredLink}, ` +
              `congestion ${s.deferredCongested})`,
          );
        },
      },
    );
  }

  start() {
    if (this.timer !== undefined) return;
    // lastRun reste 0 : la première passe part au premier tick (~5 s)
    // — une seule passe bornée par le budget, pas une rafale ; la
    // protection du boot vient de isBusy (session visible en
    // chargement/replay) et non d'un délai, qui désynchroniserait les
    // E2E et retarderait le switch instantané sans gain réel (#565).
    this.timer = window.setInterval(() => void this.tick(), TICK_MS);
  }

  private tick() {
    const ms = prefetchIntervalMs();
    const now = Date.now();
    if (!ms) {
      this.lastRun = 0;
      return;
    }
    if (now - this.lastRun < ms) return;
    // Passe suspendue tant que la session visible charge/rejoue — le
    // tick revérifie toutes les 5 s et la passe n'est PAS consommée :
    // elle part au premier tick libre (≤5 s après la fin du replay)
    // plutôt qu'après un intervalle complet — une passe = budget
    // borné, pas une rafale de rattrapage.
    if (this.isBusy()) return;
    this.lastRun = now;
    this.run(now);
  }

  private run(now: number) {
    const candidates = this.planner.plan(
      now,
      app.lastSessions as PlanSession[],
      app.current?.id,
    );
    this.scheduler.submit(candidates);
  }

  private async fetch(
    s: SessionMeta,
    k: string,
    conn: string,
    launch: Launch,
  ) {
    let bytes = 0;
    try {
      const page = await callBg<{ events: AcEvent[] }>("events", {
        session: s.id,
        conn,
        limit: PREFETCH_EVENTS,
      });
      // Octets réels de la réponse — soldent la réservation EST du
      // budget (wireBytes ≈ taille NDJSON, même approximations que la
      // télémétrie #554 ; payé une fois par fetch, ~5 events max).
      bytes = wireBytes(page);
      if (page.events.length) {
        this.tails.merge(
          s.id,
          conn,
          page.events,
          s.native_session_id,
          bytes,
        );
      }
      logUi("debug", `prefetch ${k}: ${bytes} o`);
    } catch (e) {
      // Prefetch = optimisation : jamais de toast pour une entrée de
      // cache — transitoire silencieux, erreur applicative loguée.
      if (!isConnLost(e, conn)) logUi("warn", `prefetch ${k}: ${e}`);
    } finally {
      launch.settle(bytes, Date.now());
      this.scheduler.done(k);
    }
  }
}
