// Tests du contrôle visuel sans navigateur ni modèle : diff par tuiles,
// contraste, ancrage DOM, attribution introduit/préexistant, dédoublonnage,
// verdict, et protocole du juge contre une fausse commande `claude`.
//   node tests/visual-check-test.mjs
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { PNG } from "pngjs";
import { cropPng, diffShots, pickCells, readPng } from "./visual/diff.mjs";
import { compareDom, contrast, contrastFaults, domFindings, parseColor, restyled } from "./visual/dom-checks.mjs";
import { anchor, EXIT, finalize, mergeFindings, verdict, visionFindings } from "./visual/findings.mjs";
import { judge } from "./visual/judge.mjs";
import { analyse } from "./visual/pipeline.mjs";
import { cellFile } from "./gallery/capture.mjs";
import { SCREENS } from "./gallery/screens.mjs";
import { screenIds, screensAt, staleBuild } from "./visual/baseline.mjs";
import { html, markdown } from "./visual/report.mjs";

let n = 0;
const test = async (name, fn) => { await fn(); n++; console.log(`✓ ${name}`); };

/** Image unie avec des rectangles peints par-dessus. */
function image(w, h, bg, rects = []) {
  const p = new PNG({ width: w, height: h });
  const paint = (x0, y0, x1, y1, c) => {
    for (let y = y0; y < y1; y++) for (let x = x0; x < x1; x++) p.data.set([...c, 255], (y * w + x) * 4);
  };
  paint(0, 0, w, h, bg);
  for (const [x, y, rw, rh, c] of rects) paint(x, y, x + rw, y + rh, c);
  return PNG.sync.write(p);
}
const el = (o) => ({ sel: "#x", ctl: false, own: true, covered: false, off: false, text: "Texte",
  x: 0, y: 0, w: 40, h: 20, color: "rgb(0, 0, 0)", opacity: 1, px: 14, bold: false, ...o });

// ---------- table des écrans ----------
await test("tout écran clé prouve l'état qu'il montre", () => {
  const mute = SCREENS.filter((s) => s.key && (s.scen ?? ["real"]).some((scen) => !s.expect?.[scen]));
  assert.deepEqual(mute.map((s) => s.id), []);
});
await test("écrans connus d'un commit : table lue en entier, null si illisible", () => {
  const src = readFileSync(new URL("./gallery/screens.mjs", import.meta.url), "utf8");
  assert.deepEqual([...screenIds(src)].sort(), SCREENS.map((s) => s.id).sort());
  assert.equal(screensAt("0".repeat(40)), null);
});

// ---------- diff ----------
const GREY = [40, 40, 40], RED = [200, 40, 40];
await test("diff : images identiques → null", () => {
  assert.equal(diffShots(image(64, 64, GREY), image(64, 64, GREY)), null);
});
await test("diff : bruit de rastérisation ignoré, vrai changement localisé", () => {
  const a = image(320, 160, GREY);
  assert.equal(diffShots(a, image(320, 160, GREY, [[10, 10, 60, 2, [62, 62, 62]]])), null); // 22/255, traits fins
  const d = diffShots(a, image(320, 160, GREY, [[100, 50, 40, 20, RED]]));
  assert.deepEqual(d.regions, [{ x: 96, y: 48, w: 48, h: 32 }]);
});
await test("diff : glissement léger mais étendu détecté", () => {
  assert.ok(diffShots(image(64, 64, GREY), image(64, 64, [46, 46, 46])));
});
await test("diff : teinte de texte à peine changée, invisible aux pixels, lue dans le DOM", () => {
  const thin = (c) => image(320, 160, GREY, [[100, 50, 40, 1, c]]);
  const a = [el({ x: 100, y: 48, color: "rgb(150, 150, 150)" })], b = [{ ...a[0], color: "rgb(125, 125, 125)" }];
  assert.equal(diffShots(thin([150, 150, 150]), thin([125, 125, 125]), "", restyled(a, a, 1)), null);
  const d = diffShots(thin([150, 150, 150]), thin([125, 125, 125]), "", restyled(a, b, 1));
  assert.deepEqual(d.regions, [{ x: 96, y: 48, w: 48, h: 32 }]);
  // Une classe renommée ou un doublon ne sont pas un changement d'aspect.
  assert.deepEqual(restyled([a[0], a[0]], [{ ...a[0], sel: ".neuf" }, a[0]], 1), []);
  assert.equal(restyled(a, [a[0], a[0]], 2)[0].x, 200); // px image
});
await test("diff : dimensions différentes → tout est modifié", () => {
  assert.equal(diffShots(image(64, 64, GREY), image(64, 80, GREY)).ratio, 1);
});
await test("sélection : un changement identique sur deux écrans n'est jugé qu'une fois", () => {
  const before = image(320, 160, GREY), bar = [0, 0, 32, 160, RED];
  const both = diffShots(before, image(320, 160, GREY, [bar, [200, 40, 32, 32, RED]]), "desktop");
  const bare = diffShots(before, image(320, 160, GREY, [bar]), "desktop");
  const other = diffShots(before, image(320, 160, GREY, [bar]), "narrow");
  const { picked, coveredBy } = pickCells([{ key: "bare", diff: bare }, { key: "both", diff: both }, { key: "other", diff: other }]);
  assert.deepEqual([...picked].sort(), ["both", "other"]); // autre vue = autre rendu
  assert.deepEqual(coveredBy.get("bare"), ["both"]);
});
await test("recadrage borné à l'image", () => {
  const c = readPng(cropPng(image(100, 100, GREY), { x: 90, y: 90, w: 30, h: 30 }, 5));
  assert.deepEqual([c.width, c.height], [15, 15]);
});

// ---------- contrôles DOM ----------
await test("contraste : formats de couleur et ratio WCAG", () => {
  assert.deepEqual(parseColor("rgba(255, 0, 10, 0.5)"), [255, 0, 10, 0.5]);
  assert.deepEqual(parseColor("color(srgb 1 0 0.5 / 0.25)"), [255, 0, 127.5, 0.25]);
  assert.equal(Math.round(contrast([0, 0, 0], [255, 255, 255])), 21);
});
await test("contraste : texte pâle signalé, désactivé et recouvert exemptés", () => {
  const shot = image(200, 100, [240, 236, 226]);
  const pale = { color: "rgb(255, 254, 248)" };
  const faults = contrastFaults([el({ ...pale, text: "Autoriser" }), el({ ...pale, off: true }),
    el({ ...pale, covered: true }), el({ ...pale, text: "›" }), el({ text: "Net" })], shot, 1);
  assert.deepEqual(faults.map((f) => f.text), ["Autoriser"]);
  assert.ok(faults[0].ratio < 1.3);
});
await test("contraste : l'opacité du texte compte", () => {
  const shot = image(200, 100, [255, 255, 255]);
  assert.equal(contrastFaults([el({ opacity: 0.3 })], shot, 1).length, 1);
});
await test("débordement du lint → finding avec boîte", () => {
  const [f] = domFindings({ rec: { lint: [{ kind: "spill-x", sel: "div#bar", text: "abc", detail: "90>40", box: { x: 1, y: 2, w: 3, h: 4 } }] },
    dom: [], shot: image(8, 8, GREY) }, 1);
  assert.deepEqual([f.category, f.severity, f.box.x], ["debordement", "majeur", 1]);
});

/** Capture factice : un texte à `ratio` sur fond blanc, lint optionnel. */
const shotOf = (grey, lint = [], n = 1) => ({ rec: { lint }, shot: image(200, 100, [255, 255, 255]),
  dom: Array.from({ length: n }, () => el({ sel: ".age", text: "17 h", color: `rgb(${grey}, ${grey}, ${grey})` })) });
const origins = (a, b) => compareDom(domFindings(a, 1), domFindings(b, 1)).map((f) => [f.severity, f.origin]);
await test("DOM : aggravation d'un défaut préexistant → introduit", () => {
  assert.deepEqual(origins(shotOf(140), shotOf(140)), [["mineur", "preexistant"]]);   // 3,4:1 inchangé
  assert.deepEqual(origins(shotOf(140), shotOf(170)), [["majeur", "introduit"]]);     // 3,4 → 2,3:1
  assert.deepEqual(origins(shotOf(170), shotOf(215)), [["majeur", "introduit"]]);     // déjà majeur, bien pire
  assert.deepEqual(origins(shotOf(149), shotOf(150)), [["majeur", "preexistant"]]);   // 3,00 → 2,96 : bruit, même s'il passe le seuil
  assert.deepEqual(origins(shotOf(170), shotOf(140)), [["mineur", "preexistant"]]);   // amélioré, encore sous le seuil
});
await test("DOM : balisage remanié, même texte au même contraste → préexistant", () => {
  const moved = (s) => ({ ...s, dom: s.dom.map((e) => ({ ...e, sel: ".wrap > .age" })) });
  assert.deepEqual(origins(shotOf(149), moved(shotOf(150))), [["majeur", "preexistant"]]);
  assert.deepEqual(origins(shotOf(140), moved(shotOf(170))), [["majeur", "introduit"]]); // remanié ET bien pire
  // L'élément resté en place garde son vis-à-vis : c'est l'autre qui est nouveau.
  const both = { ...shotOf(140), dom: [...shotOf(140).dom, ...moved(shotOf(140)).dom] };
  const r = compareDom(domFindings(shotOf(140), 1), domFindings(both, 1));
  assert.deepEqual(r.map((f) => [f.selector, f.origin]).sort(), [[".age", "preexistant"], [".wrap > .age", "introduit"]]);
});
await test("DOM : un défaut qui gagne des éléments n'est pas « préexistant »", () => {
  assert.deepEqual(origins(shotOf(140, [], 1), shotOf(140, [], 2)).map(([, o]) => o).sort(), ["introduit", "preexistant"]);
});
await test("DOM : débordement qui s'étend → introduit, avec la mesure d'avant", () => {
  const over = (d) => shotOf(0, [{ kind: "spill-x", sel: "div#bar", text: "abc", detail: d, box: { x: 1, y: 2, w: 3, h: 4 } }]);
  assert.deepEqual(origins(over("90>40"), over("91>40")), [["majeur", "preexistant"]]);
  const [f] = compareDom(domFindings(over("50>40"), 1), domFindings(over("140>40"), 1));
  assert.equal(f.origin, "introduit");
  assert.match(f.observed, /avant/);
});

// ---------- findings ----------
const DOM = [el({ sel: "#perm > button.primary", ctl: true, text: "Autoriser une fois", x: 100, y: 100, w: 140, h: 35 }),
  el({ sel: "#perm > button.ref", ctl: true, text: "Refuser", x: 20, y: 100, w: 70, h: 35 })];
await test("ancrage : bon élément, texte inventé repéré", () => {
  const { score, ...hit } = anchor({ x: 101, y: 101, w: 138, h: 33 }, "Autoriser une fo", DOM);
  assert.ok(score > 1);
  assert.deepEqual(hit, { selector: "#perm > button.primary", scrolled: false, grounded: true });
  assert.equal(anchor({ x: 101, y: 101, w: 138, h: 33 }, "Au…", DOM).grounded, true);
  assert.equal(anchor({ x: 101, y: 101, w: 138, h: 33 }, "Supprimer définitivement", DOM).grounded, false);
});
const ctx = (o) => ({ key: "real/claude/desktop-light/permission", dpr: 1, dom: DOM, before: Buffer.alloc(1),
  tiles: [{ x: 96, y: 96 }], ...o });
const out = (o) => ({ findings: [{ contexte: "A", aussi: [], categorie: "contraste", gravite: "bloquant", titre: "T", constat: "C",
  texte: "Autoriser une fois", boite: { x: 100, y: 100, w: 140, h: 35 }, avant: "absent", confiance: 0.9, ...o }] });
const one = (c, o, compare = true) => finalize(visionFindings({ contexts: [ctx(c)] }, out(o), { compare }))[0];
await test("attribution : introduit seulement si absent avant ET pixels modifiés", () => {
  assert.deepEqual([one({}, {}).origin, one({}, {}).blocking], ["introduit", true]);
  assert.equal(one({}, { avant: "moindre" }).origin, "introduit");
  assert.equal(one({}, { avant: "identique" }).blocking, false);
  assert.equal(one({ tiles: [{ x: 800, y: 800 }] }, {}).origin, "preexistant");
  assert.equal(one({ before: null, isNew: true, tiles: [] }, {}).origin, "introduit");
  const lost = one({ before: null, isNew: false, tiles: [] }, {}); // référence impossible à capturer
  assert.deepEqual([lost.origin, lost.blocking], ["indetermine", false]);
  assert.deepEqual([one({}, {}, false).origin, one({}, {}, false).blocking], ["audit", false]);
});
await test("chevauchement : citer le texte masqué est légitime", () => {
  const dom = [{ ...DOM[0], covered: true }, el({ sel: "#dock", text: "Refuser", x: 90, y: 90, w: 400, h: 60 })];
  const f = one({ dom }, { categorie: "chevauchement" });
  assert.deepEqual([f.grounded, f.blocking], [true, true]);
});
await test("élément disparu : ancré sur le DOM d'avant", () => {
  const gone = { dom: [DOM[1]], domBefore: DOM };
  const f = one(gone, { categorie: "regression" });
  assert.deepEqual([f.selector, f.grounded, f.blocking], ["#perm > button.primary", true, true]);
  assert.notEqual(one(gone, { categorie: "contraste" }).selector, "#perm > button.primary");
});
await test("coupure par une zone défilante : ramenée à mineur", () => {
  const dom = DOM.map((e) => ({ ...e, scrolled: true }));
  const cut = one({ dom }, { categorie: "troncature", gravite: "majeur" });
  assert.deepEqual([cut.severity, cut.blocking], ["mineur", false]);
  assert.equal(one({ dom }, {}).severity, "bloquant"); // le contraste, lui, ne se défile pas
});
await test("jamais bloquant : peu sûr, mineur ou texte introuvable", () => {
  assert.equal(one({}, { confiance: 0.4 }).blocking, false);
  assert.equal(one({}, { gravite: "mineur" }).blocking, false);
  assert.equal(one({}, { texte: "Libellé imaginaire" }).blocking, false);
});
await test("boîte ramenée en px CSS sur un écran à densité 2", () => {
  const dom = DOM.map((e) => ({ ...e }));
  const f = one({ dpr: 2, dom, tiles: [{ x: 208, y: 208 }] }, { boite: { x: 200, y: 200, w: 280, h: 70 } });
  assert.deepEqual([f.box, f.selector], [{ x: 100, y: 100, w: 140, h: 35 }, "#perm > button.primary"]);
});
await test("fusion : vision + DOM sur une capture, même défaut entre écrans", () => {
  const v = visionFindings({ contexts: [ctx({})] }, out({}), { compare: true })[0];
  const d = { ...v, source: "dom", severity: "majeur", selector: "#perm > button.primary > span", confidence: 1 };
  const elsewhere = { ...v, capture: "real/claude/desktop-dark/permission", severity: "mineur" };
  const m = mergeFindings([elsewhere, d, v]);
  assert.equal(m.length, 1);
  assert.deepEqual([m[0].severity, m[0].source, m[0].also], ["bloquant", "vision+dom", ["real/claude/desktop-dark/permission"]]);
});
await test("identité stable et unique", () => {
  const v = visionFindings({ contexts: [ctx({})] }, out({}), { compare: true })[0];
  const ids = finalize([v, { ...v }]).map((f) => f.id);
  assert.equal(new Set(ids).size, 2);
  assert.ok(ids.includes(finalize([v])[0].id));
});
await test("verdict : un trou de couverture n'est jamais un feu vert", () => {
  const gap = [{ capture: "x", reason: "y" }];
  assert.equal(EXIT[verdict([], [])], 0);
  assert.equal(EXIT[verdict([{ blocking: false }], [])], 0);
  assert.equal(EXIT[verdict([{ blocking: true }], gap)], 1);
  assert.equal(EXIT[verdict([], gap)], 2);
});

// ---------- analyse de deux jeux de captures ----------
const dir = mkdtempSync(join(tmpdir(), "vc-test-"));
const CELL = { scen: "real", agent: "claude", view: "desktop", theme: "dark", id: "permission", title: "Demande" };
/** Range des captures factices comme captureTo. */
function store(name, shots) {
  const at = join(dir, name);
  mkdirSync(at, { recursive: true });
  for (const { rec, dom, shot } of shots) {
    const f = join(at, cellFile(CELL, "png"));
    mkdirSync(dirname(f), { recursive: true });
    writeFileSync(f, shot);
    writeFileSync(f.replace(/png$/, "json"), JSON.stringify({ rec, dom }));
  }
  return at;
}
const pale = { rec: { lint: [] }, shot: image(200, 100, [255, 255, 255]), dom: [el({ color: "rgb(200, 200, 200)" })] };
const run = (o) => analyse({ cells: [CELL], afterDir: store("apres", [pale]), judging: null, ...o });
await test("référence impossible à capturer sur un écran connu → trou, jamais « ok »", async () => {
  const r = await run({ beforeDir: store("vide", []), known: new Set(["permission"]), baseFailed: new Map([["real/claude/desktop-dark/permission", "rendu instable"]]) });
  assert.equal(EXIT[verdict(r.findings, r.gaps)], 2);
  assert.match(r.gaps[0].reason, /référence.*rendu instable/);
  assert.deepEqual(r.findings.map((f) => [f.origin, f.blocking]), [["indetermine", false]]);
  assert.deepEqual(r.added, []);
});
await test("écran inconnu de la base → nouveau, jugé en entier, sans trou", async () => {
  const r = await run({ beforeDir: store("vide", []), known: new Set(["session"]) });
  assert.deepEqual([r.gaps, r.added], [[], ["real/claude/desktop-dark/permission"]]);
  assert.deepEqual(r.findings.map((f) => [f.origin, f.blocking]), [["introduit", true]]);
});
await test("liste des écrans de la base illisible → prudence, trou", async () => {
  assert.equal((await run({ beforeDir: store("vide", []), known: null })).gaps.length, 1);
});
await test("image à contrôler absente → trou, même sans échec signalé", async () => {
  const r = await run({ afterDir: store("rien", []), beforeDir: store("pareil", [pale]), known: new Set(["permission"]) });
  assert.equal(EXIT[verdict(r.findings, r.gaps)], 2);
  assert.equal(r.captured, 0);
});
await test("écran couvert par un autre qui n'a pas pu être jugé → trou lui aussi", async () => {
  const cells = ["dark", "light"].map((theme) => ({ ...CELL, theme })); // deux captures, même changement
  const put = (name, shot) => { for (const c of cells) { const f = join(dir, name, cellFile(c, "png")); mkdirSync(dirname(f), { recursive: true });
    writeFileSync(f, shot); writeFileSync(f.replace(/png$/, "json"), JSON.stringify({ rec: { lint: [] }, dom: [] })); } return join(dir, name); };
  const r = await analyse({ cells, known: new Set(["permission"]), judging: { maxCalls: 0 },
    beforeDir: put("av", image(200, 100, GREY)), afterDir: put("ap", image(200, 100, GREY, [[0, 0, 60, 60, RED]])) });
  assert.deepEqual(r.gaps.map((g) => g.capture).sort(), cells.map((c) => `real/claude/desktop-${c.theme}/permission`).sort());
});
await test("mêmes pixels des deux côtés → rien à dire", async () => {
  const r = await run({ beforeDir: store("pareil", [pale]), known: new Set(["permission"]) });
  assert.deepEqual([r.gaps, r.findings, r.touched], [[], [], []]);
});

// ---------- juge (fausse commande claude) ----------
const PATH = process.env.PATH;
/** Installe un `claude` factice : journalise ses entrées, rend `body`. */
function fakeClaude(body) {
  writeFileSync(join(dir, "claude"), `#!/usr/bin/env node
const fs = require("fs");
fs.appendFileSync(${JSON.stringify(join(dir, "log"))}, JSON.stringify({ argv: process.argv.slice(2),
  nested: "CLAUDECODE" in process.env, input: JSON.parse(fs.readFileSync(0, "utf8")) }) + "\\n");
${body}`);
  chmodSync(join(dir, "claude"), 0o755);
  rmSync(join(dir, "log"), { force: true });
}
const calls = () => { try { return readFileSync(join(dir, "log"), "utf8").trim().split("\n").map((l) => JSON.parse(l)); } catch { return []; } };
const reply = (o) => `console.log(JSON.stringify(${JSON.stringify({ type: "result", total_cost_usd: 0.01, ...o })}));`;
const G = (key) => ({ key, id: "permission", title: "Demande", contexts: [{ label: "Desktop", before: Buffer.from("a"), after: Buffer.from(key), regions: [{ x: 1, y: 2, w: 3, h: 4 }] }] });
const VERDICT = { changement: "Rien.", findings: [] };
try {
  process.env.PATH = `${dir}:${PATH}`;
  process.env.CLAUDECODE = "1";
  await test("juge : avant/après étiquetés, intention, session parente non héritée", async () => {
    fakeClaude(reply({ structured_output: VERDICT, modelUsage: { "claude-opus-x": {} } }));
    const r = await judge([G("a")], { intent: "- fix: bouton" });
    assert.deepEqual([r.verdicts.get("a"), r.failed.size, r.model], [VERDICT, 0, "claude-opus-x"]);
    const [c] = calls();
    const said = c.input.message.content.filter((p) => p.type === "text").map((p) => p.text).join("\n");
    assert.match(said, /fix: bouton/); assert.match(said, /A, AVANT[\s\S]*A, APRÈS/); assert.match(said, /x=1 y=2 l=3 h=4/);
    assert.equal(c.input.message.content.filter((p) => p.type === "image").length, 2);
    assert.equal(c.nested, false);
    assert.equal(c.argv[c.argv.indexOf("--tools") + 1], "");
  });
  await test("juge : verdict relu du cache sur mêmes images, redemandé sinon", async () => {
    fakeClaude(reply({ structured_output: VERDICT }));
    const cacheDir = join(dir, "cache");
    await judge([G("a")], { cacheDir });
    const r = await judge([G("a"), G("b")], { cacheDir });
    assert.deepEqual([r.cached, r.calls, calls().length], [1, 1, 2]);
  });
  await test("juge : plafond d'appels → écrans restants signalés", async () => {
    fakeClaude(reply({ structured_output: VERDICT }));
    const r = await judge([G("a"), G("b"), G("c")], { maxCalls: 2 });
    assert.equal(calls().length, 2);
    assert.match(r.failed.get("c"), /plafond/);
  });
  await test("juge : le plafond compte les appels réels, relances comprises", async () => {
    fakeClaude(reply({ is_error: true, result: "schema mismatch" }));
    const r = await judge([G("a"), G("b"), G("c")], { maxCalls: 3 });
    assert.deepEqual([calls().length, r.calls, r.failed.size], [3, 3, 3]);
  });
  await test("juge : réponse invalide retentée une fois puis en échec", async () => {
    fakeClaude(reply({ is_error: true, result: "schema mismatch" }));
    const r = await judge([G("a")]);
    assert.equal(calls().length, 2);
    assert.match(r.failed.get("a"), /schema mismatch/);
  });
  await test("juge : quota épuisé → arrêt immédiat, tout est non jugé", async () => {
    fakeClaude(reply({ is_error: true, result: "Claude usage limit reached" }));
    const r = await judge([G("a"), G("b"), G("c")], { parallel: 1 });
    assert.equal(calls().length, 1);
    assert.equal(r.failed.size, 3);
  });
  await test("juge : claude absent du PATH → indisponible, pas de faux vert", async () => {
    process.env.PATH = join(dir, "vide");
    const r = await judge([G("a")]);
    assert.match(r.failed.get("a"), /introuvable/);
  });
} finally {
  process.env.PATH = PATH;
  rmSync(dir, { recursive: true, force: true });
}

// ---------- rapport ----------
await test("rapport : md et html, texte de page échappé", () => {
  const f = { ...one({}, { titre: "<b>T</b>" }), file: "a.png", crop: "crops/x.png", crop_before: null };
  const r = { verdict: "echec", base: "a".repeat(40), head: "b".repeat(40), dirty: true, generated_at: "2026", gaps: [{ capture: "k", reason: "plafond" }],
    added: ["neuf"],
    stats: { captured: 3, changed: 1, added: 0, judged: 1, covered: 0 }, judge: { model: "m", calls: 1, cached: 0, cost_usd: 0.05 },
    findings: [f], screens: [{ title: "Demande", contexts: ["desktop-light"], links: [{ label: "l", file: "a.png" }], change: "a | b" }] };
  const md = markdown(r);
  assert.match(md, /## À corriger[\s\S]*#perm > button\.primary/); assert.match(md, /## Non couvert[\s\S]*plafond/); assert.match(md, /a \\\| b/); assert.match(md, /## Nouveaux écrans[\s\S]*neuf/);
  assert.match(markdown({ ...r, findings: [{ ...f, blocking: false, origin: "indetermine" }] }), /## À vérifier[\s\S]*origine indéterminée/);
  const audit = markdown({ ...r, base: null, findings: [{ ...f, blocking: false, origin: "audit" }] });
  assert.match(audit, /# Audit visuel : 1 constat[\s\S]*## Bloquants et majeurs/); assert.ok(!audit.includes("Changements vus"));
  const h = html({ ...r, before: [], views: { [f.capture]: { w: 1440, h: 900 } } });
  assert.ok(!h.includes("<b>T</b>") && h.includes("&lt;b&gt;T&lt;/b&gt;"));
});

// ---------- ligne de commande ----------
const cli = (...a) => spawnSync("node", [fileURLToPath(new URL("./visual-check.mjs", import.meta.url)), ...a], { encoding: "utf8" });
await test("option invalide : refusée avant toute capture, sortie 3", () => {
  for (const a of [["--jobs", "abc"], ["--jobs", "0"], ["--max-calls", "-1"], ["--themes", "sepia"], ["--ouate"], ["--base"]]) {
    const r = cli(...a);
    assert.equal(r.status, 3, a.join(" "));
    assert.match(r.stderr, new RegExp(a[0]));
  }
});
await test("build plus vieux que les sources : repéré", () => {
  const at = (f, s) => { const p = join(tmp, f); mkdirSync(dirname(p), { recursive: true }); writeFileSync(p, ""); utimesSync(p, s, s); };
  const tmp = mkdtempSync(join(tmpdir(), "vc-dist-"));
  try {
    at("index.html", 100); at("src/a.ts", 100); at("src/x/b.css", 100); at("public/f.svg", 100); at("dist/index.html", 200);
    assert.equal(staleBuild(tmp), null);
    at("src/x/b.css", 300);
    assert.equal(staleBuild(tmp), join("src", "x", "b.css"));
  } finally { rmSync(tmp, { recursive: true, force: true }); }
});

console.log(`${n} tests ✓`);
