// ---------------------------------------------------------------------------
// Merge du delta `list_sessions_delta` (#564) — logique pure partagée
// par le transport web (wsclient) : le pont Tauri a sa propre
// implémentation Rust (commands/session.rs) avec le même contrat.
//
// Le client garde `sessionsCache` = id → dernière ligne reçue (avec
// `rev`) ; chaque round envoie `known` = id→rev et le démon ne sert
// que `sessions` (upsert), `removed` (ids) et `more` (diff tronqué à
// la borne octets — les rev fraîchement reçues sortent les entrées
// servies du diff suivant, convergence garantie).
// ---------------------------------------------------------------------------

type Row = Record<string, unknown>;

/** Plafond `known` du delta sessions (#564) : la map id→rev voyage
 *  dans la REQUÊTE — au-delà, elle approcherait le cap de frame et la
 *  pagination (sans `known`) reste le chemin. */
export const SESSIONS_DELTA_MAX_KNOWN = 1000;
/** Rounds max d'un delta tronqué (`more`) — miroir de LIST_PAGE_MAX
 *  côté bridge Tauri : le démon sert ≥1 entrée par round, la
 *  convergence est bornée. */
export const SESSIONS_DELTA_MAX_ROUNDS = 40;

/** Tri identique au démon : created_at décroissant puis id
 *  croissant — le delta merge côté client doit rendre le même ordre
 *  que la liste complète. */
export function byCreatedDesc(a: Row, b: Row): number {
  const ca = String(a.created_at ?? "");
  const cb = String(b.created_at ?? "");
  if (ca !== cb) return ca < cb ? 1 : -1;
  const ia = String(a.id ?? "");
  const ib = String(b.id ?? "");
  return ia < ib ? -1 : ia > ib ? 1 : 0;
}

/** `known` = id → rev pour la requête — les lignes sans `rev` (vieux
 *  démon) sont ignorées : le démon les servira comme nouvelles une
 *  fois puis elles entreront dans le cache. */
export function deltaKnown(byId: ReadonlyMap<string, Row>): Record<string, string> {
  const known: Record<string, string> = {};
  for (const [id, row] of byId) {
    if (typeof row.rev === "string") known[id] = row.rev;
  }
  return known;
}

/** Applique une réponse `list_sessions_delta` au cache de travail.
 *  Formes validées avant application — une réponse malformée est une
 *  erreur, jamais un merge partiel. Retourne `more` (faut-il un
 *  round suivant). */
export function applySessionsDelta(
  byId: Map<string, Row>,
  v: unknown,
): boolean {
  const r = v as {
    sessions?: unknown;
    removed?: unknown;
    more?: unknown;
    total?: unknown;
  } | null;
  if (
    !r ||
    !Array.isArray(r.sessions) ||
    r.sessions.some((s) => !s || typeof s !== "object" || Array.isArray(s))
  ) {
    throw new Error("list_sessions_delta: malformed sessions");
  }
  if (
    !Array.isArray(r.removed) ||
    r.removed.some((x) => typeof x !== "string")
  ) {
    throw new Error("list_sessions_delta: malformed removed");
  }
  if (typeof r.more !== "boolean") {
    throw new Error("list_sessions_delta: missing more");
  }
  for (const id of r.removed as string[]) byId.delete(id);
  for (const s of r.sessions as Row[]) {
    const id = s.id;
    if (typeof id === "string") byId.set(id, s);
  }
  return r.more;
}

/** Liste triée (created_at décroissant, id croissant) prête à
 *  servir — vérifie `total` quand le démon le fournit : un écart
 *  signale un protocole incohérent, jamais une liste tronquée rendue
 *  pour complète. */
export function sortedSessionRows(byId: ReadonlyMap<string, Row>, total: unknown): Row[] {
  const out = [...byId.values()].sort(byCreatedDesc);
  if (typeof total === "number" && out.length !== total) {
    throw new Error("list_sessions_delta: total mismatch");
  }
  return out;
}
