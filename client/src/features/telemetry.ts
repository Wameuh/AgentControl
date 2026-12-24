// ---------------------------------------------------------------------------
// Télémétrie perf locale (#297) — agrégat de compteurs/mesures versé dans
// client.log via logUi("info", …) toutes les ~5 min : UNE ligne compacte
// key=value greppable. But : transformer « ça lag » en chiffres
// (diagnostics à l'aveugle : #290, #294).
//
// Surcoût : compteurs scalaires + réservoir borné (256) par métrique de
// latence — pas d'allocation par frappe, performance.now() seul sur le
// chemin chaud. Chaque source est feature-détectée : absent = champ omis,
// jamais d'exception (WebKitGTK n'a ni longtask ni performance.memory).
// Les points chauds du core (rpc/wsclient/bridge) passent par les sondes
// core/probe.ts — injectées ici au démarrage, nulles quand OFF.
//
// Vie privée : métriques uniquement — jamais de contenu ni de chemins.
// ---------------------------------------------------------------------------

import { logUi } from "../core/dom";
import {
  perfProbes,
  type OpenExtra,
  type OpenPhase,
  type WatchdogInfo,
} from "../core/probe";

const FLUSH_MS = 5 * 60_000;
/** Taille du réservoir par métrique de latence (percentiles approchés). */
const RES_CAP = 256;
/** Garde-fou : le nombre de méthodes RPC distinctes reste borné. */
const RPC_MAX_METHODS = 32;

/** Réservoir d'échantillons borné : comptage exact + percentiles
 *  approchés sur un échantillon aléatoire — mémoire constante quelle
 *  que soit la fenêtre. */
class Reservoir {
  private buf: number[] = [];
  private seen = 0;

  add(v: number) {
    this.seen++;
    if (this.buf.length < RES_CAP) {
      this.buf.push(v);
    } else {
      const j = (Math.random() * this.seen) | 0;
      if (j < RES_CAP) this.buf[j] = v;
    }
  }

  get n() {
    return this.seen;
  }

  /** Percentile sur l'échantillon trié (rang le plus proche). */
  pct(p: number): number {
    if (!this.buf.length) return 0;
    const s = [...this.buf].sort((a, b) => a - b);
    return s[Math.min(s.length - 1, Math.floor((p / 100) * s.length))];
  }

  max(): number {
    let m = 0;
    for (const v of this.buf) if (v > m) m = v;
    return m;
  }
}

interface Agg {
  /** Handlers `input` de #input mesurés (≙ frappes). */
  keys: number;
  inH: Reservoir; // durée du handler input (ms)
  inPaint: Reservoir; // délai event → frame (ms)
  ltN: number; // long tasks
  ltTotal: number; // ms cumulés
  ltWorst: number; // pire ms
  flush: Reservoir; // batch render flushLive (ms)
  flushNodes: number; // nœuds .ev ajoutés sur la fenêtre
  fit: Reservoir; // fitInput() (ms)
  wsN: number; // messages WS reçus (mode web)
  wsBytes: number; // octets de charge utile reçus (décompressée si
                   // permessage-deflate est négocié, #561)
  parse: Reservoir; // durée JSON.parse (ms)
  pushN: number; // deliveries d'events Tauri (desktop/Android)
  pushBytes: number; // octets estimés des pushes (#554)
  rpc: Map<string, { n: number; res: Reservoir; rx: number; tx: number }>;
  rpcRx: number; // octets de réponse RPC cumulés (toutes méthodes)
  rpcTx: number; // octets de requête RPC cumulés
  flightMax: number; // pic de concurrence sur la fenêtre
  // #554 — ouverture session, caches, replay, watchdog, transport.
  openN: number; // ouvertures tentées
  openRes: Reservoir; // durée totale par ouverture (ms)
  cache: Map<string, { h: number; m: number }>; // kind → hit/miss
  replayAnnEv: number; // events de replay annoncés (hors ligne open)
  replayAnnBytes: number;
  replayRxEv: number; // events de replay reçus (hors ligne open)
  replayRxBytes: number;
  replayDone: number; // ouvertures soldées par replay_done
  wdExcused: number; // timeouts de sonde excusés (transport vivant)
  wdGrace: number; // … excusés sous flood expliqué (#548)
  wdStrike: number; // strikes de sonde
  wdDead: number; // connexions déclarées mortes
  wdGiant: number; // lignes NDJSON géantes en vidange (rx_partial)
  wdRxBytes: number; // octets rx cumulés pendant les fenêtres watchdog
  transports: Set<string>; // tags transport vus (web/ssh-cli/…)
  // FPS/frametime — frames échantillonnées par fenêtres bornées.
  frameN: number;
  frameMs: number; // somme des deltas inter-frames (ms)
  frameRes: Reservoir; // deltas de frame (ms)
  j16: number; // frames > 16.7 ms
  j33: number; // frames > 33 ms
  j50: number; // frames > 50 ms
}

const freshAgg = (): Agg => ({
  keys: 0,
  inH: new Reservoir(),
  inPaint: new Reservoir(),
  ltN: 0,
  ltTotal: 0,
  ltWorst: 0,
  flush: new Reservoir(),
  flushNodes: 0,
  fit: new Reservoir(),
  wsN: 0,
  wsBytes: 0,
  parse: new Reservoir(),
  pushN: 0,
  pushBytes: 0,
  rpc: new Map(),
  rpcRx: 0,
  rpcTx: 0,
  flightMax: 0,
  openN: 0,
  openRes: new Reservoir(),
  cache: new Map(),
  replayAnnEv: 0,
  replayAnnBytes: 0,
  replayRxEv: 0,
  replayRxBytes: 0,
  replayDone: 0,
  wdExcused: 0,
  wdGrace: 0,
  wdStrike: 0,
  wdDead: 0,
  wdGiant: 0,
  wdRxBytes: 0,
  transports: new Set(),
  frameN: 0,
  frameMs: 0,
  frameRes: new Reservoir(),
  j16: 0,
  j33: 0,
  j50: 0,
});

let agg = freshAgg();
/** Appels RPC en vol — volontairement HORS agg : la jauge est
 *  instantanée et doit survivre au flush 5 min (un RPC long peut
 *  chevaucher deux fenêtres ; son +1/-1 reste apparié par rpc.ts).
 *  Clampée à 0 : un -1 orphelin (télémétrie re-toggleée en vol) ne doit
 *  jamais afficher une concurrence négative. */
let flightNow = 0;
let enabled = false;
let timer = 0;
let po: PerformanceObserver | null = null;

// ---- Sonde temps réel (chemin chaud : une fonction + un push) -------------

export function telemetryActive() {
  return enabled;
}

/** Durée du handler `input` de #input (mesurée côté Composer). */
export function probeInputHandler(ms: number) {
  if (!enabled) return;
  agg.keys++;
  agg.inH.add(ms);
}

/** Délai event → paint : `t0` = performance.now() au début du handler ;
 *  la sonde rAF s'exécute en fin de frame (enregistrée après le rAF de
 *  coalescence UI du composer) → delta ≈ jusqu'au paint. */
export function probeInputPaint(t0: number) {
  if (!enabled) return;
  requestAnimationFrame(() => {
    if (enabled) agg.inPaint.add(performance.now() - t0);
  });
}

/** Batch render des events live (ChatView.flushLive) : durée + nœuds. */
export function probeDomFlush(ms: number, nodes: number) {
  if (!enabled) return;
  agg.flush.add(ms);
  agg.flushNodes += nodes;
}

/** Durée de fitInput() (Composer) — suspect n°1 des lag de frappe. */
export function probeFitInput(ms: number) {
  if (!enabled) return;
  agg.fit.add(ms);
}

// ---- #554 : phases d'ouverture, caches, replay, watchdog, transport ----

interface OpenPhaseRec {
  name: string;
  ms: number; // depuis la phase précédente (total via t0 à part)
  n?: number;
  rx?: number;
  tx?: number;
  note?: string; // annotation key=value (ex. cat=hit)
}

/** Ouverture de conversation en cours — les phases s'accumulent jusqu'à
 *  "done" (pas de replay annoncé) ou "replay_done" (replay drainé) ; une
 *  ouverture abandonnée (open plus récent, flush 5 min) est soldée
 *  `partial=1` — jamais de perte silencieuse. */
interface OpenRec {
  sid: string;
  t0: number;
  last: number;
  phases: OpenPhaseRec[];
  annEv: number;
  annBytes: number;
}

let openRec: OpenRec | null = null;
/** Dernier rx_bytes cumulés par conn — le delta entre deux événements
 *  watchdog mesure le volume reçu pendant la fenêtre de congestion. */
const wdRxLast = new Map<string, number>();

function flushOpen(rec: OpenRec, partial: boolean) {
  const parts = [
    `telemetry open ${rec.sid}:`,
    `total=${ms(performance.now() - rec.t0)}ms`,
  ];
  if (partial) parts.push("partial=1");
  for (const ph of rec.phases) {
    let s = `${ph.name}=${ms(ph.ms)}ms`;
    if (ph.n != null) s += ` n=${ph.n}`;
    if (ph.rx != null) s += ` rx=${kb(ph.rx)}`;
    if (ph.tx != null) s += ` tx=${kb(ph.tx)}`;
    parts.push(s);
    if (ph.note) parts.push(ph.note);
  }
  if (rec.annEv || rec.annBytes)
    parts.push(`replay_ann=${rec.annEv}ev/${kb(rec.annBytes)}`);
  logUi("info", parts.join(" "));
}

function noteOpen(phase: OpenPhase, x: OpenExtra = {}) {
  const now = performance.now();
  if (phase === "start") {
    agg.openN++;
    // Une ouverture jamais soldée est refermée avant la nouvelle — sa
    // ligne part tout de même (diagnostic d'un open avorté).
    if (openRec) flushOpen(openRec, true);
    openRec = {
      sid: x.sid ?? "?",
      t0: now,
      last: now,
      phases: [],
      annEv: 0,
      annBytes: 0,
    };
    return;
  }
  if (phase === "replay") {
    // Annonce subscribe : rattachée à l'open en cours, sinon agrégée
    // seule (open déjà soldé ou jamais ouvert — ex. resubscribe).
    if (openRec) {
      openRec.annEv = x.replayEv ?? 0;
      openRec.annBytes = x.replayBytes ?? 0;
    } else {
      agg.replayAnnEv += x.replayEv ?? 0;
      agg.replayAnnBytes += x.replayBytes ?? 0;
    }
    return;
  }
  const rec = openRec;
  if (!rec) {
    // replay_done hors fenêtre d'open (open soldé « done » sans attendre
    // le drain — annonce nulle côté client) : compteurs agrégés seuls.
    if (phase === "replay_done") {
      agg.replayDone++;
      agg.replayRxEv += x.n ?? 0;
      agg.replayRxBytes += x.rx ?? 0;
    }
    return;
  }
  if (phase === "done" || phase === "replay_done") {
    rec.phases.push({
      name: phase === "replay_done" ? "replay" : "done",
      ms: now - rec.last,
      n: x.n,
      rx: x.rx,
    });
    rec.last = now;
    agg.openRes.add(now - rec.t0);
    if (phase === "replay_done") agg.replayDone++;
    flushOpen(rec, false);
    openRec = null;
    return;
  }
  rec.phases.push({
    name: phase,
    ms: now - rec.last,
    n: x.n,
    rx: x.rx,
    tx: x.tx,
    note: x.note,
  });
  rec.last = now;
}

function noteCache(kind: string, hit: boolean) {
  let e = agg.cache.get(kind);
  if (!e) {
    e = { h: 0, m: 0 };
    agg.cache.set(kind, e);
  }
  if (hit) e.h++;
  else e.m++;
}

function noteWatchdog(kind: string, info?: WatchdogInfo) {
  if (kind === "excused") agg.wdExcused++;
  else if (kind === "grace") agg.wdGrace++;
  else if (kind === "strike") agg.wdStrike++;
  else if (kind === "dead") agg.wdDead++;
  else if (kind === "giant") agg.wdGiant++;
  if (info?.conn) {
    const tag = transportTag(info.conn);
    if (tag) agg.transports.add(tag);
  }
  if (info?.rxBytes != null) {
    const key = info.conn ?? "?";
    const last = wdRxLast.get(key);
    // last null → base posée sans delta ; rxBytes < last → compteur
    // remis à zéro (reconnexion) : le cumul courant est le delta.
    const delta =
      last == null ? 0 : info.rxBytes >= last ? info.rxBytes - last : info.rxBytes;
    agg.wdRxBytes += delta;
    wdRxLast.set(key, info.rxBytes);
  }
}

/** Tag de transport sans information sensible : le préfixe de la clé
 *  de connexion (ssh:/ssh-native:/tcp:/local/web) — jamais l'hôte. */
function transportTag(conn: string): string {
  if (!conn || conn === "web") return "web";
  const p = conn.split(":", 1)[0];
  if (p === "ssh") return "ssh-cli";
  if (p === "ssh-native") return "ssh-native";
  if (p === "tcp") return "tcp";
  if (p === "local") return "local";
  return p || "?";
}

// ---- Sondes core (features → core via perfProbes) ------------------------

function wireCoreProbes() {
  perfProbes.rpc = (method, ms, rx = 0, tx = 0) => {
    if (!enabled) return;
    // Totaux globales AVANT le cap : rpcbytes doit rester complet même
    // quand la table par méthode (RPC_MAX_METHODS) sature.
    agg.rpcRx += rx;
    agg.rpcTx += tx;
    let e = agg.rpc.get(method);
    if (!e) {
      if (agg.rpc.size >= RPC_MAX_METHODS) return;
      e = { n: 0, res: new Reservoir(), rx: 0, tx: 0 };
      agg.rpc.set(method, e);
    }
    e.n++;
    e.res.add(ms);
    e.rx += rx;
    e.tx += tx;
  };
  perfProbes.rpcFlight = (d) => {
    if (!enabled) return;
    flightNow = Math.max(0, flightNow + d);
    if (flightNow > agg.flightMax) agg.flightMax = flightNow;
  };
  perfProbes.wsMsg = (bytes, parseMs) => {
    if (!enabled) return;
    agg.wsN++;
    agg.wsBytes += bytes;
    agg.parse.add(parseMs);
  };
  perfProbes.push = (bytes) => {
    if (!enabled) return;
    agg.pushN++;
    agg.pushBytes += bytes ?? 0;
  };
  perfProbes.open = (phase, x) => {
    if (enabled) noteOpen(phase, x);
  };
  perfProbes.watchdog = (kind, info) => {
    if (enabled) noteWatchdog(kind, info);
  };
  perfProbes.cache = (kind, hit) => {
    if (enabled) noteCache(kind, hit);
  };
  perfProbes.transport = (conn) => {
    if (!enabled) return;
    const tag = transportTag(conn);
    if (tag) agg.transports.add(tag);
  };
}

// ---- Sondes features (chat-view / connections → télémétrie) --------------

/** Phase de la timeline d'ouverture (voir OpenPhase dans core/probe). */
export function probeOpen(phase: OpenPhase, extra?: OpenExtra) {
  if (enabled) noteOpen(phase, extra);
}

/** Compteur watchdog : "excused" | "grace" | "strike" | "dead" | "giant". */
export function probeWatchdog(kind: string, info?: WatchdogInfo) {
  if (enabled) noteWatchdog(kind, info);
}

/** Cache conversation/catalogues/tail : hit ou miss. */
export function probeCache(kind: string, hit: boolean) {
  if (enabled) noteCache(kind, hit);
}

/** Connexion (re)établie — tag de transport pour la ligne de flush. */
export function probeTransport(conn: string) {
  if (!enabled) return;
  const tag = transportTag(conn);
  if (tag) agg.transports.add(tag);
}

// ---- Observateurs (démarrés seulement quand la télémétrie est ON) --------

function attachLongtask() {
  try {
    if (
      typeof PerformanceObserver !== "function" ||
      !PerformanceObserver.supportedEntryTypes?.includes("longtask")
    )
      return;
    po = new PerformanceObserver((list) => {
      for (const e of list.getEntries()) {
        agg.ltN++;
        agg.ltTotal += e.duration;
        if (e.duration > agg.ltWorst) agg.ltWorst = e.duration;
      }
    });
    po.observe({ entryTypes: ["longtask"] });
  } catch {
    // API présente mais observe() refusé (WebKitGTK ancien) — on laisse
    // le champ longtasks omis plutôt que de casser le boot.
    po = null;
  }
}

// ---- Échantillonnage FPS/frametime ----------------------------------------
// ⚠️ Une boucle rAF permanente entretiendrait la présentation de frames en
// continu (GPU/batterie) et fausserait la mesure sur machine chargée —
// le lag recherché. On échantillonne donc par fenêtres bornées :
// ~FPS_ON_MS de deltas inter-frames puis FPS_OFF_MS de pause (~17 % de
// duty cycle), uniquement onglet visible + toggle ON. Un rAF pending ne
// doit jamais survivre à un passage hidden (son delta géant au retour
// polluerait les stats) → la boucle est arrêtée net sur visibilitychange.
const FPS_ON_MS = 5_000;
const FPS_OFF_MS = 25_000;

let fpsRaf = 0;
let fpsWake = 0;
let fpsBudget = 0;
let lastFrame = -1;

const fpsVisible = () => document.visibilityState === "visible";

function fpsStartWindow() {
  if (fpsRaf || fpsWake || !enabled || !fpsVisible()) return;
  fpsBudget = FPS_ON_MS;
  lastFrame = -1;
  fpsRaf = requestAnimationFrame(fpsTick);
}

function fpsKick() {
  if (!enabled || !fpsVisible() || fpsRaf || fpsWake) return;
  fpsStartWindow();
}

function fpsStopLoop() {
  if (fpsRaf) cancelAnimationFrame(fpsRaf);
  fpsRaf = 0;
}

/** Fin de fenêtre ON → pause OFF, puis nouvelle fenêtre (tant que
 *  visible + ON). */
function fpsPause() {
  fpsStopLoop();
  if (!fpsWake) {
    fpsWake = window.setTimeout(() => {
      fpsWake = 0;
      fpsStartWindow();
    }, FPS_OFF_MS);
  }
}

function onVisibility() {
  if (!enabled) return;
  if (fpsVisible()) {
    fpsKick();
  } else {
    fpsStopLoop();
    if (fpsWake) {
      window.clearTimeout(fpsWake);
      fpsWake = 0;
    }
  }
}

function recordFrame(d: number) {
  const a = agg;
  a.frameN++;
  a.frameMs += d;
  a.frameRes.add(d);
  if (d > 16.7) a.j16++;
  if (d > 33) a.j33++;
  if (d > 50) a.j50++;
}

function fpsTick(t: number) {
  fpsRaf = 0;
  if (lastFrame >= 0) {
    const d = t - lastFrame;
    lastFrame = t;
    fpsBudget -= d;
    recordFrame(d);
    if (fpsBudget <= 0) {
      fpsPause();
      return;
    }
  } else {
    lastFrame = t;
  }
  fpsRaf = requestAnimationFrame(fpsTick);
}

// ---- Formatage ------------------------------------------------------------

const ms = (v: number) => String(Math.round(v * 10) / 10);
const kb = (b: number) => (b / 1024).toFixed(0) + "k";
/** Compact : 999 → "999", 1234 → "1.2k", 2.1M → "2.1M". */
const cnt = (n: number) =>
  n >= 1_000_000
    ? (n / 1_000_000).toFixed(1) + "M"
    : n >= 1000
      ? (n / 1000).toFixed(1) + "k"
      : String(n);

function buildLine(tag: string): string {
  const a = agg;
  const p: string[] = [`telemetry ${tag}:`, `keys=${a.keys}`];
  if (a.inH.n)
    p.push(
      `input_h_n=${a.inH.n}`,
      `input_h_p50=${ms(a.inH.pct(50))}`,
      `input_h_p95=${ms(a.inH.pct(95))}`,
      `input_h_max=${ms(a.inH.max())}`,
    );
  if (a.inPaint.n)
    p.push(
      `input_paint_n=${a.inPaint.n}`,
      `input_paint_p50=${ms(a.inPaint.pct(50))}`,
      `input_paint_p95=${ms(a.inPaint.pct(95))}`,
      `input_paint_max=${ms(a.inPaint.max())}`,
    );
  if (a.ltN) p.push(`longtasks=${a.ltN}/${Math.round(a.ltTotal)}/${Math.round(a.ltWorst)}`);
  if (a.flush.n)
    p.push(
      `domflush=${a.flush.n}`,
      `domflush_p95=${ms(a.flush.pct(95))}`,
      `domflush_max=${ms(a.flush.max())}`,
      `domnodes=${a.flushNodes}`,
    );
  if (a.fit.n)
    p.push(`fit=${a.fit.n}`, `fit_p95=${ms(a.fit.pct(95))}`, `fit_max=${ms(a.fit.max())}`);
  if (a.wsN)
    p.push(`ws=${a.wsN}/${kb(a.wsBytes)}`, `parse_p95=${ms(a.parse.pct(95))}`);
  if (a.pushN) p.push(`push=${a.pushN}/${kb(a.pushBytes)}`);
  if (a.rpc.size) {
    const top = [...a.rpc.entries()]
      .sort((x, y) => y[1].n - x[1].n)
      .slice(0, 3)
      .map(([m, e]) => `${m}:${e.n}/${ms(e.res.pct(95))}ms/${kb(e.rx)}rx/${kb(e.tx)}tx`)
      .join(",");
    p.push(`rpc=${top}`, `rpcbytes=${kb(a.rpcRx)}/${kb(a.rpcTx)}`);
  }
  if (a.flightMax || flightNow) p.push(`rpc_flight=${flightNow}/${a.flightMax}`);
  // #554 — caches, replay, watchdog, transport, ouvertures.
  if (a.cache.size) {
    const c = [...a.cache.entries()]
      .map(([k, e]) => `${k}:${e.h}/${e.m}`)
      .join(",");
    p.push(`cache=${c}`);
  }
  if (a.replayAnnEv || a.replayAnnBytes || a.replayRxEv || a.replayRxBytes)
    p.push(
      `replay=ann${cnt(a.replayAnnEv)}ev/${kb(a.replayAnnBytes)}` +
        ` rx${cnt(a.replayRxEv)}ev/${kb(a.replayRxBytes)} done${a.replayDone}`,
    );
  if (a.wdExcused + a.wdGrace + a.wdStrike + a.wdDead + a.wdGiant)
    p.push(
      `watchdog=exc${a.wdExcused}/grace${a.wdGrace}/strike${a.wdStrike}` +
        `/dead${a.wdDead}/giant${a.wdGiant} rx${kb(a.wdRxBytes)}`,
    );
  if (a.transports.size)
    p.push(`transports=${[...a.transports].sort().join("+")}`);
  if (a.openN)
    p.push(`opens=${a.openN}`, `open_p95=${ms(a.openRes.pct(95))}ms`);
  const mem = (performance as { memory?: { usedJSHeapSize: number } }).memory;
  if (mem) p.push(`heap=${Math.round(mem.usedJSHeapSize / 1048576)}MB`);
  p.push(`nodes=${cnt(document.getElementsByTagName("*").length)}`);
  const ev = document.getElementById("events");
  if (ev) p.push(`ev_children=${cnt(ev.childElementCount)}`);
  // FPS/frametime sur les fenêtres échantillonnées : fps moyen,
  // low1 = 1000/p99 frametime (le « 1 % bas »), p95 frametime, part de
  // frames >16.7/>33/>50 ms. frame_n donne la taille d'échantillon.
  if (a.frameN) {
    const p99 = a.frameRes.pct(99);
    const pct = (n: number) => `${Math.round((100 * n) / a.frameN)}%`;
    p.push(
      `fps=${Math.round((a.frameN * 1000) / a.frameMs)}`,
      `low1=${p99 > 0 ? Math.round(1000 / p99) : 0}`,
      `frame_p95=${ms(a.frameRes.pct(95))}ms`,
      `frame_n=${a.frameN}`,
      `j16=${pct(a.j16)}`,
      `j33=${pct(a.j33)}`,
      `j50=${pct(a.j50)}`,
    );
  }
  return p.join(" ");
}

function finish() {
  // Une ouverture jamais soldée ( replay annoncé non drainé, open
  // avorté sans successeur) produit sa ligne ici — bornée par le
  // flush, jamais perdue.
  if (openRec) {
    flushOpen(openRec, true);
    openRec = null;
  }
  logUi("info", buildLine("5m"));
  agg = freshAgg();
}

// ---- Cycle de vie ----------------------------------------------------------

function start() {
  if (timer) return;
  wireCoreProbes();
  attachLongtask();
  document.addEventListener("visibilitychange", onVisibility);
  fpsKick();
  timer = window.setInterval(finish, FLUSH_MS);
}

function stop() {
  if (!timer) return;
  window.clearInterval(timer);
  timer = 0;
  document.removeEventListener("visibilitychange", onVisibility);
  fpsStopLoop();
  if (fpsWake) {
    window.clearTimeout(fpsWake);
    fpsWake = 0;
  }
  po?.disconnect();
  po = null;
  perfProbes.rpc = perfProbes.rpcFlight = perfProbes.wsMsg =
    perfProbes.push = perfProbes.open = perfProbes.watchdog =
    perfProbes.cache = perfProbes.transport = null;
  openRec = null;
  wdRxLast.clear();
  flightNow = 0;
  agg = freshAgg();
}

export function setTelemetryEnabled(on: boolean) {
  if (on === enabled) return;
  enabled = on;
  if (on) start();
  else stop();
}

// ---- Préférence (checkbox Paramètres → Diagnostics) -----------------------

export const telemetryPref = () => localStorage.getItem("ac-telemetry") !== "0";

export function setTelemetryPref(on: boolean) {
  localStorage.setItem("ac-telemetry", on ? "1" : "0");
  setTelemetryEnabled(on);
}

/** Boot : expose le dump debug et applique la préférence persistée.
 *  `window.__telemetry()` écrit l'agrégat courant dans client.log sans
 *  reset — pour corréler un lag « à chaud ». */
export function initTelemetry() {
  (window as { __telemetry?: () => string }).__telemetry = () => {
    const line = buildLine("dump");
    logUi("info", line);
    return line;
  };
  setTelemetryEnabled(telemetryPref());
}
