// E2E « scroll-up + pages tronquées par la borne OCTETS » (#444, #415) —
// le démon borne chaque page `events` à ~48 Ko : une queue de gros events
// (catalogues, diffs) fait renvoyer une poignée d'events + `more:true`.
// Le client doit re-paginer vers l'arrière jusqu'à reconstituer la
// fenêtre INITIAL_PAGE — sinon la vue ne déborde pas et le scroll-up
// n'a plus de prise (sentinelle jamais visible).
// Mock : au plus CAP events par réponse quels que soient `limit`, avec
// `more` = « il reste des events plus anciens hors page ».
// Usage : npm run build && node tests/scrollup-trunc-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";
const CAP = 60; // events max par page — simule la borne OCTETS du démon

const MOCK = `(function () {
  const CAP = ${CAP};
  const J = [];
  for (let s = 1; s <= 650; s++) {
    J.push({ seq: s, ts: "x", type: "agent_text", text: "msg " + s });
  }
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "ScrollTrunc",
    cwd: "/home/agent/api", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "idle" };
  const calls = [];
  window.__calls = calls;
  function rpc(method, args) {
    switch (method) {
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESS, pending: [], alive: true, last_seq: J.length };
      case "events": {
        calls.push({ before: args.before_seq ?? null, limit: args.limit });
        const lim = Math.min(args.limit ?? 200, CAP);
        const pool = args.before_seq ? J.filter((e) => e.seq < args.before_seq) : J;
        const page = pool.slice(-lim);
        // more = il reste des events plus anciens que le plus vieux rendu.
        return { events: page, last_seq: J.length, more: pool.length > page.length };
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
           scrollH: el.scrollHeight, clientH: el.clientHeight };
});
const calls = () => p.evaluate(() => window.__calls.slice());
const scrollTop = async () => { await p.evaluate(() => { document.getElementById("events").scrollTop = 0; }); await sleep(700); };

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await click("#btn-connect"); await sleep(300);
await p.type("#c-host", "local"); await click("#c-go"); await sleep(1200);
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(2000);

// LE test : la 1re page est tronquée (60 events + more) — le client doit
// re-paginer (before_seq=591, 531, 471…) jusqu'à ~INITIAL_PAGE events.
const openCalls = (await calls()).filter((c) => c.limit === 200);
check("open : ≥4 pages events (repli sur more)", openCalls.length >= 4, JSON.stringify(openCalls));
check("open : chaîne before_seq 591→531→471",
  openCalls[1]?.before === 591 && openCalls[2]?.before === 531 && openCalls[3]?.before === 471,
  JSON.stringify(openCalls));
let s = await st();
check("open : fenêtre reconstituée (~240 events)", s.n === 240, JSON.stringify(s));
check("open : premier seq = 411", s.first === "411", JSON.stringify(s));
check("open : le fil déborde (scroll-up possible)", s.scrollH > s.clientH, JSON.stringify(s));

// Scroll-up : les pages de 50 continuent de charger jusqu'à la tête.
for (let i = 0; i < 14; i++) await scrollTop();
s = await st();
check("scroll-up : tête atteinte (seq 1)", s.first === "1", JSON.stringify(s));

// Fin de journal : plus d'appels events.
const mark = (await calls()).length;
await scrollTop(); await scrollTop();
check("fin de journal : plus aucun appel", (await calls()).length === mark,
  JSON.stringify((await calls()).slice(mark)));

console.log(`\n${pass} PASS, ${fail} FAIL`);
await b.close(); server.kill();
process.exit(fail ? 1 : 0);
