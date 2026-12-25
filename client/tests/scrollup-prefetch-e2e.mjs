// E2E « scroll-up après prefetch » (#444) — session active préfetchée
// (queue de 5 events, prefetchOnly) puis ouverte : la fenêtre
// INITIAL_PAGE se complète en arrière-plan via fillInitialBefore, et le
// scroll-up doit enchaîner les pages before_seq normalement.
// Usage : npm run build && node tests/scrollup-prefetch-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

const MOCK = `(function () {
  const J = [];
  for (let s = 1; s <= 650; s++) {
    J.push({ seq: s, ts: "x", type: "agent_text", text: "msg " + s });
  }
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "ScrollTest",
    cwd: "/home/agent/api", created_at: "2026-10-20T10:00:00Z",
    last_event_ts: new Date().toISOString(),
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "working" };
  const calls = [];
  window.__calls = calls;
  function rpc(method, args) {
    switch (method) {
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESS, pending: [], alive: true, last_seq: J.length };
      case "events": {
        calls.push({ before: args.before_seq ?? null, limit: args.limit });
        const lim = args.limit ?? 200;
        const pool = args.before_seq ? J.filter((e) => e.seq < args.before_seq) : J;
        return { events: pool.slice(-lim), last_seq: J.length };
      }
      case "daemon_status": return { version: "0.6.0", sessions: 1 };
      case "pr_list": return [];
      default: return null;
    }
  }
  let cbId = 0;
  const callbacks = new Map();
  window.__acListeners = {};
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback(cb) { const id = ++cbId; callbacks.set(id, cb); return id; },
    runCallback(id, data) { callbacks.get(id)?.(data); },
    convertFileSrc(p) { return p; },
    invoke(cmd, args) {
      const p = Promise.resolve();
      if (cmd === "platform") return p.then(() => "linux");
      if (cmd === "app_version") return p.then(() => "0.6.0");
      if (cmd === "plugin:event|listen") {
        window.__acListeners[args.event] = args.handler;
        return p.then(() => ++cbId);
      }
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => ({ version: "0.6.0", sessions: 1, servers: 1 }));
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": return p.then(() => null);
        case "saved_connections": case "ssh_hosts": return p.then(() => []);
        case "other_instances": return p.then(() => []);
        case "ssh_pubkey": return p.then(() => "ssh-ed25519 AAAA x");
        case "check_update": return p.then(() => { throw new Error("offline"); });
        default: return p.then(() => null);
      }
    },
  };
})();`;

const { server, base: BASE } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: CHROMIUM, headless: true, args: ["--no-sandbox"] });
const p = await b.newPage();
await p.setViewport({ width: 1280, height: 860 });
p.on("console", (m) => { if (m.type() === "error") console.log("[page]", m.text()); });
p.on("pageerror", (e) => console.log("[pageerror]", e.message));
await p.evaluateOnNewDocument(MOCK);

let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const click = (sel) => p.evaluate((s) => document.querySelector(s)?.click(), sel);
const st = () => p.evaluate(() => {
  const evs = [...document.querySelectorAll("#events .ev")];
  const el = document.getElementById("events");
  return { n: evs.length, first: evs[0]?.dataset.seq, last: evs[evs.length - 1]?.dataset.seq,
           top: Math.round(el.scrollTop), h: el.scrollHeight };
});
const calls = () => p.evaluate(() => window.__calls.slice());
const scrollTop = async () => { await p.evaluate(() => { document.getElementById("events").scrollTop = 0; }); await sleep(700); };

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await click("#btn-connect"); await sleep(300);
await p.type("#c-host", "local"); await click("#c-go"); await sleep(1200);

// Attendre le prefetch de la queue (tick 5 s, intervalle défaut 60 s →
// premier tick éligible immédiatement) : events?limit=5 sans before_seq.
let mark = (await calls()).length;
for (let i = 0; i < 30; i++) {
  await sleep(500);
  if ((await calls()).slice(mark).some((c) => c.limit === 5 && c.before === null)) break;
}
const pre = (await calls()).slice(mark);
check("prefetch : events limit=5 parti", pre.some((c) => c.limit === 5 && c.before === null), JSON.stringify(pre));

// Ouvrir la session : queue préfetchée (5 events) + fill INITIAL_PAGE.
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(1500);

let s = await st();
check("open prefetch : ~205 events rendus", s.n === 205, JSON.stringify(s));
check("open prefetch : premier seq = 446", s.first === "446", JSON.stringify(s));
check("open prefetch : fill before_seq=646 parti",
  (await calls()).some((c) => c.before === 646 && c.limit === 200), JSON.stringify(await calls()));

// LE test : scroll-up doit charger les pages anciennes.
for (let i = 0; i < 10; i++) await scrollTop();
s = await st();
check("scroll-up prefetch : tête atteinte (seq 1)", s.first === "1", JSON.stringify(s));

// Fin de journal : plus d'appels.
mark = (await calls()).length;
await scrollTop(); await scrollTop();
check("fin de journal : plus aucun appel", (await calls()).length === mark,
  JSON.stringify((await calls()).slice(mark)));

console.log(`\n${pass} PASS, ${fail} FAIL`);
await b.close(); server.kill();
process.exit(fail ? 1 : 0);
