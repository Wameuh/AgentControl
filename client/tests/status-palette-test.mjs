// Test unitaire — palette d'états --st-* (base.css) : une teinte par
// état de session, partagée par les gemmes (crystal.ts), les pastilles
// (.badge/.sess-st), le diagramme et la légende. Régression revue
// galerie M-3 : « en attente » ≈ « erreur » et « En attente » ≈
// « En cours » (deux ors) — les paires d'états adjacents doivent rester
// discernables dans les DEUX thèmes.
//   - deltaE2000 ≥ SEUIL entre chaque paire d'états (working/idle/wait/
//     waiting_input/error/dead/compacting — les états « aux limites »
//     d'une session) ;
//   - contraste WCAG ≥ 4,5:1 de chaque teinte sur --panel-solid — la
//     surface la plus défavorable réelle (badges, sidebar, en-tête ;
//     --bg est plus sombre en dark et laissait passer un gris à ~4,3:1,
//     revue #556).
// Usage : node tests/status-palette-test.mjs — Node ≥ 22.18 requis.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const css = readFileSync(join(root, "src/styles/base.css"), "utf8");

// --- extraction : bloc `:root` (dark) et `:root.light`, vars --st-* --
// Les valeurs peuvent être des var() (--gold, --sage…) : on résout
// dans le même bloc d'abord, sinon dans :root (les alias clairs comme
// --err pointent sur --red du thème).
function blockOf(selector) {
  const i = css.indexOf(`${selector} {`);
  if (i < 0) throw new Error(`bloc ${selector} introuvable`);
  const j = css.indexOf("}", i);
  return css.slice(i, j);
}
const darkBlock = blockOf(":root");
const lightBlock = blockOf(":root.light");

function varsOf(block) {
  const m = new Map();
  for (const mm of block.matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) {
    m.set(mm[1], mm[2].trim());
  }
  return m;
}
const darkVars = varsOf(darkBlock);
const lightVars = varsOf(lightBlock);

function resolve(vars, name, seen = new Set()) {
  // :root.light hérite de :root — une var absente du bloc clair
  // retombe sur la valeur dark (ex. --ok n'est définie qu'en :root).
  let v = vars.get(name) ?? darkVars.get(name);
  if (v === undefined) throw new Error(`var ${name} absente`);
  while (v.startsWith("var(")) {
    const inner = v.slice(4, -1);
    const ref = inner.split(",")[0].trim();
    if (seen.has(ref)) throw new Error(`cycle var() sur ${name}`);
    seen.add(ref);
    // var() non définie dans le bloc clair → retombe sur :root ;
    // dans :root, vars === darkVars donc le ?? est un no-op.
    const next = vars.get(ref) ?? darkVars.get(ref);
    if (next === undefined) throw new Error(`var ${ref} introuvable`);
    v = next;
  }
  return v;
}

const STATES = [
  "st-busy",     // working · running · starting
  "st-idle",     // idle
  "st-wait",     // wait · wait-asleep · asleep
  "st-att",      // waiting_input
  "st-err",      // failed · error
  "st-retry",    // error à reprise automatique (orange — #510)
  "st-compact",  // compacting
  "st-dead",     // dead · interrupted · gone
];

// Séries du graphe backlog (features/backlog.ts drawMetrics) — elles
// doivent rester disjointes ET insensibles à l'accent utilisateur :
// aucune ne passe par --accent/--warn (devient --violet sous l'accent
// violet → collision wip/working, revue #556).
const CHART = ["st-wait", "st-busy", "ok", "st-compact"];

function hexOf(vars, name) {
  const v = resolve(vars, `--${name}`);
  const h = v.match(/^#([0-9a-f]{3,8})$/i);
  if (!h) throw new Error(`--${name} = «${v}» n'est pas un hex`);
  let s = h[1];
  if (s.length === 3) s = s.split("").map((c) => c + c).join("");
  return [0, 2, 4].map((i) => parseInt(s.slice(i, i + 2), 16));
}

// --- colorimétrie : sRGB → Lab (D65) → CIEDE2000 -----------------------
function srgbToLin(c) {
  c /= 255;
  return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}
function lab([r, g, b]) {
  const [rl, gl, bl] = [srgbToLin(r), srgbToLin(g), srgbToLin(b)];
  const x = (rl * 0.4124 + gl * 0.3576 + bl * 0.1805) / 0.95047;
  const y = rl * 0.2126 + gl * 0.7152 + bl * 0.0722;
  const z = (rl * 0.0193 + gl * 0.1192 + bl * 0.9505) / 1.08883;
  const f = (t) => (t > 0.008856 ? Math.cbrt(t) : 7.787 * t + 16 / 116);
  const [fx, fy, fz] = [f(x), f(y), f(z)];
  return [116 * fy - 16, 500 * (fx - fy), 200 * (fy - fz)];
}
function deltaE2000(l1, l2) {
  const [L1, a1, b1] = l1, [L2, a2, b2] = l2;
  const C1 = Math.hypot(a1, b1), C2 = Math.hypot(a2, b2);
  const Cb = (C1 + C2) / 2;
  const G = 0.5 * (1 - Math.sqrt(Math.pow(Cb, 7) / (Math.pow(Cb, 7) + Math.pow(25, 7))));
  const a1p = a1 * (1 + G), a2p = a2 * (1 + G);
  const C1p = Math.hypot(a1p, b1), C2p = Math.hypot(a2p, b2);
  const h = (a, b) => {
    if (a === 0 && b === 0) return 0;
    let t = (Math.atan2(b, a) * 180) / Math.PI;
    return t < 0 ? t + 360 : t;
  };
  const h1p = h(a1p, b1), h2p = h(a2p, b2);
  const dLp = L2 - L1, dCp = C2p - C1p;
  let dhp = h2p - h1p;
  if (C1p * C2p === 0) dhp = 0;
  else if (dhp > 180) dhp -= 360;
  else if (dhp < -180) dhp += 360;
  const dHp = 2 * Math.sqrt(C1p * C2p) * Math.sin((dhp * Math.PI) / 360);
  const Lbp = (L1 + L2) / 2, Cbp = (C1p + C2p) / 2;
  let hbp;
  if (C1p * C2p === 0) hbp = h1p + h2p;
  else if (Math.abs(h1p - h2p) <= 180) hbp = (h1p + h2p) / 2;
  else hbp = (h1p + h2p + (h1p + h2p < 360 ? 360 : -360)) / 2;
  const T =
    1 - 0.17 * Math.cos(((hbp - 30) * Math.PI) / 180) +
    0.24 * Math.cos((2 * hbp * Math.PI) / 180) +
    0.32 * Math.cos(((3 * hbp + 6) * Math.PI) / 180) -
    0.2 * Math.cos(((4 * hbp - 63) * Math.PI) / 180);
  const dRo = 30 * Math.exp(-Math.pow((hbp - 275) / 25, 2));
  const Rc = 2 * Math.sqrt(Math.pow(Cbp, 7) / (Math.pow(Cbp, 7) + Math.pow(25, 7)));
  const Sl = 1 + (0.015 * Math.pow(Lbp - 50, 2)) / Math.sqrt(20 + Math.pow(Lbp - 50, 2));
  const Sc = 1 + 0.045 * Cbp;
  const Sh = 1 + 0.015 * Cbp * T;
  const Rt = -Math.sin((2 * dRo * Math.PI) / 180) * Rc;
  return Math.sqrt(
    Math.pow(dLp / Sl, 2) + Math.pow(dCp / Sc, 2) + Math.pow(dHp / Sh, 2) +
      Rt * (dCp / Sc) * (dHp / Sh),
  );
}

// --- contraste WCAG ----------------------------------------------------
function luminance([r, g, b]) {
  const [rl, gl, bl] = [srgbToLin(r), srgbToLin(g), srgbToLin(b)];
  return 0.2126 * rl + 0.7152 * gl + 0.0722 * bl;
}
function contrast(c1, c2) {
  const [l1, l2] = [luminance(c1), luminance(c2)].sort((a, b) => b - a);
  return (l1 + 0.05) / (l2 + 0.05);
}

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};

const SEUIL_DE = 15;   // deltaE2000 — en dessous, deux teintes se confondent
const SEUIL_CR = 4.5;  // WCAG AA pour texte normal

function checkPalette(vars, names, label) {
  const cols = Object.fromEntries(names.map((s) => [s, hexOf(vars, s)]));
  // Surface de référence = --panel-solid (pire fond réel pour du texte
  // de statut : badges au-dessus d'un voile +7 % de teinte, sidebar et
  // en-tête en --glass) — pas --bg, trop optimiste.
  const bg = hexOf(vars, "panel-solid");

  // Toutes les paires : le pire couple pilote le seuil.
  let minPair = Infinity, minName = "";
  for (let i = 0; i < names.length; i++) {
    for (let j = i + 1; j < names.length; j++) {
      const de = deltaE2000(lab(cols[names[i]]), lab(cols[names[j]]));
      if (de < minPair) {
        minPair = de;
        minName = `${names[i]} ↔ ${names[j]}`;
      }
    }
  }
  console.log(`  min deltaE2000 = ${minPair.toFixed(1)} (${minName})`);
  ok(minPair >= SEUIL_DE, `${label} deltaE2000 min ≥ ${SEUIL_DE} — worst: ${minName}`);

  for (const s of names) {
    const cr = contrast(cols[s], bg);
    console.log(`  --${s} #${cols[s].map((c) => c.toString(16).padStart(2, "0")).join("")} contraste ${cr.toFixed(2)}:1`);
    ok(cr >= SEUIL_CR, `${label} --${s} contraste ≥ ${SEUIL_CR}:1 sur --panel-solid (${cr.toFixed(2)})`);
  }
}

for (const [theme, vars] of [["dark", darkVars], ["light", lightVars]]) {
  console.log(`palette (${theme})`);
  checkPalette(vars, STATES, "états");
  checkPalette(vars, CHART, "séries backlog");
}

if (fails) {
  console.log(`\n${fails} échec(s)`);
  process.exit(1);
}
console.log("\nOK — palette d'états discernable dans les deux thèmes");
