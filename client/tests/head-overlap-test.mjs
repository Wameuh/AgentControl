// Régression #455 — en-tête de session en largeur contrainte :
// les boîtes ne doivent JAMAIS se superposer ni se couper net
// (ellipsis + title exigés). Mesure les bounding boxes des items du
// header (#chat-gem, titre, badges, #agent-opts, actions) sur deux
// sessions du fixture head-overlap-scenario.js (bypass + modèle long,
// et session occupée → « Interrompre ») à plusieurs largeurs.
//
//   npm run build && node tests/head-overlap-test.mjs
//   (chromium via $CHROMIUM/$CHROME/$CHROME_BIN, cache puppeteer,
//    puis /usr/bin/chromium|google-chrome)
//
// Couplage avec la galerie UI : tests/ui-gallery.mjs --lint (PR #453)
// attrape les débordements scrollWidth classiques ; ce test vérifie en
// plus l'INTERSECTION des boîtes — invisible pour un lint d'overflow.
import puppeteer from "puppeteer-core";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROME = process.env.CHROMIUM ?? process.env.CHROME ?? process.env.CHROME_BIN ?? (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return existsSync("/usr/bin/chromium") ? "/usr/bin/chromium" : "/usr/bin/google-chrome";
})();

const { server, base } = await startVitePreview();
const b = await puppeteer.launch({
  executablePath: CHROME, headless: true,
  args: ["--no-sandbox", "--disable-dev-shm-usage"],
});
const p = await b.newPage();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

await p.evaluateOnNewDocument((theme) => {
  try {
    localStorage.clear();
    localStorage.setItem("ac-theme", theme);
    localStorage.setItem("ac-lang", "fr");
  } catch { /* iframes sandboxées */ }
}, "dark");
await p.evaluateOnNewDocument(readFileSync("tests/tauri-mock.js", "utf8"));
await p.evaluateOnNewDocument(readFileSync("tests/fixtures/head-overlap-scenario.js", "utf8"));

await p.goto(`${base}/#desktop`, { waitUntil: "networkidle0", timeout: 20000 });
await p.waitForSelector(".sess", { visible: true, timeout: 15000 }).catch(async () => {
  if (await p.$("#c-host:not([hidden])")) {
    await p.evaluate(() => {
      document.getElementById("c-host").value = "me@pi5.local";
      document.getElementById("c-go").click();
    });
  }
  await p.waitForSelector(".sess", { visible: true, timeout: 15000 });
});
await sleep(700);

// Mesures côté page : items visibles du header, intersections de
// bounding boxes, débordement hors du header, et éléments rognés SANS
// ellipsis (text-overflow absent sur le conteneur qui clippe).
const measure = () => p.evaluate(() => {
  const hdr = document.getElementById("chat-header");
  const hr = hdr.getBoundingClientRect();
  // .ch-in = coquille de colonne : max-width var(--read-col-w) et
  // conteneur des paliers @container (#490) — les seuils d'ordre de
  // sacrifice ET le débordement se mesurent sur SA largeur, pas sur
  // la fenêtre ni sur la colonne chat entière (panneau latéral ou
  // plafond 900 px : la largeur utile est plus petite que les deux).
  const col = hdr.querySelector(".ch-in");
  const cr = col ? col.getBoundingClientRect() : hr;
  const vis = (e) => {
    const r = e.getBoundingClientRect();
    const s = getComputedStyle(e);
    return r.width > 1 && r.height > 1 &&
      s.display !== "none" && s.visibility !== "hidden" && +s.opacity > 0.05;
  };
  const items = [...hdr.querySelectorAll(".ch-id > *, .ch-set > *, .ch-act > *")]
    .filter(vis)
    .map((e) => {
      const r = e.getBoundingClientRect();
      return {
        id: e.id || e.className || e.tagName,
        x: r.x, r: r.right, w: r.width,
        txt: (e.innerText || "").trim().slice(0, 30),
      };
    });
  const overlaps = [];
  for (let i = 0; i < items.length; i++) {
    for (let j = i + 1; j < items.length; j++) {
      const a = items[i], c = items[j];
      if (a.x < c.r - 0.5 && c.x < a.r - 0.5) overlaps.push(`${a.id} × ${c.id}`);
    }
  }
  const spill = items.filter((e) => e.r > cr.right + 1 || e.x < cr.left - 1)
    .map((e) => `${e.id} [${Math.round(e.x)}..${Math.round(e.r)}]`);
  const clipped = [];
  for (const el of hdr.querySelectorAll("*")) {
    if (!vis(el)) continue;
    const ox = getComputedStyle(el).overflowX;
    if (ox !== "hidden" && ox !== "clip") continue;
    if (el.scrollWidth <= el.clientWidth + 2) continue;
    if (getComputedStyle(el).textOverflow !== "ellipsis") {
      clipped.push(`${el.id || el.className || el.tagName} scrollW=${el.scrollWidth} clientW=${el.clientWidth}`);
    }
  }
  const bpTxt = hdr.querySelector("#chat-bypass .bp-txt");
  const bp = hdr.querySelector("#chat-bypass");
  const ctTxt = hdr.querySelector("#chat-title .ct-txt");
  // Pastille rate-limit : si elle est affichée, au moins un enfant
  // (.rl-pct ou .rl-bar) doit rester visible — jamais une pilule vide
  // (régression attrapée en revue #558 : pct masqué à 1150, barre à
  // 1050 → badge creux même en severe).
  const rl = hdr.querySelector("#chat-rl");
  const rlShown =
    !!rl && !rl.hidden && getComputedStyle(rl).display !== "none" &&
    rl.getBoundingClientRect().width > 1;
  const rlKids = rlShown
    ? [...rl.children].filter((c) => {
        const s = getComputedStyle(c);
        return s.display !== "none" && c.getBoundingClientRect().width > 1;
      }).length
    : -1;
  return {
    vw: innerWidth,
    // Largeur de la COLONNE DE LECTURE utile (.ch-in = conteneur des
    // paliers @container, #490) — min(colonne chat, --read-col-w) :
    // un panneau latéral la réduit, le plafond la fige.
    paneW: Math.round(cr.width),
    titleTxtW: ctTxt ? Math.round(ctTxt.getBoundingClientRect().width) : null,
    overlaps, spill, clipped,
    bpTxtShown: bpTxt ? getComputedStyle(bpTxt).display !== "none" : null,
    bpW: bp && !bp.hidden ? Math.round(bp.getBoundingClientRect().width) : null,
    rlEmpty: rlShown && rlKids === 0,
    items: items.map((e) => `${e.id}:${Math.round(e.w)}`),
  };
});

const open = async (sid) => {
  await p.evaluate((id) => document.querySelector(`.sess[data-sid="${id}"]`)?.click(), sid);
  await sleep(1200);
};

const WIDTHS = [1440, 1250, 1100, 950, 900, 800, 700, 640, 560, 480, 380];
const fails = [];
for (const w of WIDTHS) {
  await p.setViewport({ width: w, height: 800, deviceScaleFactor: 1 });
  await sleep(250);
  for (const sid of ["hx-bypass", "hx-working"]) {
    await open(sid);
    const m = await measure();
    const tag = `${w}px/${sid}`;
    if (m.overlaps.length) fails.push(`${tag} superposition: ${m.overlaps.join(" ; ")}`);
    if (m.spill.length) fails.push(`${tag} hors header: ${m.spill.join(" ; ")}`);
    if (m.clipped.length) fails.push(`${tag} rogné sans ellipsis: ${m.clipped.join(" ; ")}`);
    // Titre : jamais réduit au chevron seul — .ct-txt garde une largeur
    // visible (plancher #chat-title) à TOUTES les largeurs (#490).
    if (m.titleTxtW !== null && m.titleTxtW < 8)
      fails.push(`${tag} titre: .ct-txt quasi invisible (${m.titleTxtW}px)`);
    if (m.rlEmpty) fails.push(`${tag} rate-limit: pastille vide affichée`);
    // Pastille bypass (paliers @container sur la colonne chat, #490) :
    // texte entier > 1050 px de colonne, icône ⚠ seule entre 431 et
    // 1050 px, pastille entière effacée ≤ 430 px.
    if (sid === "hx-bypass") {
      const pw = m.paneW;
      if (pw > 1050 && m.bpTxtShown !== true) fails.push(`${tag} bypass: texte attendu visible`);
      if (pw > 430 && pw <= 1050 && m.bpTxtShown !== false) fails.push(`${tag} bypass: icône seule attendue (bp-txt display=${m.bpTxtShown})`);
      if (pw > 430 && pw <= 1050 && (m.bpW === null || m.bpW > 60)) fails.push(`${tag} bypass: pastille trop large (${m.bpW}px)`);
      if (pw <= 430 && m.bpW) fails.push(`${tag} bypass: pastille attendue effacée (${m.bpW}px)`);
    }
    console.log(`${fails.length ? "✗" : "✓"} ${tag}  [${m.items.join(" ")}]` +
      (m.overlaps.length ? `  OVERLAPS ${m.overlaps}` : "") +
      (m.clipped.length ? `  CLIPPED ${m.clipped}` : ""));
  }
}

// Pré-réglage non défaut (#457) : colonne 1200 px sur viewport large —
// .ch-in suit var(--read-col-w) : l'en-tête s'aligne sur le fil élargi
// et les paliers se mesurent sur les ~1200 px utiles (le plafond 900 px
// des viewports ci-dessus était déjà le cas « colonne plafonnée »).
await p.setViewport({ width: 1600, height: 800, deviceScaleFactor: 1 });
await p.evaluate(() => {
  document.documentElement.style.setProperty("--read-col-w", "1200px");
});
await sleep(300);
await open("hx-bypass");
{
  const m = await measure();
  const tag = "1600px+readcol-1200/hx-bypass";
  if (m.overlaps.length) fails.push(`${tag} superposition: ${m.overlaps.join(" ; ")}`);
  if (m.spill.length) fails.push(`${tag} hors header: ${m.spill.join(" ; ")}`);
  if (m.clipped.length) fails.push(`${tag} rogné sans ellipsis: ${m.clipped.join(" ; ")}`);
  if (m.titleTxtW !== null && m.titleTxtW < 8)
    fails.push(`${tag} titre: .ct-txt quasi invisible (${m.titleTxtW}px)`);
  // Colonne chat ~1350 px > 1200 px → .ch-in plafonnée à 1200 : à cette
  // largeur utile (>1050) la pastille bypass garde son texte entier.
  if (Math.abs(m.paneW - 1200) > 40)
    fails.push(`${tag} .ch-in devrait mesurer ~1200 px (mesuré ${m.paneW})`);
  if (m.bpTxtShown !== true) fails.push(`${tag} bypass: texte attendu visible à 1200 px`);
  console.log(`${fails.length ? "✗" : "✓"} ${tag}  [${m.items.join(" ")}]` +
    (m.overlaps.length ? `  OVERLAPS ${m.overlaps}` : ""));
}

await b.close();
// server.kill + exit explicite : les pipes du child gardent sinon
// l'event loop vivante et le process ne rend jamais la main (timeout
// du job CI — le test lui-même était vert).
server.kill();
if (fails.length) {
  console.error(`\n${fails.length} échec(s):`);
  for (const f of fails) console.error(`  - ${f}`);
  process.exit(1);
}
console.log("\nOK — aucune superposition ni coupe nette sur toutes les largeurs.");
process.exit(0);
