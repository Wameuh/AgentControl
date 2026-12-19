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
import { autoRetryAt, dotCls, dotIcon, errorAutoRetry, sessionDisplayTitle, sessionStateLabel } from "../features/status";
import { fmtDur } from "../core/format";
import { sessionBypass } from "../features/bypass";
import { sessionConfigParts } from "../features/modelbar";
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
  // « reprise auto » (erreur à retry planifié, #510) : le sous-titre
  // porte le compte à rebours — même vocabulaire « ↻ 4 min » que la
  // ligne sidebar ; icône seule dans la gemme, pas de second gemme.
  gem.title = sessionStateLabel(st, s.last_error);
  gem.classList.toggle("spin", st === "working" || st === "compacting");
  $("m-sbar-name").textContent = sessionDisplayTitle(s);
  // « agent · modèle · effort » — libellés des options sélectionnées
  // (sessionConfigParts, source unique avec le header desktop ; les
  // selects restent la référence pour le reste du sous-titre).
  // Bypass en tête de sous-titre : le ⚠ seul était inexplicable —
  // le libellé bypass_badge (« Bypass actif ») lève l'ambiguïté (#490).
  const bp = sessionBypass(s);
  const sub = [...(bp ? [t("bypass_badge")] : []), ...sessionConfigParts(s)];
  // Jauge desktop = « Contexte N % » + barre : sous-titre = le même
  // libellé pourcentage (lisible, cohérent avec le desktop) ; les
  // tokens exacts restent dans .ctx-tok, lus par la feuille Session.
  const ctxEl = $("chat-ctx");
  const ctxTxt =
    ctxEl.querySelector(".ctx-pct")?.textContent?.trim() ||
    ctxEl.querySelector(".ctx-tok")?.textContent ||
    ctxEl.textContent;
  if (!ctxEl.hidden && ctxTxt) sub.push(ctxTxt);
  if (st === "dead" || st === "failed" || st === "interrupted") {
    const badge = $("chat-state");
    if (badge.textContent) sub.push(badge.textContent);
  }
  if (errorAutoRetry(st, s.last_error)) {
    const ra = autoRetryAt(st, s.last_error);
    sub.push(
      ra != null
        ? t("sess_retry_in", { d: fmtDur(ra - Date.now() / 1000) })
        : t("sess_st_retry"),
    );
  }
  const subEl = $("m-sbar-sub");
  // Chevron = affordance « tap → feuille » (mockup : sous-titre ⌄).
  const html = `${bp ? icon("warn") : ""}<span class="m-sub-t">${esc(sub.join(" · "))}</span>${icon("chev-down")}`;
  if (subEl.innerHTML !== html) subEl.innerHTML = html;
  subEl.title = bp ? t("bypass_tip") : "";
  $("m-sbar-stop").hidden = ($("btn-cancel") as HTMLElement).hidden;
}
