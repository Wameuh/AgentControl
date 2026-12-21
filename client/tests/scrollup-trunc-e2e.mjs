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
const CAP = 40; // events max par page — sous PAGE=50 : chaque page est tronquée

const MOCK = `(function () {
  // Fond animé (mesh-bg) off : sa boucle rAF non cadencée dévie des
  // centaines de tris canvas en software-rendu headless et affame les
  // evaluate/waitForFunction du test — sans rapport avec le scénario.
  try { localStorage.setItem("ac-bganim", "0"); } catch {}
  const CAP = ${CAP};
  const J = [];
  for (let s = 1; s <= 650; s++) {
    J.push({ seq: s, ts: "x", type: "agent_text", text: "msg " + s });
  }
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "ScrollTrunc",
    cwd: "/home/agent/api", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "idle" };
  // s2 = même journal, ouverte à froid avec un replay tronqué en octets.
  const SESS2 = { ...SESS, id: "s2", title: "TruncReplay" };
  const calls = [];
  window.__calls = calls;
  // Events max renvoyés par le replay subscribe — simule la borne
  // OCTETS du démon (read_tail) : few events + skipped > 0.
  window.__replayCap = 200;
  function rpc(method, args) {
    switch (method) {
      case "list_sessions": return [SESS, SESS2];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": {
        const m = args.session === "s2" ? SESS2 : SESS;
        return { meta: m, pending: [], alive: true, last_seq: J.length };
      }
      case "events": {
        calls.push({ before: args.before_seq ?? null, limit: args.limit });
        const lim = Math.min(args.limit ?? 200, CAP);
        const pool = args.before_seq ? J.filter((e) => e.seq < args.before_seq) : J;
        const page = pool.slice(-lim);
        // more = il reste des events plus anciens que le plus vieux rendu.
        return { events: page, last_seq: J.length, more: pool.length > page.length };
      }
      case "daemon_status": return { version: "0.6.0", sessions: 1, subscribe_replay: true };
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
        case "connect": return p.then(() => ({ version: "0.6.0", sessions: 1, servers: 1, subscribe_replay: true }));
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": {
          // Fenêtre initiale via replay subscribe (#555) : les derniers
          // seqs arrivent en pushes, bornés comme le démon — __replayCap
          // simule la troncature en octets (peu d'events + skipped).
          const after = Number(args.afterSeq ?? args.after_seq ?? 0);
          const pool = J.filter((e) => e.seq > after);
          const evs = pool.slice(-window.__replayCap);
          const skipped = pool.length - evs.length;
          const sid = args.session ?? "s1";
          setTimeout(() => {
            const id = window.__acListeners["session-event"];
            for (const ev of evs) {
              window.__TAURI_INTERNALS__.runCallback(id, {
                event: "session-event",
                payload: { session: sid, event: ev } });
            }
          }, 0);
          return p.then(() => ({
            replay_capable: true, replay_events: evs.length, replay_bytes: 0,
            skipped, last_seq: J.length, replay_after: after }));
        }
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
await p.select("#c-kind", "local"); await click("#c-go"); await sleep(1200);
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(2000);

// LE test : l'ouverture ne pagine plus par events — la fenêtre initiale
// (200 derniers seqs) arrive par le replay subscribe (#555). Le scroll-up
// garde la pagination events/before_seq, chaque page bornée à CAP=40.
const openCalls = (await calls()).filter((c) => c.limit === 200);
check("open : aucune page events initiale (replay subscribe)",
  openCalls.length === 0, JSON.stringify(openCalls));
let s = await st();
check("open : fenêtre initiale = 200 events", s.n === 200, JSON.stringify(s));
check("open : premier seq = 451", s.first === "451", JSON.stringify(s));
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

// REPLAY initial tronqué en OCTETS (s2, ouverture à froid, cap=3 +
// skipped>0) : la vue ne déborde pas avec 3 nœuds et la sentinelle
// reste visible sans transition d'intersection — le client doit
// reprendre la pagination events/before_seq TOUT SEUL après le drain,
// sinon le scroll-up n'a plus de prise (#555 revue).
await p.evaluate(() => { window.__replayCap = 3; });
const mark2 = (await calls()).length;
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("TruncReplay"));
  (row ?? rows[rows.length - 1])?.click();
});
await sleep(2500);
s = await st();
const newCalls = (await calls()).slice(mark2);
check("replay tronqué : pagination events repartie seule",
  newCalls.filter((c) => c.before != null).length > 0,
  JSON.stringify(newCalls.slice(0, 6)));
check("replay tronqué : fenêtre reconstituée (fil déborde)",
  s.n > 10 && s.scrollH > s.clientH, JSON.stringify(s));
check("replay tronqué : tête non atteinte (first > 1)",
  Number(s.first) > 1, JSON.stringify(s));

console.log(`\n${pass} PASS, ${fail} FAIL`);
await b.close(); server.kill();
process.exit(fail ? 1 : 0);
