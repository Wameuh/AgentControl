// ---------------------------------------------------------------------------
// Estimation du coût d'une session devin depuis la sortie `/session-stats`
// (#556) : les compteurs de tokens du message agent sont tarifés au
// catalogue `model_costs` (tarifs structurés USD/1M exposés par le
// démon). C'est une ESTIMATION « équivalent API au tarif catalogue
// actuel » — jamais la facturation réelle : la consommation provider
// (#520, pastille header) reste la seule source de coût officiel.
// Parsing/calcul purs : sessionstats-core.ts.
// ---------------------------------------------------------------------------

import { esc } from "../core/dom";
import { fmtTok, formatConsumption } from "../core/format";
import { app } from "../core/state";
import type { AcEvent, ModelCostInfo } from "../core/types";
import { t } from "../i18n";
import { costsSnapshot, ensureCosts, type CostMap } from "./modelcosts";
import {
  estimateStats,
  parseSessionStats,
  type SessionStats,
} from "./sessionstats-core";

/** Normalisation pour le mapping nom↔UID : casse et ponctuation
 *  ignorées (« SWE-2.1 Max » ≡ « swe21max »). */
const normName = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, "");

interface Resolved {
  cost?: ModelCostInfo;
  /** Raison d'indisponibilité affichée (clé i18n + modèle). */
  reason?: "no_model" | "ambiguous";
}

function resolveCost(
  stats: SessionStats,
  model: string | undefined,
  snap: CostMap,
): Resolved {
  // 1) UID de session (meta.model) — source la plus fiable.
  if (model && snap[model]) return { cost: snap[model] };
  // 2) Nom affiché → entrées catalogue par `name` normalisé ;
  //    plusieurs UID peuvent partager le même nom → ambigu, on
  //    n'invente pas de tarif.
  const want = normName(stats.model);
  const hits = Object.values(snap).filter(
    (c) => normName(c.name ?? "") === want,
  );
  if (hits.length === 1) return { cost: hits[0] };
  if (hits.length > 1) return { reason: "ambiguous" };
  return { reason: "no_model" };
}

function reasonText(r: Resolved, stats: SessionStats): string {
  return r.reason === "ambiguous"
    ? t("stats_est_ambiguous", { model: stats.model })
    : t("stats_est_no_model", { model: stats.model });
}

function renderEstimate(stats: SessionStats, resolved: Resolved): HTMLElement {
  const d = document.createElement("div");
  d.className = "stats-est";
  d.title = t("stats_est_tip");
  const head = document.createElement("div");
  head.className = "stats-est-head";
  if (!resolved.cost) {
    d.classList.add("stats-est-na");
    head.textContent = `${t("stats_est_unavailable")} — ${reasonText(resolved, stats)}`;
    d.appendChild(head);
    return d;
  }
  const est = estimateStats(stats, resolved.cost);
  if (est.kind === "no_prices" || est.kind === "unsupported") {
    d.classList.add("stats-est-na");
    head.textContent = `${t("stats_est_unavailable")} — ${t(
      est.kind === "unsupported" ? "stats_est_old_daemon" : "stats_est_no_prices",
    )}`;
    d.appendChild(head);
    return d;
  }
  const total =
    est.kind === "free"
      ? formatConsumption(0, "USD")
      : formatConsumption(est.total, "USD");
  // Le nom du tarif appliqué est affiché : les totaux /session-stats
  // sont cumulés sur toute la session — si le modèle a changé en cours
  // de route, ce libellé rend l'approximation visible.
  const tariff = resolved.cost.name || stats.model;
  const kind =
    est.kind === "free"
      ? `${t("stats_est_free")} · ${tariff}`
      : `${t("stats_est_kind")} · ${tariff}`;
  head.innerHTML =
    `<span class="stats-est-total">≈ ${esc(total)}</span>` +
    `<span class="stats-est-kind">${esc(kind)}</span>`;
  d.appendChild(head);
  if (est.kind === "priced") {
    for (const r of est.rows) {
      const row = document.createElement("div");
      row.className = "stats-est-row";
      row.textContent =
        `${r.cls} · ${fmtTok(r.tokens)} × ${formatConsumption(r.perM, "USD")}/1M` +
        ` → ${formatConsumption(r.subtotal, "USD")}`;
      d.appendChild(row);
    }
  }
  return d;
}

/** À appeler sur chaque `agent_text` rendu : si le texte est une sortie
 *  `/session-stats` et que le provider a un catalogue de coûts, ajoute
 *  l'estimation sous le message. Silencieux sinon — et silencieux pour
 *  les providers sans tarifs (map vide). */
export function annotateStatsCost(el: HTMLElement, ev: AcEvent) {
  const text = typeof ev.text === "string" ? ev.text : "";
  const stats = parseSessionStats(text);
  if (!stats) return;
  const s = app.current;
  if (!s?.agent) return;
  const conn = s.conn ?? "";
  const agent = s.agent;
  const sid = s.id;
  el.querySelector(".stats-est")?.remove();
  const snap = costsSnapshot(conn, agent);
  if (snap === undefined) {
    // Catalogue pas encore chargé : charger puis ré-annoter à
    // l'arrivée — uniquement si la même session est toujours ouverte.
    ensureCosts(conn, agent, () => {
      if (app.current?.id === sid) annotateStatsCost(el, ev);
    });
    return;
  }
  if (!snap || Object.keys(snap).length === 0) return;
  el.appendChild(renderEstimate(stats, resolveCost(stats, s.model, snap)));
}
