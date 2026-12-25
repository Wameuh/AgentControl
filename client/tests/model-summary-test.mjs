// Test unitaire — résumé « agent · modèle · effort » (#471).
// Régression : optsSummary (header desktop) et la barre session mobile
// concatenaient les valeurs brutes des selects (joinModel(ms.value,
// es.value)) → id interne (« swe-2-1-medium ») ou pseudo-id composite
// affiché au lieu du libellé choisi dans le dialogue de création.
// Règle : thought_level orthogonal → « modèle · effort » avec les
// libellés d'options ; effort = variante du modèle → libellé de la
// variante complète rapportée (meta.model), jamais d'id brut.
// Usage : node tests/model-summary-test.mjs   — Node ≥ 22.18 requis
// (type stripping + hook tests/lib/ts-ext-loader.mjs pour les imports
// sans extension ; globals DOM/navigator stubbés — voir
// errcode-test.mjs pour le pattern).

import { register } from "node:module";
register(new URL("./lib/ts-ext-loader.mjs", import.meta.url));

// --- Stubs DOM AVANT l'import dynamique -------------------------------
// $() = document.getElementById ; sessionConfigParts ne lit que
// hidden/value/dataset/selectedOptions — des objets suffisent.
// modelOpts() lit model-select.dataset.opts (JSON des options brutes,
// même forme que chat-view.ts).
const els = new Map();
const mkSel = (id, { hidden = false, value = "", opts = [], raw = [], lbl = {} } = {}) => {
  const sel = {
    id, hidden, value, title: "", dataset: { opts: JSON.stringify(raw) },
    options: opts.map(([v, text]) => ({
      value: v, textContent: text, dataset: { lbl: lbl[v] ?? text },
    })),
  };
  Object.defineProperty(sel, "selectedOptions", {
    get: () => sel.options.filter((o) => o.value === sel.value),
  });
  els.set(id, sel);
  return sel;
};
const mkInput = (id, { hidden = true, value = "" } = {}) => {
  const el = { id, hidden, value, dataset: {}, title: "" };
  els.set(id, el);
  return el;
};

const g = globalThis;
for (const [k, v] of Object.entries({
  window: {},
  navigator: { userAgent: "node", language: "en" },
  localStorage: { getItem: () => null, setItem: () => {}, removeItem: () => {} },
  location: { origin: "http://localhost", href: "http://localhost/" },
})) {
  try { Object.defineProperty(g, k, { value: v, configurable: true }); }
  catch { Object.defineProperty(g, k, { value: v, configurable: true, writable: true }); }
}
Object.defineProperty(g, "document", {
  value: {
    getElementById: (id) => els.get(id) ?? null,
    documentElement: { dataset: {} },
    querySelectorAll: () => [],
    createElement: () => ({ style: {}, dataset: {}, classList: { add() {}, remove() {}, toggle() {} }, appendChild() {}, setAttribute() {} }),
    body: { classList: { add() {}, remove() {}, toggle() {} }, appendChild() {} },
    addEventListener() {},
  },
  configurable: true,
});

const { sessionConfigParts, modelValueLabel, selOptionLabel, stripCatalogBadge, noteAppliedModel } =
  await import("../src/features/modelbar.ts");
const { app } = await import("../src/core/state.ts");

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};
const eq = (got, want, n) =>
  ok(JSON.stringify(got) === JSON.stringify(want), `${n} — ${JSON.stringify(got)}`);

// Options annoncées d'un agent « suffixe d'effort » (pas de
// thought_level) : ids complets + noms humains par variante — la même
// forme que les caps du dialogue de création.
const RAW_SUFFIX = [
  { v: "swe-2-1-low", name: "SWE-2.1 Low", label: "SWE-2.1 Low" },
  { v: "swe-2-1-medium", name: "SWE-2.1 Medium", label: "SWE-2.1 Medium" },
  { v: "swe-2-1-high", name: "SWE-2.1 High", label: "SWE-2.1 High" },
  { v: "gpt-6-2-astra-medium", name: "GPT-6.2 Astra Medium", label: "GPT-6.2 Astra Medium" },
];
const OPT_THOUGHT = {
  id: "thought_level", name: "Thinking", category: "thought_level",
  currentValue: "high",
  options: [
    { value: "low", name: "Low" },
    { value: "high", name: "High" },
    { value: "max", name: "Max" },
  ],
};

// --- Cas 1 : effort = variante du modèle (pas de thought_level) ------
// Sélection « SWE-2.1 » + effort « medium » ; meta.model rapporte la
// variante complète « swe-2-1-medium » → résumé = libellé de la
// variante, identique à l'option choisie à la création. Jamais
// « swe-2-1-medium » ni « swe-2-1-medium » reconstruit à la main.
{
  mkSel("model-select", {
    value: "swe-2-1",
    opts: [["swe-2-1", "SWE-2.1"], ["gpt-6-2-astra", "GPT-6.2 Astra"]],
    lbl: { "swe-2-1": "SWE-2.1", "gpt-6-2-astra": "GPT-6.2 Astra" },
    raw: RAW_SUFFIX,
  });
  mkSel("effort-select", {
    value: "medium",
    opts: [["low", "low"], ["medium", "medium"], ["high", "high"]],
    lbl: { low: "low", medium: "medium", high: "high" },
  });
  mkInput("model-free", { hidden: true });
  eq(
    sessionConfigParts({ agent: "devin", model: "swe-2-1-medium", config_options: [] }),
    ["devin", "SWE-2.1 Medium"],
    "variante suffixe : libellé de la variante rapportée",
  );
}

// --- Cas 2 : thought_level orthogonal → « modèle · effort » ----------
// La base et l'effort restent deux libellés humains distincts — pas de
// pseudo-id « swe-2-1-high » synthétisé.
{
  mkSel("model-select", {
    value: "swe-2-1",
    opts: [["swe-2-1", "SWE-2.1"], ["gpt-6-2-astra", "GPT-6.2 Astra"]],
    lbl: { "swe-2-1": "SWE-2.1", "gpt-6-2-astra": "GPT-6.2 Astra" },
    raw: [
      { v: "swe-2-1-medium", name: "SWE-2.1", label: "SWE-2.1" },
      { v: "swe-2-1-high", name: "SWE-2.1", label: "SWE-2.1" },
      { v: "gpt-6-2-astra-medium", name: "GPT-6.2 Astra", label: "GPT-6.2 Astra" },
    ],
  });
  mkSel("effort-select", {
    value: "high",
    opts: [["low", "Low"], ["high", "High"], ["max", "Max"]],
    lbl: { low: "Low", high: "High", max: "Max" },
  });
  mkInput("model-free", { hidden: true });
  eq(
    sessionConfigParts({
      agent: "devin",
      model: "swe-2-1-high",
      config_options: [OPT_THOUGHT],
    }),
    ["devin", "SWE-2.1", "High"],
    "thought_level : modèle · effort avec libellés humains",
  );
}

// --- Cas 3 : fusion active -------------------------------------------
{
  mkSel("model-select", {
    value: "__fusion",
    opts: [["__fusion", "Fusion"]],
    raw: [
      { v: "fusion-swe-2-1-medium-sidekick-gpt-6-2-astra-medium",
        name: "SWE-2.1 + GPT-6.2 Astra", label: "SWE-2.1 + GPT-6.2 Astra" },
    ],
  });
  mkSel("effort-select", { value: "", opts: [] });
  mkInput("model-free", { hidden: true });
  eq(
    sessionConfigParts({
      agent: "devin",
      model: "fusion-swe-2-1-medium-sidekick-gpt-6-2-astra-medium",
      config_options: [],
    }),
    ["devin", "SWE-2.1 + GPT-6.2 Astra"],
    "fusion : libellé du combo, pas l'id composite",
  );
}

// --- Cas 4 : agent sans liste → saisie libre --------------------------
{
  mkSel("model-select", { hidden: true });
  mkSel("effort-select", { hidden: true });
  mkInput("model-free", { hidden: false, value: "mon-modele-custom" });
  eq(
    sessionConfigParts({ agent: "custom", model: "mon-modele-custom", config_options: [] }),
    ["custom", "mon-modele-custom"],
    "modèle libre : valeur saisie affichée telle quelle",
  );
}

// --- Cas 5 : selects vides → repli meta.model avec libellé ----------
{
  mkSel("model-select", { hidden: true });
  mkSel("effort-select", { hidden: true });
  mkInput("model-free", { hidden: true });
  // dataset.opts encore rempli (rendu précédent) : la variante exacte
  // retrouve son libellé d'annonce.
  els.get("model-select").dataset.opts = JSON.stringify(RAW_SUFFIX);
  eq(
    sessionConfigParts({ agent: "devin", model: "gpt-6-2-astra-medium", config_options: [] }),
    ["devin", "GPT-6.2 Astra Medium"],
    "repli meta.model : libellé de la variante connue",
  );
  eq(
    sessionConfigParts({ agent: "devin", model: "id-inconnu-9", config_options: [] }),
    ["devin", "id-inconnu-9"],
    "valeur inconnue : brut assumé (pas de libellé connu)",
  );
}

// --- Helpers unitaires -----------------------------------------------
// Sélecteurs refabriqués : les cas ci-dessus les ont remplacés.
mkSel("effort-select", {
  value: "medium",
  opts: [["medium", "medium"]],
  lbl: { medium: "medium" },
});
eq(selOptionLabel(els.get("effort-select")), "medium", "selOptionLabel lit data-lbl");
eq(modelValueLabel("swe-2-1-high"), "SWE-2.1 High", "modelValueLabel variante exacte");
ok(
  modelValueLabel("swe-2-1").startsWith("SWE-2.1"),
  `modelValueLabel groupe (base) — libellé annoncé, pas l'id (${modelValueLabel("swe-2-1")})`,
);
eq(stripCatalogBadge("Fable 5.1 · catalogue"), "Fable 5.1", "badge catalogue retiré");
eq(stripCatalogBadge("SWE-2.1"), "SWE-2.1", "sans badge : inchangé");

// --- Cas 6 : noteAppliedModel propage la valeur effective (#471) -----
// Sans read-back agent (ni configOptions ni notification), la réponse
// RPC `{"model"|"value": applied}` est la SEULE vérité : la méta
// cliente doit suivre la valeur appliquée — sinon le résumé garde la
// valeur demandée indéfiniment (bloquant de la review).
{
  app.current = {
    id: "s1", agent: "devin",
    model: "swe-2-1-medium", // valeur demandée, affichée à tort
    config_options: [
      { id: "model", category: "model", currentValue: "swe-2-1-medium", options: [] },
    ],
  };
  noteAppliedModel("default"); // clamp rapporté par le démon
  eq(app.current.model, "default", "noteAppliedModel : meta.model = rapporté");
  eq(
    app.current.config_options[0].currentValue,
    "default",
    "noteAppliedModel : currentValue de l'option aligné",
  );
  noteAppliedModel(undefined);
  eq(app.current.model, "default", "noteAppliedModel : undefined ignoré");
  // Réponse tardive pour une AUTRE session : la session affichée a
  // changé entre l'envoi du RPC et sa résolution — n'écrire que si
  // l'id correspond (sinon le modèle de A s'affiche dans B).
  app.current = { id: "s2", agent: "devin", model: "gpt-6-2-astra-medium", config_options: [] };
  noteAppliedModel("default", "s1");
  eq(app.current.model, "gpt-6-2-astra-medium", "noteAppliedModel : autre session ignorée");
  noteAppliedModel("default", "s2");
  eq(app.current.model, "default", "noteAppliedModel : même session appliquée");
  app.current = null;
}

if (fails) {
  console.log(`\n${fails} échec(s)`);
  process.exit(1);
}
console.log("\nTous les tests passent.");
