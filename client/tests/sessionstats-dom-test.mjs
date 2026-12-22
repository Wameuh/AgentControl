// Vérif DOM jetable (#556) : ouvre la session r5 du scénario real et
// contrôle que l'estimation `.stats-est` est rendue sous la sortie
// /session-stats. Usage : node tests/sessionstats-dom-test.mjs
import puppeteer from "puppeteer-core";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { startVitePreview } from "./lib/vite-preview.mjs";

const HERE = new URL(".", import.meta.url).pathname;
const CLIENT = resolve(HERE, "..");
process.chdir(CLIENT);
const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
const SCENARIO = readFileSync(join(HERE, "fixtures/ui-scenario.js"), "utf8");
// Capability model_costs annoncée (miroir de CAPS_PATCH ui-gallery).
const CAPS = `(() => {
  const ti = window.__TAURI_INTERNALS__; if (!ti) return;
  const patch = (s) => s && typeof s === "object" && typeof s.version === "string"
    ? { ...s, model_costs: true } : s;
  const wrap = (x) => x && typeof x === "object" && x.local && typeof x.local === "object"
    ? { ...x, local: patch(x.local) } : patch(x);
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    const r = inv(cmd, args, opts);
    if (cmd === "connect" || (cmd === "call" && args?.method === "daemon_status"))
      return r.then(wrap);
    return r;
  };
})();`;
const CHROME = (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
})();

const { base } = await startVitePreview();
const browser = await puppeteer.launch({
  executablePath: CHROME, headless: "new",
  args: ["--no-sandbox", "--disable-dev-shm-usage"],
});
const p = await (await browser.createBrowserContext()).newPage();
await p.setViewport({ width: 1440, height: 900 });
await p.evaluateOnNewDocument(() => {
  try {
    localStorage.clear();
    localStorage.setItem("ac-theme", "dark");
    localStorage.setItem("ac-lang", "fr");
  } catch {}
});
await p.evaluateOnNewDocument(MOCK);
await p.evaluateOnNewDocument(CAPS);
await p.evaluateOnNewDocument(
  `window.__GALLERY_AGENT = "devin";\nwindow.__GAL_ENV = {};\n${SCENARIO}`);
// #desktop : platform() → linux → clés conn « ssh:… » alignées sur les
// sessions du mock (sans hash le mock annonce « android » → ssh-native:).
await p.goto(`${base}/#desktop`, { waitUntil: "networkidle2", timeout: 30000 });
await new Promise((r) => setTimeout(r, 2500));
// Ouvre la session r5 (Manager, devin) puis descend en bas du fil.
await p.evaluate(() => {
  document.querySelector('.sess[data-sid="r5"]')
    ?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
});
await new Promise((r) => setTimeout(r, 3000));
await p.evaluate(() => {
  const ev = document.getElementById("events");
  if (ev) ev.scrollTop = ev.scrollHeight;
});
await new Promise((r) => setTimeout(r, 2000));
const info = await p.evaluate(() => ({
  count: document.querySelectorAll(".stats-est").length,
  blocks: [...document.querySelectorAll(".stats-est")].map((d) => ({
    text: d.innerText, title: d.title, cls: d.className,
  })),
  tail: document.getElementById("events")?.innerText.slice(-900),
}));
console.log(JSON.stringify(info, null, 2));
await browser.close();
process.exit(info.count > 0 ? 0 : 1);
