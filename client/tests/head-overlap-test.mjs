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
  const spill = items.filter((e) => e.r > hr.right + 1 || e.x < hr.left - 1)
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
  return {
    vw: innerWidth,
    overlaps, spill, clipped,
    bpTxtShown: bpTxt ? getComputedStyle(bpTxt).display !== "none" : null,
    bpW: bp && !bp.hidden ? Math.round(bp.getBoundingClientRect().width) : null,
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
    // Pastille bypass : texte entier au-delà de 1100 px, icône seule
    // entre 421 et 1100 px (palier CSS = max-width:1100 inclus),
    // pastille entière effacée ≤ 420 px.
    if (sid === "hx-bypass") {
      if (w >= 1200 && m.bpTxtShown !== true) fails.push(`${tag} bypass: texte attendu visible`);
      if (w > 420 && w <= 1100 && m.bpTxtShown !== false) fails.push(`${tag} bypass: icône seule attendue (bp-txt display=${m.bpTxtShown})`);
      if (w > 420 && w <= 1100 && (m.bpW === null || m.bpW > 60)) fails.push(`${tag} bypass: pastille trop large (${m.bpW}px)`);
      if (w <= 420 && m.bpW) fails.push(`${tag} bypass: pastille attendue effacée (${m.bpW}px)`);
    }
    console.log(`${fails.length ? "✗" : "✓"} ${tag}  [${m.items.join(" ")}]` +
      (m.overlaps.length ? `  OVERLAPS ${m.overlaps}` : "") +
      (m.clipped.length ? `  CLIPPED ${m.clipped}` : ""));
  }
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
