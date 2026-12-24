// ---------------------------------------------------------------------------
// Latence EWMA des RPC légères par connexion — signal de congestion pour
// le prefetch adaptatif (#565). Alimenté par rpc.ts sur les méthodes
// légères uniquement : une méthode lourde (pr_sync, grosses pages
// events) n'y entre pas — sa latence mesurerait sa taille, pas la santé
// du lien. EWMA α=0,3 : ~7 échantillons pour oublier un régime passé,
// sans fenêtre explicite à entretenir.
// ---------------------------------------------------------------------------

const LIGHT_METHODS = new Set(["daemon_status", "session_info", "events"]);

const ewma = new Map<string, number>();

/** Clé de connexion normalisée — "" (conn non résolue / appel fusionné
 *  multi-conns comme daemon_status) retombe sur "default", la même
 *  convention que connOf() des features. Limite connue : une sonde
 *  fusionnée est attribuée à la conn affichée — approximatif en
 *  multi-conn, exact en mono-conn (le cas dominant). */
function key(conn: string): string {
  return conn || "default";
}

/** Enregistre la latence d'un appel RPC abouti (succès ou erreur
 *  transport). Ignorée pour les méthodes hors LIGHT_METHODS. */
export function noteRpcLatency(conn: string, method: string, ms: number): void {
  if (!LIGHT_METHODS.has(method)) return;
  if (!Number.isFinite(ms) || ms < 0) return;
  const k = key(conn);
  const prev = ewma.get(k);
  ewma.set(k, prev == null ? ms : prev * 0.7 + ms * 0.3);
}

/** Latence EWMA de la conn (undefined = aucune mesure pour l'instant). */
export function linkLatencyMs(conn: string): number | undefined {
  return ewma.get(key(conn));
}
