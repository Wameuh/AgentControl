// ---------------------------------------------------------------------------
// Barre de session mobile (S1) : en session, remplace #titlebar +
// #chat-header (body.m-in-session) — ← retour à l'accueil à gauche,
// gemme d'état, titre + sous-titre (tap → feuille Session), Stop à droite
// quand l'agent est occupé. Synchronisée par le hook afterHeader de
// ChatView (fin d'updateHeader/setChatTitle).
// ---------------------------------------------------------------------------

import { app } from "../core/state";
import { $, esc, q } from "../core/dom";
import { isAndroid } from "../core/chrome";
import { icon } from "../ui/icons";
import { nav } from "../ui/nav";
import { t } from "../i18n";
import { autoRetryAt, dotCls, dotIcon, errorAutoRetry, sessionDisplayTitle, sessionStateLabel } from "../features/status";
import { fmtDur, formatConsumption } from "../core/format";
import { sessionBypass } from "../features/bypass";
import { sessionConfigParts } from "../features/modelbar";
import { quotaBadgeLabel } from "../features/quota-protect";
import { refreshSessionSheet } from "./session-sheet";

let gemCls = "";
// Dernier HTML du sous-titre rendu — subEl.innerHTML se resérialise
// (width:60% → width: 60%;) donc la comparaison DOM ne filtrait plus
// rien : sans ce cache, chaque render (ticks 1 s compacting/retry)
// réécrivait le sous-arbre pour rien.
let lastSubHtml = "";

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
  // Protection quota armée (#544) : marqueur discret en sous-titre —
  // la pastille #chat-qp du header desktop est masquée sous Android.
  const qpLbl = quotaBadgeLabel();
  if (qpLbl) sub.push(qpLbl);
  // Jauge contexte dédiée (#543) : sous m-in-session la pastille
  // #chat-ctx est masquée par CSS et le % finissait en DERNIER dans le
  // sous-titre ellipsisé — invisible dès que les libellés de config
  // sont longs. La mini-jauge est un item flex:none du sous-titre :
  // toujours rendue, avant les libellés qui ellipsisent. Seuils
  // identiques au desktop (classe ctx-hot de #chat-ctx : ≥80 % ou
  // seuil compact franchi compact off) ; les tokens exacts restent
  // dans .ctx-tok, lus par la feuille Session et l'infobulle.
  const ctxEl = $("chat-ctx");
  const used = s.context_used;
  const size = s.context_size;
  let ctxGauge = "";
  if (!ctxEl.hidden && used != null && size) {
    // Libellé non plafonné comme le desktop (« Contexte 143 % » quand
    // le dépassement est rapporté) ; seul le remplissage de la barre
    // est borné à 100 %.
    const pct = Math.round((used / size) * 100);
    ctxGauge =
      `<span class="m-ctx${ctxEl.classList.contains("ctx-hot") ? " hot" : ""}" title="${q(esc(ctxEl.title))}">` +
      `<i class="m-ctx-bar"><b style="width:${Math.min(100, pct)}%"></b></i>` +
      `<span class="m-ctx-pct">${pct}%</span></span>`;
  } else {
    // Pas de mesure (agent sans usage_update → pastille « non
    // rapporté ») : repli historique — le libellé reste dans le
    // sous-titre ellipsisé.
    const ctxTxt =
      ctxEl.querySelector(".ctx-pct")?.textContent?.trim() ||
      ctxEl.querySelector(".ctx-tok")?.textContent ||
      ctxEl.textContent;
    if (!ctxEl.hidden && ctxTxt) sub.push(ctxTxt);
  }
  // Consommation de session (#520) : parité mobile (#543) — même
  // formatConsumption que la pastille #chat-cost du header desktop,
  // en pastille compacte du sous-titre (unité native : devise ISO ou
  // ACU/credits). Absente = aucune source n'a rapporté → rien affiché.
  const c = s.consumption;
  let costChip = "";
  if (c && Number.isFinite(c.amount)) {
    const txt = formatConsumption(c.amount, c.unit);
    costChip =
      `<span class="m-cost" title="${q(esc(t("cost_title", { amount: txt })))}">${esc(txt)}</span>`;
  }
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
  const html = `${bp ? icon("warn") : ""}${ctxGauge}${costChip}<span class="m-sub-t">${esc(sub.join(" · "))}</span>${icon("chev-down")}`;
  if (lastSubHtml !== html) {
    lastSubHtml = html;
    subEl.innerHTML = html;
  }
  subEl.title = bp ? t("bypass_tip") : "";
  $("m-sbar-stop").hidden = ($("btn-cancel") as HTMLElement).hidden;
}
