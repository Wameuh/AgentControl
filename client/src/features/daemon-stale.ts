// ---------------------------------------------------------------------------
// Bannière « démon obsolète » (#421) : un daemon_status sans `frame_cap`
// signale un démon pré-cap (#415) — il émet des frames que le client
// tolère, mais le protocole n'est plus à jour (variantes paginées non
// utilisées, charges lourdes, risque d'erreurs). La bannière rend la
// mise à jour visible et cliquable au lieu d'une absence silencieuse
// des sessions — les démons distants ne s'auto-updatent pas à la même
// vitesse que le client (#406).
// ---------------------------------------------------------------------------

import { getVersion, isWeb } from "../core/bridge";
import { $ } from "../core/dom";
import { cmpVer, connLabel } from "../core/conn";
import { t } from "../i18n";
import { icon } from "../ui/icons";
import type { ConnectionManager } from "./connections";
import { daemonCfgFor, performDaemonUpdate, remoteVersion } from "./update";

/** Conns dismissées pour la session — la bannière ne revient pas tant
 *  que le démon n'a pas changé (caps rafraîchies → même clé ignorée). */
const DISMISSED = new Set<string>();

/** Conns liées, joignables, dont le daemon_status ne déclare pas
 *  `frame_cap` → démon pré-cap. `frame_cap` absent = vieux démon ;
 *  `version` absente = statut illisible → pas de verdict. */
function staleConns(conns: ConnectionManager): string[] {
  return conns.knownConns().filter((k) => {
    if (DISMISSED.has(k)) return false;
    const cap = conns.cap(k);
    if (!cap || cap.frame_cap === true) return false;
    if (typeof cap.version !== "string" || !cap.version) return false;
    const st = conns.isGone(k) ? "down" : conns.state(k);
    return st === "ok" || st === "reconnecting";
  });
}

/** Cible d'update du démon : la version du client quand elle est à
 *  jour, sinon la release distante plus récente — même règle que la
 *  fenêtre Mises à jour (le démon ne doit pas dépasser le client). */
async function updateTarget(): Promise<string> {
  const [lv, remote] = await Promise.all([
    getVersion().catch(() => ""),
    remoteVersion().catch(() => ""),
  ]);
  if (isWeb) return remote;
  if (lv && remote && cmpVer(remote, lv) > 0) return remote;
  return lv || remote;
}

/** Re-render de la bannière — appelé sur capsChanged/liveChanged.
 *  Aucun coût RPC : lit les capabilities déjà en mémoire. */
export function syncStaleDaemon(conns: ConnectionManager) {
  const el = $("daemon-stale") as HTMLElement;
  const stale = staleConns(conns);
  if (!stale.length) {
    el.hidden = true;
    el.innerHTML = "";
    return;
  }
  // Une bannière par session : la première conn obsolète porte
  // l'action ; les autres restent listées dans la fenêtre Mises à jour.
  const k = stale[0];
  const others = stale.length - 1;
  const dv = String(conns.cap(k)?.version ?? "?");
  const host = k === "web" || k === "local" ? location.host : connLabel(k);
  const msg = document.createElement("span");
  msg.className = "ds-msg";
  msg.textContent = t("daemon_stale_msg", {
    host,
    dv,
    n: others > 0 ? ` (+${others})` : "",
  });
  // La bannière est bornée à 2 lignes (sidebar ~230 px) — le texte
  // complet reste accessible au survol.
  msg.title = msg.textContent ?? "";
  const go = document.createElement("button");
  go.className = "ds-go";
  go.textContent = t("daemon_update_now");
  go.onclick = () => {
    go.disabled = true;
    void (async () => {
      const target = await updateTarget();
      if (target) {
        await performDaemonUpdate({
          conn: k,
          target,
          current: dv,
          cfg: await daemonCfgFor(k),
        });
      }
      go.disabled = false;
      // Le démon redémarre ou non : les caps seront re-sondées — on
      // re-rend dans tous les cas (disparaît si l'update a pris).
      syncStaleDaemon(conns);
    })();
  };
  const x = document.createElement("button");
  x.className = "ds-x";
  x.innerHTML = icon("close");
  x.title = t("daemon_stale_hide");
  x.onclick = () => {
    DISMISSED.add(k);
    syncStaleDaemon(conns);
  };
  el.replaceChildren(msg, go, x);
  el.hidden = false;
}

// `syncStaleDaemon` est appelée depuis main.ts sur capsChanged et
// liveChanged — pas d'init propre : elle lit les caps en mémoire.
