// Test unitaire — interpolation cubique monotone des charts canvas (#542).
// Garde-fou d'honnêteté : la courbe lissée ne doit jamais dépasser les
// valeurs réelles (ni sous 0 ni au-dessus du max), et rester monotone sur
// les suites monotones. Usage : node tests/chart-math-test.mjs
// (Node ≥ 22.18 — type stripping + ts-ext-loader pour les imports TS).

import { register } from "node:module";
register(new URL("./lib/ts-ext-loader.mjs", import.meta.url));

const { monotoneTangents, hermite } = await import(
  "../src/features/chart-math.ts"
);

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};

/** Échantillonne la courbe segment par segment (20 pas / segment). */
function sample(values) {
  const m = monotoneTangents(values);
  const out = [values[0]];
  for (let i = 0; i < values.length - 1; i++) {
    for (let k = 1; k <= 20; k++) {
      out.push(hermite(values[i], values[i + 1], m[i], m[i + 1], k / 20));
    }
  }
  return out;
}

// --- Cas 1 : zéros + pics — bornée par les extrémités de chaque segment --
{
  const values = [0, 10, 0, 8, 0, 3, 0, 12, 1];
  const pts = sample(values);
  const max = Math.max(...values);
  ok(
    pts.every((v) => v >= -1e-6 && v <= max + 1e-6),
    "zéros/pics : aucun overshoot global [0, max]",
  );
  let bounded = true;
  for (let i = 0; i < values.length - 1; i++) {
    const lo = Math.min(values[i], values[i + 1]) - 1e-6;
    const hi = Math.max(values[i], values[i + 1]) + 1e-6;
    // La borne par segment est vérifiée sur l'échantillon global aux
    // positions correspondantes (20 pas par segment).
    for (let k = 1; k <= 20; k++) {
      const v = pts[(i * 20) + k];
      if (v < lo || v > hi) bounded = false;
    }
  }
  ok(bounded, "zéros/pics : chaque segment reste entre ses extrémités");
}

// --- Cas 2 : suite monotone → courbe monotone --------------------------
{
  const values = [0, 2, 5, 5, 9, 9, 12, 20];
  const pts = sample(values);
  let mono = true;
  for (let i = 1; i < pts.length; i++) {
    if (pts[i] < pts[i - 1] - 1e-6) mono = false;
  }
  ok(mono, "monotone : pas de dépassement vers le bas");
}

// --- Cas 3 : pic franc → tangente nulle au sommet ------------------------
{
  const m = monotoneTangents([1, 5, 1]);
  ok(m[1] === 0, "pic : tangente nulle au maximum local");
}

// --- Cas 4 : deux points → segment droit ---------------------------------
{
  const m = monotoneTangents([3, 9]);
  ok(m[0] === 6 && m[1] === 6, "n=2 : tangentes = pente de la sécante");
}

console.log(fails ? `${fails} FAIL` : "all ok");
process.exit(fails ? 1 : 0);
