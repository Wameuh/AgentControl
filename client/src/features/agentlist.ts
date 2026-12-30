// ---------------------------------------------------------------------------
// Catalogue d'agents pour les dialogues : `list_agents` (proto ≥
// CLIENT_PROTO_AGENT_CAPS ne porte plus `caps` — #505, la frame unique
// dépassait le cap à cause des catalogues modèles) + `agent_caps` par
// profil, fusionnés dans la forme AgentOpt historique. Repli : un
// démon ancien sert déjà `caps` inline (il répond « unknown variant »
// sur agent_caps → l'entrée reste sans caps, saisie libre).
// ---------------------------------------------------------------------------

import { call } from "../core/rpc";
import { t, type Key } from "../i18n";
import type { AgentCaps, AgentOpt } from "../core/types";

/** Clés i18n des raisons d'indisponibilité servies par le démon
 *  (`unavailable.reason`, #528) — valeur inconnue → pas de libellé
 *  (repli sur le hint seul). */
const REASON_KEYS: Record<string, Key> = {
  cli_missing: "agent_reason_cli_missing",
  adapter_missing: "agent_reason_adapter_missing",
  command_missing: "agent_reason_command_missing",
};

/** Vrai quand le bouton « installer » a un sens pour ce profil :
 *  `install_fixes` côté démon (l'install registre répare CE profil —
 *  commande canonique du spec, #528 review) ; absent = vieux démon
 *  sans le champ → repli sur `installable`. Une commande custom
 *  cassée (`/opt/codex-acp`) n'est pas réparée par `npm i -g` → pas
 *  de bouton ; `cli_missing`/`command_missing` canoniques le sont
 *  (codex-acp pose l'adaptateur, gemini pose le binaire cherché). */
export function installCandidate(a: AgentOpt): boolean {
  if (a.available !== false || !a.unavailable) return false;
  return a.unavailable.install_fixes ?? (a.unavailable.installable === true);
}

/** Libellé localisé de `unavailable.reason` — undefined si absent
 *  ou inconnu (vieux démon sans le champ). */
export function unavailableReasonLabel(reason?: string): string | undefined {
  const k = reason ? REASON_KEYS[reason] : undefined;
  return k ? t(k) : undefined;
}

/** Texte complet « pourquoi indisponible » — raison localisée +
 *  outils `detect` trouvés + commande d'install exacte + binaires
 *  recherchés + hint. Partagé par le tooltip du select agent et la
 *  carte du dialogue capacités (les deux disaient la même chose en
 *  double avant #528). */
export function unavailableText(a: AgentOpt): string {
  const u = a.unavailable;
  if (!u) return "";
  return [
    unavailableReasonLabel(u.reason) ?? "",
    u.detected?.length ? `${t("agent_detected")}: ${u.detected.join(", ")}` : "",
    u.install_cmd ? u.install_cmd : "",
    u.searched?.length ? `${t("agent_searched")}: ${u.searched.join(", ")}` : "",
    u.hint ?? "",
  ]
    .filter(Boolean)
    .join(" — ");
}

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
