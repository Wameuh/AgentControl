// ---------------------------------------------------------------------------
// Graphe « Activité » du backlog — canvas maison (pas de lib de chart,
// choix délibéré du client) : axes gradués, ticks temporels adaptés à la
// fenêtre, tooltip crosshair au survol (tap = pointerdown sur tactile),
// double échelle Y (items à gauche, workers à droite — les compteurs
// d'items et de workers ont des ordres de grandeur trop différents pour
// une échelle commune, audit #541), séries masquables via la légende.
// Dessin ×DPR aux couleurs des vars thème → lisible clair et sombre.
// ---------------------------------------------------------------------------

import { esc } from "../core/dom";
import { q } from "../core/escape";
import { themeRgb } from "../core/chrome";
import { icon } from "../ui/icons";
import { getLang, t, type Key } from "../i18n";

export type SeriesKey = "pending" | "wip" | "workers_alive" | "working";

/** Sample du journal orch (1 point par tick) — séries du graphe. */
export interface ChartSample {
  ts?: number;
  pending?: number;
  wip?: number;
  workers_alive?: number;
  working?: number;
}

interface SeriesDef {
  key: SeriesKey;
  /** Var CSS thème de la courbe (palette d'états --st-* / --ok —
   *  pas d'alias d'accent : --accent devient --violet sous l'accent
   *  violet et recollerait wip sur working). */
  cssVar: string;
  labelKey: Key;
  /** L = compteurs d'items (pending/wip), R = workers. */
  axis: "L" | "R";
}

export const CHART_SERIES: SeriesDef[] = [
  { key: "pending", cssVar: "--st-wait", labelKey: "bl_pending", axis: "L" },
  { key: "wip", cssVar: "--st-busy", labelKey: "bl_wip", axis: "L" },
  { key: "workers_alive", cssVar: "--ok", labelKey: "bl_m_workers", axis: "R" },
  { key: "working", cssVar: "--st-compact", labelKey: "bl_m_working", axis: "R" },
];

const seriesDef = (k: SeriesKey): SeriesDef =>
  CHART_SERIES.find((s) => s.key === k) ?? CHART_SERIES[0];

/** Décimation régulière — le serveur borne déjà la série (~40 Kio),
 *  ce plafond ne sert que de garde-fou client. */
const MAX_PTS = 800;

function decimate(samples: ChartSample[]): ChartSample[] {
  const pts = [...samples].sort((a, b) => (a.ts ?? 0) - (b.ts ?? 0));
  const stride = Math.max(1, Math.ceil(pts.length / MAX_PTS));
  if (stride === 1) return pts;
  const out: ChartSample[] = [];
  pts.forEach((s, i) => {
    if (i % stride === 0 || i === pts.length - 1) out.push(s);
  });
  return out;
}

/** Échelle « nice » pour compteurs : pas ∈ {1,2,2.5,5}×10ⁿ giving ≥4
 *  graduations ; labels entiers tant que max ≤ 20 (pas de « 0,25 »
 *  sur des compteurs d'items). */
function axisScale(maxV: number): { top: number; step: number } {
  const m = Math.max(maxV, 1);
  let step: number;
  if (m <= 20) {
    step = Math.max(1, Math.ceil(m / 4));
  } else {
    const mag = 10 ** Math.floor(Math.log10(m / 4));
    const n = (m / 4) / mag;
    step = (n <= 1 ? 1 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 5 ? 5 : 10) * mag;
  }
  const top = Math.max(step, Math.ceil(m / step) * step);
  return { top, step };
}

/** Pas de temps candidats pour les ticks X — le premier ≥ span/6
 *  donne ~6 ticks ou moins, lisibles même à 240 px. */
const X_STEPS = [
  900, 1800, 3600, 7200, 14400, 21600, 43200, 86400, 129600, 172800,
  259200, 345600, 604800,
];

function xTicks(
  t0: number,
  t1: number,
): { ts: number; label: string; step: number }[] {
  const span = Math.max(1, t1 - t0);
  const step = X_STEPS.find((s) => s >= span / 6) ?? X_STEPS[X_STEPS.length - 1];
  const fmt = (ts: number) => {
    const d = new Date(ts * 1000);
    const lang = getLang();
    if (step < 86400) {
      // Fenêtre ≤ ~1 j : heure seule (ou HH:MM sous 2 h de pas).
      return step < 7200
        ? d.toLocaleTimeString(lang, {
            hour: "2-digit",
            minute: "2-digit",
            hour12: false,
          })
        : d.toLocaleTimeString(lang, { hour: "2-digit", hour12: false });
    }
    return d.toLocaleDateString(lang, { day: "numeric", month: "short" });
  };
  const out: { ts: number; label: string; step: number }[] = [];
  const first = Math.ceil(t0 / step) * step;
  for (let ts = first; ts <= t1 + 1e-6; ts += step) {
    out.push({ ts, label: fmt(ts), step });
  }
  return out;
}

/** Géométrie du tracé — partagée entre drawChart (rendu) et le binding
 *  de survol (cssX → index de sample) pour que crosshair et tooltip
 *  visent exactement les mêmes points. */
export interface ChartGeom {
  pts: ChartSample[];
  t0: number;
  span: number;
  w: number;
  h: number;
  padL: number;
  padR: number;
  padT: number;
  padB: number;
  iw: number;
  ih: number;
  /** Échelles par axe — null = axe masqué (aucune série visible). */
  scaleL: { top: number; step: number } | null;
  scaleR: { top: number; step: number } | null;
  maxL: number;
  maxR: number;
}

export function chartGeom(
  canvas: HTMLCanvasElement,
  samples: ChartSample[],
  hidden: ReadonlySet<SeriesKey>,
): ChartGeom | null {
  const pts = decimate(samples);
  if (!pts.length) return null;
  const w = canvas.clientWidth || canvas.parentElement?.clientWidth || 240;
  const h = canvas.clientHeight || 120;
  const vis = CHART_SERIES.filter((s) => !hidden.has(s.key));
  let maxL = 0;
  let maxR = 0;
  for (const s of pts) {
    for (const d of vis) {
      const v = s[d.key] ?? 0;
      if (d.axis === "L") maxL = Math.max(maxL, v);
      else maxR = Math.max(maxR, v);
    }
  }
  const showL = vis.some((s) => s.axis === "L");
  const showR = vis.some((s) => s.axis === "R");
  const padL = showL ? 30 : 8;
  const padR = showR ? 30 : 8;
  const padT = 14;
  const padB = 14;
  const iw = Math.max(1, w - padL - padR);
  const ih = Math.max(1, h - padT - padB);
  const t0 = pts[0].ts ?? 0;
  const t1 = pts[pts.length - 1].ts ?? t0;
  return {
    pts,
    t0,
    span: Math.max(1e-9, t1 - t0),
    w,
    h,
    padL,
    padR,
    padT,
    padB,
    iw,
    ih,
    scaleL: showL ? axisScale(maxL) : null,
    scaleR: showR ? axisScale(maxR) : null,
    maxL,
    maxR,
  };
}

/** Index du sample le plus proche de cssX (recherche binaire sur ts). */
export function nearestIndex(g: ChartGeom, cssX: number): number {
  const fx = Math.min(1, Math.max(0, (cssX - g.padL) / g.iw));
  const target = g.t0 + fx * g.span;
  const ts = (s: ChartSample) => s.ts ?? g.t0;
  let lo = 0;
  let hi = g.pts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (ts(g.pts[mid]) < target) lo = mid + 1;
    else hi = mid;
  }
  if (lo > 0 && Math.abs(ts(g.pts[lo - 1]) - target) <= Math.abs(ts(g.pts[lo]) - target)) {
    return lo - 1;
  }
  return lo;
}

/** Hauteur y d'une valeur pour une série donnée (échelle de son axe). */
function yOf(g: ChartGeom, def: SeriesDef, v: number): number {
  const sc = def.axis === "L" ? g.scaleL : g.scaleR;
  const top = sc?.top ?? 1;
  return g.padT + g.ih - (v / top) * g.ih;
}

/** Dessine le graphe complet (fond transparent — le parent porte le
 *  fond). `hoverX` = position CSS px du crosshair (null = rien). */
export function drawChart(
  canvas: HTMLCanvasElement,
  samples: ChartSample[] | undefined,
  opts: { hidden?: ReadonlySet<SeriesKey>; hoverX?: number | null } = {},
): void {
  const hidden = opts.hidden ?? new Set<SeriesKey>();
  const w = canvas.clientWidth || canvas.parentElement?.clientWidth || 240;
  const h = canvas.clientHeight || 120;
  const dpr = window.devicePixelRatio || 1;
  const pw = Math.round(w * dpr);
  const ph = Math.round(h * dpr);
  if (canvas.width !== pw || canvas.height !== ph) {
    canvas.width = pw;
    canvas.height = ph;
  }
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  const g = chartGeom(canvas, samples ?? [], hidden);
  if (!g) return;
  const { pts, t0, span, iw, ih, padL, padR, padT, padB } = g;

  const dim = themeRgb("--dim") ?? "#888";
  const fg = themeRgb("--fg") ?? "#eee";
  ctx.font = "8.5px ui-monospace, SFMono-Regular, monospace";
  ctx.lineWidth = 1;

  // --- Grille + graduations Y -------------------------------------------
  // Les lignes de grille suivent l'axe visible prioritaire (gauche si
  // des séries items sont affichées, sinon droite) ; l'autre axe n'a
  // que ses labels — deux jeux de ticks sur une hauteur de 120 px
  // seríaient illisibles.
  const gridScale = g.scaleL ?? g.scaleR;
  if (gridScale) {
    ctx.strokeStyle = dim;
    ctx.globalAlpha = 0.22;
    const n = Math.round((gridScale.top - 0) / gridScale.step);
    for (let i = 0; i <= n; i++) {
      const v = i * gridScale.step;
      const y = padT + ih - (v / gridScale.top) * ih;
      ctx.beginPath();
      ctx.moveTo(padL, y);
      ctx.lineTo(w - padR, y);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;
  }
  const yLabels = (
    sc: { top: number; step: number } | null,
    side: "L" | "R",
  ) => {
    if (!sc) return;
    const n = Math.round(sc.top / sc.step);
    ctx.fillStyle = dim;
    ctx.textAlign = side === "L" ? "right" : "left";
    const x = side === "L" ? padL - 4 : w - padR + 4;
    for (let i = 0; i <= n; i++) {
      const v = i * sc.step;
      const y = padT + ih - (v / sc.top) * ih;
      ctx.fillText(String(Math.round(v * 10) / 10), x, y + 3);
    }
  };
  yLabels(g.scaleL, "L");
  yLabels(g.scaleR, "R");

  // --- Ticks X ------------------------------------------------------------
  const xt = xTicks(t0, t0 + span);
  ctx.fillStyle = dim;
  ctx.textAlign = "center";
  ctx.strokeStyle = dim;
  ctx.globalAlpha = 0.35;
  for (const t of xt) {
    const x = padL + ((t.ts - t0) / span) * iw;
    ctx.beginPath();
    ctx.moveTo(x, padT + ih);
    ctx.lineTo(x, padT + ih + 3);
    ctx.stroke();
    ctx.globalAlpha = 1;
    ctx.fillText(t.label, x, h - 4);
    ctx.globalAlpha = 0.35;
  }
  ctx.globalAlpha = 1;

  // --- Séries ---------------------------------------------------------------
  const vis = CHART_SERIES.filter((s) => !hidden.has(s.key));
  for (const def of vis) {
    const col = themeRgb(def.cssVar) ?? dim;
    ctx.strokeStyle = col;
    ctx.fillStyle = col;
    ctx.lineWidth = 1.6;
    ctx.beginPath();
    let first = true;
    for (const s of pts) {
      const x = padL + (((s.ts ?? t0) - t0) / span) * iw;
      const y = yOf(g, def, s[def.key] ?? 0);
      if (first) {
        ctx.moveTo(x, y);
        first = false;
      } else {
        ctx.lineTo(x, y);
      }
    }
    ctx.stroke();
    if (pts.length === 1) {
      const y = yOf(g, def, pts[0][def.key] ?? 0);
      ctx.beginPath();
      ctx.arc(padL, y, 2.5, 0, 7);
      ctx.fill();
    }
  }

  // --- Crosshair + points survolés ------------------------------------------
  if (opts.hoverX != null && opts.hoverX >= padL && opts.hoverX <= w - padR) {
    const idx = nearestIndex(g, opts.hoverX);
    const s = pts[idx];
    const sx = padL + (((s.ts ?? t0) - t0) / span) * iw;
    ctx.strokeStyle = dim;
    ctx.globalAlpha = 0.6;
    ctx.setLineDash([3, 3]);
    ctx.beginPath();
    ctx.moveTo(sx, padT);
    ctx.lineTo(sx, padT + ih);
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.globalAlpha = 1;
    for (const def of vis) {
      const col = themeRgb(def.cssVar) ?? dim;
      const y = yOf(g, def, s[def.key] ?? 0);
      ctx.fillStyle = col;
      ctx.strokeStyle = fg;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.arc(sx, y, 2.6, 0, 7);
      ctx.fill();
      ctx.stroke();
    }
  }

  // --- Captions d'axes (en haut, discrètes) ---------------------------------
  ctx.font = "8px ui-monospace, SFMono-Regular, monospace";
  ctx.fillStyle = dim;
  ctx.textAlign = "left";
  if (g.scaleL) ctx.fillText(t("bl_m_items"), padL, 9);
  if (g.scaleR) {
    ctx.textAlign = "right";
    ctx.fillText(t("bl_m_workers"), w - padR, 9);
  }
}

/** Legend chips — un chip par série, clic = masquer/afficher (état
 *  `off` = série masquée). Partagé vue réduite et overlay. */
export function legendChipsHtml(hidden: ReadonlySet<SeriesKey>): string {
  return CHART_SERIES.map(
    (d) =>
      `<span class="bl-m-chip${hidden.has(d.key) ? " off" : ""}" ` +
      `data-series="${d.key}" role="button" tabindex="0" ` +
      `title="${q(esc(t("bl_m_series")))}">` +
      `<i class="bl-m-dot" style="background:var(${d.cssVar})"></i>` +
      `${esc(t(d.labelKey))}</span>`,
  ).join("");
}

function nearestX(g: ChartGeom, idx: number): number {
  const s = g.pts[idx];
  return g.padL + (((s.ts ?? g.t0) - g.t0) / g.span) * g.iw;
}

/** Attache survol/tap sur un canvas de graphe. `getSamples`/`getHidden`
 *  sont des getters — les données et la légende évoluent entre deux
 *  événements sans ré-attacher. Retourne la fonction de détachement. */
export function bindChartHover(
  canvas: HTMLCanvasElement,
  getSamples: () => ChartSample[] | undefined,
  getHidden: () => ReadonlySet<SeriesKey>,
  onHover: (x: number | null) => void,
): () => void {
  const wrap = canvas.parentElement;
  if (!wrap) return () => {};
  wrap.classList.add("bl-m-chart");
  let tip = wrap.querySelector<HTMLDivElement>(":scope > .bl-m-tip");
  if (!tip) {
    tip = document.createElement("div");
    tip.className = "bl-m-tip";
    tip.hidden = true;
    wrap.appendChild(tip);
  }
  const tipEl = tip;

  const geom = () =>
    chartGeom(canvas, getSamples() ?? [], getHidden());
  const hide = () => {
    tipEl.hidden = true;
    onHover(null);
  };
  // Tap tactile : le pointeur disparaît juste après pointerup
  // (pointerleave immédiat, spec Pointer Events) — le tooltip est
  // épinglé (`sticky`) jusqu'au prochain appui hors graphe ou à un
  // timeout court, sinon il ne ferait que flasher.
  let sticky = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const clearTimer = () => {
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
  };
  const dismiss = () => {
    sticky = false;
    clearTimer();
    hide();
  };
  const move = (e: PointerEvent) => {
    const g = geom();
    if (!g) {
      dismiss();
      return;
    }
    const rect = canvas.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const idx = nearestIndex(g, x);
    showTip(g, getHidden(), tipEl, wrap, idx);
    onHover(x);
    if (e.pointerType === "touch") {
      sticky = true;
      clearTimer();
      timer = setTimeout(dismiss, 4000);
    } else {
      sticky = false;
      clearTimer();
    }
  };
  // leave/cancel : souris → toujours masquer ; tactile → masquer
  // seulement si rien n'est épinglé (le tap laisse sticky=true,
  // un pointercancel de scroll ne doit pas effacer la lecture).
  const leave = (e: PointerEvent) => {
    if (e.pointerType === "touch" && sticky) return;
    dismiss();
  };
  // Appui en dehors du graphe → referme l'infobulle épinglée.
  const docDown = (e: PointerEvent) => {
    if (sticky && !wrap.contains(e.target as Node | null)) dismiss();
  };
  canvas.addEventListener("pointermove", move);
  canvas.addEventListener("pointerdown", move);
  canvas.addEventListener("pointerleave", leave);
  canvas.addEventListener("pointercancel", leave);
  document.addEventListener("pointerdown", docDown);
  return () => {
    canvas.removeEventListener("pointermove", move);
    canvas.removeEventListener("pointerdown", move);
    canvas.removeEventListener("pointerleave", leave);
    canvas.removeEventListener("pointercancel", leave);
    document.removeEventListener("pointerdown", docDown);
    clearTimer();
  };
}

/** Rendu du tooltip — bulle absolue dans le wrapper `.bl-m-chart`
 *  (position:relative), valeurs exactes de chaque série visible +
 *  horodatage du sample le plus proche. `hidden` est passé explicitement
 *  (ChartGeom ne le porte pas — il ne sert qu'au tracé). */
function showTip(
  g: ChartGeom,
  hidden: ReadonlySet<SeriesKey>,
  tip: HTMLElement,
  wrap: HTMLElement,
  idx: number,
): void {
  const s = g.pts[idx];
  const ts = s.ts ?? g.t0;
  const vis = CHART_SERIES.filter((d) => !hidden.has(d.key));
  const rows = vis
    .map((d) => {
      const v = s[d.key];
      return (
        `<div class="bl-m-tip-row">` +
        `<i class="bl-m-dot" style="background:var(${d.cssVar})"></i>` +
        `<span class="bl-m-tip-l">${esc(t(d.labelKey))}</span>` +
        `<span class="bl-m-tip-v">${v == null ? "—" : String(Math.round(v))}</span>` +
        `</div>`
      );
    })
    .join("");
  tip.innerHTML =
    `<div class="bl-m-tip-t">${esc(new Date(ts * 1000).toLocaleString(getLang()))}</div>` +
    rows;
  tip.hidden = false;
  const x = Math.min(
    Math.max(4, nearestX(g, idx) + 10),
    Math.max(4, wrap.clientWidth - tip.offsetWidth - 6),
  );
  tip.style.left = `${x}px`;
  tip.style.top = `${Math.max(2, g.padT - 2)}px`;
}

/** Overlay « grand » du graphe — <dialog> natif (Échap + backdrop +
 *  garde modal du client offerts). Partage les séries masquées et les
 *  données de la vue réduite ; sa propre légende reflète le même état. */
export class MetricsOverlay {
  private dlg: HTMLDialogElement | null = null;
  private canvas: HTMLCanvasElement | null = null;
  private legendEl: HTMLElement | null = null;
  private ro: ResizeObserver | null = null;
  private unbindHover: (() => void) | null = null;
  private hoverX: number | null = null;

  constructor(
    private o: {
      title: () => string;
      samples: () => ChartSample[] | undefined;
      hidden: () => ReadonlySet<SeriesKey>;
      onToggle: (k: SeriesKey) => void;
      onClosed: () => void;
    },
  ) {}

  get isOpen(): boolean {
    return this.dlg?.open === true;
  }

  open() {
    if (this.dlg?.open) {
      this.draw();
      return;
    }
    const dlg = document.createElement("dialog");
    dlg.id = "dlg-blchart";
    dlg.className = "bl-m-overlay";
    dlg.innerHTML =
      `<div class="bl-m-overlay-card">` +
      `<div class="bl-m-overlay-head">` +
      `<span class="bl-m-overlay-title"></span>` +
      `<button type="button" class="bl-m-overlay-x" title="${q(esc(t("close")))}">${icon("close")}</button>` +
      `</div>` +
      `<div class="bl-m-chart bl-m-chart-lg"><canvas></canvas></div>` +
      `<div class="bl-m-legend"></div>` +
      `</div>`;
    dlg
      .querySelector<HTMLElement>(".bl-m-overlay-title")!
      .textContent = this.o.title();
    dlg.querySelector<HTMLButtonElement>(".bl-m-overlay-x")!.onclick = () =>
      this.close();
    // Clic sur le backdrop : le <dialog> reçoit le clic quand la cible
    // est lui-même (le card, lui, a ses propres coordonnées).
    dlg.addEventListener("click", (e) => {
      if (e.target === dlg) this.close();
    });
    // Fermeture (Échap, backdrop, bouton) : teardown complet — le
    // <dialog> est retiré du DOM, un prochain open() le recrée.
    dlg.addEventListener("close", () => {
      this.unbindHover?.();
      this.unbindHover = null;
      this.ro?.disconnect();
      this.ro = null;
      this.dlg = null;
      this.canvas = null;
      this.legendEl = null;
      this.hoverX = null;
      dlg.remove();
      this.o.onClosed();
    });
    document.body.appendChild(dlg);
    dlg.showModal();
    this.dlg = dlg;
    this.canvas = dlg.querySelector("canvas");
    this.legendEl = dlg.querySelector(".bl-m-legend");
    if (this.canvas) {
      this.unbindHover = bindChartHover(
        this.canvas,
        this.o.samples,
        this.o.hidden,
        (x) => {
          this.hoverX = x;
          this.draw();
        },
      );
      this.ro = new ResizeObserver(() => this.draw());
      this.ro.observe(this.canvas);
    }
    this.syncLegend();
    this.draw();
  }

  close() {
    this.dlg?.close();
  }

  /** Séries masquées ou échantillons changés → légende + tracé. */
  refresh() {
    if (!this.dlg?.open) return;
    this.syncLegend();
    this.draw();
  }

  /** Tracé seul (données rafraîchies par le poll) — la légende n'est
   *  pas reconstruite pour ne pas voler le focus/clic en cours. */
  draw() {
    if (!this.dlg?.open || !this.canvas) return;
    drawChart(this.canvas, this.o.samples() ?? [], {
      hidden: this.o.hidden(),
      hoverX: this.hoverX,
    });
  }

  private syncLegend() {
    if (!this.legendEl) return;
    this.legendEl.innerHTML = legendChipsHtml(this.o.hidden());
    this.legendEl.querySelectorAll<HTMLElement>(".bl-m-chip").forEach((ch) => {
      const key = ch.dataset.series as SeriesKey;
      ch.onclick = () => this.o.onToggle(key);
      ch.onkeydown = (e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          this.o.onToggle(key);
        }
      };
    });
  }
}
