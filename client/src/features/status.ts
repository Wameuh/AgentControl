// ---------------------------------------------------------------------------
// Indicateurs globaux : icône fenêtre agrégée, gemmes d'état, barre d'état
// (mémoire/CPU du client, rafraîchie périodiquement).
// ---------------------------------------------------------------------------

import { invoke, isWeb } from "../core/bridge";
import { gemSVG } from "../crystal";
import { $ } from "../core/dom";
import { t, type Key } from "../i18n";
import type { SessionMeta } from "../core/types";

/** Gemme d'état : or working, violet compacting, bleu attention
 *  (waiting_input — une réponse est due), rouge failed/error, verte
 *  idle, grise dead/interrupted, **sarcelle wait** — attente transitoire
 *  NON-erreur (session endormie réveillable, waiter ac-wait) et
 *  **orange retry** — erreur à reprise automatique planifiée
 *  (backoff rate_limit, transitoire borné) : famille chaude de
 *  l'erreur, distincte des échecs terminaux, de la demande d'input et
 *  des attentes passives (#510).
 *  Les teintes CSS correspondantes vivent dans --st-* (base.css). */
const DOT_ROLE: Record<string, string> = {
  working: "human", running: "human", starting: "human",
  waiting_input: "attention", failed: "inference", error: "inference",
  compacting: "agent",
  idle: "neutral",
  interrupted: "slate", dead: "slate", asleep: "slate",
  wait: "wait",
  retry: "retry",
};

interface LastError {
  kind?: string;
  retry_at?: number | null;
}

/** Clé effective de l'indicateur : `error` avec reprise automatique
 *  programmée — `kind=rate_limit` (backoff) ou tout kind porteur d'un
 *  `retry_at` (other transitoire borné, #502) — bascule sur `retry`
 *  (orange : « c'est une erreur, ça repart seul » — décision #510, le
 *  sarcelle wait reste aux attentes non-erreur) ; `asleep`
 *  (endormie, réveillable — pas morte) bascule sur `wait` ;
 *  `waiting_input` passe au rôle chromatique `attention` (bleu —
 *  demande d'input utilisateur, sémantique différente du wait passif)
 *  et `error`+`kind=quota` / `other` sans retry reste en `inference`
 *  (bloqué jusqu'à action humaine, pas une attente qui se résout
 *  seule). */
function dotKey(state: string, lastError?: LastError | null): string {
  if (errorAutoRetry(state, lastError)) return "retry";
  if (state === "asleep" || state === "wait-asleep") return "wait";
  return state;
}

export function dotIcon(state: string, lastError?: LastError | null): string {
  return gemSVG(DOT_ROLE[dotKey(state, lastError)] ?? "slate");
}

/** Vrai si une session en `error` a une reprise automatique engagée —
 *  `kind=rate_limit` (backoff provider) ou tout kind porteur d'un
 *  `retry_at` (transitoire borné, #502) : le démon solde l'erreur seul.
 *  Même prédicat que la branche `error` de dotKey — l'UI s'en sert pour
 *  le libellé « reprise auto », le compte à rebours et la teinte
 *  orange `retry` visibles au scan (#510 : la couleur seule ne se
 *  lisait pas, et le sarcelle wait a été réservé aux non-erreurs). */
export function errorAutoRetry(
  state: string,
  lastError?: LastError | null,
): boolean {
  return state === "error" &&
    (lastError?.kind === "rate_limit" || lastError?.retry_at != null);
}

/** `retry_at` en secondes epoch quand il est dans le futur — null sinon
 *  (pas de reprise auto, ou retry déjà échu/en cours). */
export function autoRetryAt(
  state: string,
  lastError?: LastError | null,
): number | null {
  if (!errorAutoRetry(state, lastError)) return null;
  const at = lastError?.retry_at;
  return typeof at === "number" && at * 1000 > Date.now() ? at : null;
}

/** Rôle de gemme d'un état (`DOT_ROLE[dotKey]` ou "slate") — sert au
 *  regroupement « par état » de l'accueil mobile (N3). */
export function dotRole(state: string, lastError?: LastError | null): string {
  return DOT_ROLE[dotKey(state, lastError)] ?? "slate";
}

/** Libellé utilisateur d'un état de session (badge du header,
 *  tooltips sidebar/cartes) — les états machine bruts ne doivent pas
 *  fuir dans l'UI ; un état inconnu retombe sur la valeur brute. */
const STATE_LABEL: Record<string, Key> = {
  idle: "sess_st_idle",
  starting: "sess_st_starting",
  working: "sess_st_working",
  running: "sess_st_running",
  waiting_input: "sess_st_waiting_input",
  compacting: "sess_st_compacting",
  asleep: "sess_st_asleep",
  wait: "sess_st_wait",
  "wait-asleep": "sess_st_wait_asleep",
  dead: "sess_st_dead",
  failed: "sess_st_error",
  error: "sess_st_error",
  interrupted: "sess_st_interrupted",
  gone: "sess_st_gone",
};

export function sessionStateLabel(
  state: string,
  lastError?: LastError | null,
): string {
  // Erreur à reprise automatique : libellé distinct « reprise auto » —
  // « erreur » en toutes lettres restait identique aux échecs
  // terminaux, la couleur de gemme ne suffit pas au scan (#510).
  if (errorAutoRetry(state, lastError)) return t("sess_st_retry");
  const k = STATE_LABEL[state];
  return k ? t(k) : state;
}

/** Titre affiché d'une session : le défaut historique « session »
 *  (meta.json écrite avant que le démon dérive le titre du prompt ou
 *  du cwd — ou titre réellement choisi ainsi) est remplacé par le
 *  nom du dossier de travail : trois lignes « session » ne se
 *  distinguaient pas en sidebar (#437). Un titre explicite — même
 *  « session » voulu — reste raw côté démon ; l'heuristique ne vise
 *  que l'affichage. */
export function sessionDisplayTitle(s: SessionMeta): string {
  const raw = (s.title ?? "").trim();
  if (raw && raw !== "session") return raw;
  const base = (s.cwd ?? "").split(/[\\/]/).filter(Boolean).pop();
  return base || raw || "session";
}

/** Classe `st-*` whitelistée pour l'attribut class : un état arbitraire
 *  (jamais prévu côté démon, mais la confiance n'est pas un filtre)
 *  retombe sur "dead" plutôt que d'être interpolé brut. */
export function dotCls(state: string, lastError?: LastError | null): string {
  const k = dotKey(state, lastError);
  return Object.hasOwn(DOT_ROLE, k) ? k : "dead";
}

/** Vrai si l'état attend une action utilisateur (waiting_input, failed,
 *  error) — sémantique FONCTIONNELLE indépendante du rôle chromatique
 *  de la gemme : le surlignage « needs » et la section « À traiter »
 *  doivent couvrir waiting_input même si sa teinte n'est plus
 *  « inference » (bleu attention). */
export function sessionNeedsAction(
  state: string,
  lastError?: LastError | null,
): boolean {
  const k = dotKey(state, lastError);
  return k === "waiting_input" || k === "failed" || k === "error";
}

/** Icône fenêtre : rouge si une question attend, dorée si un agent tourne,
 *  violette si une session compacte, grise sans agent vivant, gemme sauge
 *  sinon (no-op sur Android). */
let lastIconState = "";
export function setAppIcon(state: string) {
  if (state === lastIconState) return;
  lastIconState = state;
  invoke("set_app_icon", { state }).catch(() => {});
}

/** État agrégé de la flotte → la valeur passée à setAppIcon : « red » si
 *  une question attend, « gold » si un agent tourne, « violet » si une
 *  session compacte, « base » tant qu'il reste des sessions vivantes,
 *  « grey » sinon. Partagé par l'icône fenêtre et l'onglet Agents mobile.
 *  « red » pour waiting_input est un signal d'URGENCE (action requise),
 *  pas la teinte d'erreur des gemmes — la pastille session reste bleue
 *  « attention » ; l'icône fenêtre reste rouge pour rester visible. */
export function aggregateIcon(list: SessionMeta[]): string {
  const live = list.filter((s) =>
    !s.offline && s.state !== "dead" && s.state !== "interrupted" &&
    s.state !== "asleep" && s.state !== "wait-asleep");
  return live.some((s) => s.state === "waiting_input") ? "red"
    : live.some((s) =>
        s.state === "working" || s.state === "running" || s.state === "starting")
      ? "gold"
    : live.some((s) => s.state === "compacting") ? "violet"
    : live.length > 0 ? "base" : "grey";
}

/** État agrégé (valeur d'aggregateIcon) → rôle de gemme pour l'onglet
 *  Agents de la barre basse mobile. */
export const AGG_ICON_ROLE: Record<string, string> = {
  red: "inference", gold: "human", violet: "agent",
  base: "neutral", grey: "slate",
};

/** Bloc `host` du daemon_status de la conn active — absent sur un vieux
 *  démon → la section reste masquée silencieusement. */
export interface HostStats {
  cpu?: number;
  mem_used_mb?: number;
  mem_total_mb?: number;
  load1?: number;
  rss_mb?: number;
  daemon_cpu?: number;
}

/** Résout le bloc `host` à afficher (injecté par main.ts — la sonde
 *  daemon_status du watchdog l'alimente déjà, zéro polling ajouté). */
let hostStats: (() => HostStats | undefined) | undefined;

/** "3.1/8 GB" dès que le total dépasse 1024 Mo, sinon "128/512 MB" —
 *  1 décimale max, ".0" élagué (même famille de bug que #122). */
function fmtMemPair(usedMb: number, totalMb: number): string {
  const gb = totalMb >= 1024;
  const f = (v: number) => (gb ? Math.round(v / 102.4) / 10 : Math.round(v));
  return `${f(usedMb)}/${f(totalMb)} ${gb ? "GB" : "MB"}`;
}

/** Segment « srv » de la barre : cpu + mem de l'hôte démon (+ load unix
 *  et RSS/CPU du process démon — les libellés i18n distinguent la
 *  portée : « host » = machine entière, « daemon » = process seul). */
function hostPart(): string {
  const h = hostStats?.();
  if (!h || typeof h.cpu !== "number" ||
      typeof h.mem_used_mb !== "number" || typeof h.mem_total_mb !== "number") {
    return "";
  }
  // toFixed : ne pas faire confiance à la précision démon (même piège
  // d'élargissement f32→f64 que #122 côté local).
  let s = t("sb_srv", {
    cpu: h.cpu.toFixed(1),
    mem: fmtMemPair(h.mem_used_mb, h.mem_total_mb),
  });
  if (typeof h.load1 === "number") s += ` · ${t("sb_srv_load", { v: h.load1 })}`;
  if (typeof h.rss_mb === "number") {
    // daemon_cpu absent sur les vieux démons → repli « RSS seul ».
    s += ` · ${typeof h.daemon_cpu === "number"
      ? t("sb_srv_dmn_cpu", { cpu: h.daemon_cpu.toFixed(1), v: h.rss_mb })
      : t("sb_srv_dmn", { v: h.rss_mb })}`;
  }
  return ` · ${s}`;
}

// Barre d'état : mémoire + CPU du client, toutes les 3 s
async function updateStatusbar() {
  try {
    const s = await invoke<{ rss_mb: number; cpu: number; rx_bps: number; tx_bps: number }>("sys_stats");
    const fmt = (b: number) => b >= 1_048_576 ? `${(b / 1_048_576).toFixed(1)} MB/s` : b >= 1024 ? `${(b / 1024).toFixed(0)} kB/s` : `${Math.round(b)} B/s`;
    // Web : rss/cpu = métriques du process Tauri (0 en navigateur) — on
    // n'affiche que le trafic de la WebSocket vers le démon.
    const el = $("sb-stats");
    const host = hostPart();
    // Le segment `mem` est cliquable → dialogue de répartition
    // (features/meminfo.ts). Web : pas de RSS process → le span est
    // absent et c'est #sb-stats entier qui ouvre le dialogue.
    const memSeg = isWeb
      ? ""
      : `<span id="sb-mem" class="clk">mem ${Math.round(s.rss_mb)} MB</span>`;
    const body = isWeb
      ? `↓${fmt(s.rx_bps)} ↑${fmt(s.tx_bps)}`
      : `${memSeg} · cpu ${s.cpu.toFixed(1)}% · ↓${fmt(s.rx_bps)} ↑${fmt(s.tx_bps)}`;
    const txt = body + host;
    // Sonde 3 s : n'écrire que si le texte a changé — innerHTML= le
    // remplace même à l'identique (mutation DOM → invalidation pour rien).
    if (el.innerHTML !== txt) el.innerHTML = txt;
    // Tooltip : l'espace est trop compté pour expliciter chaque
    // métrique inline — la portée (client / hôte entier / process
    // démon) est détaillée au survol, + le hint du clic mémoire.
    const tip =
      `${t("sb_stats_tip")} · ${t("sb_mem_click")}` +
      (host ? `\n${t("sb_srv_tip")}` : "");
    if (el.title !== tip) el.title = tip;
  } catch { /* silencieux */ }
}

export function initStatus(host?: () => HostStats | undefined) {
  hostStats = host;
  setInterval(updateStatusbar, 3000);
  updateStatusbar();
}
