// Smoke DOM — arborescence de groupes (chemins "a/b") : rendu imbriqué,
// collapse par chemin, filtre, menu ctx (sous-groupe), drag&drop session
// et groupe (valide + refusé), rename/dissolve en sous-arbre.
// Usage : node tests/grptree-smoke.mjs   (après npm run build)
import puppeteer from "puppeteer-core";
import { readFileSync } from "node:fs";
import { startVitePreview } from "./lib/vite-preview.mjs";

const EXE = process.env.CHROME_BIN ?? "/usr/bin/chromium";
// Clé conn réelle des sessions mock + conn bound (host "pi5.local" tapé
// dans le formulaire, sans user@ — c-user porte le user séparément).
const CK = "ssh:pi5.local:22";
const { base } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: EXE, headless: true, args: ["--no-sandbox"] });
const mock = readFileSync("tests/tauri-mock.js", "utf8");
// Patch du mock : pré-seede des chemins hiérarchiques dans list_sessions
// (le mock répond group:"Serveur pi" en dur) et laisse passer les
// mutations set_session_group (applyAssign du vrai code).
const patch = `(() => {
  const inv = window.__TAURI_INTERNALS__.invoke;
  const CK = "ssh:pi5.local:22";
  const MAP = { s1: "Prod/Web", s4: "Prod", s3: "Serveur pi/Sub" };
  // Arbres spawned_by de la section J (cascade de déplacement) :
  // t1→t2→t3 avec t4 égaré hors sous-arbre, c1↔c2 cycle, p9→f9 pour
  // le rollback RPC (window.__FAIL pilote les rejets).
  const BY = { t2: "t1", t3: "t2", t4: "t1", c1: "c2", c2: "c1", f9: "p9" };
  const EXTRA = [
    { id: "t1", title: "Cascade root", group: "CasA" },
    { id: "t2", title: "Cascade child", group: "CasA/tests" },
    { id: "t3", title: "Cascade grandchild", group: "CasA" },
    { id: "t4", title: "Cascade stray", group: "Elsewhere" },
    { id: "c1", title: "Cascade cy-one", group: "Cyc" },
    { id: "c2", title: "Cascade cy-two", group: "Cyc" },
    { id: "p9", title: "Cascade fail parent", group: "FailA" },
    { id: "f9", title: "Cascade fail child", group: "Elsewhere2" },
  ].map((e) => ({ conn: CK, agent: "mock", created_at: "2026-10-20T10:00:00Z",
    state: "idle", ...e }));
  window.__FAIL = new Set();
  window.__TAURI_INTERNALS__.invoke = (cmd, args) => {
    if (cmd === "call" && args?.method === "set_session_group") {
      const sid = args.params?.session ?? args.session;
      if (window.__FAIL.has(sid)) return Promise.reject(new Error("rpc fail"));
      MAP[sid] = (args.params ?? args).group;
    }
    return inv(cmd, args).then((r) =>
      cmd === "call" && args?.method === "list_sessions" && Array.isArray(r)
        ? [
            ...r.map((s) => {
              const o = { ...s };
              if (s.id in MAP) o.group = MAP[s.id] || undefined;
              if (s.id in BY) o.spawned_by = BY[s.id];
              return o;
            }),
            ...EXTRA.map((e) => ({
              ...e,
              group: e.id in MAP ? MAP[e.id] || undefined : e.group,
              spawned_by: BY[e.id],
            })),
          ]
        : r);
  };
})();`;

let fails = 0;
const ok = (c, n) => { console.log((c ? "  PASS " : "  FAIL ") + n); if (!c) fails++; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const p = await b.newPage();
await p.setViewport({ width: 1280, height: 860 });
await p.evaluateOnNewDocument(mock);
await p.evaluateOnNewDocument(patch);
await p.goto(`${base}/#desktop`, { waitUntil: "domcontentloaded" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
// Groupe vide imbriqué stocké : "Vide/Nested" → "Vide" rendu implicitement.
await p.evaluate((k) => localStorage.setItem(`ac-groups:${k}`, JSON.stringify(["Vide/Nested", "CasB", "Cyc2", "FailB"])), CK);
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.type("#c-host", "pi5.local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(900);

// helpers page
const hdr = (path) => p.evaluate((x) => {
  const n = document.querySelector(`.grp-name[title="${CSS.escape(x)}"]`);
  return n ? n.closest(".grp-sub") !== null : false;
}, path);
const hdrHidden = (path) => p.evaluate((x) => {
  const n = document.querySelector(`.grp-name[title="${CSS.escape(x)}"]`);
  const el = n?.closest(".grp-sub");
  return el ? getComputedStyle(el).display === "none" : null;
}, path);
// Lignes de l'arbre uniquement : la section « À traiter » (#437)
// duplique en tête les sessions inference — un .sess n'appartient à
// l'arbre que s'il suit un header .grp-conn (prédicat inline : les
// evaluate sont sérialisés, pas de closure possible).
const rowVisible = (txt) => p.evaluate((t) => {
  const el = [...document.querySelectorAll(".sess")]
    .filter((s) => { for (let n = s.previousElementSibling; n; n = n.previousElementSibling)
      if (n.classList.contains("grp-conn")) return true; return false; })
    .find((s) => s.textContent.includes(t));
  return el ? getComputedStyle(el).display !== "none" : null;
}, txt);
const rowIndent = (txt) => p.evaluate((t) => {
  const el = [...document.querySelectorAll(".sess")]
    .filter((s) => { for (let n = s.previousElementSibling; n; n = n.previousElementSibling)
      if (n.classList.contains("grp-conn")) return true; return false; })
    .find((s) => s.textContent.includes(t));
  return el ? parseInt(el.style.marginLeft || "0", 10) : null;
}, txt);
const padLeft = (path) => p.evaluate((x) => {
  const n = document.querySelector(`.grp-name[title="${CSS.escape(x)}"]`);
  const el = n?.closest(".grp-sub");
  return el ? parseInt(getComputedStyle(el).paddingLeft, 10) : null;
}, path);
const clickHdr = (path) => p.evaluate((x) => {
  document.querySelector(`.grp-name[title="${CSS.escape(x)}"]`)?.closest(".grp-sub")?.click();
}, path);
const rclkHdr = (path) => p.evaluate((x) => {
  document.querySelector(`.grp-name[title="${CSS.escape(x)}"]`)?.closest(".grp-sub")
    ?.dispatchEvent(new MouseEvent("contextmenu", { clientX: 200, clientY: 300, bubbles: true, cancelable: true }));
}, path);
const drop = (payload, targetPath) => p.evaluate(({ d, tp }) => {
  const dt = new DataTransfer();
  dt.setData("application/x-ac-session", JSON.stringify(d));
  const sel = tp === null ? ".grp-head"
    : `.grp-name[title="${CSS.escape(tp)}"]`;
  const t = tp === null
    ? [...document.querySelectorAll(".grp-head")].find((h) => h.textContent.includes("local"))
    : document.querySelector(sel)?.closest(".grp-sub");
  t?.dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
}, { d: payload, tp: targetPath });
const stored = () => p.evaluate((k) => JSON.parse(localStorage.getItem(`ac-groups:${k}`) ?? "[]"), CK);
const lsGet = (k) => p.evaluate((x) => localStorage.getItem(x), k);
// Fenêtre de tokens de l'arbre agents : "G:<chemin>" par header de
// groupe, "S:<id>@<indent>" par ligne session, dans l'ordre du DOM
// (rendu préfixe : header → sous-groupes → sessions membres). Les
// lignes « À traiter » précèdent le header connexion : ignorées.
const treeToks = () => p.evaluate(() => {
  const ch = document.querySelector(".grp-head.grp-conn");
  if (!ch?.parentElement) return [];
  const out = [];
  for (const el of ch.parentElement.children) {
    if (el.classList.contains("grp-sub")) {
      const n = el.querySelector(".grp-name");
      if (n?.title) out.push("G:" + n.title);
    } else if (el.classList.contains("sess") && el.dataset.sid) {
      out.push("S:" + el.dataset.sid + "@" + (parseInt(el.style.marginLeft || "0", 10) || 0));
    }
  }
  return out;
});
const winAt = (toks, label, n = 8) => {
  const i = toks.indexOf(label);
  return i < 0 ? [] : toks.slice(i, i + n);
};

// ---------- A. Rendu initial ----------
ok(await hdr("Prod"), "A1 header Prod (racine)");
ok(await hdr("Prod/Web"), "A2 header Prod/Web (imbriqué)");
ok(await hdr("Vide") && await hdr("Vide/Nested"), "A3 ancêtre implicite Vide + Vide/Nested (stocké)");
ok(await hdr("Serveur pi") && await hdr("Serveur pi/Sub"), "A4 legacy plat + sous-groupe mélangés");
ok((await padLeft("Prod")) === 18, "A5 indent Prod = 18px");
ok((await padLeft("Prod/Web")) === 32, "A6 indent Prod/Web = 32px");
ok((await rowIndent("Refactor")) === 28, "A7 session gDepth2 → 28px");
ok((await rowIndent("Reduce context")) === 14, "A8 session gDepth1 → 14px");

// ---------- B. Collapse ----------
await clickHdr("Prod"); await sleep(400);
ok((await lsGet(`ac-grp-${CK}::Prod`)) === "1", "B1 clé collapse par chemin complet");
ok(await hdrHidden("Prod/Web") === true, "B2 header enfant masqué sous parent plié");
ok(await rowVisible("Refactor") === false && await rowVisible("Reduce context") === false, "B3 sessions du sous-arbre masquées");
ok(await hdrHidden("Serveur pi") === false, "B4 arbre voisin intact");
await clickHdr("Prod"); await sleep(400);
ok(await hdrHidden("Prod/Web") === false, "B5 repli/dépli restaure");

// ---------- C. Filtre ----------
await p.type("#sess-filter-input", "web"); await sleep(300);
ok(await hdr("Prod") && await hdr("Prod/Web") && !(await hdr("Infra")), "C1 filtre 'web' → chaîne ancêtres");
ok((await p.evaluate(() => document.querySelectorAll(".sess:not([style*='none'])").length)) === 1, "C2 seule la session matchée visible");
await p.evaluate(() => { const i = document.querySelector("#sess-filter-input"); i.value = ""; i.dispatchEvent(new Event("input")); });
await sleep(300);

// ---------- D. Menu ctx : Nouveau sous-groupe ----------
await rclkHdr("Prod"); await sleep(300);
const btns = await p.evaluate(() => [...document.querySelectorAll("#sctx button")].map((b) => b.textContent));
ok(btns.some((x) => /sub-group/i.test(x)), "D1 entrée « New sub-group » présente");
ok(btns.length === 5, "D2 menu = 5 entrées (sess, sub-group, rename, dissolve, dissolve+del)");
await p.evaluate(() => [...document.querySelectorAll("#sctx button")].find((b) => /sub-group/i.test(b.textContent))?.click());
await sleep(400);
ok((await p.evaluate(() => document.querySelector("#g-name")?.value)) === "Prod/", "D3 dlg prérempli « Prod/ »");
await p.type("#g-name", "API");
await p.evaluate(() => document.querySelector("#g-ok")?.click());
await sleep(500);
ok(await hdr("Prod/API"), "D4 sous-groupe Prod/API créé");
ok((await stored()).includes("Prod/API") && (await stored()).includes("Prod"), "D5 chemins stockés (ancêtre présent)");

// ---------- E. Drag groupe → autre groupe ----------
await drop({ kind: "group", path: "Prod/Web", conn: CK }, "Vide");
await sleep(700);
ok(await hdr("Vide/Web") && !(await hdr("Prod/Web")), "E1 Prod/Web déplacé sous Vide");
ok(await rowVisible("Refactor"), "E2 session du sous-arbre suit le déplacement");
ok((await stored()).includes("Vide/Web") && !(await stored()).includes("Prod/Web"), "E3 chemins stockés remappés");
// Cascade spawned_by : s2 (sous-session de s1) est restée dans
// "Serveur pi", hors du sous-arbre de groupe déplacé — elle suit
// quand même son parent dans Vide/Web, nichée sous lui.
const toksE = await treeToks();
ok(winAt(toksE, "G:Vide/Web", 5).join("|") === "G:Vide/Web|S:s1@28|S:s2@42",
  `E4 cascade groupe : sous-session hors sous-arbre suit son parent (${winAt(toksE, "G:Vide/Web", 5).join("|")})`);

// ---------- F. Drag groupe → refusé dans son sous-arbre ----------
await drop({ kind: "group", path: "Prod", conn: CK }, "Prod/API");
await sleep(500);
ok(await hdr("Prod") && await hdr("Prod/API"), "F1 drop dans son propre sous-arbre refusé");
ok(!(await stored()).includes("Prod/API/Prod"), "F2 aucun chemin absurde créé");

// ---------- G. Drag session → sous-groupe + dégroupage ----------
await drop({ kind: "session", id: "s2", conn: CK }, "Vide/Web");
await sleep(700);
// s2 spawned_by s1 : la sous-session niche sous son parent (même groupe)
// → 28px de groupe + 14px de nesting = 42px.
ok((await rowIndent("Fix login")) === 42, "G1 session déposée dans sous-groupe, nichée (42px)");
await drop({ kind: "session", id: "s2", conn: CK }, null);
await sleep(700);
ok((await rowIndent("Fix login")) === 0, "G2 session déposée à la racine (dégroupée)");

// ---------- H. Rename propage le préfixe ----------
await rclkHdr("Prod"); await sleep(300);
await p.evaluate(() => [...document.querySelectorAll("#sctx button")].find((b) => /rename/i.test(b.textContent))?.click());
await sleep(400);
ok((await p.evaluate(() => document.querySelector("#g-name")?.value)) === "Prod", "H1 rename prérempli du chemin complet");
await p.evaluate(() => { const i = document.querySelector("#g-name"); i.value = "Root/Prod"; });
await p.evaluate(() => document.querySelector("#g-ok")?.click());
await sleep(700);
ok(await hdr("Root") && await hdr("Root/Prod") && await hdr("Root/Prod/API"), "H2 sous-arbre renommé avec descendants");
ok((await stored()).includes("Root/Prod/API"), "H3 chemins stockés descendants migrés");
ok(await rowVisible("Reduce context"), "H4 session du nœud suit");

// ---------- I. Dissolve en sous-arbre ----------
await rclkHdr("Serveur pi"); await sleep(300);
await p.evaluate(() => [...document.querySelectorAll("#sctx button")].find((b) => /dissolve/i.test(b.textContent))?.click());
await sleep(200);
const armed = await p.evaluate(() => [...document.querySelectorAll("#sctx button")].find((b) => /ungroup|dégroup/i.test(b.textContent))?.textContent);
ok(/1 session/.test(armed ?? ""), `I1 armement compte sous-arbre (${armed})`);
await p.evaluate(() => [...document.querySelectorAll("#sctx button")].find((b) => /ungroup|dégroup/i.test(b.textContent))?.click());
await sleep(700);
ok(!(await hdr("Serveur pi")) && !(await hdr("Serveur pi/Sub")), "I2 sous-arbre dissous (headers partis)");
ok(await rowVisible("Write unit tests"), "I3 session dégroupée reste dans la liste");
ok(!(await stored()).some((g) => g.startsWith("Serveur pi")), "I4 chemins stockés purgés");

// ---------- J. Cascade spawned_by au déplacement de session ----------
// t1 (CasA) → t2 (CasA/tests) → t3 (CasA) + t4 égaré dans "Elsewhere".
// Déplacer t1 vers CasB : t2 garde son suffixe (CasB/tests), t3 rejoint
// CasB (son groupe CasA = ancien groupe de t1), t4 suit l'arbre → CasB.
await drop({ kind: "session", id: "t1", conn: CK }, "CasB");
await sleep(800);
let toks = await treeToks();
ok(JSON.stringify(winAt(toks, "G:CasB", 6)) === JSON.stringify(
  ["G:CasB", "G:CasB/tests", "S:t2@28", "S:t3@14", "S:t1@14", "S:t4@28"]),
  `J1 arbre déplacé : suffixe relatif + stray suit (${winAt(toks, "G:CasB", 6).join("|")})`);

// Cycle spawned_by artificiel c1↔c2 : la marche anti-cycle termine et
// les deux sessions suivent c1 vers Cyc2 (c2 nichée sous c1 → 28px).
await drop({ kind: "session", id: "c1", conn: CK }, "Cyc2");
await sleep(800);
toks = await treeToks();
ok(winAt(toks, "G:Cyc2", 3).join("|") === "G:Cyc2|S:c1@14|S:c2@28",
  `J2 cycle spawned_by : pas de boucle, les deux suivent (${winAt(toks, "G:Cyc2", 3).join("|")})`);

// Échec RPC sur le descendant f9 : rollback de SA seule affectation —
// p9 part dans FailB, f9 restaure "Elsewhere2", toast d'erreur agrégé.
await p.evaluate(() => window.__FAIL.add("f9"));
await drop({ kind: "session", id: "p9", conn: CK }, "FailB");
await sleep(800);
toks = await treeToks();
ok(winAt(toks, "G:FailB", 2).join("|") === "G:FailB|S:p9@14" &&
   winAt(toks, "G:Elsewhere2", 2).join("|") === "G:Elsewhere2|S:f9@14",
  `J3 échec RPC descendant → rollback partiel (${winAt(toks, "G:FailB", 2).join("|")} / ${winAt(toks, "G:Elsewhere2", 2).join("|")})`);
const toast = await p.evaluate(() => document.querySelector(".toast.t-error .toast-msg")?.textContent ?? "");
ok(/could not be moved|déplac/i.test(toast), `J4 toast rollback cascade (${toast})`);

console.log(`\n${fails === 0 ? "SMOKE OK" : "SMOKE FAIL"} — ${fails} échec(s)`);
await b.close();
process.exit(fails ? 1 : 0);
