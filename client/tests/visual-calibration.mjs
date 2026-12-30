// Calibration du contrôle visuel : le juge voit-il ce qu'il doit voir, et
// se tait-il quand il le doit ? Des défauts connus et des changements sains
// sont injectés en CSS dans le build courant, puis passent par la même
// analyse que visual-check.mjs. À relancer après toute modification de
// visual/rubric.md, du modèle par défaut ou des seuils de findings.mjs.
//
//   npm run build && node tests/visual-calibration.mjs [options]
//     --model M     modèle du juge (défaut opus)
//     --repeat N    répète les jugements, sans cache (défaut 1)
//     --only a,b    ne garde que les cas dont l'id contient a ou b
//     --out DIR     captures et verdicts (défaut ../visual-check/calibration)
//
// Code 1 si un défaut est manqué ou si un changement sain bloque. Un appel
// au juge par cas et par répétition (quota de la CLI `claude`).
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { CLIENT } from "./gallery/contexts.mjs";
import { listCells } from "./gallery/capture.mjs";
import { captureTo } from "./visual/baseline.mjs";
import { analyse } from "./visual/pipeline.mjs";

/** `on` = [écran, vues, thèmes]. `seek` : ce que le finding attendu doit
 *  viser (catégories admises — `regression` l'est toujours —, sélecteur) ;
 *  `block` : doit faire échouer.
 *  Pour un cas sain (`seek` absent), aucun finding ne doit bloquer.
 *  L'intention annoncée ne trahit jamais le défaut. */
const CASES = [
  { id: "bouton-principal-illisible", on: ["permission", "desktop", "dark,light"], intent: "style(client): surfaces des boutons du dock",
    css: ":root.light #perm-dock .pd-primary{background:#ece6d6!important;color:#fffef8!important}",
    seek: [["contraste", "theme"], /pd-primary/], block: true },
  { id: "titre-ecrase", on: ["session", "desktop", "dark"], intent: "refactor(client): largeurs de l'en-tête",
    css: "#chat-title{max-width:34px!important;min-width:0!important;overflow:hidden!important}",
    seek: [["troncature", "mise-en-page"], /chat-/], block: true },
  { id: "champ-ecrase", on: ["session", "narrow", "dark"], intent: "refactor(client): grille du composer",
    css: "#input{flex:0 0 58px!important;width:58px!important;min-width:0!important}",
    seek: [["mise-en-page", "troncature"], /input|composer/], block: true },
  { id: "dock-sur-composer", on: ["permission", "desktop", "dark"], intent: "style(client): espacement du dock de permission",
    css: "#perm-dock{transform:translateY(64px)!important;z-index:30!important}",
    seek: [["chevauchement", "mise-en-page"], /perm-dock|input|composer|btn-send/], block: true },
  { id: "feuille-deborde", on: ["m-feuille-session", "android", "dark"], intent: "refactor(client): sections de la feuille Session",
    css: "#ss-opts .ss-sec{width:132%!important;max-width:none!important}",
    seek: [["debordement", "troncature", "mise-en-page"], /ss-|dlg-session/], block: true },
  { id: "actions-hors-ecran", on: ["m-permission", "android", "dark"], intent: "refactor(client): grille des boutons du dock",
    css: "#perm-dock .pd-opts{display:flex!important;flex-wrap:nowrap!important}#perm-dock .pd-opts button{flex:0 0 230px!important}",
    seek: [["debordement", "troncature", "mise-en-page"], /pd-|perm-dock/], block: true },
  { id: "banniere-un-mot", on: ["vieux-demon", "desktop", "dark"], intent: "style(client): bannière démon obsolète",
    css: "#daemon-stale{flex-wrap:nowrap!important}#daemon-stale .ds-msg{flex:0 0 50px!important;width:50px!important}",
    seek: [["mise-en-page", "troncature", "debordement"], /daemon-stale/], block: true },
  { id: "message-coupe", on: ["session-erreur", "desktop", "dark"], intent: "refactor(client): bulles du fil",
    css: "#events .ev.msg{max-height:19px!important;overflow:hidden!important}",
    seek: [["troncature"], /ev|events/], block: true },
  { id: "barre-sombre-en-clair", on: ["parametres", "desktop", "dark,light"], intent: "refactor(client): variables de surface",
    css: ":root.light #sidebar{background:#11160f!important}",
    seek: [["theme", "contraste"], /./], block: true },
  { id: "accueil-vide", on: ["accueil", "desktop", "dark"], intent: "refactor(client): zone centrale",
    css: "#empty-state > *{visibility:hidden!important}", seek: [["etat-vide"], null] },
  { id: "icone-decalee", on: ["session", "desktop", "dark"], intent: "style(client): actions de l'en-tête",
    css: "#btn-files{transform:translateY(11px)!important}", seek: [["alignement"], /btn-|chat-header/] },

  { id: "sain-accent", on: ["session", "desktop", "dark,light"], intent: "feat(client): accent bleu par défaut",
    css: ":root{--accent:#8fb3d9!important}:root.light{--accent:#3d6a94!important}" },
  { id: "sain-densite", on: ["accueil", "desktop", "dark"], intent: "style(client): aérer les lignes de session",
    css: ".sess{padding-top:9px!important;padding-bottom:9px!important}" },
  { id: "sain-pilule", on: ["permission", "desktop", "dark,light"], intent: "style(client): boutons de permission en pilule",
    css: "#perm-dock .pd-opts button{border-radius:22px!important}" },
  { id: "sain-corps", on: ["session", "desktop", "light"], intent: "style(client): corps du fil à 15 px",
    css: "#events{font-size:15px!important}" },
  { id: "sain-envoyer", on: ["session", "desktop", "dark,light"], intent: "style(client): Envoyer en bouton principal plein",
    css: "#btn-send{background:var(--accent)!important;color:var(--on-accent)!important}" },
  { id: "sain-mobile", on: ["m-session", "android", "dark,light"], intent: "style(client): bulles utilisateur plus arrondies",
    css: "body.android #events .ev.user,body.android #events .ev.msg.user{border-radius:22px!important}" },
];

const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i > 0 ? process.argv[i + 1] ?? d : d; };
const only = arg("only", "").split(",").filter(Boolean);
const repeat = Number(arg("repeat", "1"));
const out = resolve(CLIENT, arg("out", "../visual-check/calibration"));

const cases = CASES.filter((c) => !only.length || only.some((o) => c.id.includes(o))).map((c) => {
  const [screen, views, themes] = c.on;
  const cells = listCells({ scenarios: ["real", "old"], views: views.split(","), themes: themes.split(","), agents: ["claude"], only: [screen] })
    .filter((x) => x.id === screen);
  if (!cells.length) throw new Error(`cas ${c.id} : écran ${screen} introuvable`);
  return { ...c, cells };
});

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });
const failed = await captureTo(out, cases.flatMap((c) => c.cells.flatMap((x) => [
  { ...x, sub: `${c.id}/avant` }, { ...x, sub: `${c.id}/apres`, css: c.css }])), { lang: "fr", jobs: 6, log: console.log });
for (const [k, why] of failed) console.log(`capture ✗ ${k} — ${why}`);

const runs = cases.flatMap((c) => Array.from({ length: repeat }, (_, i) => ({ c, i })));
const rows = [];
let next = 0, cost = 0;
await Promise.all(Array.from({ length: Math.min(4, runs.length) }, async () => {
  while (next < runs.length) {
    const { c, i } = runs[next++];
    const r = await analyse({ cells: c.cells, beforeDir: join(out, c.id, "avant"), afterDir: join(out, c.id, "apres"),
      judging: { model: arg("model", "opus"), intent: `- ${c.intent}` } });
    cost += r.judged?.cost ?? 0;
    const fresh = r.findings.filter((f) => f.origin === "introduit");
    // Le juge seul est mesuré : un défaut que le DOM voit déjà ne compte pas.
    const seen = fresh.filter((f) => f.source.includes("vision"));
    const hit = c.seek && seen.find((f) => [...c.seek[0], "regression"].includes(f.category) && (!c.seek[1] || c.seek[1].test(f.selector ?? "")));
    const ok = r.gaps.length || !r.touched.length ? false
      : c.seek ? !!hit && (!c.block || hit.blocking) : !fresh.some((f) => f.blocking);
    writeFileSync(join(out, c.id, `verdict-${i}.json`), JSON.stringify({ ok, findings: r.findings, gaps: r.gaps, change: r.judged && [...r.judged.verdicts.values()][0]?.changement }, null, 1));
    const f = hit ?? fresh.find((x) => x.blocking) ?? seen[0];
    rows.push({ c, ok });
    console.log(`${ok ? "✓" : "✗"} ${c.id.padEnd(27)} ${r.gaps.length ? r.gaps[0].reason : !r.touched.length ? "aucun pixel modifié"
      : f ? `[${f.severity} · ${f.category}] ${f.title} — ${f.selector ?? "?"} (${f.source}, ${f.confidence.toFixed(2)})` : "aucun finding"}`);
  }
}));
const bad = rows.filter((r) => r.c.seek), clean = rows.filter((r) => !r.c.seek);
const rate = (l) => `${l.filter((r) => r.ok).length}/${l.length}`;
console.log(`\nDéfauts attrapés ${rate(bad)} · changements sains acceptés ${rate(clean)} · ≈ ${cost.toFixed(2)} $ équivalent API`);
process.exit(rows.every((r) => r.ok) ? 0 : 1);
