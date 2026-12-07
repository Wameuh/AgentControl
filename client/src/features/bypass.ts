// ---------------------------------------------------------------------------
// « Bypass Permissions » : mode où l'agent agit SANS jamais demander
// d'autorisation — le réglage le plus risqué de l'app. Détection par la
// valeur du mode ("bypass" devin, "bypassPermissions" claude — tout id
// contenant « bypass »), signal d'alerte permanent dans les vues de
// session (header, feuille Session mobile, barre mobile) et confirmation
// explicite à l'activation via #dlg-bypass.
// ---------------------------------------------------------------------------

import { $ } from "../core/dom";
import { t } from "../i18n";
import type { ConfigOption, SessionMeta } from "../core/types";

/** Vrai quand la valeur de mode désigne un mode sans confirmation
 *  (insensible à la casse : "bypass", "bypassPermissions", variantes). */
export function isBypassMode(v?: string | null): boolean {
  return !!v && v.toLowerCase().includes("bypass");
}

/** Mode effectif d'une session : la config_option « mode » rapportée
 *  par l'agent prime, sinon meta.mode (persisté / session_info). */
export function sessionMode(
  s?: Pick<SessionMeta, "mode" | "config_options"> | null,
): string {
  const opt = s?.config_options?.find(
    (o: ConfigOption) => o.id === "mode" || o.category === "mode",
  );
  return opt?.currentValue || s?.mode || "";
}

export function sessionBypass(
  s?: Pick<SessionMeta, "mode" | "config_options"> | null,
): boolean {
  return isBypassMode(sessionMode(s));
}

// ── Dialogue de confirmation à l'activation ─────────────────────────────

let pending: ((ok: boolean) => void) | null = null;

function settle(ok: boolean) {
  const r = pending;
  pending = null;
  const dlg = $("dlg-bypass") as HTMLDialogElement;
  if (dlg.open) dlg.close();
  r?.(ok);
}

/** Ouvre le dialogue et résout vrai seulement sur « Activer quand même ».
 *  Esc / backdrop / annulation = refus (la sélection est restaurée). */
export function confirmBypass(): Promise<boolean> {
  const dlg = $("dlg-bypass") as HTMLDialogElement;
  // Un second appel pendant qu'un dialogue attend déjà = refus du
  // premier (le select a été reposé entre-temps de toute façon).
  if (pending && dlg.open) settle(false);
  $("bypass-msg").textContent = t("bypass_msg");
  return new Promise((res) => {
    pending = res;
    dlg.showModal();
    ($("bp-stay") as HTMLButtonElement).focus();
  });
}

/** Branche les boutons une fois au boot (main.ts). */
export function initBypassDialog() {
  $("bp-stay").onclick = () => settle(false);
  $("bp-go").onclick = () => settle(true);
  ($("dlg-bypass") as HTMLDialogElement).addEventListener("close", () => {
    if (pending) settle(false);
  });
}
