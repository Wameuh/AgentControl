// ---------------------------------------------------------------------------
// Latence EWMA des RPC légères par connexion — signal de congestion pour
// le prefetch adaptatif (#565). Alimenté par rpc.ts sur les appels
// réellement légers ET explicitement routés sur une conn (isLightRpc +
// conn non vide) : une sonde fusionnée multi-conns (daemon_status du
// watchdog) ne mesure pas UNE conn — son application attend toutes les
// sondes, timeout par conn — et ne doit pas alimenter l'EWMA par conn
// (#565 revue). Une méthode lourde ou une grosse page `events` n'y
// entre pas non plus : sa latence mesurerait sa volumétrie, pas la
// santé du lien. EWMA α=0,3 : ~7 échantillons pour oublier un régime
// passé, sans fenêtre explicite à entretenir ; un échantillon plus vieux
// que LINKQ_STALE_MS est expiré — une conn dont le prefetch est suspendu
// n'a plus de RPC léger pour faire redescendre l'EWMA, sans expiration
// elle le resterait indéfiniment.
// ---------------------------------------------------------------------------

const LIGHT_METHODS = new Set(["daemon_status", "session_info"]);
/** `events` n'est léger que pour les petites lectures (prefetch
 *  limit=5) — les pages d'historique (PAGE=50, INITIAL_PAGE=200,
 *  JUMP_*=40) mesureraient leur volumétrie applicative, pas la santé
 *  du lien : une pagination ou un rechargement long ne doit pas
 *  congestionner le budget (#565 revue). */
const EVENTS_LIGHT_LIMIT = 10;
/** Âge maximal d'un échantillon EWMA — au-delà, la mesure est
 *  considérée absente (retour au nominal le temps d'une re-mesure). */
const LINKQ_STALE_MS = 5 * 60_000;

interface Sample {
  ms: number;
  t: number;
}

const ewma = new Map<string, Sample>();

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

/** Clé de connexion normalisée — "" retombe sur "default", la même
 *  convention que connOf() des features (les appels sans conn explicite
 *  ne sont de toute façon pas enregistrés — voir rpc.ts). */
function key(conn: string): string {
  return conn || "default";
}

/** Enregistre la latence d'un appel RPC abouti (succès ou erreur
 *  transport). À n'appeler que pour les appels isLightRpc ET routés
 *  sur une conn explicite — le tri est fait par l'appelant qui
 *  connaît les params et la conn. */
export function noteRpcLatency(conn: string, ms: number): void {
  if (!Number.isFinite(ms) || ms < 0) return;
  const k = key(conn);
  const prev = ewma.get(k);
  ewma.set(k, {
    ms: prev == null ? ms : prev.ms * 0.7 + ms * 0.3,
    t: Date.now(),
  });
}

/** Latence EWMA de la conn (undefined = aucune mesure pour l'instant
 *  ou dernier échantillon trop vieux — voir LINKQ_STALE_MS). */
export function linkLatencyMs(conn: string): number | undefined {
  const s = ewma.get(key(conn));
  if (!s || Date.now() - s.t > LINKQ_STALE_MS) return undefined;
  return s.ms;
}
