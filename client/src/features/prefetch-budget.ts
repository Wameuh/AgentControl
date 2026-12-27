// ---------------------------------------------------------------------------
// Budget d'octets adaptatif du prefetch de fins de session (#565 —
// suite C7 de docs/internal/perf-analysis.md). Module PUR : aucune dépendance
// DOM/Tauri, testable sous Node (tests/prefetch-budget-test.mjs).
//
// Modèle : par connexion, deux plafonds qui gèrent la portée —
//  - par tick (run)  : PREFETCH_RUN_BYTES × facteur de congestion ;
//  - fenêtre glissante : PREFETCH_WINDOW_BYTES × facteur sur
//    PREFETCH_WINDOW_MS — borne les rafales quand l'intervalle réglé
//    est court (ac-prefetch-ms peut descendre à ~30 s).
// Chaque fetch en vol réserve une estimation (forfait EST, ou la taille
// de la dernière page tail quand elle est connue) ; la taille réelle
// (wireBytes de la réponse `events`) solde la réservation à l'arrivée.
// Le budget est donc strict sur les octets soldés et mou d'au plus
// MAX_INFLIGHT × (réel − EST) sur les vols — borne documentée, pas de
// dépassement en rafale.
//
// Priorité : activité récente (last_event_ts/state_since) + bonus
// « active » (working/waiting/…) + bonus « proche du switch » (présence
// dans la LRU des queues tail). La congestion du lien est estimée par
// la latence EWMA des RPC légères (core/linkq) : ≥ LINK_SLOW_MS →
// budget ×0,25 ; ≥ LINK_VERY_SLOW_MS → prefetch suspendu sur cette
// conn. Une conn dont l'état live n'est pas « ok » est ignorée — ses
// fetches partiraient en attente de reconnexion et squattéraient les
// réservations.
// ---------------------------------------------------------------------------

import { TAIL_MAX } from "./tail-cache";

/** Budget d'octets par tick ET par connexion (facteur 1). */
export const PREFETCH_RUN_BYTES = 256 * 1024;
/** Fenêtre glissante du plafond d'octets, par connexion. */
export const PREFETCH_WINDOW_MS = 5 * 60_000;
export const PREFETCH_WINDOW_BYTES = 768 * 1024;
/** Réservation d'un fetch en vol en attendant sa taille réelle. */
export const PREFETCH_EST_BYTES = 32 * 1024;
/** Latence EWMA des RPC légères au-delà de laquelle le budget est
 *  réduit (lien congestionné). */
export const LINK_SLOW_MS = 1_500;
/** Au-delà : prefetch suspendu sur la conn (le lien sert d'abord la
 *  session visible et les RPC utiles). */
export const LINK_VERY_SLOW_MS = 4_000;
const CONGESTED_FACTOR = 0.25;
/** Bonus de score : session active / queue tail présente (LRU). */
export const SCORE_ACTIVE_MS = 30 * 60_000;
export const SCORE_NEAR_MS = 10 * 60_000;
/** Bonus par passe de report budget consécutive — une session non
 *  prioritaire finit toujours par passer quand le budget le permet
 *  (pas de starvation, #565). */
export const SCORE_DEFER_MS = 10 * 60_000;
const DEFER_STREAK_MAX = 12;

export const ACTIVE_STATES = new Set([
  "working",
  "waiting_input",
  "compacting",
  "starting",
  "running",
]);

/** Facteur budgétaire selon la latence EWMA du lien (undefined = pas
 *  encore de mesure → nominal). 0 = suspendu. */
export function budgetFactor(linkMs: number | undefined): number {
  if (linkMs == null || !Number.isFinite(linkMs)) return 1;
  if (linkMs >= LINK_VERY_SLOW_MS) return 0;
  if (linkMs >= LINK_SLOW_MS) return CONGESTED_FACTOR;
  return 1;
}

/** Score de priorité : plus il est grand, plus la session est
 *  pertinente — activité récente, état actif, queue tail chaude
 *  (récemment rendue ou préfetchée = proche du prochain switch). */
export function candidateScore(
  activityMs: number,
  active: boolean,
  inTail: boolean,
): number {
  return (
    activityMs +
    (active ? SCORE_ACTIVE_MS : 0) +
    (inTail ? SCORE_NEAR_MS : 0)
  );
}

/** Vue minimisée d'une session pour la planification — SessionMeta
 *  satisfait cette forme (import type-only côté appelant). */
export interface PlanSession {
  id: string;
  conn?: string;
  state: string;
  offline?: boolean;
  /** Sentinelle conn_error de list_sessions : journal non joignable. */
  conn_error?: boolean;
  last_event_ts?: string | null;
  state_since?: number | null;
  created_at: string;
}

export interface Candidate {
  session: PlanSession;
  /** "conn:id" — clé d'inflight et de dédup. */
  key: string;
  conn: string;
  score: number;
}

/** Fetch autorisé : `settle` solde la réservation EST avec les octets
 *  réels de la réponse (0 sur échec) — à appeler exactement une fois,
 *  à l'arrivée de la réponse. */
export interface Launch {
  candidate: Candidate;
  settle: (actualBytes: number, t?: number) => void;
}

export type ReserveResult =
  | { ok: true; launch: Launch }
  | { ok: false; reason: "link" | "congested" | "budget" };

/** Réservation à solder quand le fetch aboutit — l'entrée vit dans la
 *  fenêtre du ConnMeter ; `settle` la met à jour avec le réel.
 *  `est` = octets réservés au lancement (EST par défaut, ou estimation
 *  par session via la queue tail) ; `bytes` = coût courant (est puis
 *  réel après settle). */
export interface Charge {
  t: number;
  est: number;
  bytes: number;
  epoch: number;
}

export interface MeterHooks {
  /** État live de la conn ("ok" | "reconnecting" | "down" | undefined
   *  = ok) — injecté depuis rpc.ts pour éviter l'import core→features. */
  connState?: (conn: string) => string | undefined;
  /** Latence EWMA des RPC légères (core/linkq), par clé de conn. */
  linkLatency?: (conn: string) => number | undefined;
  /** Présence dans la LRU des queues tail — bonus « proche du
   *  switch » sans toucher l'ordre. */
  inTail?: (id: string) => boolean;
  /** Estimation d'octets de la prochaine réponse pour une session
   *  (tail.rxBytes de la dernière page fusionnée) — affîne la
   *  réservation au lieu du forfait EST quand elle est connue. */
  tailEstimate?: (id: string) => number | undefined;
  now?: () => number;
}

/** Dernière activité d'une session en ms (epoch). */
export function lastActivityMs(s: PlanSession): number {
  const iso = s.last_event_ts ? Date.parse(s.last_event_ts) : NaN;
  if (Number.isFinite(iso)) return iso;
  if (s.state_since != null) return s.state_since * 1000;
  const created = Date.parse(s.created_at);
  return Number.isFinite(created) ? created : 0;
}

const connOf = (s: PlanSession) => s.conn || "default";
const keyOf = (s: PlanSession) => `${connOf(s)}:${s.id}`;

// Fenêtre d'amorçage d'une session inactive : passée, elle est
// « dormante » et ne coûte plus rien jusqu'à son prochain événement.
const INACTIVE_WINDOW_MS = 15 * 60_000;
// Borné au LRU des queues (TAIL_MAX de tail-cache) : préfetcher au-delà
// serait évincé avant usage — la constante est reprise de tail-cache
// pour ne pas dériver (tail-cache n'a pas de dépendance runtime).

/** Budget par connexion : fenêtre glissante + compteur par run.
 *  Les charges en vol sont des entrées {t, bytes, epoch} — la
 *  réservation EST puis le réel soldé mutent la même entrée, donc la
 *  fenêtre voit toujours le coût engagé. */
export class ConnMeter {
  private charges: Charge[] = [];
  private epoch = 0;
  private runSpent = 0;
  private runCap = PREFETCH_RUN_BYTES;
  private winCap = PREFETCH_WINDOW_BYTES;

  /** Ouvre une passe : le budget par tick repart à zéro, la fenêtre
   *  glissante survit (c'est elle qui borne les rafales). `factor`
   *  réduit les deux plafonds (congestion du lien). */
  beginRun(factor: number): void {
    this.epoch++;
    this.runSpent = 0;
    this.runCap = PREFETCH_RUN_BYTES * factor;
    this.winCap = PREFETCH_WINDOW_BYTES * factor;
  }

  private prune(now: number) {
    const cut = now - PREFETCH_WINDOW_MS;
    while (this.charges.length && this.charges[0].t <= cut) {
      this.charges.shift();
    }
  }

  /** Octets engagés dans la fenêtre (réels + réservations en vol). */
  usedBytes(now: number): number {
    this.prune(now);
    let s = 0;
    for (const c of this.charges) s += c.bytes;
    return s;
  }

  /** Reste-t-il de la place pour une réservation de `est` octets ? */
  canLaunch(now: number, est: number): boolean {
    this.prune(now);
    return (
      this.runSpent + est <= this.runCap &&
      this.usedBytes(now) + est <= this.winCap
    );
  }

  /** Réserve `est` octets — ne jamais appeler sans canLaunch.
   *  L'entrée retournée est SOLDÉE par settle() à l'arrivée de la
   *  réponse (réelle ou 0 sur échec). */
  launch(now: number, est: number): Charge {
    const c: Charge = {
      t: now,
      est,
      bytes: est,
      epoch: this.epoch,
    };
    this.charges.push(c);
    this.runSpent += est;
    return c;
  }

  /** Solde une réservation avec la taille réelle mesurée (0 si le
   *  fetch a échoué — on ne connaît pas les octets partis). Un settle
   *  tardif (fetch à cheval sur deux runs) ne revient pas charger le
   *  budget du run courant : seul la fenêtre glissante le voit. */
  settle(now: number, charge: Charge, actual: number): void {
    charge.bytes = Math.max(0, actual);
    if (charge.epoch === this.epoch) {
      this.runSpent += charge.bytes - charge.est;
    }
    this.prune(now);
  }
}

/** Planificateur du prefetch : éligibilité des sessions (actives,
 *  transitions, fenêtre d'inactivité), score de priorité, et budget
 *  par connexion. Ne fait AUCUN appel réseau — la couche au-dessus
 *  exécute les `reserve()` et solde les `settle()` à l'arrivée des
 *  réponses. */
export class PrefetchPlanner {
  /** État de la passe précédente : une session inactive n'est
   *  refetchée qu'au moment de sa transition (ou d'une nouvelle
   *  activité), pas à chaque tick — c'est ce qui garde le coût
   *  marginal. */
  private prev = new Map<string, { active: boolean; key: string }>();
  private meters = new Map<string, ConnMeter>();
  /** Passes de report budget consécutives par session — traduit en
   *  bonus de score à la passe suivante (anti-starvation). */
  private deferStreak = new Map<string, number>();
  private readonly hooks: Required<MeterHooks>;

  constructor(hooks: MeterHooks = {}) {
    this.hooks = {
      connState: hooks.connState ?? (() => undefined),
      linkLatency: hooks.linkLatency ?? (() => undefined),
      inTail: hooks.inTail ?? (() => false),
      tailEstimate: hooks.tailEstimate ?? (() => undefined),
      now: hooks.now ?? (() => Date.now()),
    };
  }

  private meterFor(conn: string): ConnMeter {
    let m = this.meters.get(conn);
    if (!m) {
      m = new ConnMeter();
      this.meters.set(conn, m);
    }
    return m;
  }

  /** Prépare une passe : ouvre les budgets des conns candidates et
   *  renvoie les candidates triées par pertinence (budget reporté des
   *  passes précédentes = bonus de score, anti-starvation). Les sauts
   *  effectifs (lien down, congestion, budget) sont comptés par
   *  reserve(), pas bloquants pour les autres conns. */
  plan(now: number, sessions: PlanSession[], currentId?: string): Candidate[] {
    const next = new Map<string, { active: boolean; key: string }>();
    const candidates: Candidate[] = [];
    const conns = new Set<string>();
    for (const s of sessions) {
      // Sentinelles conn_error / entrées hors-ligne : pas de journal
      // joignable — le repli cache sidebar suffit.
      if (!s.id || s.offline || s.conn_error) continue;
      const k = keyOf(s);
      const active = ACTIVE_STATES.has(s.state);
      const akey = `${active ? "1" : "0"}:${s.state}:${s.state_since ?? ""}:${s.last_event_ts ?? ""}`;
      const seen = this.prev.get(k);
      const recentInactive =
        !active && now - lastActivityMs(s) <= INACTIVE_WINDOW_MS;
      const streak = this.deferStreak.get(k) ?? 0;
      const include =
        active ||
        seen?.active === true ||
        (recentInactive && seen?.key !== akey) ||
        // Reportée au budget, au lien ou à la congestion : tant que son
        // rapport n'est pas soldé par un lancement, elle reste candidate
        // — sinon le bonus anti-starvation ne servirait qu'aux sessions
        // déjà éligibles et une fin de session reportée ne repasserait
        // jamais (#565 revue).
        (streak > 0 && recentInactive);
      next.set(k, { active, key: akey });
      if (!include || s.id === currentId) continue;
      const conn = connOf(s);
      conns.add(conn);
      candidates.push({
        session: s,
        key: k,
        conn,
        score:
          candidateScore(
            lastActivityMs(s),
            active,
            this.hooks.inTail(s.id),
          ) + Math.min(streak, DEFER_STREAK_MAX) * SCORE_DEFER_MS,
      });
    }
    this.prev = next;
    // Sessions disparues de la liste : leur série de report tombe —
    // une session supprimée ne doit pas garder son bonus à vie.
    for (const k of this.deferStreak.keys()) {
      if (!next.has(k)) this.deferStreak.delete(k);
    }
    // Les budgets des conns qui n'ont plus de candidate ne sont purgés
    // que lorsque leur fenêtre est vide : une session active → idle →
    // active dans les 5 min doit retrouver SES octets encore engagés,
    // sinon le plafond glissant serait réinitialisé à chaque trou de
    // candidat (#565 revue). usedBytes() élague les charges expirées —
    // 0 = meter réellement vide, suppression sans perte.
    for (const [k, m] of this.meters) {
      if (!conns.has(k) && m.usedBytes(now) === 0) this.meters.delete(k);
    }
    // Conn éligible = état live « ok » ET facteur de congestion > 0.
    // Les candidates des conns suspendues sont exclues AVANT la borne
    // TAIL_MAX : sinon une conn congestionnée remplissant le top-12
    // affamerait les candidates saines au-delà du slice (#565 revue).
    // reserve() garde son garde-fou pour les changements d'état en
    // cours de passe.
    const eligible = new Set<string>();
    for (const conn of conns) {
      const factor = budgetFactor(this.hooks.linkLatency(conn));
      this.meterFor(conn).beginRun(factor);
      if (
        factor > 0 &&
        (this.hooks.connState(conn) ?? "ok") === "ok"
      ) {
        eligible.add(conn);
      }
    }
    // Les plus pertinentes d'abord, bornées au LRU des queues.
    const ranked = candidates.filter((c) => eligible.has(c.conn));
    ranked.sort((a, b) => b.score - a.score);
    return ranked.slice(0, TAIL_MAX);
  }

  /** Octets engagés dans la fenêtre glissante d'une conn (log borné). */
  usedBytes(conn: string, now: number): number {
    return this.meters.get(conn)?.usedBytes(now) ?? 0;
  }

  /** Tente de réserver le budget pour une candidate. Tout échec —
   *  budget, lien, congestion — incrémente la série de la session :
   *  elle reste candidate (plan) et gagne du score jusqu'à passer,
   *  hors « trop gros pour un tick » qui ne sera jamais lançable. */
  reserve(c: Candidate, now: number): ReserveResult {
    const conn = c.conn;
    const defer = () =>
      this.deferStreak.set(
        c.key,
        Math.min((this.deferStreak.get(c.key) ?? 0) + 1, DEFER_STREAK_MAX),
      );
    if ((this.hooks.connState(conn) ?? "ok") !== "ok") {
      defer();
      return { ok: false, reason: "link" };
    }
    if (budgetFactor(this.hooks.linkLatency(conn)) === 0) {
      defer();
      return { ok: false, reason: "congested" };
    }
    const meter = this.meterFor(conn);
    // Estimation par session quand la queue tail en connaît une
    // (rxBytes de la dernière page) — sinon forfait EST.
    const est = Math.max(
      PREFETCH_EST_BYTES,
      this.hooks.tailEstimate(c.session.id) ?? 0,
    );
    // Une page plus grosse que le budget d'un tick entier ne passera
    // jamais — skip franc, sans série de report (sinon elle gonflerait
    // le score pour rien et louperait les autres candidates).
    if (est > PREFETCH_RUN_BYTES) return { ok: false, reason: "budget" };
    if (!meter.canLaunch(now, est)) {
      defer();
      return { ok: false, reason: "budget" };
    }
    this.deferStreak.delete(c.key);
    const charge = meter.launch(now, est);
    return {
      ok: true,
      launch: {
        candidate: c,
        settle: (actual, t) =>
          meter.settle(t ?? this.hooks.now(), charge, actual),
      },
    };
  }
}

/** Stats d'une passe, remises une fois la file vide — télémétrie
 *  bornée (logUi debug côté session-prefetch). */
export interface RunStats {
  launched: number;
  deferredBudget: number;
  deferredLink: number;
  deferredCongested: number;
}

export interface SchedulerOpts {
  /** Requêtes simultanées max (défaut 3 — l'ancien MAX_INFLIGHT). */
  maxInflight?: number;
  /** Vrai tant que la session visible charge/rejoue : les lancements
   *  en attente sont conservés, pas perdus — repris au prochain
   *  done()/submit quand la disponibilité revient. */
  isBusy?: () => boolean;
  /** Appelé une fois par passe quand la file est vide. */
  onDrain?: (stats: RunStats) => void;
  now?: () => number;
}

/** File de lancement du prefetch (#565 revue) : les candidates d'une
 *  passe ne sont PAS toutes tentées d'un coup — la borne de
 *  concurrence (maxInflight) ne laisse partir que quelques fetches au
 *  tick ; les suivantes attendent qu'un slot se libère (done()) et
 *  reçoivent alors leur reserve() — budget, streak anti-starvation et
 *  télémétrie restent exacts. Sans ça les candidates hors top-N ne
 *  voyaient jamais d'échec de budget (donc pas de bonus de report) et
 *  les mêmes sessions gagnantes étaient reforcées par le bonus inTail
 *  — famine durable des autres. */
export class PrefetchScheduler {
  private pending: Candidate[] = [];
  private inflight = new Set<string>();
  private launched = 0;
  private deferred = { budget: 0, link: 0, congested: 0 };
  private drained = false;
  private readonly reserveFn: (
    c: Candidate,
    now: number,
  ) => ReserveResult;
  private readonly startFetch: (c: Candidate, launch: Launch) => void;
  private readonly opts: SchedulerOpts;

  constructor(
    reserveFn: (c: Candidate, now: number) => ReserveResult,
    startFetch: (c: Candidate, launch: Launch) => void,
    opts: SchedulerOpts = {},
  ) {
    this.reserveFn = reserveFn;
    this.startFetch = startFetch;
    this.opts = opts;
  }

  /** Nouvelle passe : remplace la file en attente (les vols en cours
   *  survivent — leur done() libérera un slot pour la suite). */
  submit(candidates: Candidate[]): void {
    this.pending = candidates.filter((c) => !this.inflight.has(c.key));
    this.launched = 0;
    this.deferred = { budget: 0, link: 0, congested: 0 };
    this.drained = false;
    this.pump();
  }

  /** Un fetch s'est terminé — succès ou échec : libère son slot et
   *  tente la candidate suivante de la file. */
  done(key: string): void {
    this.inflight.delete(key);
    this.pump();
  }

  /** Tente de lancer les candidates en attente tant que des slots et
   *  du budget existent. Chaque reserve() est fait AU MOMENT du
   *  lancement : les settles des fetchs terminés entre-temps ont déjà
   *  libéré la fenêtre — plus de candidate gaspillées par un plafond
   *  de concurrence qui n'est pas une contrainte budgétaire. */
  private pump(): void {
    if (this.opts.isBusy?.()) return;
    const now = this.opts.now?.() ?? Date.now();
    const max = this.opts.maxInflight ?? 3;
    while (this.pending.length && this.inflight.size < max) {
      const c = this.pending.shift()!;
      if (this.inflight.has(c.key)) continue;
      const r = this.reserveFn(c, now);
      if (!r.ok) {
        if (r.reason === "link") this.deferred.link++;
        else if (r.reason === "congested") this.deferred.congested++;
        else this.deferred.budget++;
        continue;
      }
      this.inflight.add(c.key);
      this.launched++;
      this.startFetch(c, r.launch);
    }
    if (!this.drained && !this.pending.length) {
      this.drained = true;
      const d = this.deferred;
      this.opts.onDrain?.({
        launched: this.launched,
        deferredBudget: d.budget,
        deferredLink: d.link,
        deferredCongested: d.congested,
      });
    }
  }
}
