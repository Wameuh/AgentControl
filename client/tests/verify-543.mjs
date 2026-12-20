// Vérif #543 — jauge contexte + pastille consommation dans la barre de
// session mobile à 360 px (cas pire : bypass + nom de modèle long).
// Usage : node tests/verify-543.mjs [devin|claude|codex]
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";
import { readFileSync, readdirSync, existsSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";

const HERE = new URL(".", import.meta.url).pathname;
const CLIENT = resolve(HERE, "..");
const AGENT = process.argv[2] ?? "devin";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const CHROME = process.env.CHROME ?? (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
})();

const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
const SCENARIO_JS = readFileSync(join(HERE, "fixtures/ui-scenario.js"), "utf8");
const VERSION = JSON.parse(readFileSync(join(CLIENT, "package.json"), "utf8")).version;
const VERSION_PATCH = `(() => {
  const V = ${JSON.stringify(VERSION)};
  const ti = window.__TAURI_INTERNALS__; if (!ti) return;
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) =>
    cmd === "app_version" ? Promise.resolve(V) : inv(cmd, args, opts);
})();`;
const CAPS_PATCH = `(() => {
  const V = ${JSON.stringify(VERSION)};
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const CUR = {
    frame_cap: true, supervised: true, queue_clear: true, queue_get: true,
    model_costs: true, usage_stats: true, agent_caps: true,
    daemon_logs: true, agent_install: true, model_catalog: true,
    steps: true, rollback: true, auth_agents: true,
  };
  const patchStatus = (s) =>
    s && typeof s === "object" && typeof s.version === "string"
      ? { ...s, ...CUR, version: V } : s;
  const patch = (r) => {
    if (!r || typeof r !== "object") return r;
    if (r.local && typeof r.local === "object")
      return { ...r, local: patchStatus(r.local) };
    return patchStatus(r);
  };
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    if (cmd === "connect") return inv(cmd, args, opts).then(patch);
    if (cmd === "call" && args?.method === "daemon_status")
      return inv(cmd, args, opts).then(patch);
    return inv(cmd, args, opts);
  };
})();`;

process.chdir(CLIENT);
const { server, base } = await startVitePreview();
const browser = await puppeteer.launch({
  executablePath: CHROME, headless: "new",
  args: ["--no-sandbox", "--disable-dev-shm-usage", "--font-render-hinting=none"],
});
const ctx = await browser.createBrowserContext();
const p = await ctx.newPage();
p.on("pageerror", (e) => console.log("PAGEERROR", e.message));
await p.setUserAgent("Mozilla/5.0 (Linux; Android 15; SM-S931B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36");
await p.setViewport({ width: 360, height: 800, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
await p.evaluateOnNewDocument((theme, lang) => {
  try {
    localStorage.clear();
    localStorage.setItem("ac-theme", theme);
    localStorage.setItem("ac-lang", lang);
    localStorage.setItem("ac-hint-longpress", "1");
  } catch {}
}, "dark", "fr");
await p.evaluateOnNewDocument(MOCK);
await p.evaluateOnNewDocument(VERSION_PATCH);
await p.evaluateOnNewDocument(CAPS_PATCH);
await p.evaluateOnNewDocument(
  `window.__GALLERY_AGENT = ${JSON.stringify(AGENT)};\nwindow.__GAL_ENV = {};\n${SCENARIO_JS}`);

await p.goto(base, { waitUntil: "networkidle0", timeout: 30000 });
await sleep(1500);

const open = async (sid) => {
  await p.evaluate((id) => {
    document.querySelector(`.sess[data-sid="${id}"]`)?.click();
  }, sid);
  await sleep(1500);
};

const measure = () => p.evaluate(() => {
  const R = (sel) => {
    const e = document.querySelector(sel);
    if (!e) return null;
    const cs = getComputedStyle(e);
    if (cs.display === "none" || cs.visibility === "hidden") return { hidden: true };
    const r = e.getBoundingClientRect();
    return { x: r.x, y: r.y, w: r.width, h: r.height, right: r.right,
      text: (e.textContent || "").trim().slice(0, 60) };
  };
  const sub = document.querySelector("#m-sbar-sub");
  const subR = sub?.getBoundingClientRect();
  const sbar = document.querySelector("#m-sbar")?.getBoundingClientRect();
  const subTxt = document.querySelector("#m-sbar-sub .m-sub-t");
  return {
    vw: innerWidth,
    sbarH: sbar?.height,
    sub: R("#m-sbar-sub"),
    ctx: R("#m-sbar-sub .m-ctx"),
    ctxPct: R("#m-sbar-sub .m-ctx-pct"),
    ctxBarW: document.querySelector("#m-sbar-sub .m-ctx-bar b")?.style.width,
    cost: R("#m-sbar-sub .m-cost"),
    subTxtEllipsis: subTxt ? subTxt.scrollWidth > subTxt.clientWidth : null,
    subTxt: subTxt?.textContent,
    name: R("#m-sbar-name"),
    hot: !!document.querySelector("#m-sbar-sub .m-ctx.hot"),
  };
});

let fail = 0;
const check = (label, cond, extra = "") => {
  console.log(`${cond ? "PASS" : "FAIL"} ${label}${extra ? " — " + extra : ""}`);
  if (!cond) fail++;
};
// Agents avec source de consommation dans la fixture (miroir de CONS
// dans ui-scenario.js) — les autres (codex…) n'en rapportent pas et
// les assertions positives ne s'appliquent pas.
const HAS_CONS = AGENT === "devin" || AGENT === "claude";

// Session r5 = cas pire (bypass + modèle long swe-2-max / opus).
await open("r5");
let m = await measure();
console.log(JSON.stringify(m, null, 1));
check("m-ctx visible", !!m.ctx && !m.ctx.hidden && m.ctx.w > 30, JSON.stringify(m.ctx));
check("m-ctx dans le viewport", m.ctx && m.ctx.x >= 0 && m.ctx.right <= m.vw + 0.5);
check("m-cost " + (HAS_CONS ? "visible" : "absent"),
  HAS_CONS ? (!!m.cost && !m.cost.hidden && m.cost.w > 10) : (!m.cost || m.cost.hidden === true),
  JSON.stringify(m.cost));
if (HAS_CONS)
  check("m-cost dans le viewport", m.cost && m.cost.x >= 0 && m.cost.right <= m.vw + 0.5);
check("sous-titre une ligne (hauteur barre ~tb-h)", m.sbarH && m.sbarH <= 90, `h=${m.sbarH}`);
check("libellés config ellipsés (preuve que sans jauge le % serait coupé)", m.subTxtEllipsis === true);

// Feuille Session : pastille consommation.
await p.tap("#m-sbar-title");
await sleep(600);
const sheet = await p.evaluate(() => {
  const e = document.querySelector("#ss-cost");
  if (!e) return null;
  const r = e.getBoundingClientRect();
  return { text: e.textContent, w: r.width, h: r.height,
    title: e.getAttribute("title") };
});
console.log("ss-cost:", JSON.stringify(sheet));
check("#ss-cost " + (HAS_CONS ? "affiché" : "absent") + " dans la feuille",
  HAS_CONS ? (!!sheet && sheet.w > 10) : sheet === null,
  JSON.stringify(sheet));
await p.keyboard.press("Escape");
await sleep(400);

// Session r6 claude : 212000/262000 = 81 % → jauge .hot (seuil ≥80 %).
await open("r6");
m = await measure();
console.log(JSON.stringify(m, null, 1));
check("r6: m-ctx hot (≥80 %)", m.hot === true, `pct=${m.ctxPct?.text}`);
check("r6: m-cost " + (HAS_CONS ? "présent" : "absent"),
  HAS_CONS ? (!!m.cost && !m.cost.hidden) : (!m.cost || m.cost.hidden === true),
  JSON.stringify(m.cost));

// Agent sans source de conso : sous --agents=codex toutes les
// sessions ouvertes prennent les caps codex → pas de pastille.
if (!HAS_CONS) {
  await open("r5");
  m = await measure();
  console.log(JSON.stringify(m, null, 1));
  check("sans source: pas de m-cost", !m.cost || m.cost.hidden === true, JSON.stringify(m.cost));
}

await browser.close();
try { process.kill(-server.pid, "SIGKILL"); } catch {}
process.exit(fail ? 1 : 0);
