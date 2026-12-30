// ---------------------------------------------------------------------------
// Syslines daemon→client : le démon émet un `code` stable + `params` JSON
// (EventKind::System.code/params) et le client rédige la phrase dans la
// langue de l'utilisateur — fini l'anglais codé en dur côté démon.
//   - codes « techniques » (FOLD) : repliés dans UNE ligne « détails »
//     par run d'events consécutifs (event-renderers.ts) ;
//   - codes « notables » : sysline classique traduite — erreur,
//     interruption, contexte perdu, action utilisateur à connaître ;
//   - sans `code` (vieux démon, notice ACP…) : texte brut affiché tel quel.
// ---------------------------------------------------------------------------

import { getLang, t, type Key } from "../i18n";
import { fmtDur } from "../core/format";
import type { AcEvent } from "../core/types";

type Params = Record<string, unknown>;

function paramsOf(ev: AcEvent): Params {
  const p = ev.params;
  return p && typeof p === "object" && !Array.isArray(p) ? (p as Params) : {};
}

function str(p: Params, k: string): string {
  const v = p[k];
  return v == null ? "" : String(v);
}

function num(p: Params, k: string): number {
  const v = p[k];
  return typeof v === "number" ? v : Number(v) || 0;
}

/** Formatage localisé des compteurs (« 11 729 » en fr). */
function fmt(n: number): string {
  try {
    return new Intl.NumberFormat(getLang()).format(n);
  } catch {
    return String(n);
  }
}

/** « 184 000 / 200 000 tokens » — variante sans taille connue. */
function usageText(p: Params): string {
  const used = fmt(num(p, "used"));
  const size = num(p, "size");
  return size > 0
    ? t("sys_usage_full", { used, size: fmt(size) })
    : t("sys_usage_part", { used });
}

/** Libellé du seuil compact effectif (compact_policy) — reconstruit
 *  depuis les champs structurés plutôt que le fragment anglais du
 *  démon (describe_policy). */
function policyText(p: Params): string {
  if (p.enabled !== true) return t("sys_pol_disabled");
  const parts: string[] = [];
  const tok = p.at_tokens;
  const pct = p.at_pct;
  if (typeof tok === "number" && tok > 0) {
    parts.push(t("sys_pol_tokens", { n: fmt(tok) }));
  }
  if (typeof pct === "number" && pct > 0) {
    parts.push(t("sys_pol_pct", { n: fmt(Math.round(pct * 100)) }));
  }
  if (!parts.length) return t("sys_pol_inert");
  return parts.join(` ${t("sys_pol_or")} `);
}

/** Issue d'un compact initié par l'agent (compaction_update ACP). */
const COMPACT_OUTCOME: Record<string, Key> = {
  done: "sys_compact_agent_done",
  failed: "sys_compact_agent_failed",
  cancelled: "sys_compact_agent_cancelled",
};

/** Raison de fin de compact (end_compact / /compact manuel). */
const COMPACT_REASON: Record<string, Key> = {
  "context compacted": "sys_reason_compacted",
  cancelled: "sys_reason_cancelled",
  "compaction failed": "sys_reason_failed",
  "command failed": "sys_reason_cmd_failed",
};

/** Traduit `sys_<code>` avec interpolation des params. Les clés à
 *  variante (sous-états) sont résolues ici ; un code inconnu retombe
 *  sur le texte de repli du démon (`ev.text`). */
export function sysLineText(ev: AcEvent): string {
  const code = typeof ev.code === "string" ? ev.code : "";
  const p = paramsOf(ev);
  const T = (k: Key, vars?: Record<string, string | number>) => t(k, vars);
  switch (code) {
    // ---- codes à variante -------------------------------------------------
    case "agent_respawned": {
      const n = num(p, "n");
      return n > 0
        ? T("sys_agent_respawned_n", { n: fmt(n) })
        : T("sys_agent_respawned");
    }
    case "watchdog_silence": {
      const d = fmtDur(num(p, "secs"));
      return num(p, "tools") > 0
        ? T("sys_watchdog_silence_tools", { d, tools: fmt(num(p, "tools")) })
        : T("sys_watchdog_silence", { d });
    }
    case "watchdog_escalate":
      return T("sys_watchdog_escalate", { d: fmtDur(num(p, "secs")) });
    case "watchdog_stuck":
      return T("sys_watchdog_stuck", { d: fmtDur(num(p, "secs")) });
    case "watchdog_respawn":
      // #518 : cause=dead_backend = mort du backend agent (pas un
      // silence de tour) — texte dédié, la cause « toujours
      // silencieux » serait fausse.
      return str(p, "cause") === "dead_backend"
        ? T("sys_watchdog_respawn_dead")
        : T("sys_watchdog_respawn");
    case "agent_process_exited":
      return T("sys_agent_process_exited", { msg: str(p, "msg") });
    case "agent_respawn_gave_up":
      return T("sys_agent_respawn_gave_up", { n: fmt(num(p, "attempts")) });
    case "compact_agent": {
      const k = COMPACT_OUTCOME[str(p, "outcome")] ?? "sys_compact_agent_done";
      return T(k);
    }
    case "compact_done": {
      const reason = str(p, "reason");
      // Timeout : aucune confirmation reçue — phrase honnête avec la
      // borne écoulée (exposée par le démon en `secs`), pas un
      // « compact done » qui laisserait croire à une compaction
      // réussie (#461). `secs` absent = ancien journal / vieux démon
      // → repli générique plutôt qu'un « après 0 s » faux. Rejet
      // métier : la compaction n'a jamais démarré.
      if (reason === "timeout" && num(p, "secs") > 0) {
        return T("sys_compact_done_timeout", { d: fmtDur(num(p, "secs")) });
      }
      if (reason === "command rejected") {
        return T("sys_compact_rejected");
      }
      const rk = COMPACT_REASON[reason];
      return rk
        ? T("sys_compact_done", { reason: T(rk) })
        : T("sys_compact_done_raw", { reason });
    }
    case "catalogue_model":
      return p.busy === true
        ? T("sys_catalogue_model_busy", { model: str(p, "model") })
        : T("sys_catalogue_model", { model: str(p, "model") });
    case "model_applied":
      return p.wanted
        ? T("sys_model_applied_resolved", {
            applied: str(p, "applied"),
            wanted: str(p, "wanted"),
          })
        : T("sys_model_applied", { applied: str(p, "applied") });
    case "config_changed": {
      // Timeline des changements de config (#447) : `old` absent =
      // valeur effective initiale (première occurrence après spawn).
      const id = str(p, "label") || str(p, "id");
      const hasOld = p.old !== undefined && p.old !== null;
      return hasOld
        ? T("sys_config_changed_old", {
            id, old: str(p, "old"), new: str(p, "new"),
          })
        : T("sys_config_changed", { id, new: str(p, "new") });
    }
    case "config_mismatch":
      // #471 — la valeur demandée n'est pas celle rapportée par
      // l'agent (clamp/fallback provider) : jamais de substitution
      // silencieuse.
      return T("sys_config_mismatch", {
        id: str(p, "id"), want: str(p, "want"), got: str(p, "got"),
      });
    case "config_unverified":
      // #471 — RPC réussi mais aucun compte-rendu pour prouver la
      // valeur retenue : affichée, honnêtement non vérifiée.
      return T("sys_config_unverified", {
        id: str(p, "id"), want: str(p, "want"),
      });
    // ---- codes paramétrés simples ----------------------------------------
    case "agent_init_retry":
      return T("sys_agent_init_retry", { err: str(p, "err") });
    case "agent_init_no_retry":
      return T("sys_agent_init_no_retry", { err: str(p, "err") });
    case "config_dropped":
      return T("sys_config_dropped", {
        id: str(p, "id"), value: str(p, "value"), err: str(p, "err"),
      });
    case "opt_stored":
      return T("sys_opt_stored", { id: str(p, "id"), value: str(p, "value") });
    case "opt_not_reasserted":
      return T("sys_opt_not_reasserted", {
        id: str(p, "id"), value: str(p, "value"), err: str(p, "err"),
      });
    case "opt_not_applied":
      return T("sys_opt_not_applied", {
        id: str(p, "id"), want: str(p, "want"), err: str(p, "err"),
      });
    case "model_ambiguous":
      return T("sys_model_ambiguous", {
        want: str(p, "want"), candidates: str(p, "candidates"),
      });
    case "model_absent":
      return T("sys_model_absent", {
        want: str(p, "want"), values: str(p, "values"),
      });
    case "compact_policy":
      return T("sys_compact_policy", {
        key: str(p, "key"), value: str(p, "value"), threshold: policyText(p),
      });
    case "compact_threshold":
    case "compact_threshold_off":
    case "compact_unsupported":
      return T(`sys_${code}` as Key, { usage: usageText(p) });
    case "compact_suspended":
      return T("sys_compact_suspended", { n: fmt(num(p, "n")) });
    case "turn_no_output":
      return T("sys_turn_no_output", { reason: str(p, "reason") });
    case "turn_ended":
      return T("sys_turn_ended", { reason: str(p, "reason") });
    case "queue_cancelled":
      return T("sys_queue_cancelled", { n: fmt(num(p, "n")) });
    case "fork_done":
      return T("sys_fork_done", { sid: str(p, "sid") });
    case "fork_failed":
    case "fork_source_lost":
      return T(`sys_${code}` as Key, { err: str(p, "err") });
    case "model_replay":
      return T("sys_model_replay", {
        sid: str(p, "sid"), model: str(p, "model"),
      });
    case "event_omitted":
      return T("sys_event_omitted", {
        size: fmt(num(p, "size")), budget: fmt(num(p, "budget")),
      });
    case "pr_skipped_release":
      return T("sys_pr_skipped_release", { pr: str(p, "pr") });
    case "pr_skipped_missing":
      return T("sys_pr_skipped_missing", {
        pr: str(p, "pr"), forge: str(p, "forge"),
      });
    case "pr_registered":
      return T("sys_pr_registered", { pr: str(p, "pr") });
    case "pr_state":
      return T("sys_pr_state", { pr: str(p, "pr"), status: str(p, "status") });
    case "pr_failed":
      return T("sys_pr_failed", { pr: str(p, "pr") });
    case "peer_session_created":
      return T("sys_peer_session_created", {
        id: str(p, "id"), title: str(p, "title"), agent: str(p, "agent"),
      });
    case "peer_created_by":
      return T("sys_peer_created_by", {
        title: str(p, "title"), from: str(p, "from"),
      });
    case "svc_session_created":
      return T("sys_svc_session_created", { origin: str(p, "origin") });
    case "advisor_set":
      return T("sys_advisor_set", { advisor: str(p, "advisor") });
    case "commands_snapshot":
      // #523 — le journal ne porte plus le catalogue en clair
      // (commands_available/config_options) : dénombrement seul,
      // les listes fraîches viennent de session_info/session_catalogs.
      return T("sys_commands_snapshot", { n: fmt(num(p, "commands")) });
    case "config_snapshot": {
      const model = str(p, "model");
      const vars = {
        options: fmt(num(p, "options")),
        models: fmt(num(p, "models")),
      };
      return model
        ? T("sys_config_snapshot", { ...vars, model })
        : T("sys_config_snapshot_plain", vars);
    }
    case "native_lost_fresh":
      return T("sys_native_lost_fresh", { err: str(p, "err") });
    case "err_rate_limit":
    case "err_quota":
    case "err_other":
      return T(`sys_${code}` as Key, { kind: str(p, "kind"), msg: str(p, "msg") });
    case "err_transient":
      return T("sys_err_transient", {
        kind: str(p, "kind"), msg: str(p, "msg"),
        count: fmt(num(p, "count")), max: fmt(num(p, "max")),
      });
    case "orch_error_recover":
      return T("sys_orch_error_recover", {
        age: fmtDur(num(p, "age_s")),
        n: fmt(num(p, "attempt")),
        max: fmt(num(p, "max")),
      });
    case "orch_error_escalate":
      return T("sys_orch_error_escalate", { item: str(p, "item") });
    case "rate_limited": {
      // Transition quota provider (#460) — `secs` = secondes avant le
      // prochain reset (absent/null = pas de fenêtre datée).
      const w = str(p, "window") || "provider";
      const secs = num(p, "secs");
      return secs > 0
        ? T("sys_rate_limited", { window: w, d: fmtDur(secs) })
        : T("sys_rate_limited_anytime", { window: w });
    }
    case "rate_limit_cleared":
      return T("sys_rate_limit_cleared");
    case "quota_autopilot_stop":
      return T("sys_quota_autopilot_stop", {
        consumed: fmt(Math.round(num(p, "consumed"))),
        at: fmt(Math.round(num(p, "at"))),
        window: str(p, "window") || "quota",
      });
    case "quota_autopilot_reset":
      return T("sys_quota_autopilot_reset");
    case "steer_refused":
    case "steer_requeued":
      return T(`sys_${code}` as Key, { err: str(p, "err") });
    default:
      break;
  }
  // Codes sans paramètre : la clé sys_<code> suffit.
  const k = `sys_${code}` as Key;
  const s = t(k);
  return s === k ? "" : s;
}

/** Codes « notables » : err, interruption, contexte perdu, actions
 *  utilisateur — sysline classique. Tout AUTRE code connu est technique
 *  et rejoint le run replié. Un code inconnu (démon plus récent) est
 *  traité comme notable : mieux vaut une ligne de trop qu'une alerte
 *  cachée. */
const NOTABLE = new Set([
  "agent_exited",
  "agent_respawned_fresh",
  "native_lost_fresh",
  "ctx_fresh_restart",
  "context_cleared",
  "rebound_reloaded",
  "compact_agent",
  "compact_done",
  "compact_failed",
  "compact_interrupted",
  "compact_suspended",
  "err_rate_limit",
  "err_quota",
  "err_other",
  "err_transient",
  "orch_error_recover",
  "orch_error_escalate",
  "rate_limited",
  "rate_limit_cleared",
  "quota_autopilot_stop",
  "quota_autopilot_reset",
  "fork_failed",
  "fork_source_lost",
  "wake_interrupted",
  "daemon_restarted",
  "pr_registered",
  "pr_state",
  "pr_failed",
  "peer_session_created",
  "peer_created_by",
  "svc_session_created",
  "catalogue_model",
  "advisor_set",
  "model_applied",
  "config_mismatch",
  "config_unverified",
  "session_asleep",
  "session_asleep_override",
  "queued_turn_end",
  "queued_compact",
  "queued_starting",
  "compact_deferred",
  "queued_rate_limit",
  "queued_error",
  "steer_sent",
  "steer_refused",
  "steer_requeued",
  "queue_cancelled",
  // Watchdog « tour silencieux » : visible + actionnable (bouton
  // Interrompre sur la sysline) — un silence prolongé ne doit plus
  // passer inaperçu dans le run replié (#501).
  "watchdog_silence",
  "watchdog_escalate",
  "watchdog_stuck",
  "watchdog_respawn",
  // Mort du backend agent (#518) : visible + actionnable —
  // c'est le signal qui explique un « error » qui n'est
  // pas une panne provider.
  "agent_process_exited",
  "agent_respawn_gave_up",
]);

/** Vrai si l'event est une sysline technique à replier dans le run. */
export function sysFoldable(ev: AcEvent): boolean {
  if (ev.type !== "system" || typeof ev.code !== "string") return false;
  return !NOTABLE.has(ev.code);
}

/** Texte traduit d'une sysline à afficher — code connu → i18n, sinon
 *  le texte de repli du démon (vieux client lit `text`, pas de code). */
export function sysDisplayText(ev: AcEvent): string {
  const s = sysLineText(ev);
  return s || String(ev.text ?? "");
}
