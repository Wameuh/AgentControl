// Smoke DOM — onglet Backlog, section « Activité » (RPC backlog_metrics) :
// samples présents → canvas réellement tracé + cartes d'agrégats ;
// RPC inconnue → section masquée sans erreur brute ; journal vide →
// placeholder discret + cartes conservées. Usage :
//   node tests/backlog-metrics-smoke.mjs   (après npm run build)
import puppeteer from "puppeteer-core";
import { readFileSync } from "node:fs";
import { startVitePreview } from "./lib/vite-preview.mjs";

const EXE = process.env.CHROME_BIN ?? "/usr/bin/chromium";
// vite preview : port libre + poll HTTP jusqu'à réponse — la sortie
// vite n'est pas un contrat fiable (muette >60 s sur runner GHA) et
// un port fixe squatté piloterait le build d'un autre worktree
// (faux négatifs déjà observés).
const { server, base: BASE } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: EXE, headless: true, args: ["--no-sandbox"] });
const mock = readFileSync("tests/tauri-mock.js", "utf8");

let failed = 0;
const ok = (cond, name) => { console.log(cond ? "ok  " : "FAIL", name); if (!cond) failed++; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Conn « local » liée au boot : sans saved_connection la cap
// `components` reste fausse et la file affiche l'état « démon vieux »
// au lieu des items — le graphe seul ne suffit pas à tout vérifier.
const PATCH_CONN = `(() => {
  const inv = window.__TAURI_INTERNALS__.invoke;
  window.__TAURI_INTERNALS__.invoke = (cmd, args) =>
    cmd === "saved_connections" ? Promise.resolve([{ kind: "local" }]) : inv(cmd, args);
})();`;

/** Page avec le mock (+ script d'amorce) puis onglet Backlog ouvert. */
const open = async (pre) => {
  const p = await b.newPage();
  await p.evaluateOnNewDocument(mock + "\n" + PATCH_CONN + "\n" + (pre ?? ""));
  await p.goto(BASE + "/", { waitUntil: "networkidle0" });
  await p.evaluate(() => document.querySelector("#sv-backlog")?.click());
  return p;
};

// --- 1) Série présente : canvas tracé + 4 cartes alimentées par les
//        agrégats RPC (pas de recalcul client — les valeurs mockées
//        doivent transparaître). --------------------------------------
const p1 = await open();
try {
  await p1.waitForSelector("#bl-mcanvas", { timeout: 9000 });
  ok(true, "samples → canvas présent");
  const painted = await p1.evaluate(() => {
    const c = document.querySelector("#bl-mcanvas");
    const d = c.getContext("2d").getImageData(0, 0, c.width, c.height).data;
    for (let i = 3; i < d.length; i += 4) if (d[i] > 0) return true;
    return false;
  });
  ok(painted, "canvas réellement tracé (pixels non vides)");
  // firstChild = valeur seule — la pastille de tendance (.bl-m-delta)
  // vit dans le même .bl-m-v depuis #541.
  const cards = await p1.evaluate(() =>
    [...document.querySelectorAll(".bl-m-card .bl-m-v")].map((x) =>
      x.firstChild.textContent.trim()));
  ok(cards.length === 4, "4 cartes stats rendues");
  // lead_time_avg_s = 60300 s → « 17 h » ; done_per_day 0.86 → « 0.9 » ;
  // workers_peak 3 → « 3 » — signe que les agrégats RPC traversent.
  ok(cards[0].endsWith("h") && cards[3] === "3",
    `agrégats RPC affichés (${cards.join(" | ")})`);
  // Tendances vs fenêtre précédente (aggregates_prev du mock) : une
  // pastille par carte, classes good/bad/flat cohérentes — lead time
  // en baisse = good, done/jour en hausse = good, pic workers = flat.
  const deltas = await p1.evaluate(() =>
    [...document.querySelectorAll(".bl-m-delta")].map((x) => x.className));
  ok(deltas.length === 4 &&
     deltas[0].includes("good") && deltas[2].includes("good") &&
     deltas[3].includes("flat"),
    `pastilles de tendance (${deltas.join(" | ")})`);
  const legend = await p1.evaluate(() => document.querySelectorAll(".bl-m-legend span").length);
  ok(legend >= 3, `légende des séries tracées (${legend})`);
  // Steppers orchestrateur : valeurs lues dans spec.params de
  // list_components (mock : max_workers=5, pr_review_max_parallel=2).
  const steps = await p1.evaluate(() =>
    [...document.querySelectorAll(".bl-m-ctl")].map((c) => ({
      label: c.querySelector(".bl-m-ctl-l")?.textContent,
      val: c.querySelector(".bl-m-step-v")?.textContent,
    })));
  ok(steps.length === 2 && steps[0].val === "5" && steps[1].val === "2",
    `steppers orchestrateur rendus (${JSON.stringify(steps)})`);
  // « + » sur max_workers → double-tap (M-22) : le premier tap arme
  // (cible « 5 → 6 » affichée, aucune RPC), le second dans les 3 s
  // applique → component_set_params {max_workers:"6"} — le mock mute
  // spec.params, le prochain list_components confirme.
  await p1.evaluate(() =>
    document.querySelector('[data-orch-step="max_workers:+1"]').click());
  await sleep(300);
  const armedVal = await p1.evaluate(() =>
    document.querySelector('[data-orch-step="max_workers:+1"]')
      ?.closest(".bl-m-ctl")?.querySelector(".bl-m-step-v")?.textContent);
  const armed = await p1.evaluate(() =>
    document.querySelector('[data-orch-step="max_workers:+1"]')
      ?.closest(".bl-m-ctl")?.classList.contains("armed"));
  const noRpc = await p1.evaluate(() =>
    (window.__setParamsCalls ?? []).length === 0);
  ok(armed && armedVal === "5 → 6" && noRpc,
    `premier tap → armé « 5 → 6 » sans RPC (${armedVal}, armed=${armed})`);
  await p1.evaluate(() =>
    document.querySelector('[data-orch-step="max_workers:+1"]').click());
  await sleep(300);
  const setCall = await p1.evaluate(() => window.__setParamsCalls?.at(-1));
  ok(setCall?.name === "backlog-orchestrator" &&
     setCall?.params?.max_workers === "6",
    `second tap → component_set_params (${JSON.stringify(setCall)})`);
  await p1.waitForFunction(
    () => document.querySelector(
      '[data-orch-step="max_workers:+1"]')
      ?.closest(".bl-m-ctl")
      ?.querySelector(".bl-m-step-v")?.textContent === "6",
    { timeout: 9000 });
  ok(true, "valeur max_workers rafraîchie à 6");
} catch (e) {
  ok(false, `scénario samples: ${e.message}`);
}
await p1.close();

// --- 2) RPC inconnue (vieux démon) : section absente du DOM, aucune
//        erreur brute dans le panneau. --------------------------------
const p2 = await open(`window.__blMetrics = "off";`);
// La file charge son propre cycle — attendre son rendu plutôt qu'un
// sleep fixe (le fetch métriques échoue en parallèle, plus rapide).
await p2.waitForSelector("#backlog-list .bl-item", { timeout: 9000 });
await sleep(800); // le rejet RPC masque la section au re-render suivant
ok(await p2.evaluate(() => !document.querySelector("#bl-m-tgl")),
  "RPC inconnue → section masquée");
ok(await p2.evaluate(() => !document.querySelector("#backlog-list .warn")),
  "pas d'erreur brute affichée");
// La file elle-même reste fonctionnelle.
ok(await p2.evaluate(() => document.querySelectorAll("#backlog-list .bl-item").length > 0),
  "la file reste affichée");
await p2.close();

// --- 3) Journal vide (orch off) : placeholder discret + cartes. ------
const p3 = await open(`window.__blMetrics = [];`);
try {
  await p3.waitForSelector(".bl-metrics .sess-none", { timeout: 9000 });
  ok(true, "journal vide → placeholder affiché");
  ok(await p3.evaluate(() => !document.querySelector("#bl-mcanvas")),
    "pas de canvas sans samples");
  ok(await p3.evaluate(() => document.querySelectorAll(".bl-m-card").length === 4),
    "cartes conservées (agrégats items exploitables)");
} catch (e) {
  ok(false, `scénario journal vide: ${e.message}`);
}
await p3.close();

await b.close();
try { process.kill(-server.pid); } catch { server.kill(); }
console.log(failed ? `${failed} FAIL` : "all ok");
process.exit(failed ? 1 : 0);
