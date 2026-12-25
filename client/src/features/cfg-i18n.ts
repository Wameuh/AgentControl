// ---------------------------------------------------------------------------
// Libellés localisés des config_options annoncées par les agents ACP.
// Les agents envoient des noms anglais (« Speed », « auto-compact »,
// « Bypass Permissions », « Low »…) : pour les ids/valeurs connus on
// affiche la langue de l'interface, sinon le nom brut de l'agent.
// ---------------------------------------------------------------------------

import { t, type Key } from "../i18n";
import type { ConfigOption } from "../core/types";

/** Titre d'une config_option (select dyn-opts + sections miroir) —
 *  clé i18n par id connu, repli sur le nom annoncé par l'agent. */
const OPT_TITLE: Record<string, Key> = {
  speed: "cfg_opt_speed",
  auto_compact: "cfg_opt_auto_compact",
};

export function cfgOptTitle(o: Pick<ConfigOption, "id" | "name">): string {
  const k = OPT_TITLE[o.id];
  return k ? t(k) : o.name || o.id;
}

/** Valeurs de mode (config_option « mode » / available_modes) —
 *  les agents annoncent des ids techniques (bypassPermissions,
 *  read-only, acceptEdits…) : langue produit, jamais la clé brute. */
const MODE_LABEL: Record<string, Key> = {
  default: "cfg_mode_default",
  acceptEdits: "cfg_mode_accept_edits",
  "accept-edits": "cfg_mode_accept_edits",
  dontAsk: "cfg_mode_dont_ask",
  "read-only": "cfg_mode_read_only",
  auto: "cfg_mode_auto",
  "full-access": "cfg_mode_full_access",
  // Ids de session ACP partagés (orch : plan/smart/ask) et vocabulaire
  // CLI devin (normal/accept-edits/dangerous/autonomous) — cf.
  // crates/daemon/src/server/cfg.rs::env_mode.
  plan: "cfg_mode_plan",
  smart: "cfg_mode_smart",
  ask: "cfg_mode_ask",
  normal: "cfg_mode_normal",
  agent: "cfg_mode_agent",
  dangerous: "cfg_mode_dangerous",
  autonomous: "cfg_mode_autonomous",
  // Ids « bypass » variables selon l'agent (bypassPermissions claude,
  // bypass devin…) — tous ramenés au même libellé produit.
  bypass: "cfg_mode_bypass",
  bypassPermissions: "cfg_mode_bypass",
  bypass_permissions: "cfg_mode_bypass",
};

export function cfgModeLabel(value: string, fallback?: string): string {
  const k = MODE_LABEL[value];
  if (k) return t(k);
  // Variante d'id bypass non répertoriée (bypassPermissionsFoo…) :
  // même famille → même libellé, jamais la clé brute.
  if (value.toLowerCase().includes("bypass")) return t("cfg_mode_bypass");
  // « normal », « plan » : même mot dans les 4 langues (termes
  // produit) — le repli suffit.
  return fallback || value;
}

/** Niveaux d'effort (thought_level : low|medium|high|max…) — partagés
 *  par tous les agents qui les annoncent. */
const EFFORT_LABEL: Record<string, Key> = {
  minimal: "cfg_v_minimal",
  low: "cfg_v_low",
  medium: "cfg_v_medium",
  high: "cfg_v_high",
  xhigh: "cfg_v_xhigh",
  max: "cfg_v_max",
};

export function cfgEffortLabel(value: string, fallback?: string): string {
  const k = EFFORT_LABEL[value];
  return k ? t(k) : fallback || value;
}

/** Vrai si la valeur est un niveau d'effort connu (low/medium/…). */
export function isEffortValue(value: string): boolean {
  return value in EFFORT_LABEL;
}

/** Libellé d'une valeur de config_option générique (selects dyn-opts) :
 *  table par id d'abord (speed, auto_compact…), niveaux d'effort en
 *  repli pour les options de raisonnement, sinon nom/valeur brut. */
const VALUE_LABEL: Record<string, Record<string, Key>> = {
  speed: {
    standard: "cfg_v_standard",
    fast: "cfg_v_fast",
  },
  auto_compact: {
    disabled: "cfg_v_disabled",
    enabled: "cfg_v_enabled",
    on: "cfg_v_on",
    off: "cfg_v_off",
    inherit: "cfg_v_inherit",
  },
};

export function cfgValueLabel(
  o: Pick<ConfigOption, "id" | "category">,
  value: string,
  name?: string,
): string {
  const byId = VALUE_LABEL[o.id]?.[value];
  if (byId) return t(byId);
  if (
    (o.id === "thought_level" || o.category === "thought_level") &&
    isEffortValue(value)
  ) {
    return cfgEffortLabel(value);
  }
  return name || value;
}
