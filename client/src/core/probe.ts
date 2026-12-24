// ---------------------------------------------------------------------------
// Sondes de télémétrie perf (#297, #554) — points d'injection côté core :
// rpc/wsclient/bridge rapportent leurs mesures ici sans dépendre de la
// feature features/telemetry.ts (les imports vont features → core,
// jamais l'inverse). Null = télémétrie OFF ou pas encore initialisée →
// les points chauds ne paient qu'un test de nullité.
//
// #554 : au-delà de la latence, on mesure les OCTETS (tailles JSON
// estimées — le format fil est du NDJSON, la taille sérialisée en est
// une bonne approximation ; les frames WS brutes donnent le réel en
// mode web), les phases d'ouverture de conversation et les compteurs
// watchdog. Métriques uniquement : jamais de contenu ni de chemins —
// les ids de session sont des identifiants opaques déjà présents dans
// client.log.
// ---------------------------------------------------------------------------

/** Phases de la timeline d'ouverture d'une conversation (chat-view). */
export type OpenPhase =
  | "start"
  | "info"
  | "tail"
  | "pages"
  | "render"
  | "subscribe"
  | "replay"
  | "first"
  | "done"
  | "replay_done";

export interface OpenExtra {
  /** Id de session opaque (corrélation avec le reste de client.log). */
  sid?: string;
  /** Nombre d'events (pages/tail/replay reçu). */
  n?: number;
  /** Octets estimés du segment (réponse RPC, page d'events, replay). */
  rx?: number;
  /** Octets estimés émis (params de la requête). */
  tx?: number;
  /** Replay annoncé par la réponse subscribe (phase "replay"). */
  replayEv?: number;
  replayBytes?: number;
  /** Annotation key=value ajoutée telle quelle à la phase (ex. cat=hit). */
  note?: string;
}

export interface WatchdogInfo {
  /** Clé de connexion brute — la télémétrie n'en tire qu'un tag de
   *  transport (ssh-cli/ssh-native/tcp/local/web), jamais l'hôte. */
  conn?: string;
  silentMs?: number;
  /** rx_bytes cumulés du transport (delta entre événements = volume
   *  reçu pendant la fenêtre de congestion). */
  rxBytes?: number;
  replayPending?: number;
}

/** Taille fil estimée d'une valeur déjà désérialisée — JSON.stringify
 *  approche les octets NDJSON à quelques octets d'enveloppe près.
 *  À n'appeler que quand la télémétrie est ON (coût non nul). */
export function wireBytes(v: unknown): number {
  if (v == null) return 0;
  if (typeof v === "string") return v.length;
  if (typeof v === "number" || typeof v === "boolean") return String(v).length;
  try {
    return JSON.stringify(v).length;
  } catch {
    return 0;
  }
}

export const perfProbes: {
  /** Latence d'un appel RPC `call` abouti (succès ou erreur transport),
   *  avec octets de réponse/requête estimés (#554). */
  rpc: ((method: string, ms: number, rxBytes?: number, txBytes?: number) => void) | null;
  /** Appel RPC en vol : +1 au départ, -1 à l'issue — jauge de
   *  concurrence (les timeouts sous flood se lisent avec le vol). */
  rpcFlight: ((delta: 1 | -1) => void) | null;
  /** Message WS reçu (mode web) : octets de la charge utile + durée
   *  JSON.parse. C'est la charge *décompressée* — avec
   *  permessage-deflate (#561), ce n'est plus le volume sur le fil. */
  wsMsg: ((bytes: number, parseMs: number) => void) | null;
  /** Livraison d'un event Tauri au listener (mode desktop/Android) ;
   *  `bytes` = taille estimée du payload quand connue (#554). */
  push: ((bytes?: number) => void) | null;
  /** Phase de la timeline d'ouverture session (chat-view, #554). */
  open: ((phase: OpenPhase, extra?: OpenExtra) => void) | null;
  /** Événement watchdog connexion (excused/strike/dead/giant, #554). */
  watchdog: ((kind: string, info?: WatchdogInfo) => void) | null;
  /** Cache conversation/catalogues/tail : hit ou miss (#554). */
  cache: ((kind: string, hit: boolean) => void) | null;
  /** Connexion (re)établie — alimente le tag de transport de la ligne
   *  (web/ssh-cli/ssh-native/tcp/local, sans hôte). */
  transport: ((conn: string) => void) | null;
} = {
  rpc: null,
  rpcFlight: null,
  wsMsg: null,
  push: null,
  open: null,
  watchdog: null,
  cache: null,
  transport: null,
};
