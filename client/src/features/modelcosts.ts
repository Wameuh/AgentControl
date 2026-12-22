// ---------------------------------------------------------------------------
// Coûts des modèles : sondés côté démon par profil agent (catalogue
// provider, ex. `devin models`), mis en cache ici par (conn, agent).
// Provider sans source → map vide → les selects restent inchangés.
// ---------------------------------------------------------------------------

import { callBg } from "../core/rpc";
import { app } from "../core/state";
import type { ModelCostInfo } from "../core/types";

export type CostMap = Record<string, ModelCostInfo>;

const TTL = 10 * 60_000;
const FAIL_TTL = 60_000;
const cache = new Map<string, { at: number; ttl: number; data: CostMap | null }>();
const inflight = new Map<string, { waiters: Set<() => void> }>();

let capable: (conn: string) => boolean = () => false;
export function initModelCosts(d: { capable: (conn: string) => boolean }) {
  capable = d.capable;
}

/** Clé de cache/capability : conn absente = démon par défaut. */
function ckey(conn: string, agent: string) {
  return `${conn || "default"} ${agent}`;
}

function fresh(k: string): CostMap | null | undefined {
  const e = cache.get(k);
  return e && Date.now() - e.at < e.ttl ? e.data : undefined;
}

/** Coût connu d'un id de modèle exact (variantes effort incluses —
 *  `joinModel(base, eff)` côté modelbar). conn/agent omis = session
 *  courante. */
export function costFor(
  model: string,
  conn?: string,
  agent?: string,
): ModelCostInfo | undefined {
  const c = conn ?? app.current?.conn ?? "";
  const a = agent ?? app.current?.agent ?? "";
  if (!a) return undefined;
  return fresh(ckey(c, a))?.[model];
}

/** Instantané synchrone de la map chargée : `undefined` = pas encore
 *  chargée (lancer ensureCosts), `null` = dernière sonde en échec,
 *  map (évent. vide) = catalogue du provider. */
export function costsSnapshot(
  conn: string,
  agent: string,
): CostMap | null | undefined {
  return fresh(ckey(conn, agent));
}

interface CostsPage {
  models?: CostMap;
  next_offset?: number | null;
  total?: number;
}

/** `model_costs` complet : suit `next_offset` tant que le démon
 *  pagine (proto ≥ COMPONENTS) — borne de pages comme les autres
 *  variantes paginées du client. */
async function modelCostsAll(conn: string, agent: string): Promise<CostMap> {
  const all: CostMap = {};
  let offset = 0;
  for (let i = 0; i < 20; i++) {
    const r = await callBg<CostsPage>("model_costs", {
      agent,
      offset,
      limit: 400,
      ...(conn ? { conn } : {}),
    });
    Object.assign(all, r?.models ?? {});
    const next = r?.next_offset;
    if (typeof next === "number" && next > offset) offset = next;
    else return all;
  }
  return all;
}

/** Charge les coûts du profil `agent` sur `conn` si absents/périmés.
 *  `onReady` est appelé à chaque arrivée de données non vides (permet
 *  un re-render du select après le premier affichage sans coût). */
export function ensureCosts(conn: string, agent: string, onReady?: () => void) {
  if (!agent || !capable(conn || "default")) return;
  const k = ckey(conn, agent);
  const cur = inflight.get(k);
  if (cur) {
    if (onReady) cur.waiters.add(onReady);
    return;
  }
  if (fresh(k) !== undefined) return;
  const st = { waiters: new Set<() => void>() };
  if (onReady) st.waiters.add(onReady);
  inflight.set(k, st);
  // proto ≥ COMPONENTS : réponse paginée {models, next_offset, total}
  // (un catalogue ~1000 modèles ≈ 200 Ko — #429) ; un vieux démon
  // renvoie la map complète sans next_offset → une page suffit.
  modelCostsAll(conn, agent)
    .then((data) => {
      cache.set(k, { at: Date.now(), ttl: TTL, data });
    })
    .catch(() => {
      // Échec transitoire : TTL court — retenté vite sans marteler
      // le provider à chaque rendu.
      cache.set(k, { at: Date.now(), ttl: FAIL_TTL, data: null });
    })
    .finally(() => {
      inflight.delete(k);
      const data = cache.get(k)?.data;
      if (data && Object.keys(data).length) {
        for (const cb of st.waiters) cb();
      }
    });
}
