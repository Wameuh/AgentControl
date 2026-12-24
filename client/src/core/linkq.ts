// ---------------------------------------------------------------------------
// Latence EWMA des RPC légères par connexion — signal de congestion pour
// le prefetch adaptatif (#565). Alimenté par rpc.ts sur les appels
// réellement légers uniquement (isLightRpc) : une méthode lourde ou une
// grosse page `events` n'y entre pas — sa latence mesurerait sa
// volumétrie, pas la santé du lien. EWMA α=0,3 : ~7 échantillons pour
// oublier un régime passé, sans fenêtre explicite à entretenir.
// ---------------------------------------------------------------------------

const LIGHT_METHODS = new Set([
  "daemon_status",
  "session_info",
  "list_sessions_delta",
]);
/** `events` n'est léger que pour les petites lectures (prefetch
 *  limit=5) — les pages d'historique (PAGE=50, INITIAL_PAGE=200,
 *  JUMP_*=40) mesureraient leur volumétrie applicative, pas la santé
 *  du lien : une pagination ou un rechargement long ne doit pas
 *  congestionner le budget (#565 revue). */
const EVENTS_LIGHT_LIMIT = 10;

const ewma = new Map<string, number>();

/** Vrai si l'appel mesure la santé du lien et pas sa propre taille. */
export function isLightRpc(
  method: string,
  params: Record<string, unknown> | undefined,
): boolean {
  if (LIGHT_METHODS.has(method)) return true;
  if (method === "events") {
    const limit = Number(params?.limit);
    return Number.isFinite(limit) && limit > 0 && limit <= EVENTS_LIGHT_LIMIT;
  }
  return false;
}

/** Clé de connexion normalisée — "" (conn non résolue / appel fusionné
 *  multi-conns comme daemon_status) retombe sur "default", la même
 *  convention que connOf() des features. Limite connue : une sonde
 *  fusionnée est attribuée à la conn affichée — approximatif en
 *  multi-conn, exact en mono-conn (le cas dominant). */
function key(conn: string): string {
  return conn || "default";
}

/** Enregistre la latence d'un appel RPC abouti (succès ou erreur
 *  transport). À n'appeler que pour les méthodes isLightRpc — le tri
 *  est fait par l'appelant qui connaît les params. */
export function noteRpcLatency(conn: string, ms: number): void {
  if (!Number.isFinite(ms) || ms < 0) return;
  const k = key(conn);
  const prev = ewma.get(k);
  ewma.set(k, prev == null ? ms : prev * 0.7 + ms * 0.3);
}

/** Latence EWMA de la conn (undefined = aucune mesure pour l'instant). */
export function linkLatencyMs(conn: string): number | undefined {
  return ewma.get(key(conn));
}
