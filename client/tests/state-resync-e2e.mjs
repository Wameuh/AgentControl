// Repro #545 — « vue session figée sur Error — dead après reprise auto ».
// La session ouverte affiche error (last_error dead) ; les events de
// reprise (status_changed idle→working) ne sont JAMAIS poussés — trou
// de live (reconnexion, vue ancrée). La liste list_sessions repollée
// par le watchdog porte l'état frais : la vue doit se resynchroniser
// (badge + bandeau lifecycle) sans qu'aucun event ne soit rejoué.
// Garde-fou vérifié dans l'autre sens : un event live PLUS RÉCENT que
// la liste (state_since) ne doit pas être écrasé par un poll périmé.
// Usage : npm run build && node tests/state-resync-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

// État mutable côté « démon » : list_sessions/session_info lisent les
// variables window.__* à chaque appel — le test les fait basculer sans
// pousser d'event (simule le trou de live).
const MOCK = `(function () {
  window.__acWdMs = 300;
  window.__STATE = "error";
  window.__STATE_SINCE = 100;
  window.__LAST_ERROR = { message: "backend died", kind: "dead",
    at: "2026-12-21T08:36:29Z", count: 1, retry_at: null };
  window.__EVENTS = [
    { seq: 1, ts: "2026-12-21T08:00:00Z", type: "user_message",
      text: "travaille" },
    { seq: 2, ts: "2026-12-21T08:36:29Z", type: "status_changed",
      state: "error" },
  ];
  const meta = () => ({
    id: "s1", conn: "local", agent: "devin", title: "Resync",
    cwd: "/w", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: window.__STATE,
    state_since: window.__STATE_SINCE,
    last_error: window.__LAST_ERROR ?? undefined,
  });
  // __DEGRADE simule une entrée list_sessions dégradée
  // (minimal_session_json) : la clé last_error disparaît quand elle
  // existe — absent ≠ null, le client ne doit pas l'interpréter
  // comme « pas d'erreur ».
  const listMeta = () => {
    const m = meta();
    if (window.__DEGRADE) delete m.last_error;
    return m;
  };
  function rpc(method, args) {
    switch (method) {
      case "list_sessions": return [listMeta()];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info":
        return { meta: meta(), pending: [], alive: true,
          last_seq: window.__EVENTS.length };
      case "events": {
        let out = window.__EVENTS;
        if (args.before_seq != null)
          out = out.filter((e) => e.seq < args.before_seq).slice(-args.limit);
        else if (args.after_seq != null)
          out = out.filter((e) => e.seq > args.after_seq).slice(0, args.limit);
        else out = out.slice(-args.limit ?? out.length);
        return { events: out, last_seq: window.__EVENTS.length };
      }
      case "queue_list": return { queue: [] };
      case "daemon_status": return { version: "0.9.0", sessions: 1 };
      case "pr_list": return [];
      case "list_components": return [];
      case "list_pinned": return { pinned: [] };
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
      if (cmd === "app_version") return p.then(() => "0.9.0");
      if (cmd === "plugin:event|listen") {
        window.__acListeners[args.event] = args.handler;
        return p.then(() => ++cbId);
      }
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => ({ version: "0.9.0", sessions: 1, servers: 1 }));
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": return p.then(() => null);
        case "saved_connections": case "ssh_hosts": return p.then(() => []);
        case "other_instances": return p.then(() => []);
        case "cli_conn": return p.then(() => null);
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
p.on("pageerror", (e) => console.log("[pageerror]", e.message));
await p.evaluateOnNewDocument(MOCK);

let failures = 0;
const check = (name, ok, extra = "") => {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${extra ? ` — ${extra}` : ""}`);
  if (!ok) failures++;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const ev = (fn, ...args) => p.evaluate(fn, ...args);

// Badge header : classe st-* + texte.
const badge = () => ev(() => {
  const st = document.getElementById("chat-state");
  return st ? { cls: st.className, txt: st.textContent } : null;
});
// Bandeau lifecycle (#sess-life) — « error »/« dead » l'affichent.
const lifeHidden = () => ev(() => document.getElementById("sess-life")?.hidden !== false);

// Pousse un event live session-event (status_changed) — journalisé.
// La « vérité démon » (__STATE/__STATE_SINCE/__LAST_ERROR) n'est PAS
// touchée : le test pilote séparément le poll list_sessions pour
// simuler un event reçu côté client mais absent d'un poll périmé.
const emitStatus = (state, ts) => ev((st, t) => {
  const seq = Math.max(...window.__EVENTS.map((e) => e.seq)) + 1;
  const event = { seq, ts: t, type: "status_changed", state: st };
  window.__EVENTS.push(event);
  window.__TAURI_INTERNALS__.runCallback(window.__acListeners["session-event"], {
    event: "session-event", payload: { session: "s1", event } });
}, state, ts);

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await ev(() => document.getElementById("btn-connect").click());
await sleep(300);
await p.type("#c-host", "local");
await ev(() => document.getElementById("c-go").click());
await sleep(500);
await p.waitForSelector(".sess", { timeout: 10000 });
await ev(() => document.querySelector(".sess")?.click());
await sleep(800);

// t0 — la session s'ouvre sur l'état error/dead (meta + last_error).
let bd = await badge();
check("t0 badge error", bd && /st-error/.test(bd.cls), JSON.stringify(bd));
check("t0 bandeau lifecycle visible", !(await lifeHidden()));

// t1 — LE BUG : le démon reprend (idle→working) pendant que les events
// live sont manqués. Aucun push : seul le poll list_sessions (~300 ms)
// voit le changement → reconcileOpen doit resynchroniser la vue.
await ev(() => {
  window.__STATE = "working";
  window.__STATE_SINCE = 200;
  window.__LAST_ERROR = null;
});
await sleep(1200); // ≥ 2 ticks watchdog (300 ms) → refresh → reconcile
bd = await badge();
check("t1 badge resynchronisé (working)", bd && /st-working/.test(bd.cls), JSON.stringify(bd));
check("t1 bandeau lifecycle masqué", await lifeHidden());

// t2 — garde anti-rejeu inversée : un event LIVE plus récent que la
// liste (son ts → state_since epoch ≫ list 200) ne doit PAS être
// écrasé par le poll périmé — la session passe idle en live, la
// liste dit encore working/200 : le badge doit rester idle.
// ts avec millisecondes : le live garde un state_since fractionnaire.
await emitStatus("idle", "2026-12-21T08:36:40.500Z");
await sleep(300);
bd = await badge();
check("t2 badge idle après live", bd && /st-idle/.test(bd.cls), JSON.stringify(bd));
// La liste n'a pas encore rattrapé (working/200) : deux ticks de
// reconcile ne doivent pas régresser l'état live plus récent.
await sleep(1200);
bd = await badge();
check("t2 pas de régression par poll périmé", bd && /st-idle/.test(bd.cls), JSON.stringify(bd));

// t2b — deux transitions dans la MÊME seconde (#545 revue) : le live
// idle est à t=…40.500 (state_since fractionnaire), la transition
// suivante (working, manquée côté client) est à …40.800 → la liste
// porte state_since=…40 (epoch SECONDE). Le garde doit comparer à la
// granularité démon (floor) : égalité → la liste gagne, sinon cet
// état resterait figé à jamais.
await ev(() => {
  window.__STATE = "working";
  window.__STATE_SINCE = Math.floor(Date.parse("2026-12-21T08:36:40.500Z") / 1000);
  window.__LAST_ERROR = null;
});
await sleep(1200);
bd = await badge();
check("t2b transition même seconde resynchronisée", bd && /st-working/.test(bd.cls), JSON.stringify(bd));

// t3 — la liste rattrape (idle/epoch entier supérieur) : état
// cohérent, rien à faire.
await ev(() => {
  window.__STATE = "idle";
  window.__STATE_SINCE = Math.floor(Date.parse("2026-12-21T08:36:40.500Z") / 1000) + 1;
  window.__LAST_ERROR = null;
});
await sleep(900);
bd = await badge();
check("t3 badge idle stable", bd && /st-idle/.test(bd.cls), JSON.stringify(bd));

// t4 — error + last_error.kind="dead" (backend agent mort, #518) :
// la réconciliation doit rendre app.alive=false → le bouton
// « Reprendre » (#btn-resume) réapparaît (il est masqué quand
// app.alive). Sans ça la feuille Session proposerait « Mettre en
// veille » sur un backend mort.
await ev(() => {
  window.__STATE = "error";
  window.__STATE_SINCE = Math.floor(Date.parse("2026-12-21T08:36:40.500Z") / 1000) + 2;
  window.__LAST_ERROR = { message: "backend died", kind: "dead",
    at: "2026-12-21T08:36:41Z", count: 1, retry_at: null };
});
await sleep(1200);
bd = await badge();
check("t4 badge error/dead", bd && /st-error/.test(bd.cls), JSON.stringify(bd));
const resumeVisible = await ev(() => {
  const b = document.getElementById("btn-resume");
  return b ? !b.hidden : null;
});
check("t4 Reprendre visible (alive=false)", resumeVisible === true);

// t4b — un status_changed LIVE vers error arrive alors que
// last_error.dead est déjà connu : le handler live ne doit pas
// repasser app.alive à true (backend zombie).
await emitStatus("error", "2026-12-21T08:36:42.000Z");
await sleep(400);
const resumeVisible2 = await ev(() => {
  const b = document.getElementById("btn-resume");
  return b ? !b.hidden : null;
});
check("t4b Reprendre toujours visible après live error", resumeVisible2 === true);

// t5 — entrée de liste DÉGRADÉE (clé last_error absente, minimal_
// session_json) : ne doit ni effacer le last_error connu ni
// repasser alive à true — badge error + Reprendre conservés.
await ev(() => { window.__DEGRADE = true; });
await sleep(1200);
bd = await badge();
check("t5 badge error conservé (entrée dégradée)", bd && /st-error/.test(bd.cls), JSON.stringify(bd));
const resumeVisible3 = await ev(() => {
  const b = document.getElementById("btn-resume");
  return b ? !b.hidden : null;
});
check("t5 Reprendre toujours visible", resumeVisible3 === true);
await ev(() => { window.__DEGRADE = false; });

await b.close();
server.kill();
console.log(failures ? `\n${failures} FAIL` : "\nall pass");
process.exit(failures ? 1 : 0);
