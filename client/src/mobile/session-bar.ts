// ---------------------------------------------------------------------------
// Barre de session mobile (S1) : en session, remplace #titlebar +
// #chat-header (body.m-in-session) — ← retour à l'accueil à gauche,
// gemme d'état, titre + sous-titre (tap → feuille Session), Stop à droite
// quand l'agent est occupé. Synchronisée par le hook afterHeader de
// ChatView (fin d'updateHeader/setChatTitle).
// ---------------------------------------------------------------------------

import { app } from "../core/state";
import { $, esc } from "../core/dom";
import { isAndroid } from "../core/chrome";
import { icon } from "../ui/icons";
import { nav } from "../ui/nav";
import { t } from "../i18n";
import { dotCls, dotIcon, sessionDisplayTitle } from "../features/status";
import { sessionBypass } from "../features/bypass";
import { joinModel } from "../features/modelbar";
import { refreshSessionSheet } from "./session-sheet";

let gemCls = "";

/** Câble les trois zones de la barre — Android uniquement (le reste de
 *  l'app garde titlebar + chat-header). ← dépile « session » de la pile
 *  de navigation → retour à l'accueil (phase 3). */
export function initSessionBar(openSheet: () => void) {
  if (!isAndroid()) return;
  // ‹ = « retour » applicatif : dépile « session » (waypoint mort dans
  // l'historique — même modèle que les overlays fermés sans back). Un
  // history.back() brut sous activation utilisateur serait traité en
  // « retour utilisateur » par Chromium et sauterait toutes les entrées
  // sans activation — no-op en tests automatisés.
  $("m-sbar-nav").onclick = () => nav.close("session");
  $("m-sbar-title").onclick = openSheet;
  $("m-sbar-title").setAttribute("aria-label", t("ss_open"));
  $("m-sbar-stop").onclick = () => ($("btn-cancel") as HTMLButtonElement).click();
}

/** Resynchronise la barre depuis app.current + le DOM du header (source
 *  unique : badge d'état, selects, jauge contexte, bouton Stop).
 *  m-in-session = session chargée ET l'écran Session affiché (m-home
 *  absent — ouverture depuis l'accueil, la carte « À traiter », la notif). */
export function renderSessionBar() {
  if (!isAndroid()) return;
  const s = app.current;
  document.body.classList.toggle(
    "m-in-session",
    !!s && !document.body.classList.contains("m-home"),
  );
  // Appelé même sans session : refreshSessionSheet referme la feuille
  // si la session affichée vient de disparaître.
  refreshSessionSheet();
  if (!s) return;
  const st = s.state ?? "dead";
  const cls = dotCls(st, s.last_error);
  const gem = $("m-sbar-gem");
  if (cls !== gemCls) {
    gemCls = cls;
    gem.innerHTML = dotIcon(st, s.last_error);
  }
  gem.classList.toggle("spin", st === "working" || st === "compacting");
  $("m-sbar-name").textContent = sessionDisplayTitle(s);
  // « agent · modèle » + jauge contexte + état terminal — sous-titre
  // relu depuis le DOM du header masqué (même source d'information).
  const sub = [`${s.agent}`];
  const ms = $("model-select") as HTMLSelectElement;
  const es = $("effort-select") as HTMLSelectElement;
  const mf = $("model-free") as HTMLInputElement;
  if (!ms.hidden && ms.value === "__fusion") sub.push(s.model ?? "");
  else if (!ms.hidden && ms.value)
    sub.push(!es.hidden && es.value ? joinModel(ms.value, es.value) : ms.value);
  else if (!mf.hidden && mf.value) sub.push(mf.value);
  else if (s.model) sub.push(s.model);
  // Jauge desktop = « Contexte N % » + barre : les tokens exacts vivent
  // dans .ctx-tok (sous-titre mobile), .ctx-pct/.ctx-bar sont visuels.
  const ctxTok = $("chat-ctx").querySelector(".ctx-tok");
  const ctxTxt = ctxTok?.textContent || $("chat-ctx").textContent;
  if (!$("chat-ctx").hidden && ctxTxt) sub.push(ctxTxt);
  if (st === "dead" || st === "failed" || st === "interrupted") {
    const badge = $("chat-state");
    if (badge.textContent) sub.push(badge.textContent);
  }
  const subEl = $("m-sbar-sub");
  // Chevron = affordance « tap → feuille » (mockup : sous-titre ⌄).
  // « Bypass Permissions » : ⚠ dans le sous-titre — la barre mobile
  // n'a pas la place d'une pastille, l'icône + tooltip suffisent.
  const bp = sessionBypass(s);
  const html = `${bp ? icon("warn") : ""}<span class="m-sub-t">${esc(sub.join(" · "))}</span>${icon("chev-down")}`;
  if (subEl.innerHTML !== html) subEl.innerHTML = html;
  subEl.title = bp ? t("bypass_tip") : "";
  $("m-sbar-stop").hidden = ($("btn-cancel") as HTMLElement).hidden;
}
