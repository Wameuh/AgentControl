// ---------------------------------------------------------------------------
// Menu « Application » mobile : entrées du ⋮ de la titlebar (accueil).
// Le diagramme n'y figure pas : c'est déjà un onglet de la barre basse
// (#side-view, visible en m-home) — le répéter était redondant (m-36).
// ---------------------------------------------------------------------------

import { $ } from "../core/dom";
import { t } from "../i18n";
import type { SheetItem } from "../ui/nav";

/** Mêmes entrées et même gate capability que les boutons titlebar
 *  masqués sur mobile. `compsCapable` est injecté (ComponentsPanel). */
export function appMenuItems(
  compsCapable: () => boolean,
  statsCapable: () => boolean,
  openUpdates: () => void,
): SheetItem[] {
  const items: SheetItem[] = [
    { icon: "scroll", label: t("logs"), fn: () => $("tb-logs").click() },
  ];
  if (statsCapable())
    items.push({ icon: "activity", label: t("stats_title"), fn: () => $("tb-stats").click() });
  if (compsCapable())
    items.push({ icon: "tool", label: t("comp_h"), fn: () => $("tb-components").click() });
  items.push(
    { icon: "settings", label: t("settings_title"), fn: () => $("tb-settings").click() },
    { icon: "up", label: t("upd_menu"), fn: openUpdates },
    { icon: "info", label: t("about_title"), fn: () => $("tb-about").click() },
  );
  return items;
}
