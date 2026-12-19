// ---------------------------------------------------------------------------
// Miroir libellé des réglages d'agent : chaque <select> réel de #chat-opts
// (câblé par modelbar.ts / chat-view.ts) devient une section « Libellé +
// choix » — le choix délègue au select réel (value + "change"), aucune
// logique n'est dupliquée. Partagé par la feuille Session mobile
// (mobile/session-sheet.ts) et le panneau « Réglages de l'agent » du
// header desktop (features/chat-head.ts).
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { t } from "../i18n";
import { isBypassMode } from "./bypass";
import { icon } from "../ui/icons";

export interface OptsMirrorHooks {
  /** Avant la délégation d'un choix — la feuille mobile s'en sert pour
   *  refermer sa <dialog> avant l'ouverture d'une modale (fusion). */
  beforePick?: (v: string) => void;
  /** Après chaque choix délégué — re-rend l'hôte (valeurs/coches). */
  afterPick?: () => void;
}

const OPT_LABELS: Record<string, Parameters<typeof t>[0]> = {
  "compact-select": "ss_compact",
  "mode-select": "ss_mode",
  "model-select": "ss_model",
  "effort-select": "ss_effort",
  "advisor-select": "ss_advisor",
};

/** Itère les contrôles réels de #chat-opts (même filtre `hidden` que la
 *  feuille mobile — les selects dyn-opts sont visités un à un) et ajoute
 *  une section libellée par contrôle visible dans `host`. */
export function renderOptsMirror(host: HTMLElement, hooks: OptsMirrorHooks = {}) {
  host.innerHTML = "";
  for (const el of $("chat-opts").children) {
    const h = el as HTMLElement;
    if (h.hidden) continue;
    if (h instanceof HTMLSelectElement) {
      host.appendChild(optSection(
        OPT_LABELS[h.id] ? t(OPT_LABELS[h.id]) : h.title || h.id,
        h, h.id === "model-select", hooks));
    } else if (h.id === "model-free") {
      host.appendChild(freeSection(h as HTMLInputElement, hooks));
    } else if (h.id === "dyn-opts") {
      // Les selects enfants peuvent être masqués un à un (option sans
      // valeur pour l'agent courant) — même filtre que le parent.
      for (const sel of h.querySelectorAll<HTMLSelectElement>("select")) {
        if (sel.hidden) continue;
        host.appendChild(optSection(sel.title || sel.id, sel, false, hooks));
      }
    }
    // #btn-fusion-edit / #btn-caps-refresh : rendus dans la section Modèle.
  }
}

/** Libellé de section d'options ; `refresh` ajoute le bouton « re-sonder
 *  les caps » — pertinent seulement sur la section Modèle (il re-scrute
 *  modes/modèles, pas chaque select). */
function optLabel(labelText: string, refresh = false): HTMLElement {
  const lab = document.createElement("div");
  lab.className = "ss-label";
  const txt = document.createElement("span");
  txt.textContent = labelText;
  lab.appendChild(txt);
  const caps = $("btn-caps-refresh") as HTMLButtonElement;
  if (refresh && !caps.hidden) {
    // .ss-refresh saigne de 8 px à droite (marge négative, même motif
    // que le menu sticky) — débordement voulu, opt-out du lint.
    lab.setAttribute("data-lint-ok", "x");
    const r = document.createElement("button");
    r.type = "button";
    r.className = "ss-refresh";
    r.title = caps.title;
    r.setAttribute("aria-label", caps.title);
    r.innerHTML = icon("sync");
    r.onclick = () => caps.click();
    lab.appendChild(r);
  }
  return lab;
}

/** Section d'un <select> : segmenté si ≤4 options courtes, sinon liste
 *  radio. Le choix délègue au select réel (value + "change"). */
function optSection(
  labelText: string,
  sel: HTMLSelectElement,
  refresh = false,
  hooks: OptsMirrorHooks = {},
): HTMLElement {
  const sec = document.createElement("div");
  sec.className = "ss-sec";
  // Section Mode en « bypass » : teinte d'alerte — même signal que la
  // pastille permanente du header.
  if (sel.id === "mode-select" && isBypassMode(sel.value)) {
    sec.classList.add("bp");
  }
  // Le select réel porte le tooltip explicatif (ex. auto-compact :
  // état effectif + seuil) — la section en hérite.
  if (sel.title) sec.title = sel.title;
  sec.appendChild(optLabel(labelText, refresh));
  const items = [...sel.options].map((o) => {
    const txt = o.textContent ?? o.value;
    const i = txt.indexOf(" · ");
    return { v: o.value, name: i < 0 ? txt : txt.slice(0, i), note: i < 0 ? "" : txt.slice(i + 3) };
  });
  const pick = (v: string) => {
    hooks.beforePick?.(v);
    sel.value = v;
    sel.dispatchEvent(new Event("change", { bubbles: true }));
    hooks.afterPick?.();
  };
  const seg = items.length <= 4 && items.every((i) => i.name.length <= 12);
  const body = document.createElement("div");
  body.className = seg ? "ss-seg" : "ss-radios";
  for (const it of items) {
    const b = document.createElement("button");
    b.type = "button";
    if (seg) {
      b.className = "ss-seg-item" + (it.v === sel.value ? " on" : "");
      b.textContent = it.name;
    } else {
      b.className = "ss-radio" + (it.v === sel.value ? " on" : "");
      b.innerHTML = `<span class="ss-dot"></span><span class="ss-rn">${esc(it.name)}</span>` +
        (it.note ? `<span class="ss-note">${esc(it.note)}</span>` : "");
    }
    b.onclick = () => pick(it.v);
    body.appendChild(b);
  }
  sec.appendChild(body);
  // Fusion déjà active : l'option du select ne re-tire pas « change » —
  // ligne dédiée qui délègue au bouton ⚙.
  const fusion = $("btn-fusion-edit") as HTMLButtonElement;
  if (sel.id === "model-select" && !fusion.hidden) {
    const f = document.createElement("button");
    f.type = "button";
    f.className = "ss-radio ss-fusion";
    f.innerHTML = `${icon("merge")}<span class="ss-rn">${esc(t("ss_fusion"))}</span>`;
    f.onclick = () => { hooks.beforePick?.("__fusion"); fusion.click(); };
    sec.appendChild(f);
  }
  return sec;
}

/** Section « modèle libre » (agent sans liste annoncée) : champ + Apply
 *  qui rejoue le keydown Enter du #model-free réel. */
function freeSection(mf: HTMLInputElement, hooks: OptsMirrorHooks = {}): HTMLElement {
  const sec = document.createElement("div");
  sec.className = "ss-sec";
  sec.appendChild(optLabel(t("ss_model"), true));
  const row = document.createElement("div");
  row.className = "ss-free";
  const inp = document.createElement("input");
  inp.value = mf.value;
  inp.placeholder = mf.placeholder;
  const go = document.createElement("button");
  go.type = "button";
  go.className = "ss-apply";
  go.textContent = t("ss_apply");
  const apply = () => {
    mf.value = inp.value.trim();
    mf.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
    hooks.afterPick?.();
  };
  go.onclick = apply;
  inp.addEventListener("keydown", (e) => {
    if (e.key === "Enter") apply();
  });
  row.append(inp, go);
  sec.appendChild(row);
  return sec;
}
