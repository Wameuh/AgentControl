// Test unitaire — libellés de dates du graphe Stats (#542).
// Garde-fou : les jours usage_stats sont UTC ; le formatage doit rester
// sur le bon jour quel que soit le fuseau de l'utilisateur (régression
// review : minuit UTC basculait la veille en UTC-négatif).
// Usage : node tests/chart-dates-test.mjs
// (Node ≥ 22.18 — type stripping + ts-ext-loader pour les imports TS).

// TZ volontairement non-UTC : sans `timeZone:"UTC"` ces assertions
// échouent (2026-12-06 minuit UTC = 5 déc. 18:00 à New York).
process.env.TZ = "America/New_York";

const { usageDayLabel, usageDayLabelFull } = await import(
  "../src/features/chart-dates.ts"
);

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};

ok(
  usageDayLabel("2026-12-06", "en-US", true) === "Dec 6, 2026",
  `axe X : « ${usageDayLabel("2026-12-06", "en-US", true)} » = Dec 6, 2026`,
);
ok(
  usageDayLabel("2026-12-06", "en-US", false) === "Dec 6",
  `axe X sans année : « ${usageDayLabel("2026-12-06", "en-US", false)} »`,
);
ok(
  usageDayLabelFull("2026-12-06", "en-US").includes("Dec 6, 2026"),
  `tooltip : « ${usageDayLabelFull("2026-12-06", "en-US")} » contient Dec 6, 2026`,
);
// Minuit UTC pile : le pire cas pour les fuseaux négatifs.
ok(
  usageDayLabel("2026-01-01", "en-US", true) === "Jan 1, 2026",
  "bord d'année : 2026-01-01 ne recule pas au 31 déc.",
);

console.log(fails ? `${fails} FAIL` : "all ok");
process.exit(fails ? 1 : 0);
