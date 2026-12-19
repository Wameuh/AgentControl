// Smoke DOM — panneau « Stats » (RPC usage_stats, #448/#459) :
//   1) vieux démon (ni flag ni `methods`) → note « démon trop ancien »
//      avec version, AUCUN appel usage_stats, pas d'erreur brute ;
//   2) `methods` annonce sans usage_stats → même incapacité (la liste
//      est authoritative sur les builds ≥ #459) ;
//   3) capability annoncée (flag legacy) mais RPC « unknown variant »
//      → bascule en incapacité, jamais l'erreur brute ;
//   4) `methods` incluant usage_stats + réponse → jours rendus ;
//   5) erreur locale « client dispatch » → PAS de note « trop ancien »
//      (trou du bridge Tauri, pas un refus du démon — #478).
// Usage : node tests/usage-stats-smoke.mjs   (après npm run build)
import puppeteer from "puppeteer-core";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { startVitePreview } from "./lib/vite-preview.mjs";

// Même détection que android-audit : CHROME_PATH, /usr/bin/chromium,
// sinon cache puppeteer local.
function findChrome() {
  if (process.env.CHROME_PATH) return process.env.CHROME_PATH;
  if (existsSync("/usr/bin/chromium")) return "/usr/bin/chromium";
  const layouts = [
    ["chrome-headless-shell", "chrome-headless-shell-linux64/chrome-headless-shell"],
    ["chrome", "chrome-linux64/chrome"],
  ];
  for (const [sub, rel] of layouts) {
    const base = `${process.env.HOME}/.cache/puppeteer/${sub}`;
    try {
      for (const v of readdirSync(base).sort().reverse()) {
        const p = `${base}/${v}/${rel}`;
        if (existsSync(p)) return p;
      }
    } catch { /* cache absent */ }
  }
  throw new Error("Chromium introuvable — CHROME_PATH=… ou /usr/bin/chromium");
}
const EXE = findChrome();
const { server, base: BASE } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: EXE, headless: true, args: ["--no-sandbox"] });
const mock = readFileSync("tests/tauri-mock.js", "utf8");

let failed = 0;
const ok = (cond, name) => { console.log(cond ? "ok  " : "FAIL", name); if (!cond) failed++; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Conn « local » liée : aligne connKey/caps comme le reste des smokes.
const PATCH_CONN = `(() => {
  const inv = window.__TAURI_INTERNALS__.invoke;
  window.__TAURI_INTERNALS__.invoke = (cmd, args) =>
    cmd === "saved_connections" ? Promise.resolve([{ kind: "local" }]) : inv(cmd, args);
})();`;

// Surcharge daemon_status (flag legacy __CAPS_PATCH ou liste
// __CAPS_METHODS) + sort de la RPC usage_stats (__USAGE_MODE) :
//   "off"  → jamais appelée (gate) ou rejet « unknown variant »
//   "ok"   → réponse __USAGE_RESP
const PATCH = `(() => {
  window.__usageCalls = 0;
  const inv0 = window.__TAURI_INTERNALS__.invoke;
  window.__TAURI_INTERNALS__.invoke = (cmd, args) => {
    if (cmd === "connect")
      return inv0(cmd, args).then((s) => {
        // connect retourne déjà le daemon_status à plat — methods
        // doit s'y appliquer aussi (caps figées dès la connexion).
        const p = { ...(window.__CAPS_PATCH ?? {}) };
        if (window.__CAPS_METHODS) p.methods = window.__CAPS_METHODS;
        return { ...s, ...p };
      });
    if (cmd === "call") {
      if (args?.method === "daemon_status")
        return inv0(cmd, args).then((s) => {
          const p = { ...(window.__CAPS_PATCH ?? {}) };
          if (window.__CAPS_METHODS) p.methods = window.__CAPS_METHODS;
          // Forme fusionnée {local: CAPS, …} ou forme mono-conn.
          return s?.local && typeof s.local === "object"
            ? { ...s, local: { ...s.local, ...p } }
            : { ...s, ...p };
        });
      if (args?.method === "usage_stats") {
        window.__usageCalls++;
        if (window.__USAGE_MODE === "old")
          return Promise.reject(new Error(
            "parse: unknown variant \`usage_stats\`, expected one of \`daemon_status\`"));
        if (window.__USAGE_MODE === "ok")
          return Promise.resolve(window.__USAGE_RESP);
        // Erreur de dispatch LOCALE du bridge Tauri (req_from sans
        // bras — #478) : ne doit JAMAIS passer pour un refus du
        // démon (« trop ancien »).
        if (window.__USAGE_MODE === "dispatch")
          return Promise.reject(new Error(
            "client dispatch: unknown method: usage_stats"));
      }
    }
    return inv0(cmd, args);
  };
})();`;

const RESP = {
  days: [{
    date: "2026-12-01", sessions: 2, active_secs: 7320,
    user_messages: 14, agent_messages: 31,
    costs: { USD: 1.23 },
    by_agent: [{
      agent: "devin", sessions: 2, active_secs: 7320,
      user_messages: 14, agent_messages: 31,
      costs: { USD: 1.23 },
      models: [{ model: "devin-latest", active_secs: 7000,
                 user_messages: 14, agent_messages: 31, costs: { USD: 1.23 } }],
    }],
  }],
  next_before: null, window_days: 30,
};

const open = async (pre) => {
  const p = await b.newPage();
  p.on("pageerror", (e) => console.log("  [pageerror]", String(e).slice(0, 200)));
  await p.evaluateOnNewDocument(mock);
  await p.evaluateOnNewDocument(PATCH_CONN);
  await p.evaluateOnNewDocument(PATCH);
  if (pre) await p.evaluateOnNewDocument(pre);
  // #desktop : sans lui platform() renvoie « android » et le menu
  // options (#tb-options) n'est pas câblé — l'assertion « entrée
  // absente » serait vacante.
  await p.goto(BASE + "/#desktop", { waitUntil: "networkidle0" });
  // Laisse la conn « local » se lier (auto-connect au boot).
  await sleep(600);
  await p.evaluate(() => document.querySelector("#tb-stats")?.click());
  return p;
};

const state = (p) => p.evaluate(() => ({
  noteHidden: document.querySelector("#stats-old-note")?.hidden,
  note: document.querySelector("#stats-old-note")?.textContent?.trim(),
  err: document.querySelector("#stats-body .stats-note.err")?.textContent ?? null,
  days: document.querySelectorAll("#stats-body .stats-day").length,
  calls: window.__usageCalls,
}));

// --- 1) Vieux démon : ni flag ni methods → note versionnée, aucun RPC.
const p1 = await open();
try {
  await p1.waitForSelector("#stats-view:not([hidden])", { timeout: 9000 });
  await sleep(400);
  const s = await state(p1);
  ok(s.noteHidden === false, "vieux démon → note « trop ancien » visible");
  ok(/v0\.10\.0/.test(s.note ?? ""), `note porte la version (${s.note})`);
  ok(s.calls === 0, `aucun appel usage_stats (${s.calls})`);
  ok(s.err === null, "pas d'erreur brute");
  // Entrée de menu masquée quand l'incapacité est connue d'avance.
  await p1.evaluate(() => document.querySelector("#tb-options")?.click());
  await sleep(200);
  const labels = await p1.evaluate(() =>
    [...document.querySelectorAll("#tb-menu-pop button .tbm-l")].map((x) => x.textContent));
  ok(!labels.some((l) => /stats/i.test(l ?? "")),
    `entrée « Usage stats » absente du menu (${labels.join(" | ")})`);
} catch (e) {
  ok(false, `scénario vieux démon: ${e.message}`);
}
await p1.close();

// --- 2) methods sans usage_stats → incapacité (liste authoritative).
const p2 = await open(`window.__CAPS_METHODS = ["daemon_status", "list_sessions"];`);
try {
  await p2.waitForSelector("#stats-view:not([hidden])", { timeout: 9000 });
  await sleep(400);
  const s = await state(p2);
  ok(s.noteHidden === false, "methods sans usage_stats → note visible");
  ok(s.calls === 0, `aucun appel usage_stats (${s.calls})`);
  ok(s.err === null, "pas d'erreur brute");
} catch (e) {
  ok(false, `scénario methods absente: ${e.message}`);
}
await p2.close();

// --- 3) Annoncé (flag legacy) mais « unknown variant » → incapacité.
const p3 = await open(
  `window.__CAPS_PATCH = { usage_stats: true }; window.__USAGE_MODE = "old";`);
try {
  await p3.waitForSelector("#stats-view:not([hidden])", { timeout: 9000 });
  await p3.waitForFunction(() => window.__usageCalls > 0, { timeout: 9000 });
  await sleep(400);
  const s = await state(p3);
  ok(s.calls > 0, `RPC tentée malgré le refus (${s.calls})`);
  ok(s.noteHidden === false, "refus « unknown variant » → note « trop ancien »");
  ok(s.err === null, "l'erreur brute n'est PAS affichée");
  ok(s.days === 0, "aucun jour rendu");
} catch (e) {
  ok(false, `scénario unknown variant: ${e.message}`);
}
await p3.close();

// --- 4) methods incluant usage_stats + réponse → jours rendus.
const p4 = await open(
  `window.__CAPS_METHODS = ["daemon_status", "usage_stats"];` +
  `window.__USAGE_MODE = "ok"; window.__USAGE_RESP = ${JSON.stringify(RESP)};`);
try {
  await p4.waitForSelector("#stats-body .stats-day", { timeout: 9000 });
  const s = await state(p4);
  ok(s.days === 1, `jour rendu via methods (${s.days})`);
  ok(s.noteHidden === true, "note masquée quand capable");
  ok(s.err === null, "pas d'erreur");
  // Survol du graphe : crosshair + tooltip avec les valeurs exactes.
  await p4.waitForSelector("#stats-chart", { visible: true, timeout: 9000 });
  const box = await p4.$eval("#stats-chart", (el) => {
    const r = el.getBoundingClientRect();
    return { x: r.left, y: r.top, w: r.width, h: r.height };
  });
  await p4.mouse.move(box.x + box.w * 0.4, box.y + box.h * 0.45);
  await sleep(250);
  const tip = await p4.evaluate(() => ({
    hidden: document.querySelector(".stats-tip")?.hidden ?? true,
    text: document.querySelector(".stats-tip")?.textContent ?? "",
  }));
  ok(tip.hidden === false, "survol → tooltip visible");
  ok(/User/.test(tip.text) && /Agent/.test(tip.text),
    `tooltip = date + user/agent (${tip.text.slice(0, 80)})`);
} catch (e) {
  ok(false, `scénario methods+ok: ${e.message}`);
}
await p4.close();

// --- 5) Erreur locale « client dispatch » → PAS de note « trop
// ancien » : c'est un trou du bridge, pas un démon incapable (#478).
const p5 = await open(
  `window.__CAPS_METHODS = ["daemon_status", "usage_stats"];` +
  `window.__USAGE_MODE = "dispatch";`);
try {
  await p5.waitForSelector("#stats-view:not([hidden])", { timeout: 9000 });
  await p5.waitForFunction(() => window.__usageCalls > 0, { timeout: 9000 });
  await sleep(400);
  const s = await state(p5);
  ok(s.calls > 0, `RPC tentée (${s.calls})`);
  ok(s.noteHidden === true, "erreur locale → note « trop ancien » absente");
  ok(/client dispatch/.test(s.err ?? ""),
    `l'erreur locale est montrée telle quelle (${s.err})`);
} catch (e) {
  ok(false, `scénario client dispatch: ${e.message}`);
}
await p5.close();

await b.close();
try { process.kill(-server.pid); } catch { server.kill(); }
console.log(failed ? `${failed} FAIL` : "all ok");
process.exit(failed ? 1 : 0);
