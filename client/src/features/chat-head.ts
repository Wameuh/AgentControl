// ---------------------------------------------------------------------------
// En-tête de session desktop (refonte P1-4) : trois grappes —
//   identité  : gemme + titre ▾ (clic → renommage) + état + jauge contexte ;
//   réglages  : UN bouton résumé « agent · modèle ▾ » → panneau
//               « Réglages de l'agent » où chaque option est libellée
//               (miroir des <select> réels via features/opts-mirror.ts,
//               même rendu que la feuille Session mobile) ;
//   actions   : ■ Interrompre + 🔍 + 📁 + ▣ + ⋯ (menu regroupant
//               première publication, épinglés, étapes, rechargement,
//               cycle de vie et suppression).
// Android : no-op — la barre session + la feuille Session (S1/S2)
// gardent leur rôle, les contrôles réels restent dans #chat-opts-host.
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { isAndroid } from "../core/chrome";
import { app } from "../core/state";
import { t } from "../i18n";
import { icon, type IconName } from "../ui/icons";
import type { SessionMeta } from "../core/types";
import { sessionBypass } from "./bypass";
import { sessionConfigParts } from "./modelbar";
import { renderOptsMirror } from "./opts-mirror";
import { mountQuotaProtect } from "./quota-protect";

export interface ChatHeadDeps {
  /** Renommage inline du titre (Composer.renameTitle). */
  renameTitle: () => void;
  /** « Supprimer la session… » : ouvre le dialogue de confirmation
   *  (Sidebar.openSessionDelDlg — nomme ce qui sera perdu). */
  confirmDeleteSession: (s: SessionMeta) => void;
  /** « Forcer l'arrêt » : kill_session (Sidebar.killSession). */
  killSession: (s: SessionMeta) => void;
}

let deps: ChatHeadDeps;

export function initChatHead(d: ChatHeadDeps) {
  deps = d;
  if (isAndroid()) return;
  // Le clic sur #chat-title → renommage est câblé par Composer.init
  // (listener addEventListener — pas d'onclick ici pour ne pas doubler).
  const more = $("chat-more") as HTMLButtonElement;
  more.onclick = () => (morePop().hidden ? openMore() : closeMore());
  const opts = $("agent-opts") as HTMLButtonElement;
  opts.onclick = () => (optsPop().hidden ? openOpts() : closeOpts());
  $("aop-close").onclick = () => closeOpts();
  document.addEventListener("mousedown", (e) => {
    const tgt = e.target as Node;
    if (!optsPop().hidden && !optsPop().contains(tgt) && !opts.contains(tgt)) closeOpts();
    if (!morePop().hidden && !morePop().contains(tgt) && !more.contains(tgt)) closeMore();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    if (!optsPop().hidden) { closeOpts(); opts.focus(); }
    else if (!morePop().hidden) { closeMore(); more.focus(); }
  });
}

const optsPop = () => $("agent-opts-pop") as HTMLElement;
const morePop = () => $("ch-more-pop") as HTMLElement;
const optsBtn = () => $("agent-opts") as HTMLButtonElement;
const moreBtn = () => $("chat-more") as HTMLButtonElement;

function placeUnder(btn: HTMLElement, pop: HTMLElement) {
  pop.hidden = false;
  const r = btn.getBoundingClientRect();
  const w = pop.getBoundingClientRect().width;
  pop.style.left = `${Math.max(8, Math.min(r.left, window.innerWidth - w - 8))}px`;
  pop.style.top = `${r.bottom + 6}px`;
}

function setExpanded(btn: HTMLElement, pop: HTMLElement, open: boolean) {
  btn.setAttribute("aria-expanded", open ? "true" : "false");
  pop.hidden = !open;
}

function closeOpts() { setExpanded(optsBtn(), optsPop(), false); }
function closeMore() { setExpanded(moreBtn(), morePop(), false); }

// ── Panneau « Réglages de l'agent » ──────────────────────────────────────

function renderOptsPanel() {
  lastOptsSig = optsSig();
  const body = $("aop-body");
  // Re-rendu live (meta) : conserver la position de scroll du panneau.
  const st = optsPop().scrollTop;
  renderOptsMirror(body, {
    // Fusion : le dialogue s'ouvre par le handler du select — le panneau
    // doit être refermé AVANT (deux popups ne se recouvrent pas proprement).
    beforePick: (v) => { if (v === "__fusion") closeOpts(); },
    afterPick: () => { if (!optsPop().hidden) renderOptsPanel(); },
  });
  // « Protection quota » (#544) : section propre au RPC quota_protection
  // — ajoutée après le miroir (qui reconstruit body.innerHTML).
  mountQuotaProtect(body);
  // « Bypass Permissions » actif : bandeau d'alerte en tête de panneau —
  // miroir de la pastille header et de la feuille mobile.
  if (sessionBypass(app.current)) {
    const w = document.createElement("div");
    w.className = "aop-bypass";
    w.innerHTML = `${icon("warn")}<span>${esc(t("bypass_banner"))}</span>`;
    body.prepend(w);
  }
  optsPop().scrollTop = st;
}

function openOpts() {
  closeMore();
  renderOptsPanel();
  // Le bouton résumé peut être masqué par les paliers responsives
  // (colonne ≤ 380 px — son entrée vit alors dans ce menu ⋯) : sa boîte
  // est nulle, on accroche le panneau sous ⋯ à la place.
  const b = optsBtn();
  placeUnder(b.getBoundingClientRect().width ? b : moreBtn(), optsPop());
  setExpanded(optsBtn(), optsPop(), true);
}

// ── Menu ⋯ : actions regroupées ──────────────────────────────────────────

interface HeadItem {
  label: string;
  icon: IconName;
  danger?: boolean;
  /** Libellé du second clic pour les actions destructives sans dialogue
   *  de confirmation (kill) — absent = exécution directe. */
  armLabel?: string;
  fn: () => void;
}

/** « Mettre en veille » possible ? — mêmes exclusions que le menu
 *  contextuel sidebar (session déjà endunie/morte ou hors ligne). */
function sleepOk(s: SessionMeta): boolean {
  return app.alive && !s.offline &&
    !["asleep", "wait-asleep", "dead", "interrupted"].includes(s.state ?? "");
}

function headItems(): (HeadItem | "sep")[] {
  const s = app.current;
  if (!s) return [];
  const out: (HeadItem | "sep")[] = [];
  const push = (id: string, label: string, ic: IconName) => {
    const b = $(id) as HTMLElement;
    if (!b.hidden) out.push({ label, icon: ic, fn: () => b.click() });
  };
  // Recherche/Fichiers : toujours visibles en session ; Terminal suit sa
  // capability comme les autres actions à gate (bouton hidden).
  push("btn-search", t("search_title"), "search");
  push("btn-files", t("files_title"), "folder");
  push("btn-term", t("term_title"), "terminal");
  // Réglages agent : le bouton résumé #agent-opts est masqué par les
  // paliers responsives les plus bas (colonne ≤ 380 px) — le panneau
  // reste accessible via cette entrée du menu ⋯ (clic programmatique,
  // ancré sous ⋯ par openOpts). offsetParent null = display:none.
  const ao = optsBtn() as HTMLElement;
  if (!ao.hidden && ao.offsetParent === null)
    out.push({ label: t("agent_opts_h"), icon: "sliders", fn: () => ao.click() });
  out.push("sep");
  push("btn-first", t("first_post"), "top");
  push("btn-pins", t("pins_title"), "pin");
  push("btn-steps", t("steps_title"), "steps");
  out.push("sep", { label: t("refresh_title"), icon: "refresh", fn: () => $("btn-refresh").click() });
  push("btn-resume", t("resume"), "play");
  push("btn-auth", t("auth_btn"), "key");
  push("btn-fresh", t("fresh_ctx"), "refresh");
  out.push(
    { label: t("ctx_rename"), icon: "edit", fn: () => deps.renameTitle() },
    ...(sleepOk(s)
      ? [{ label: t("ctx_sleep"), icon: "sleep" as IconName, fn: () => $("btn-sleep").click() }]
      : []),
    // « Forcer l'arrêt » = kill_session (process) — distinct de
    // « Interrompre » (tour) et de « Mettre en veille » (sleep) :
    // armement en deux temps, la session reste reprenable.
    {
      label: t("ctx_exit"), icon: "stop", danger: true,
      armLabel: t("ss_kill_confirm"), fn: () => deps.killSession(s),
    },
    "sep",
    {
      label: t("ctx_delete_sess"), icon: "trash", danger: true,
      fn: () => deps.confirmDeleteSession(s),
    },
  );
  return out;
}

function openMore() {
  closeOpts();
  const pop = morePop();
  pop.innerHTML = "";
  for (const it of headItems()) {
    if (it === "sep") { pop.appendChild(document.createElement("hr")); continue; }
    const b = document.createElement("button");
    b.type = "button";
    b.setAttribute("role", "menuitem");
    b.className = it.danger ? "danger" : "";
    b.innerHTML = `${icon(it.icon)}<span class="tbm-l">${esc(it.label)}</span>`;
    b.onclick = () => {
      // Action destructive à confirmation armée (kill) : le menu reste
      // ouvert le temps de confirmer. La suppression, elle, passe par
      // son dialogue qui nomme ce qui sera perdu.
      if (it.armLabel && !b.dataset.armed) {
        b.dataset.armed = "1";
        b.querySelector(".tbm-l")!.textContent = it.armLabel;
        return;
      }
      closeMore();
      it.fn();
    };
    pop.appendChild(b);
  }
  placeUnder(moreBtn(), pop);
  setExpanded(moreBtn(), pop, true);
  pop.querySelector<HTMLButtonElement>("button")?.focus();
}

// ── Synchro header (appelée via afterHeader, fin d'updateHeader) ────────

/** Signature des contrôles réels visibles — saute le re-rendu du panneau
 *  ouvert quand rien n'a changé (updateHeader tourne à chaque meta). */
let lastOptsSig = "";
function optsSig(): string {
  const parts: string[] = [];
  for (const el of ($("chat-opts") as HTMLElement).children) {
    const h = el as HTMLElement;
    if (h instanceof HTMLSelectElement || h instanceof HTMLInputElement) {
      parts.push(`${h.id}:${h.hidden ? 0 : 1}:${(h as HTMLSelectElement).value ?? ""}`);
    } else if (h.id === "dyn-opts") {
      for (const sel of h.querySelectorAll<HTMLSelectElement>("select")) {
        parts.push(`${sel.id || sel.dataset.cfgid || "dyn"}:${sel.hidden ? 0 : 1}:${sel.value}`);
      }
    } else {
      parts.push(`${h.id}:${h.hidden ? 0 : 1}`);
    }
  }
  return parts.join("|");
}

/** Libellé « agent · modèle(+effort) » du bouton résumé — même source
 *  que le sous-titre de la barre session mobile (modelbar). */
function optsSummary(): string {
  const s = app.current;
  if (!s) return "";
  return sessionConfigParts(s).join(" · ");
}

/** Resynchronise les contrôles du header depuis app.current + le DOM
 *  des selects (déjà rendus par updateHeader). No-op hors desktop. */
export function syncChatHead() {
  if (isAndroid()) return;
  const s = app.current;
  moreBtn().hidden = !s;
  const btn = optsBtn();
  btn.hidden = !s;
  if (s) {
    const txt = btn.querySelector(".ao-txt") as HTMLElement;
    const label = optsSummary();
    if (txt.textContent !== label) txt.textContent = label;
    btn.title = t("agent_opts_h");
  }
  // Panneau ouvert : re-rendu seulement si les contrôles miroités ont
  // changé (valeurs/options/visibilité) — et jamais pendant la saisie
  // dans un champ du panneau (focus input/textarea).
  if (!optsPop().hidden && s) {
    const sig = optsSig();
    const ae = document.activeElement as HTMLElement | null;
    const typing = !!(ae && optsPop().contains(ae) &&
      (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA"));
    if (sig !== lastOptsSig && !typing) {
      lastOptsSig = sig;
      renderOptsPanel();
    }
  } else if (!s) {
    closeOpts();
    closeMore();
  }
}
