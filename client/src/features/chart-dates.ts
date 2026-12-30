// ---------------------------------------------------------------------------
// Libellés de dates du graphe Stats — les jours `usage_stats` sont des
// jours UTC (« YYYY-MM-DD ») : le formatage DOIT épingler timeZone:"UTC",
// sinon minuit UTC bascule la veille dans les fuseaux UTC-négatifs et
// l'axe/le tooltip affichent une date différente du tableau (#542 review).
// ---------------------------------------------------------------------------

/** « 6 déc. » / « Dec 6 » — `withYear` pour les fenêtres longues où
 *  deux années cohabitent. */
export function usageDayLabel(
  date: string,
  lang: string,
  withYear: boolean,
): string {
  return new Date(`${date}T00:00:00Z`).toLocaleDateString(lang, {
    timeZone: "UTC",
    day: "numeric",
    month: "short",
    ...(withYear ? { year: "numeric" as const } : {}),
  });
}

/** « sam. 6 déc. 2026 » — titre du tooltip de survol. */
export function usageDayLabelFull(date: string, lang: string): string {
  return new Date(`${date}T00:00:00Z`).toLocaleDateString(lang, {
    timeZone: "UTC",
    weekday: "short",
    day: "numeric",
    month: "short",
    year: "numeric",
  });
}
