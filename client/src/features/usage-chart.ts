// ---------------------------------------------------------------------------
// Graphe « Stats d'usage » — canvas maison (pas de lib de chart) :
// barres = durée active / jour (axe gauche), courbe = messages / jour
// (axe droit, interpolation cubique monotone — lissée sans overshoot),
// graduations Y des deux échelles, ticks de dates, crosshair + tooltip
// au survol (tap tactile = pointerdown, même comportement que #541).
// ---------------------------------------------------------------------------

import { esc } from "../core/escape";
import { themeRgb } from "../core/chrome";
import { getLang, t } from "../i18n";
import { monotoneTangents } from "./chart-math";
import { usageDayLabel, usageDayLabelFull } from "./chart-dates";

/** Jour de la série calendaire (zéros synthétisés par l'appelant). */
export interface UsageChartDay {
  date: string; // YYYY-MM-DD (UTC)
  active_secs: number;
  user_messages: number;
  agent_messages: number;
}

interface Scale {
  top: number;
  step: number;
}

interface Geom {
  days: UsageChartDay[];
  n: number;
  w: number;
  h: number;
  padL: number;
  padR: number;
  padT: number;
  padB: number;
  iw: number;
  ih: number;
  baseline: number;
  slot: number;
  barW: number;
  scaleL: Scale | null;
  scaleR: Scale | null;
}

/** Pas « humain » pour l'axe durée : 5 min → 1 semaine, ~4-5 graduations. */
const TIME_STEPS = [
  300, 600, 900, 1800, 2700, 3600, 5400, 7200, 10800, 14400, 21600,
  28800, 43200, 64800, 86400, 129600, 172800, 259200, 432000, 604800,
];

function timeScale(maxSecs: number): Scale {
  const m = Math.max(maxSecs, 60);
  const step =
    TIME_STEPS.find((s) => s >= m / 4) ?? TIME_STEPS[TIME_STEPS.length - 1];
  return { top: Math.max(step, Math.ceil(m / step) * step), step };
}

/** Échelle « nice » pour compteurs de messages : pas ∈ {1,2,2.5,5}×10ⁿ,
 *  labels entiers tant que max ≤ 20. */
function countScale(maxV: number): Scale {
  const m = Math.max(maxV, 1);
  let step: number;
  if (m <= 20) {
    step = Math.max(1, Math.ceil(m / 4));
  } else {
    const mag = 10 ** Math.floor(Math.log10(m / 4));
    const n = (m / 4) / mag;
    step = (n <= 1 ? 1 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 5 ? 5 : 10) * mag;
  }
  return { top: Math.max(step, Math.ceil(m / step) * step), step };
}

function chartGeom(canvas: HTMLCanvasElement, days: UsageChartDay[]): Geom | null {
  if (!days.length) return null;
  const w = canvas.clientWidth || canvas.parentElement?.clientWidth || 320;
  const h = canvas.clientHeight || 150;
  let maxA = 0;
  let maxM = 0;
  for (const d of days) {
    maxA = Math.max(maxA, d.active_secs);
    maxM = Math.max(maxM, d.user_messages + d.agent_messages);
  }
  const scaleL = maxA > 0 ? timeScale(maxA) : null;
  const scaleR = maxM > 0 ? countScale(maxM) : null;
  const padL = scaleL ? 48 : 10;
  const padR = scaleR ? 40 : 10;
  const padT = 16;
  const padB = 22;
  const iw = Math.max(1, w - padL - padR);
  const ih = Math.max(1, h - padT - padB);
  const n = days.length;
  const slot = iw / n;
  const cap = n <= 3 ? 56 : n <= 10 ? 30 : n <= 45 ? 20 : 14;
  const barW = Math.min(slot * 0.6, cap);
  return {
    days,
    n,
    w,
    h,
    padL,
    padR,
    padT,
    padB,
    iw,
    ih,
    baseline: padT + ih,
    slot,
    barW,
    scaleL,
    scaleR,
  };
}

const xCenter = (g: Geom, i: number) => g.padL + i * g.slot + g.slot / 2;
const barX = (g: Geom, i: number) => xCenter(g, i) - g.barW / 2;
const yFor = (g: Geom, scale: Scale | null, v: number) =>
  g.baseline - (scale ? (v / scale.top) * g.ih : 0);

function nearestIndex(g: Geom, cssX: number): number {
  const f = Math.min(1, Math.max(0, (cssX - g.padL) / g.iw));
  return Math.min(g.n - 1, Math.floor(f * g.n));
}

function dateLabel(date: string, withYear: boolean): string {
  return usageDayLabel(date, getLang(), withYear);
}

function dateLabelFull(date: string): string {
  return usageDayLabelFull(date, getLang());
}

/** Indices de ticks X : cadence régulière calée sur la largeur RÉELLE
 *  du plus long libellé (mesurée au ctx — « 19 déc. 2026 » ne tient pas
 *  dans 42 px). Le dernier jour n'est ajouté que si l'écart en pixels
 *  entre son centre et le tick précédent le permet vraiment. */
function xTickIdx(
  g: Geom,
  ctx: CanvasRenderingContext2D,
  withYear: boolean,
): number[] {
  let maxW = 0;
  for (const d of g.days) {
    maxW = Math.max(maxW, ctx.measureText(dateLabel(d.date, withYear)).width);
  }
  const minGap = Math.ceil(maxW) + 8;
  const step = Math.max(1, Math.ceil(minGap / g.slot));
  const out: number[] = [];
  for (let i = 0; i < g.n; i += step) out.push(i);
  const last = out[out.length - 1];
  if (g.n - 1 > last && (g.n - 1 - last) * g.slot >= minGap) {
    out.push(g.n - 1);
  }
  return out;
}

export interface DrawUsageChartOpts {
  /** Formatteur de durée active (partagé avec le tableau : fmtDur). */
  formatActive: (secs: number) => string;
  hoverIndex?: number | null;
}

/** Dessine le graphe complet. Le fond reste transparent (le parent porte
 *  le fond) ; `hoverIndex` = jour sous le crosshair (null = rien). */
export function drawUsageChart(
  canvas: HTMLCanvasElement,
  days: UsageChartDay[],
  opts: DrawUsageChartOpts,
): void {
  const w = canvas.clientWidth || canvas.parentElement?.clientWidth || 320;
  const h = canvas.clientHeight || 150;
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
  const g = chartGeom(canvas, days);
  if (!g) return;

  const dim = themeRgb("--dim") ?? "#888";
  const fg = themeRgb("--ink") ?? "#eee";
  const accent = themeRgb("--accent") ?? "#cdb68c";
  const warn = themeRgb("--warn") ?? "#e0c996";
  ctx.font = "9px ui-monospace, SFMono-Regular, monospace";
  ctx.lineWidth = 1;

  // --- Grille : suit l'axe gauche (durée) sinon le droit (messages) ----
  const gridScale = g.scaleL ?? g.scaleR;
  if (gridScale) {
    const ticks = Math.max(1, Math.round(gridScale.top / gridScale.step));
    ctx.strokeStyle = dim;
    ctx.globalAlpha = 0.18;
    for (let i = 0; i <= ticks; i++) {
      const y = g.baseline - (i / ticks) * g.ih;
      ctx.beginPath();
      ctx.moveTo(g.padL, y);
      ctx.lineTo(w - g.padR, y);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;
  }
  // Axes de base : baseline + bord gauche, un peu plus marqués.
  ctx.strokeStyle = dim;
  ctx.globalAlpha = 0.45;
  ctx.beginPath();
  ctx.moveTo(g.padL, g.baseline);
  ctx.lineTo(w - g.padR, g.baseline);
  ctx.stroke();
  ctx.globalAlpha = 1;

  // --- Graduations Y ----------------------------------------------------
  const yLabels = (
    sc: Scale | null,
    side: "L" | "R",
    fmt: (v: number) => string,
  ) => {
    if (!sc) return;
    const ticks = Math.max(1, Math.round(sc.top / sc.step));
    ctx.fillStyle = dim;
    ctx.textAlign = side === "L" ? "right" : "left";
    const x = side === "L" ? g.padL - 5 : w - g.padR + 5;
    for (let i = 0; i <= ticks; i++) {
      const v = i * sc.step;
      const y = g.baseline - (i / ticks) * g.ih;
      ctx.fillText(fmt(v), x, y + 3);
    }
  };
  yLabels(g.scaleL, "L", opts.formatActive);
  yLabels(g.scaleR, "R", (v) => String(Math.round(v)));

  // --- Captions d'axes --------------------------------------------------
  ctx.font = "8px ui-monospace, SFMono-Regular, monospace";
  ctx.fillStyle = dim;
  ctx.globalAlpha = 0.85;
  if (g.scaleL) {
    ctx.textAlign = "left";
    ctx.fillText(t("stats_legend_active"), g.padL, 10);
  }
  if (g.scaleR) {
    ctx.textAlign = "right";
    ctx.fillText(t("stats_legend_msgs"), w - g.padR, 10);
  }
  ctx.globalAlpha = 1;
  ctx.font = "9px ui-monospace, SFMono-Regular, monospace";

  // --- Ticks X ----------------------------------------------------------
  const withYear = g.n > 300;
  ctx.fillStyle = dim;
  ctx.textAlign = "center";
  ctx.strokeStyle = dim;
  ctx.globalAlpha = 0.4;
  for (const i of xTickIdx(g, ctx, withYear)) {
    const x = xCenter(g, i);
    ctx.beginPath();
    ctx.moveTo(x, g.baseline);
    ctx.lineTo(x, g.baseline + 4);
    ctx.stroke();
    ctx.globalAlpha = 1;
    ctx.fillText(dateLabel(g.days[i].date, withYear), x, h - 6);
    ctx.globalAlpha = 0.4;
  }
  ctx.globalAlpha = 1;

  // --- Barres : durée active (axe gauche) --------------------------------
  if (g.scaleL) {
    ctx.fillStyle = accent;
    ctx.globalAlpha = 0.82;
    for (const [i, d] of g.days.entries()) {
      const bh = (d.active_secs / g.scaleL.top) * g.ih;
      if (bh > 0) {
        ctx.fillRect(barX(g, i), g.baseline - bh, g.barW, bh);
      }
    }
    ctx.globalAlpha = 1;
  }

  // --- Courbe : messages / jour (axe droit), cubique monotone -----------
  const msgs = g.days.map((d) => d.user_messages + d.agent_messages);
  if (g.scaleR && g.n) {
    const px = g.days.map((_, i) => xCenter(g, i));
    const py = msgs.map((v) => yFor(g, g.scaleR, v));
    ctx.strokeStyle = warn;
    ctx.lineWidth = 1.6;
    ctx.lineJoin = "round";
    if (g.n === 1) {
      ctx.beginPath();
      ctx.arc(px[0], py[0], 2.6, 0, Math.PI * 2);
      ctx.fillStyle = warn;
      ctx.fill();
    } else {
      const slopes = monotoneTangents(msgs);
      ctx.beginPath();
      ctx.moveTo(px[0], py[0]);
      for (let i = 0; i < g.n - 1; i++) {
        const dx = px[i + 1] - px[i];
        const c1v = msgs[i] + slopes[i] / 3;
        const c2v = msgs[i + 1] - slopes[i + 1] / 3;
        ctx.bezierCurveTo(
          px[i] + dx / 3,
          yFor(g, g.scaleR, c1v),
          px[i + 1] - dx / 3,
          yFor(g, g.scaleR, c2v),
          px[i + 1],
          py[i + 1],
        );
      }
      ctx.stroke();
      // Marqueurs sur les points vrais — seulement quand la densité reste
      // lisible ; au-delà la courbe lisse suffit (le survol donne la valeur).
      if (g.n <= 120) {
        ctx.fillStyle = warn;
        for (let i = 0; i < g.n; i++) {
          if (!msgs[i]) continue;
          ctx.beginPath();
          ctx.arc(px[i], py[i], 1.7, 0, Math.PI * 2);
          ctx.fill();
        }
      }
    }
  }

  // --- Crosshair + surlignage du jour survolé ---------------------------
  const hi = opts.hoverIndex;
  if (hi != null && hi >= 0 && hi < g.n) {
    const x = xCenter(g, hi);
    const d = g.days[hi];
    ctx.strokeStyle = dim;
    ctx.globalAlpha = 0.55;
    ctx.setLineDash([3, 3]);
    ctx.beginPath();
    ctx.moveTo(x, g.padT);
    ctx.lineTo(x, g.baseline);
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.globalAlpha = 1;
    if (g.scaleL && d.active_secs > 0) {
      const bh = (d.active_secs / g.scaleL.top) * g.ih;
      ctx.strokeStyle = fg;
      ctx.lineWidth = 1;
      ctx.strokeRect(barX(g, hi) + 0.5, g.baseline - bh + 0.5, g.barW - 1, bh - 1);
    }
    if (g.scaleR) {
      const m = d.user_messages + d.agent_messages;
      const y = yFor(g, g.scaleR, m);
      ctx.fillStyle = warn;
      ctx.strokeStyle = fg;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.arc(x, y, 3, 0, Math.PI * 2);
      ctx.fill();
      ctx.stroke();
    }
  }
}

/** Attache survol/tap sur le canvas. `getDays`/`formatActive` sont des
 *  getters — données et formatage évoluent entre deux événements sans
 *  ré-attacher. Retourne la fonction de détachement. */
export function bindUsageChartHover(
  canvas: HTMLCanvasElement,
  getDays: () => UsageChartDay[] | undefined,
  formatActive: (secs: number) => string,
  onHover: (index: number | null) => void,
): () => void {
  const wrap = canvas.parentElement;
  if (!wrap) return () => {};
  wrap.classList.add("stats-chart-wrap");
  let tip = wrap.querySelector<HTMLDivElement>(":scope > .stats-tip");
  if (!tip) {
    tip = document.createElement("div");
    tip.className = "stats-tip";
    tip.hidden = true;
    wrap.appendChild(tip);
  }
  const tipEl = tip;

  const geom = () => chartGeom(canvas, getDays() ?? []);
  const hide = () => {
    tipEl.hidden = true;
    onHover(null);
  };
  // Tap tactile : pointerleave arrive juste après pointerup (spec Pointer
  // Events) — le tooltip est épinglé jusqu'au prochain appui hors graphe
  // ou à un timeout court, sinon il ne ferait que flasher.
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

  const showTip = (g: Geom, idx: number) => {
    const d = g.days[idx];
    if (!d) {
      hide();
      return;
    }
    const row = (label: string, value: string, cssVar: string) =>
      `<div class="stats-tip-row">` +
      `<i class="stats-dot" style="background:var(${cssVar})"></i>` +
      `<span class="stats-tip-l">${esc(label)}</span>` +
      `<span class="stats-tip-v">${esc(value)}</span>` +
      `</div>`;
    tipEl.innerHTML =
      `<div class="stats-tip-t">${esc(dateLabelFull(d.date))}</div>` +
      row(t("stats_col_active"), formatActive(d.active_secs), "--accent") +
      row(t("stats_col_msg_user"), String(d.user_messages), "--warn") +
      row(t("stats_col_msg_agent"), String(d.agent_messages), "--warn");
    tipEl.hidden = false;
    const x = Math.min(
      Math.max(6, xCenter(g, idx) + 8),
      Math.max(6, wrap.clientWidth - tipEl.offsetWidth - 6),
    );
    tipEl.style.left = `${x}px`;
    tipEl.style.top = `${Math.max(4, g.padT - 2)}px`;
  };

  const move = (e: PointerEvent) => {
    const g = geom();
    if (!g) {
      dismiss();
      return;
    }
    const rect = canvas.getBoundingClientRect();
    const x = e.clientX - rect.left;
    if (x < g.padL || x > g.w - g.padR) {
      dismiss();
      return;
    }
    const idx = nearestIndex(g, x);
    showTip(g, idx);
    onHover(idx);
    if (e.pointerType === "touch") {
      sticky = true;
      clearTimer();
      timer = setTimeout(dismiss, 4000);
    } else {
      sticky = false;
      clearTimer();
    }
  };
  const leave = (e: PointerEvent) => {
    if (e.pointerType === "touch" && sticky) return;
    dismiss();
  };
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
