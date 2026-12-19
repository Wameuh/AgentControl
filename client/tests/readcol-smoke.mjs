// Smoke « colonne de lecture redimensionnable » (#457) :
//   - défaut 900 px, poignée visible et drag → largeur libre persistée ;
//   - persistance au rechargement (localStorage « ac-read-w ») ;
//   - paliers des Paramètres → Discussion (dont « Personnalisée » et
//     « Pleine largeur ») appliqués via Enregistrer.
//
//   node tests/readcol-smoke.mjs   (après `npm run build`)
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";
import { readFileSync, existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";

const HERE = new URL(".", import.meta.url).pathname;
const CLIENT = resolve(HERE, "..");
if (!existsSync(join(CLIENT, "dist/index.html"))) {
  console.error("dist/ absent — lancer d'abord `npm run build`.");
  process.exit(1);
}
const CHROME = process.env.CHROME ?? process.env.CHROME_BIN ?? process.env.CHROMIUM ?? (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
})();
const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

process.chdir(CLIENT);
const { base } = await startVitePreview();
const browser = await puppeteer.launch({
  executablePath: CHROME, headless: "new",
  args: ["--no-sandbox", "--disable-dev-shm-usage"],
});

let failures = 0;
const check = (name, ok, detail = "") => {
  console.log(`${ok ? "✓" : "✗"} ${name}${detail ? ` — ${detail}` : ""}`);
  if (!ok) failures++;
};

async function newPage() {
  const p = await browser.newPage();
  p.on("pageerror", (e) => console.log("  [pageerror]", e.message));
  await p.setViewport({ width: 1600, height: 900, deviceScaleFactor: 1 });
  await p.evaluateOnNewDocument(MOCK);
  await p.goto(`${base}/#desktop`, { waitUntil: "networkidle0", timeout: 20000 });
  await p.waitForSelector("#events", { visible: true, timeout: 15000 });
  await sleep(600);
  return p;
}

const colW = (p) =>
  p.evaluate(() => document.getElementById("events").getBoundingClientRect().width);
const colRight = (p) =>
  p.evaluate(() => document.getElementById("events").getBoundingClientRect().right);
const chatW = (p) =>
  p.evaluate(() => document.getElementById("chat").getBoundingClientRect().width);
const stored = (p) =>
  p.evaluate(() => localStorage.getItem("ac-read-w"));

// — 1. défaut 900 px + poignée visible —
let p = await newPage();
let w0 = await colW(p);
check("défaut ~900 px", Math.abs(w0 - 900) < 4, `w=${w0.toFixed(1)}`);
const gripBox = await p.evaluate(() => {
  const g = document.getElementById("read-col-grip");
  const r = g.getBoundingClientRect();
  return { display: getComputedStyle(g).display, x: r.x, y: r.y, w: r.width, h: r.height };
});
check("poignée visible", gripBox.display !== "none" && gripBox.h > 100,
  `display=${gripBox.display} h=${gripBox.h.toFixed(0)}`);

// — 2. drag +200 px → bord +200 px / largeur +400 px (colonne centrée :
//    le bord suit le curseur 1:1, la largeur bouge de 2× le dx), persisté —
const edge0 = await colRight(p);
{
  const b = await (await p.$("#read-col-grip")).boundingBox();
  const cx = b.x + b.width / 2, cy = b.y + Math.min(200, b.height / 2);
  await p.mouse.move(cx, cy);
  await p.mouse.down();
  await p.mouse.move(cx + 200, cy, { steps: 8 });
  await p.mouse.up();
  await sleep(300);
}
let w1 = await colW(p);
const edge1 = await colRight(p);
check("drag : bord sous le curseur", Math.abs(edge1 - (edge0 + 200)) < 8,
  `edge ${edge0.toFixed(1)} → ${edge1.toFixed(1)}`);
check("drag +200 px → +400 px", Math.abs(w1 - (w0 + 400)) < 14, `w=${w1.toFixed(1)}`);
let s1 = await stored(p);
check("drag persisté", s1 !== null && /^\d+px$/.test(s1), `ac-read-w=${s1}`);

// — 3. rechargement : la valeur survit —
await p.reload({ waitUntil: "networkidle0" });
await p.waitForSelector("#events", { visible: true, timeout: 15000 });
await sleep(500);
let w2 = await colW(p);
check("persistance reload", Math.abs(w2 - w1) < 4, `w=${w2.toFixed(1)}`);

// — 3b. croissance du composer : #events rétrécit sans que #chat bouge —
//    la poignée (RO sur #events) doit suivre ses bornes, pas déborder.
//    #input est désactivé sans session ouverte → on en ouvre une (le mock
//    en fournit) pour que la frappe fasse réellement grandir le composer.
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(1200);
const boundsOk = () =>
  p.evaluate(() => {
    const g = document.getElementById("read-col-grip").getBoundingClientRect();
    const e = document.getElementById("events").getBoundingClientRect();
    return g.top >= e.top - 1 && g.bottom <= e.bottom + 1 && g.height > 50;
  });
check("bornes poignée = #events", await boundsOk());
const evH0 = await p.evaluate(
  () => document.getElementById("events").getBoundingClientRect().height);
await p.click("#input");
await p.keyboard.type("x".repeat(400));
await sleep(400);
const evH1 = await p.evaluate(
  () => document.getElementById("events").getBoundingClientRect().height);
check("composer a grandi (#events rétréci)", evH1 < evH0 - 10,
  `events ${evH0.toFixed(0)} → ${evH1.toFixed(0)}`);
check("bornes après croissance composer", await boundsOk());
await p.evaluate(() => {
  const i = document.getElementById("input");
  i.value = "";
  i.dispatchEvent(new Event("input", { bubbles: true }));
});
await sleep(300);

// — 4. paliers dans Paramètres → Discussion —
await p.evaluate(() => document.getElementById("tb-settings").click());
await sleep(400);
await p.evaluate(() =>
  document.querySelector('.s-rail-item[data-sec="s-sec-chat"]')?.click());
await sleep(400);
const selInfo = await p.evaluate(() => {
  const s = document.getElementById("s-colw");
  return { value: s.value, options: [...s.options].map((o) => o.value) };
});
check("select custom visible", selInfo.value === s1 && selInfo.options.includes(s1),
  `value=${selInfo.value}`);
await p.select("#s-colw", "1200px");
await sleep(200);
await p.evaluate(() => document.getElementById("s-save").click());
await sleep(300);
await p.evaluate(() => document.getElementById("settings-close").click());
await sleep(300);
let w3 = await colW(p);
check("palier 1200 px", Math.abs(w3 - 1200) < 4, `w=${w3.toFixed(1)}`);
check("palier persisté", (await stored(p)) === "1200px", `ac-read-w=${await stored(p)}`);

// — 5. « Pleine largeur » —
await p.evaluate(() => document.getElementById("tb-settings").click());
await sleep(300);
await p.evaluate(() =>
  document.querySelector('.s-rail-item[data-sec="s-sec-chat"]')?.click());
await sleep(300);
await p.select("#s-colw", "100%");
await p.evaluate(() => document.getElementById("s-save").click());
await p.evaluate(() => document.getElementById("settings-close").click());
await sleep(300);
const [w4, cw4] = await Promise.all([colW(p), chatW(p)]);
check("pleine largeur = chat", Math.abs(w4 - cw4) < 4, `col=${w4.toFixed(1)} chat=${cw4.toFixed(1)}`);
// En pleine largeur la marge est nulle : la zone de saisie doit migrer
// dans le padding, à gauche de la scrollbar de #events — jamais dessus.
const sbClear = await p.evaluate(() => {
  const g = document.getElementById("read-col-grip").getBoundingClientRect();
  const e = document.getElementById("events");
  const er = e.getBoundingClientRect();
  const sbw = Math.max(0, er.width - e.clientWidth);
  return { gRight: g.right, sbLeft: er.right - sbw, margin: er.right - document.getElementById("chat").getBoundingClientRect().right };
});
check("pleine largeur : poignée hors scrollbar",
  sbClear.gRight <= sbClear.sbLeft + 0.5,
  `grip.right=${sbClear.gRight.toFixed(1)} scrollbar.left=${sbClear.sbLeft.toFixed(1)}`);

// — 6. clavier sur la poignée (focus + ArrowLeft depuis 100 %) —
await p.evaluate(() => {
  const g = document.getElementById("read-col-grip");
  g.focus();
});
await p.keyboard.press("ArrowLeft"); // 100 % → chatW - 20… via End? non : base=chatW
await sleep(200);
// En « 100 % », base = largeur chat ; ArrowLeft donne chatW-20 → px (snap -8).
let w5 = await colW(p);
const cw5 = await chatW(p);
check("clavier rétrécit", w5 < cw5 - 10, `col=${w5.toFixed(1)} chat=${cw5.toFixed(1)}`);

await browser.close();
console.log(failures ? `\n${failures} échec(s)` : "\nsmoke OK");
process.exit(failures ? 1 : 0);
