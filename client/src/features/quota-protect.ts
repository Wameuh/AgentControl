// ---------------------------------------------------------------------------
// « Protection quota » (#544) — toggle off/fallback/stop de la session
// affichée, au-dessus du RPC `quota_protection`. Toute la plomberie
// (installation/démarrage du composant devin-quota-autopilot, enrôlement
// de la chaîne dans sa config) est côté démon — la section lit l'état
// et envoie le mode choisi. L'état vit dans la config du composant sur
// le démon : relu à chaque affichage, jamais dupliqué en localStorage.
// Partagée par le panneau « Réglages de l'agent » desktop
// (features/chat-head.ts) et la feuille Session mobile
// (mobile/session-sheet.ts) — à ajouter APRÈS renderOptsMirror qui
// reconstruit host.innerHTML.
// ---------------------------------------------------------------------------

import { $ } from "../core/dom";
import { app } from "../core/state";
import { call } from "../core/rpc";
import { t } from "../i18n";

interface QuotaProtection {
  supported: boolean;
  eligible: boolean;
  mode: string;
  chain_state?: string | null;
  managed?: boolean;
  component?: { installed: boolean; state: string };
  stop_supported?: boolean;
  stop_reason?: string | null;
}

const MODES = ["off", "fallback", "stop"] as const;
type Mode = (typeof MODES)[number];

const HINT: Record<Mode, Parameters<typeof t>[0]> = {
  off: "qp_hint_off",
  fallback: "qp_hint_fallback",
  stop: "qp_hint_stop",
};

const BADGE: Record<Mode, Parameters<typeof t>[0]> = {
  off: "qp_off",
  fallback: "qp_badge_fallback",
  stop: "qp_badge_stop",
};

// ── Pastille header (#chat-qp) + sous-titre barre session mobile ────────
// État mis en cache par session (la source de vérité reste le démon —
// relu au plus toutes les BADGE_TTL, jamais persisté en localStorage).

interface QpBadge {
  session: string;
  mode: Mode;
  chain_state: string | null;
  /** state du composant autopilot ("running"…|"absent") — une
   *  protection « armée » sur un composant mort est un faux positif. */
  component_state: string | null;
  at: number;
}

let badge: QpBadge | null = null;
let badgeInflight = false;
const BADGE_TTL = 20_000;

/** Pastille courante de la session affichée (null = off/inconnue). */
export function quotaBadge(): {
  mode: Mode;
  chain_state: string | null;
  component_state: string | null;
} | null {
  return badge && badge.session === app.current?.id && badge.mode !== "off"
    ? {
        mode: badge.mode,
        chain_state: badge.chain_state,
        component_state: badge.component_state,
      }
    : null;
}

/** Libellé court de la pastille (« quota → free » / « quota : stop »)
 *  — null quand la session n'est pas protégée. Utilisé par la barre
 *  session mobile (le pastille #chat-qp est masquée hors desktop). */
export function quotaBadgeLabel(): string | null {
  const b = quotaBadge();
  return b ? t(BADGE[b.mode]) : null;
}

/** États composant où la protection tourne réellement — un processus
 *  stopped/failed/absent ne protège rien (miroir du verdict daemon). */
const COMP_ALIVE = new Set(["running", "starting", "degraded"]);

function noteBadge(st: QuotaProtection, sid: string) {
  // L'id est CAPTURÉ à l'appel — jamais relu via app.current : un
  // changement de session pendant le RPC ne doit pas attribuer
  // l'état de l'ancienne à la nouvelle.
  badge = {
    session: sid,
    mode: (MODES as readonly string[]).includes(st.mode)
      ? (st.mode as Mode)
      : "off",
    chain_state: st.chain_state ?? null,
    component_state: st.component?.installed
      ? (st.component.state ?? null)
      : "absent",
    at: Date.now(),
  };
}

/** Re-rend la pastille desktop et déclenche une re-lecture throttlée.
 *  Appelée à chaque afterHeader (meta/live) — le RPC ne part que si le
 *  cache est périmé ou absent. */
export function updateQuotaBadge() {
  const el = $("chat-qp") as HTMLElement | null;
  const b = quotaBadge();
  if (el) {
    if (!b) {
      el.hidden = true;
    } else {
      el.hidden = false;
      const dead =
        b.component_state != null && !COMP_ALIVE.has(b.component_state);
      el.className =
        "badge qp-badge" +
        (b.chain_state === "fired" ||
        b.chain_state === "manual" ||
        dead
          ? " warn"
          : "");
      el.textContent = t(BADGE[b.mode]);
      el.title =
        b.mode === "fallback" ? t("qp_hint_fallback") : t("qp_hint_stop");
    }
  }
  const s = app.current;
  if (!s || badgeInflight) return;
  if (badge && badge.session === s.id && Date.now() - badge.at < BADGE_TTL) return;
  const sid = s.id;
  badgeInflight = true;
  void call<QuotaProtection>("quota_protection", { session: sid })
    .then((st) => {
      noteBadge(st, sid);
      updateQuotaBadge();
      // La barre session mobile a été rendue AVANT la réponse async —
      // le marqueur de sous-titre n'y apparaîtrait qu'au prochain
      // refresh meta. Événement léger → main.ts re-rend la barre.
      window.dispatchEvent(new Event("ac-qp-badge"));
    })
    .catch(() => {
      // Vieux démon sans le kind / session sans droit : pas de
      // pastille, pas de spam — le cache « off » attend le TTL.
      badge = {
        session: sid, mode: "off", chain_state: null,
        component_state: null, at: Date.now(),
      };
      updateQuotaBadge();
    })
    .finally(() => {
      badgeInflight = false;
    });
}

/** Ajoute la section « Protection quota » à `host` (conteneur des
 *  réglages). No-op visuel si le RPC répond non supporté ou la session
 *  n'est pas éligible (agent ≠ devin). */
export function mountQuotaProtect(host: HTMLElement) {
  const s = app.current;
  if (!s) return;
  const sec = document.createElement("div");
  sec.className = "ss-sec qp-sec";
  const lab = document.createElement("div");
  lab.className = "ss-label";
  const txt = document.createElement("span");
  txt.textContent = t("qp_label");
  lab.appendChild(txt);
  sec.appendChild(lab);
  const body = document.createElement("div");
  body.className = "ss-seg";
  const note = document.createElement("div");
  note.className = "ss-note qp-note";
  sec.appendChild(body);
  sec.appendChild(note);
  host.appendChild(sec);

  const session = s.id;
  const alive = () => app.current?.id === session;

  const fill = (st: QuotaProtection | null, err?: string) => {
    if (!alive()) return;
    body.innerHTML = "";
    if (!st || !st.supported || !st.eligible) {
      sec.hidden = true;
      return;
    }
    sec.hidden = false;
    for (const m of MODES) {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "ss-seg-item" + (st.mode === m ? " on" : "");
      b.textContent = t(`qp_${m}` as Parameters<typeof t>[0]);
      // Honnêteté des prérequis : le mode stop est indisponible tant
      // que le script autopilot sondé ne connaît pas l'action (<0.2.0)
      // — le tooltip porte la raison renvoyée par le démon.
      if (m === "stop" && st.stop_supported === false) {
        b.disabled = true;
        b.title = st.stop_reason ?? t("qp_stop_old");
      }
      b.onclick = () => { void pick(m); };
      body.appendChild(b);
    }
    const mode = (MODES as readonly string[]).includes(st.mode)
      ? (st.mode as Mode)
      : "off";
    let n = t(HINT[mode]);
    // Chaîne posée à la main (panneau composants / CLI) : le toggle la
    // voit mais ne la gère pas — le note doit le dire, pas la revendiquer.
    if (mode !== "off" && st.managed === false) n += ` · ${t("qp_foreign")}`;
    if (st.chain_state === "fired") n += ` · ${t("qp_fired")}`;
    else if (st.chain_state === "stopped") n += ` · ${t("qp_stopped")}`;
    else if (st.chain_state === "manual") n += ` · ${t("qp_manual_state")}`;
    // Composant arrêté/crashé : la chaîne est armée mais rien ne la
    // fait vivre — la protection affichée serait un faux positif.
    if (
      st.component?.installed &&
      st.component.state &&
      !COMP_ALIVE.has(st.component.state)
    ) {
      n += ` · ${t("qp_comp_down")}`;
    }
    if (err) n = err;
    note.textContent = n;
  };

  const load = async () => {
    try {
      const st = await call<QuotaProtection>("quota_protection", { session });
      fill(st);
    } catch (e) {
      fill(null, e instanceof Error ? e.message : String(e));
      //Erreur RPC (vieux démon sans le kind) : masquer la section.
      if (!sec.hidden) sec.hidden = true;
    }
  };

  const pick = async (m: Mode) => {
    for (const b of body.querySelectorAll("button")) b.disabled = true;
    try {
      const st = await call<QuotaProtection>("quota_protection", {
        session,
        mode: m,
      });
      noteBadge(st, session);
      updateQuotaBadge();
      window.dispatchEvent(new Event("ac-qp-badge"));
      fill(st);
    } catch (e) {
      note.textContent = e instanceof Error ? e.message : String(e);
      void load();
    }
  };

  void load();
}
