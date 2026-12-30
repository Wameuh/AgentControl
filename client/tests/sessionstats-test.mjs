// Test unitaire — parsing `/session-stats` et estimation de coût (#556).
// Garde-fous d'honnêteté : le parse échoue en silence sur tout texte
// ambigu, et l'estimation n'invente jamais de montant (prix manquant
// → no_prices, Free → 0).
// Usage : node tests/sessionstats-test.mjs (Node ≥ 22.18).

import { register } from "node:module";
register(new URL("./lib/ts-ext-loader.mjs", import.meta.url));

const { parseSessionStats, estimateStats } = await import(
  "../src/features/sessionstats-core.ts"
);

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};

// Sortie réelle observée (session devin, 2026-12).
const REAL = `**Response statistics**

- Model: \`SWE-2.1 Max\`
- Request ID: \`req-abc123\`

**Response Statistics**

- Agent messages: 4529 messages

**Token Usage**

- Input tokens: 40526592 tokens
- Output tokens: 2583933 tokens
- Cached input tokens: 476058080 tokens
`;

// --- Parse : exemple réel ----------------------------------------------
{
  const s = parseSessionStats(REAL);
  ok(s !== null, "sortie réelle parsée");
  ok(s.model === "SWE-2.1 Max", "modèle extrait");
  ok(s.input === 40526592, "input tokens");
  ok(s.output === 2583933, "output tokens");
  ok(s.cachedInput === 476058080, "cached input tokens");
  ok(s.agentMessages === 4529, "agent messages");
}

// --- Parse : rejets silencieux ------------------------------------------
{
  ok(parseSessionStats("du texte quelconque") === null, "texte libre rejeté");
  ok(
    parseSessionStats("**Token Usage**\n\n- Input tokens: 10 tokens") === null,
    "compteurs incomplets rejetés",
  );
  ok(
    parseSessionStats(
      "Token Usage\n- Model: `X`\n- Input tokens: 1 tokens\n- Output tokens: 2 tokens",
    ) === null,
    "cached input absent rejeté",
  );
  ok(
    parseSessionStats(REAL.replace("Token Usage", "Token Stats")) === null,
    "section renommée rejetée",
  );
  // « Cached input tokens » ne doit pas être lu comme « Input tokens ».
  const s = parseSessionStats(
    "Token Usage\n- Model: `M`\n- Input tokens: 5 tokens\n- Output tokens: 7 tokens\n- Cached input tokens: 9 tokens",
  );
  ok(s && s.input === 5 && s.cachedInput === 9, "champs disjoints");
}

// --- Estimation : modèle payant -----------------------------------------
{
  const stats = parseSessionStats(REAL);
  const cost = {
    label: "$5/$25",
    name: "SWE-2.1 Max Priority",
    input_per_mtok: 0.5,
    cached_input_per_mtok: 0.05,
    output_per_mtok: 2.5,
    free: false,
  };
  const est = estimateStats(stats, cost);
  ok(est.kind === "priced", "estimation priced");
  if (est.kind === "priced") {
    const [i, c, o] = est.rows;
    ok(Math.abs(i.subtotal - 20.263296) < 1e-6, "sous-total input");
    ok(Math.abs(c.subtotal - 23.802904) < 1e-6, "sous-total cached");
    ok(Math.abs(o.subtotal - 6.4598325) < 1e-6, "sous-total output");
    ok(Math.abs(est.total - 50.5260325) < 1e-6, "total");
  }
}

// --- Estimation : Free / prix manquant ----------------------------------
{
  const stats = parseSessionStats(REAL);
  ok(
    estimateStats(stats, { label: "Free", free: true }).kind === "free",
    "modèle Free → free",
  );
  ok(
    estimateStats(stats, {
      label: "$1/$5",
      input_per_mtok: 1,
      output_per_mtok: 5,
      free: false,
    }).kind === "no_prices",
    "prix cached manquant → no_prices",
  );
  ok(
    estimateStats(stats, { label: "?", free: false }).kind === "no_prices",
    "aucun prix → no_prices",
  );
  // Ancien démon : entrée label/detail sans aucun champ structuré —
  // `free` absent est le marqueur fiable → raison dédiée, pas
  // « pas de tarifs ».
  ok(
    estimateStats(stats, { label: "$1/$5", detail: "d" }).kind ===
      "unsupported",
    "entrée sans champs structurés → unsupported",
  );
}

process.exit(fails ? 1 : 0);
