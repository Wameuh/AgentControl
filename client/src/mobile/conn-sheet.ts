// ---------------------------------------------------------------------------
// Feuille « connexion » de la puce d'accueil (N1) : actions réseau sans
// #conn-bar (masqué sur mobile) — reconnecter le chip d'alerte, nouvelle
// connexion, appairage, gestion des connexions et capacités agents délèguent
// chacun au bouton d'origine. En-tête d'état (M-24) : chaque démon connu
// avec son état live et sa version, la courante en premier — la feuille ne
// se limite plus à deux actions sans contexte.
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { connLabel } from "../core/conn";
import { t } from "../i18n";
import { nav, type SheetItem } from "../ui/nav";
import { icon } from "../ui/icons";
import type { ConnectionManager } from "../features/connections";

export interface ConnSheetDeps {
  conns: ConnectionManager;
  /** « Appairer un appareil » : ouvre les Paramètres dépliés sur la
   *  section Connexion (même motif que les hints STT/TTS de main.ts). */
  openPairSettings: () => void;
  /** « Gérer les connexions » : ouvre la vue connexion complète (liste
   *  des démons sauvegardés, édition, suppression). */
  openConnView: () => void;
}

let deps: ConnSheetDeps;

export function initConnSheet(d: ConnSheetDeps) {
  deps = d;
}

/** État live → classe .conn-st (mêmes classes que la puce d'accueil et la
 *  statusbar) + libellé court i18n pour la ligne d'état. */
function stateOf(k: string): { cls: string; label: string } {
  const st = deps.conns.isGone(k)
    ? "off"
    : (deps.conns.state(k) ?? "ok");
  if (st === "ok") return { cls: "ok", label: t("conn_ok") };
  if (st === "reconnecting")
    return { cls: "warn", label: t("reconnecting") };
  // « off » = déconnexion volontaire : libellé neutre (conn_off parle
  // de clic, or cette ligne d'état n'est pas cliquable).
  if (st === "off") return { cls: "off", label: t("conn_off_state") };
  return { cls: "bad", label: t("conn_offline") };
}

/** Bloc « état courant » : une ligne par connexion liée connue par
 *  cette instance (les démons sauvegardés non liés vivent dans la vue
 *  « Gérer les connexions ») — point d'état, libellé, état et version
 *  démon quand annoncée. La première conn liée est la courante (même
 *  convention que la puce #m-conn). */
function statusBlock(): HTMLElement {
  const box = document.createElement("div");
  box.className = "cs-status";
  const keys = deps.conns.knownConns();
  keys.forEach((k, i) => {
    const { cls, label } = stateOf(k);
    const dv = deps.conns.cap(k)?.version;
    const row = document.createElement("div");
    row.className = "cs-conn" + (i === 0 ? " cur" : "");
    row.innerHTML =
      `<span class="conn-st ${cls}">${icon(cls === "warn" ? "refresh" : "dot")}</span>` +
      `<span class="cs-name">${esc(connLabel(k))}</span>` +
      `<span class="cs-state">${i === 0 ? `<span class="cs-cur">${esc(t("caps_current"))}</span> ` : ""}${esc(label)}${typeof dv === "string" && dv ? ` · v${esc(dv)}` : ""}</span>`;
    box.appendChild(row);
  });
  if (!keys.length) {
    box.innerHTML = `<div class="cs-empty">${esc(t("conn_offline"))}</div>`;
  }
  return box;
}

/** Actions de la puce #m-conn : « Reconnecter » n'apparaît que quand le
 *  chip d'alerte connexion l'est aussi (conn down/en essai), « Capacités
 *  des agents » que si le bouton caché est affiché (capability connue).
 *  « Déconnecter » n'a de sens que sur une conn liée non déjà partie. */
export function openConnSheet() {
  const conns = deps.conns;
  const items: SheetItem[] = [];
  if (!($("conn-chip") as HTMLElement).hidden) {
    items.push({
      icon: "refresh",
      label: t("home_conn_retry"),
      fn: () => $("conn-chip").click(),
    });
  }
  items.push(
    { icon: "plus", label: t("home_conn_new"), fn: () => $("btn-connect").click() },
    { icon: "qr", label: t("home_conn_pair"), fn: () => deps.openPairSettings() },
    { icon: "external", label: t("home_conn_manage"), fn: () => deps.openConnView() },
  );
  // Déconnexion volontaire de la conn courante — même sémantique que le
  // menu contextuel groupe (connexion conservée, réactivable).
  const cur = conns.knownConns()[0];
  if (cur && !conns.isGone(cur) && conns.state(cur) !== "reconnecting") {
    items.push({
      icon: "power",
      label: t("home_conn_disconnect", { host: connLabel(cur) }),
      fn: () => void conns.disconnect(cur),
    });
  }
  if (!($("btn-agent-caps") as HTMLElement).hidden) {
    items.push({
      icon: "sliders",
      label: t("agent_caps_h"),
      fn: () => $("btn-agent-caps").click(),
    });
  }
  nav.sheet(items, t("conn_h"), statusBlock());
}
