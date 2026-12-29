// Contrôle visuel automatisé du client : capture les écrans clés avant et
// après une modification, isole ce qui a changé, fait juger ces écrans par
// un modèle multimodal et rend des findings localisés.
//
//   npm run visual-check -- [options]        (build + contrôle)
//
//   Par défaut : HEAD (arbre de travail compris) contre sa merge-base avec
//   origin/next_release, sur les écrans marqués `key` de gallery/screens.mjs.
//
//   --base REF         autre référence de comparaison
//   --audit            pas de comparaison : juge chaque écran en entier
//   --only a,b         ne garde que les écrans dont l'id contient a ou b
//   --full             tous les écrans de la galerie, pas seulement les clés
//   --scenarios a,b    défaut real,old     --views a,b    défaut desktop,narrow,android
//   --themes a,b       défaut dark,light   --agents a,b   défaut claude
//   --judge claude|none   none : diff et contrôles DOM seuls (aucun envoi)
//   --model M          opus (défaut) · sonnet · haiku · id complet
//   --max-calls N      plafond d'appels au juge (défaut 24)
//   --intent "…"       intention à confronter (défaut : messages des commits)
//   --no-cache         refait la base et redemande les verdicts
//   --jobs N           pages en parallèle (défaut 6)
//   --out DIR          défaut ../visual-check
//
// Sortie : findings.json, report.md, report.html, after/, before/, crops/.
// Code : 0 rien d'introduit de grave · 1 défaut bloquant ou majeur introduit
//        2 incomplet (capture en échec, juge indisponible, plafond atteint)
//        3 usage ou panne du contrôle lui-même
//
// Les captures viennent du mock (données fictives) ; le juge les envoie à
// Anthropic via la CLI `claude` de la machine et consomme son quota.
// Format, calibration et suite prévue en CI : docs/visual-check.md.
import { existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { AGENT_LABELS, CLIENT, VIEW } from "./gallery/contexts.mjs";
import { cellFile, listCells } from "./gallery/capture.mjs";
import { CACHE, baseDist, captureTo, prune, resolveRange, screensAt, shotsDir, staleBuild } from "./visual/baseline.mjs";
import { cropPng } from "./visual/diff.mjs";
import { EXIT, verdict } from "./visual/findings.mjs";
import { analyse } from "./visual/pipeline.mjs";
import { html, markdown } from "./visual/report.mjs";

const FLAGS = ["audit", "full", "no-cache"];
const VALUES = {
  base: "origin/next_release", only: "", scenarios: "real,old", views: "desktop,narrow,android",
  themes: "dark,light", agents: "claude", judge: "claude", model: "opus", "max-calls": "24",
  intent: "", jobs: "6", out: "../visual-check", lang: "fr",
};

function parseArgs(argv) {
  const o = { ...VALUES };
  for (let i = 0; i < argv.length; i++) {
    const k = argv[i].replace(/^--/, "");
    if (FLAGS.includes(k)) o[k] = true;
    else if (k in VALUES && argv[i + 1] !== undefined) o[k] = argv[++i];
    else throw new Error(`option inconnue ou sans valeur : ${argv[i]}`);
  }
  for (const [k, min] of [["jobs", 1], ["max-calls", 0]]) {
    if (!/^\d+$/.test(o[k]) || +o[k] < min) throw new Error(`--${k} : entier ≥ ${min} attendu, reçu « ${o[k]} »`);
    o[k] = +o[k];
  }
  for (const k of ["only", "scenarios", "views", "themes", "agents"])
    o[k] = o[k].split(",").map((s) => s.trim()).filter(Boolean);
  for (const [k, ok] of [["views", Object.keys(VIEW)], ["themes", ["dark", "light"]], ["agents", Object.keys(AGENT_LABELS)], ["scenarios", ["real", "demo", "old"]]])
    for (const v of o[k]) if (!ok.includes(v)) throw new Error(`--${k} : « ${v} » inconnu (${ok.join(", ")})`);
  if (!["claude", "none"].includes(o.judge)) throw new Error("--judge : claude ou none");
  return o;
}

const log = (s) => console.log(s);
const screens = (n) => `${n} écran${n > 1 ? "s" : ""}`;

async function main() {
  const o = parseArgs(process.argv.slice(2));
  const out = resolve(CLIENT, o.out);
  if (!existsSync(join(CLIENT, "dist/index.html"))) throw new Error("dist/ absent — lancer `npm run visual-check` ou `npm run build`");
  const stale = staleBuild(CLIENT);
  if (stale) throw new Error(`dist/ plus ancien que ${stale} — lancer \`npm run visual-check\`, qui reconstruit`);
  const cells = listCells({ ...o, key: !o.full });
  if (!cells.length) throw new Error("aucun écran ne correspond aux filtres");
  const compare = !o.audit;
  const range = compare ? resolveRange(o.base) : { ...resolveRange("HEAD"), base: null };

  // Ne vide que ce que l'outil produit : --out peut viser un dossier existant.
  for (const f of ["after", "before", "crops", "findings.json", "report.md", "report.html"])
    rmSync(join(out, f), { recursive: true, force: true });
  mkdirSync(join(out, "crops"), { recursive: true });

  // 1. Captures. La base d'abord : elle est en cache dès la deuxième fois.
  let baseDir = null, baseFailed = null;
  if (compare) {
    baseDir = shotsDir(range.base, o.lang);
    if (o["no-cache"]) rmSync(baseDir, { recursive: true, force: true });
    const dist = baseDist(range.base, log);
    log(`base ${range.base.slice(0, 8)} : ${screens(cells.length)}`);
    baseFailed = await captureTo(baseDir, cells, { dist, lang: o.lang, jobs: o.jobs, reuse: true, log });
  }
  log(`HEAD ${range.head.slice(0, 8)}${range.dirty ? " + modifications locales" : ""} : ${screens(cells.length)}`);
  const afterDir = join(out, "after");
  const headFailed = await captureTo(afterDir, cells, { lang: o.lang, jobs: o.jobs, log });

  // 2. Diff, contrôles DOM, juge.
  const intent = [o.intent ? `- ${o.intent}` : range.intent, range.dirty && "- (modifications locales non commitées)"]
    .filter(Boolean).join("\n");
  const { captured, touched, groups, coveredBy, judged, added, gaps, ...found } = await analyse({
    cells, beforeDir: baseDir, afterDir, baseFailed, afterFailed: headFailed,
    known: compare ? screensAt(range.base) : null,
    judging: o.judge === "none" ? null : {
      model: o.model, intent, maxCalls: o["max-calls"],
      cacheDir: o["no-cache"] ? null : join(CACHE, "verdicts"),
      onDone: (g, how) => log(`  juge ${g.key} : ${how}`),
    },
  });
  prune(join(CACHE, "verdicts"), 400);

  // 3. Recadrages et rapport.
  for (const t of touched) if (t.before) {
    const f = join(out, "before", cellFile(t.cell, "png"));
    mkdirSync(dirname(f), { recursive: true });
    writeFileSync(f, t.before);
  }
  const byKey = new Map(touched.map((t) => [t.key, t]));
  const findings = found.findings.map((f) => {
    const t = byKey.get(f.capture);
    const r = { ...f, file: cellFile(t.cell, "png"), crop: null, crop_before: null };
    if (f.box) {
      const img = Object.fromEntries(Object.entries(f.box).map(([k, v]) => [k, v * t.dpr]));
      for (const [side, name] of [["after", "crop"], ["before", "crop_before"]]) {
        if (!t[side]) continue;
        r[name] = `crops/${f.id}${side === "before" ? "-avant" : ""}.png`;
        writeFileSync(join(out, r[name]), cropPng(t[side], img, 48 * t.dpr));
      }
    }
    return r;
  });
  const result = {
    schema: 1, generated_at: new Date().toISOString(), verdict: verdict(findings, gaps),
    base: range.base, head: range.head, dirty: range.dirty,
    stats: { captured, changed: touched.filter((t) => t.changed).length, added: added.length,
      judged: judged?.verdicts.size ?? 0, covered: judged ? coveredBy.size : 0 },
    judge: o.judge === "none" ? null : { model: judged?.model ?? o.model, calls: judged?.calls ?? 0,
      cached: judged?.cached ?? 0, cost_usd: Math.round((judged?.cost ?? 0) * 1e4) / 1e4 },
    gaps, added, findings,
    screens: groups.map((g) => ({ screen: g.key, title: g.title,
      contexts: g.contexts.map((c) => `${c.cell.view}-${c.cell.theme}`),
      links: g.contexts.map((c) => ({ label: `${c.cell.view}-${c.cell.theme}`, file: cellFile(c.cell, "png") })),
      change: judged?.verdicts.get(g.key)?.changement ?? "" })),
  };
  writeFileSync(join(out, "findings.json"), JSON.stringify(result, null, 1));
  writeFileSync(join(out, "report.md"), markdown(result));
  writeFileSync(join(out, "report.html"), html({ ...result,
    before: touched.filter((t) => t.before).map((t) => t.key),
    views: Object.fromEntries(touched.map((t) => [t.key, { w: VIEW[t.cell.view].w, h: VIEW[t.cell.view].h }])) }));

  const count = (s) => findings.filter((f) => f.severity === s).length;
  const n = findings.filter((f) => f.blocking).length;
  log(compare
    ? `\n${result.verdict.toUpperCase()} — ${n} à corriger, ${findings.filter((f) => !f.blocking && f.origin !== "preexistant").length} à vérifier, ${gaps.length} non couvert${gaps.length > 1 ? "s" : ""}`
    : `\nAUDIT — ${count("bloquant")} bloquant(s), ${count("majeur")} majeur(s), ${count("mineur")} mineur(s), ${gaps.length} non couvert(s)`);
  for (const f of findings.filter((x) => (compare ? x.blocking : x.severity !== "mineur"))) log(`  [${f.severity} · ${f.category}] ${f.title} — ${f.capture}`);
  log(`Rapport : ${join(out, "report.md")} · ${join(out, "report.html")}`);
  return EXIT[result.verdict];
}

main().then((code) => process.exit(code), (e) => {
  console.error(`visual-check : ${e.message}`);
  process.exit(3);
});
