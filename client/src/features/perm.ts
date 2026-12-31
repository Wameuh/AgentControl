// ---------------------------------------------------------------------------
// Options de permission : libellés dérivés du `kind` ACP plutôt que du
// texte de l'agent (qui peut être anglais ou porter des raccourcis CLI
// sans sens hors contexte — « (option+tab) »), sauf quand le kind ne
// distingue pas les choix (permOptionLabel). Ordre et bouton principal
// uniques partagés par la carte du fil, le dock mobile et l'accueil.
// ---------------------------------------------------------------------------

import { t, type Key } from "../i18n";

export interface PermOption {
  option_id: string;
  name: string;
  kind: string;
}

/** Permission « sortie de plan » (ExitPlanMode / exit_plan_mode) :
 *  titre ou kind le signalent — le détail porte le plan lui-même. */
export function isExitPlanReq(
  title: string | undefined,
  kind: string | undefined,
): boolean {
  const s = `${title ?? ""} ${kind ?? ""}`.toLowerCase();
  return (
    s.includes("exit_plan") ||
    s.includes("exit-plan") ||
    s.includes("exit plan") ||
    kind === "switch_mode"
  );
}

/** Sortie de plan : les options partagent des kinds génériques
 *  (deux reject_once…) — les option_id stables de l'adaptateur portent
 *  le sens, pas le kind. */
const EXIT_PLAN_LABELS: Record<string, Key> = {
  acceptEdits: "perm_plan_accept_edits",
  default: "perm_plan_accept",
  plan: "perm_plan_keep",
  request_changes: "perm_plan_changes",
};

/** Option qui lève les permissions (devin : switch_bypass,
 *  plan_bypass). */
const isBypass = (optionId: string | undefined): boolean =>
  /bypass/i.test(optionId ?? "");

/** Libellé affiché d'une option parmi celles de la demande (`all`).
 *  Le kind ne suffit que s'il désigne un choix unique : plusieurs
 *  options de même kind (devin : « toujours » session / projet /
 *  global / bypass) ou un bypass gardent le texte de l'agent, sinon
 *  l'utilisateur répond à l'aveugle (#587). Le texte brut reste
 *  disponible en infobulle (permOptionTitle). */
export function permOptionLabel(
  o: PermOption,
  exitPlan: boolean,
  all: PermOption[],
): string {
  if (exitPlan) {
    const k = EXIT_PLAN_LABELS[o.option_id];
    if (k) return t(k);
  }
  const kind = o.kind ?? "";
  if (isBypass(o.option_id) || all.filter((x) => x.kind === o.kind).length > 1) {
    const name = cleanAgentName(o.name ?? "");
    if (name) return name;
  }
  if (kind.startsWith("reject_always")) return t("perm_opt_reject_always");
  if (kind.startsWith("reject")) return t("perm_opt_reject");
  if (kind.startsWith("allow_always")) return allowAlwaysLabel(o.name ?? "");
  if (kind.startsWith("allow")) return t("perm_opt_allow_once");
  // Kind inconnu : repli sur le nom de l'agent, nettoyé des artefacts
  // CLI (raccourcis clavier entre parenthèses — « option+tab »…).
  return cleanAgentName(o.name ?? "") || o.option_id;
}

/** « Toujours autoriser » + portée réelle quand l'agent la fournit
 *  entre parenthèses dans son nom (« Always allow (this session)») —
 *  sans portée explicite, le libellé reste nu plutôt que de mentir. */
function allowAlwaysLabel(agentName: string): string {
  const base = t("perm_opt_allow_always");
  const m = /\(([^)]*)\)/.exec(agentName);
  if (!m) return base;
  const inner = m[1];
  if (/session/i.test(inner)) return `${base} (${t("perm_scope_session")})`;
  if (/project|local/i.test(inner)) return `${base} (${t("perm_scope_project")})`;
  return base;
}

/** Nom d'agent nettoyé pour un libellé de repli : parenthèses de
 *  raccourcis CLI retirées, espaces résiduels collapsés. */
export function cleanAgentName(name: string): string {
  return name
    .replace(/\s*\([^)]*\b(?:tab|esc)\b[^)]*\)/gi, "")
    .replace(/\s{2,}/g, " ")
    .trim();
}

/** Infobulle : le texte d'origine de l'agent, quand il diffère du
 *  libellé affiché (presque toujours — il porte le détail que le kind
 *  ne dit pas). */
export function permOptionTitle(
  o: PermOption,
  label: string,
): string | undefined {
  const raw = (o.name ?? "").trim();
  return raw && raw !== label ? raw : undefined;
}

/** Ordre d'affichage des options d'une permission, partagé par la carte
 *  du fil, le dock mobile et la carte « À traiter » de l'accueil :
 *  reject_* à gauche, allow_always au milieu, allow_once en dernier —
 *  l'action principale. L'ordre annoncé par l'agent ne compte pas :
 *  « toujours autoriser » n'est jamais l'action mise en avant. */
export function sortPermOptions<T extends { kind: string }>(opts: T[]): T[] {
  const rank = (k: string) =>
    k.startsWith("reject") ? 0 : k.startsWith("allow_always") ? 1 : 2;
  return [...opts].sort((a, b) => rank(a.kind) - rank(b.kind));
}

/** Index de l'option principale (allow_once) dans la liste TRIÉE :
 *  « autoriser une fois » est l'action plein accent ; à défaut la
 *  première allow_always devient principale ; -1 si aucune allow.
 *  À kind égal, la première annoncée par l'agent ; jamais un bypass. */
export function permPrimaryIndex(
  opts: { kind: string; option_id?: string }[],
): number {
  const find = (always: boolean) =>
    opts.findIndex((o) => {
      const k = o.kind ?? "";
      return (
        k.startsWith("allow") &&
        k.startsWith("allow_always") === always &&
        !isBypass(o.option_id)
      );
    });
  const once = find(false);
  return once >= 0 ? once : find(true);
}
