// Galerie UI : rend chaque écran du client dans plusieurs contextes
// (scénario × vue × thème) et produit une page index navigable pour
// relire l'interface d'un coup d'œil — revue UX, avant/après d'un
// changement, vérification d'un écran rarement visité.
//
//   npm run build && node tests/ui-gallery.mjs [options]
//
//   --out DIR          dossier de sortie (défaut ../ui-gallery)
//   --scenarios a,b    demo (mock des tests) · real (tests/fixtures/
//                      ui-scenario.js : parc réaliste) · old (parc
//                      real + démon sans frame_cap : bannière « démon
//                      obsolète » — écrans dédiés seulement) —
//                      défaut: real,demo,old
//   --agents a,b       agents de la dimension agent (scénario real
//                      uniquement — les écrans de session sont capturés
//                      une fois par agent avec ses caps réalistes) —
//                      défaut: tous les agents connus
//   --views a,b        desktop (1440) · wide (2000) · narrow (1100) ·
//                      android (412) — défaut: toutes
//   --themes a,b       dark · light — défaut: dark,light
//   --only a,b         ne garde que les écrans dont l'id contient a ou b
//                      (régénération partielle : fusionnée dans la galerie
//                      existante, les autres captures sont conservées)
//   --lang fr|en|…     langue de l'UI (défaut fr)
//   --lint             mode test : pas de captures ni de manifeste,
//                      parcourt le DOM de chaque écran pour les
//                      débordements de texte et sort en erreur si un
//                      élément déborde (usage CI — voir test.yml)
//   --jobs N           pages en parallèle (défaut 4)
//   CHROME=/chemin     binaire Chromium (sinon chrome-headless-shell du
//                      cache puppeteer, CHROME_BIN/CHROMIUM, /usr/bin/chromium)
//
// Les captures sont déterministes (tests/gallery/freeze.mjs : horloge,
// animations, fuseau figés) — deux fournées du même build se comparent au
// pixel. Le contrôle automatisé bâti dessus : tests/visual-check.mjs.
//
// Chaque capture est accompagnée de mesures (contrôles visibles, icônes
// sans texte, cibles < 24 px, éléments qui débordent de l'écran) reprises
// dans la galerie. Rien n'est envoyé hors de la machine : le démon est
// simulé (tests/tauri-mock.js), le serveur est un vite preview local.
import { mkdirSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { AGENT_LABELS, CLIENT, HERE, SCEN, VIEW } from "./gallery/contexts.mjs";
import { SCREENS } from "./gallery/screens.mjs";
import { cellFile, cellKey as key, listCells, startCapture } from "./gallery/capture.mjs";

const arg = (k, d) => {
  const i = process.argv.indexOf(`--${k}`);
  return i > 0 && process.argv[i + 1] ? process.argv[i + 1] : d;
};
const list = (k, d) => arg(k, d).split(",").map((s) => s.trim()).filter(Boolean);
const OUT = resolve(CLIENT, arg("out", "../ui-gallery"));
const SCENARIOS = list("scenarios", "real,demo,old");
const AGENTS = list("agents", Object.keys(AGENT_LABELS).join(","))
  .filter((a) => {
    if (AGENT_LABELS[a]) return true;
    console.error(`agent inconnu « ${a} » — ignoré (connus : ${Object.keys(AGENT_LABELS).join(", ")})`);
    return false;
  });
const VIEWS = list("views", "desktop,wide,narrow,android");
const THEMES = list("themes", "dark,light");
const ONLY = list("only", "");
const LANG = arg("lang", "fr");
const LINT = process.argv.includes("--lint");
const JOBS = Number(arg("jobs", "4"));

if (!existsSync(join(CLIENT, "dist/index.html"))) {
  console.error("dist/ absent — lancer d'abord `npm run build`.");
  process.exit(1);
}

const cells = listCells({ scenarios: SCENARIOS, views: VIEWS, themes: THEMES, agents: AGENTS, only: ONLY });
console.log(`${cells.length} captures → ${OUT}`);
mkdirSync(OUT, { recursive: true });
// Mode --lint : le parcours du DOM est le test — pas de capture, et des
// animations laissées vivantes (leurs débordements transitoires comptent).
const engine = await startCapture({
  lang: LANG, freeze: !LINT, image: LINT ? null : { type: "webp", quality: 82 },
});
const results = await engine.run(cells, {
  jobs: JOBS,
  onShot: async ({ rec, shot }) => {
    rec.file = cellFile(rec, "webp");
    if (shot) {
      mkdirSync(dirname(join(OUT, rec.file)), { recursive: true });
      writeFileSync(join(OUT, rec.file), shot);
    }
    console.log(`${rec.ok ? "✓" : "✗"} ${key(rec)}${rec.err ? "  — " + rec.err : ""}${rec.lint?.length ? `  (${rec.lint.length} débord.)` : ""}`);
  },
});
await engine.close();

// Mode --lint : verdict de test — chaque débordement est listé et
// fait échouer la commande (CI). Pas de manifeste : rien à fusionner.
if (LINT) {
  const dirty = results.filter((r) => r.lint?.length);
  const total = results.reduce((n, r) => n + (r.lint?.length ?? 0), 0);
  for (const r of dirty) {
    console.log(`✗ ${r.scen}/${r.agent ?? "-"}/${r.view}-${r.theme}/${r.id} — ${r.title}`);
    for (const l of r.lint)
      console.log(`    ${l.kind} ${l.sel} ${l.detail}${l.text ? ` «${l.text}»` : ""}`);
  }
  console.log(`Lint overflow : ${dirty.length}/${results.length} écrans en faute, ${total} éléments`);
  process.exit(dirty.length || results.some((r) => !r.ok) ? 1 : 0);
}

// Régénération partielle : les captures non refaites restent dans la
// galerie (même clé scénario/agent/vue/thème/écran = remplacée).
const prev = existsSync(join(OUT, "manifest.json"))
  ? JSON.parse(readFileSync(join(OUT, "manifest.json"), "utf8")) : null;
if (prev && (ONLY.length || SCENARIOS.length < 3 || AGENTS.length < Object.keys(AGENT_LABELS).length ||
    VIEWS.length < 4 || THEMES.length < 2)) {
  const fresh = new Set(results.map(key));
  for (const r of prev.shots ?? []) if (!fresh.has(key(r))) results.push(r);
}
// Les cellules en échec (page blanche, mauvais thème, interaction
// sans effet, timeout) ne sont PAS des entrées de galerie — sinon la
// revue mesurerait des écrans qui ne montrent pas l'état voulu.
const shots = results.filter((r) => r.ok);
const allScen = [...new Set(shots.map((r) => r.scen))];
const allAgents = [...new Set(shots.map((r) => r.agent).filter(Boolean))];
const allViews = Object.keys(VIEW).filter((v) => shots.some((r) => r.view === v));
const allThemes = ["dark", "light"].filter((t) => shots.some((r) => r.theme === t));
const order = (r) => SCREENS.findIndex((s) => s.id === r.id);
const agentIdx = (a) => allAgents.indexOf(a);
shots.sort((a, b) => allScen.indexOf(a.scen) - allScen.indexOf(b.scen) || order(a) - order(b) ||
  agentIdx(a.agent) - agentIdx(b.agent) ||
  allViews.indexOf(a.view) - allViews.indexOf(b.view) || allThemes.indexOf(a.theme) - allThemes.indexOf(b.theme));
const manifest = {
  generated_at: new Date().toISOString(), lang: LANG,
  scenarios: Object.fromEntries(allScen.map((s) => [s, SCEN[s].label])),
  agents: Object.fromEntries(allAgents.map((a) => [a, AGENT_LABELS[a] ?? a])),
  views: Object.fromEntries(allViews.map((v) => [v, VIEW[v].label])),
  themes: allThemes, shots,
};
writeFileSync(join(OUT, "manifest.json"), JSON.stringify(manifest, null, 1));
writeFileSync(join(OUT, "index.html"), readFileSync(join(HERE, "fixtures/ui-gallery.html"), "utf8")
  .replace("/*__MANIFEST__*/null", JSON.stringify(manifest)));
// Résumé final : X/Y capturées + liste des cellules en échec (une
// capture ratée ne tue pas la fournée — exigence du pipeline).
const failed = results.filter((r) => !r.ok);
console.log(`Terminé : ${results.length - failed.length}/${results.length} captures · ${join(OUT, "index.html")}`);
for (const f of failed) console.log(`  ✗ ${key(f)} — ${f.err}`);
// Sortie explicite, code ≠ 0 si des cellules ont échoué : un run avec
// pages blanches ou écrans manqués est un échec visible, pas un succès
// silencieux.
process.exit(failed.length ? 1 : 0);
