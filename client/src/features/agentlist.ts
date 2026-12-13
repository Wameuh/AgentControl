// ---------------------------------------------------------------------------
// Catalogue d'agents pour les dialogues : `list_agents` (proto ≥
// CLIENT_PROTO_AGENT_CAPS ne porte plus `caps` — #505, la frame unique
// dépassait le cap à cause des catalogues modèles) + `agent_caps` par
// profil, fusionnés dans la forme AgentOpt historique. Repli : un
// démon ancien sert déjà `caps` inline (il répond « unknown variant »
// sur agent_caps → l'entrée reste sans caps, saisie libre).
// ---------------------------------------------------------------------------

import { call } from "../core/rpc";
import type { AgentCaps, AgentOpt } from "../core/types";

/** Agents + capacités détaillées — même forme que l'ancien list_agents
 *  complet (`caps`/`extra_models` présents quand le démon les sert). */
export async function listAgentOpts(conn?: string): Promise<AgentOpt[]> {
  const params = conn ? { conn } : {};
  const list = await call<AgentOpt[]>("list_agents", params);
  // Démon proto < AGENT_CAPS : caps déjà inline (ou absents si le
  // démon a dégradé une frame trop grosse — agent_caps répondra
  // « unknown variant » et l'entrée reste en saisie libre).
  const needsDetail =
    list.length > 0 &&
    list.every((a) => a && typeof a === "object" && !("caps" in a));
  if (!needsDetail) return list;
  return Promise.all(
    list.map(async (a) => {
      try {
        const d = await call<{
          caps?: AgentCaps | null;
          caps_bounded?: boolean;
        }>("agent_caps", {
          agent: a.id,
          ...params,
        });
        return {
          ...a,
          caps: d?.caps ?? undefined,
          caps_bounded: d?.caps_bounded || undefined,
        };
      } catch {
        // agent_caps indisponible ou profil disparu entre les deux
        // appels : saisie libre, pas de blocage du dialogue.
        return a;
      }
    }),
  );
}
