// E2E « envoi sans écho optimiste » — depuis #541/#469 le user_message
// n'apparaît dans le fil QU'À LA REMISE effective à l'agent (journal
// du démon) : Enter vide le champ et inscrit l'envoi dans la zone de
// file (#queue-bar) sans bulle .msg.user ; le vrai user_message la
// crée une seule fois ; un envoi refusé retire l'entrée de file et
// restaure le brouillon.
// Usage : npm run build && node tests/echo-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

// Session s1 ; window.__sendFail fait échouer le RPC send ;
// window.__queue alimente queue_list (barre de file). La « remise » est
// simulée par deliver() : dépile __queue + émet user_message +
// queue_changed (comme le démon à la livraison effective).
const MOCK = `(function () {
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "Echo",
    cwd: "/w", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "working" };
  window.__queue = [];
  window.__sendFail = false;
  window.__rpc = [];
  function rpc(method, args) {
    window.__rpc.push({ method, args });
    switch (method) {
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESS, pending: [], alive: true, last_seq: 1 };
      case "events": return { events: [{ seq: 1, ts: "x", type: "agent_text", text: "hi" }], last_seq: 1 };
      case "queue_list": return { queue: window.__queue.slice() };
      case "send": {
        if (window.__sendFail) throw new Error("send refused");
        window.__queue.push(args.text);
        return { queued: true, queue: window.__queue.slice() };
      }
      case "daemon_status": return { version: "0.9.0", sessions: 1 };
      case "pr_list": return [];
      case "list_components": return [];
      case "list_pinned": return { pinned: [] };
      case "other_instances": return [];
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
p.on("pageerror", (e) => console.log("[pageerror]", (e.stack || e.message)));
await p.evaluateOnNewDocument(MOCK);

let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const click = (sel) => p.evaluate((s) => document.querySelector(s)?.click(), sel);
const userBubbles = (txt) => p.evaluate((t) =>
  [...document.querySelectorAll("#events .msg.user")]
    .filter((n) => n.textContent.includes(t)).length, txt);
const queueBarText = () => p.evaluate(() =>
  document.getElementById("queue-bar")?.textContent ?? "");
const queueBarVisible = () => p.evaluate(() =>
  !document.getElementById("queue-bar")?.hidden);
// Remise effective côté démon : l'entrée sort de prompt_queue
// (queue_changed) et le user_message est journalisé — les deux events
// que le client écoute pour la bulle et la zone de file.
const deliver = (text, seq) => p.evaluate(({ text, seq }) => {
  window.__queue = window.__queue.filter((t) => t !== text);
  const fire = (event) => {
    const id = window.__acListeners["session-event"];
    window.__TAURI_INTERNALS__.runCallback(id, { event: "session-event", payload: {
      session: "s1", event } });
  };
  fire({ seq, ts: "x", type: "queue_changed" });
  fire({ seq: seq + 1, ts: "x", type: "user_message", text });
}, { text, seq });

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await click("#btn-connect"); await sleep(300);
await p.select("#c-kind", "local");
await click("#c-go"); await sleep(1200);
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(1200);

// --- envoi : pas de bulle avant remise, retour visuel = zone de file ---
await p.type("#input", "hello echo");
await click("#btn-send");
await sleep(200);
check("aucune bulle user avant la remise (#541)", (await userBubbles("hello echo")) === 0);
check("champ vidé après envoi", (await p.$eval("#input", (n) => n.value)) === "");
check("envoi visible dans la zone de file", await queueBarVisible() &&
  (await queueBarText()).includes("hello echo"), await queueBarText());

// --- remise : le user_message journalisé crée la bulle, une seule ------
await deliver("hello echo", 2);
await sleep(300);
check("user_message réel → une seule bulle user",
  (await userBubbles("hello echo")) === 1);
check("file vidée après livraison", !(await queueBarVisible()),
  await queueBarText());

// --- second envoi en file : toujours pas de bulle, file visible ---------
await p.type("#input", "queued msg");
await click("#btn-send");
await sleep(200);
check("envoi en file → aucune bulle anticipée",
  (await userBubbles("queued msg")) === 0);
check("barre de file visible (représentation file distincte)",
  await queueBarVisible());

// --- erreur RPC : l'entrée de file est purgée + brouillon restauré ------
await p.evaluate(() => { window.__sendFail = true; });
await p.type("#input", "bad msg");
await click("#btn-send");
await sleep(300);
check("aucune bulle pour l'envoi refusé",
  (await userBubbles("bad msg")) === 0);
check("brouillon restauré dans le champ",
  (await p.$eval("#input", (n) => n.value)).includes("bad msg"),
  await p.$eval("#input", (n) => n.value));
check("la zone de file ne contient plus que « queued msg »",
  (await queueBarText()).includes("queued msg") &&
  !(await queueBarText()).includes("bad msg"),
  await queueBarText());

// --- livraison du message en file : la bulle arrive à la remise ---------
await deliver("queued msg", 4);
await sleep(300);
check("livraison → une seule bulle, file refermée",
  (await userBubbles("queued msg")) === 1 && !(await queueBarVisible()));

await b.close();
server.kill();
console.log(`\n${pass} PASS, ${fail} FAIL`);
process.exit(fail ? 1 : 0);
