// E2E « clé outil = activité » — la classe tool-active (animation de la
// clé) suit le statut ACP pending/running tant que la session est
// vivante : running → pulse, tool_call_update terminal → statique,
// has-new (sortie non lue, bloc replié) reste une pastille SANS
// animation, status_changed dead coupe l'animation d'un « running »
// journalisé, et le rejeu d'un journal soldé ne réanime rien.
// Usage : npm run build && node tests/tool-active-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

// Journal mutable : les events live poussés y sont ajoutés pour que le
// rechargement (rejeu d'historique) reparte du même état.
const MOCK = `(function () {
  // Journal persistant (localStorage) : les events live poussés survivent
  // au rechargement — le rejeu d'historique repart du même état.
  const saved = (() => { try { return JSON.parse(localStorage.getItem("__tl") || "null"); } catch { return null; } })();
  window.__EVENTS = saved?.events ?? [
    { seq: 1, ts: "x", type: "user_message", text: "lance un shell long" },
    { seq: 2, ts: "x", type: "tool_call", call_id: "c1",
      title: "Run make release", status: "running", excerpt: "" },
    { seq: 3, ts: "x", type: "tool_call", call_id: "c2",
      title: "Read README.md", status: "done", excerpt: "readme" },
  ];
  window.__STATE = saved?.state ?? "working";
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "Tools",
    cwd: "/w", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: window.__STATE, native_session_id: "nat-1" };
  window.__rpc = [];
  function rpc(method, args) {
    window.__rpc.push({ method, args });
    switch (method) {
      case "list_sessions": return [{ ...SESS, state: window.__STATE }];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: { ...SESS, state: window.__STATE },
        pending: [], alive: window.__STATE !== "dead", last_seq: window.__EVENTS.length };
      // Auto-resume : le process repart → la session redevient vivante.
      case "resume_session": window.__STATE = "working"; return { session: "s1" };
      case "events": {
        // Contrat réel : before_seq/after_seq exclusifs + limit ; sans
        // curseur = queue du journal (bornée).
        let out = window.__EVENTS;
        if (args.before_seq != null)
          out = out.filter((e) => e.seq < args.before_seq).slice(-args.limit);
        else if (args.after_seq != null)
          out = out.filter((e) => e.seq > args.after_seq).slice(0, args.limit);
        else out = out.slice(-args.limit ?? out.length);
        return { events: out, last_seq: window.__EVENTS.length,
          more: args.before_seq != null && out.length >= args.limit };
      }
      case "search_events": {
        const q = String(args.query ?? "").toLowerCase();
        const matches = window.__EVENTS
          .filter((e) => JSON.stringify(e).toLowerCase().includes(q))
          .map((e) => ({ seq: e.seq, ts: e.ts, type: e.type,
            excerpt: String(e.text ?? e.title ?? "").slice(0, 80) }))
          .slice(0, args.limit ?? 100);
        return { matches, next_before: 0, done: true, scanned: window.__EVENTS.length };
      }
      case "queue_list": return { queue: [] };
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

let failures = 0;
const check = (name, ok, extra = "") => {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${extra ? ` — ${extra}` : ""}`);
  if (!ok) failures++;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const ev = (fn, ...args) => p.evaluate(fn, ...args);

// État DOM du bloc outil c1 : classes du head + animation calculée de
// l'icône + pastille has-new.
const toolState = (callId) => ev((cid) => {
  const d = document.querySelector(`.ev.tool[data-call-id="${cid}"]`);
  if (!d) return null;
  const head = d.querySelector(".tool-head");
  const ico = d.querySelector(".tool-ico");
  return {
    active: head.classList.contains("tool-active"),
    hasNew: head.classList.contains("has-new"),
    badge: head.querySelector(".badge")?.className ?? "",
    anim: getComputedStyle(ico).animationName,
    open: d.classList.contains("open"),
  };
}, callId);

// Pousse un event live (session-event) ET l'ajoute au journal mocké.
const emit = (event) => ev((e) => {
  window.__EVENTS.push(e);
  localStorage.setItem("__tl", JSON.stringify({ events: window.__EVENTS, state: window.__STATE }));
  const id = window.__acListeners["session-event"];
  window.__TAURI_INTERNALS__.runCallback(id, {
    event: "session-event", payload: { session: "s1", event: e } });
}, event);
// Variante batch : un seul evaluate pour N events (les syslines de
// remplissage ne doivent pas coûter un round-trip chacune).
const emitMany = (events) => ev((list) => {
  const id = window.__acListeners["session-event"];
  for (const e of list) {
    window.__EVENTS.push(e);
    window.__TAURI_INTERNALS__.runCallback(id, {
      event: "session-event", payload: { session: "s1", event: e } });
  }
  localStorage.setItem("__tl", JSON.stringify({ events: window.__EVENTS, state: window.__STATE }));
}, events);

await p.evaluateOnNewDocument(MOCK);
await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await ev(() => document.getElementById("btn-connect").click());
await sleep(300);
await p.type("#c-host", "local");
await ev(() => document.getElementById("c-go").click());
await sleep(1200);
await ev(() => document.querySelector(".sess")?.click());
await sleep(1200);

// --- Rejeu initial : c1 running → animée ; c2 done → statique ------------
let s1 = await toolState("c1");
check("rejeu : tool running → tool-active", s1?.active === true, JSON.stringify(s1));
check("rejeu : tool running → pulse sur la clé", s1?.anim === "pulse", s1?.anim);
let s2 = await toolState("c2");
check("rejeu : tool done → pas de tool-active", s2?.active === false, JSON.stringify(s2));
check("rejeu : tool done → aucune animation", s2?.anim === "none", s2?.anim);

// --- Update running avec sortie, bloc replié → actif + has-new ----------
await emit({ seq: 4, ts: "x", type: "tool_call_update", call_id: "c1",
  status: "running", excerpt: "gcc -o app main.c\n" });
await sleep(400);
s1 = await toolState("c1");
check("update running : tool-active conservé", s1?.active === true, JSON.stringify(s1));
check("update running : has-new posé (non lu)", s1?.hasNew === true, JSON.stringify(s1));
check("update running : pulse toujours liée à l'activité", s1?.anim === "pulse", s1?.anim);

// --- Update terminal done + sortie → animation coupée, has-new reste ---
await emit({ seq: 5, ts: "x", type: "tool_call_update", call_id: "c1",
  status: "done", excerpt: "gcc -o app main.c\nbuild ok\n" });
await sleep(400);
s1 = await toolState("c1");
check("update done : tool-active retiré", s1?.active === false, JSON.stringify(s1));
check("update done : badge st-done", s1?.badge.includes("st-done"), s1?.badge);
check("update done : plus d'animation sur la clé", s1?.anim === "none", s1?.anim);
check("update done : has-new conservé (pastille statique)", s1?.hasNew === true, JSON.stringify(s1));

// has-new ne doit JAMAIS animer : même replié, la clé ne pulse pas.
check("has-new seul : animation none", s1?.anim === "none", s1?.anim);

// --- Déplier le bloc → la pastille « non lu » tombe ---------------------
await ev(() => document.querySelector('.ev.tool[data-call-id="c1"] .tool-head')?.click());
await sleep(200);
s1 = await toolState("c1");
check("ouverture : has-new retiré", s1?.hasNew === false && s1?.open === true, JSON.stringify(s1));

// --- Session meurt avec un tool « running » → animation coupée ---------
await emit({ seq: 6, ts: "x", type: "tool_call", call_id: "c3",
  title: "Run make test", status: "running", excerpt: "" });
await sleep(400);
const s3a = await toolState("c3");
check("tool running live : tool-active posé", s3a?.active === true, JSON.stringify(s3a));
await emit({ seq: 7, ts: "x", type: "status_changed", state: "dead" });
await sleep(400);
const s3b = await toolState("c3");
check("session dead : tool-active retiré malgré status running",
  s3b?.active === false, JSON.stringify(s3b));
check("session dead : plus d'animation", s3b?.anim === "none", s3b?.anim);

// --- Rejeu complet (rechargement) : session morte → AUTO-RESUME ------
// Le scénario du review : session rouverte alors que __STATE=dead →
// openInner reprend l'agent (resume_session → vivante) AVANT de rendre
// l'historique. Le tool c3 « running » journalisé seq6 est orphelin
// (frontière status_changed dead seq7) : il ne doit PAS ré-animer même
// avec app.alive === true — le process qui le portait est mort.
// Placé ICI, journal encore petit (seqs 1..7) : après reload la page
// initiale (200 events) rend c1/c3 — la section ancrée ci-dessous
// portera le journal à ~300 events et les évincent de la queue.
await ev(() => {
  window.__STATE = "dead";
  localStorage.setItem("__tl", JSON.stringify({ events: window.__EVENTS, state: "dead" }));
});
await p.reload({ waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await ev(() => document.getElementById("btn-connect").click());
await sleep(300);
await p.type("#c-host", "local");
await ev(() => document.getElementById("c-go").click());
await sleep(1200);
await ev(() => document.querySelector(".sess")?.click());
await sleep(2000); // session_info + auto-resume + rechargement historique
const resumed = await ev(() => window.__STATE);
check("auto-resume : session redevenue vivante", resumed === "working", resumed);
const r1 = await toolState("c1");
const r3 = await toolState("c3");
check("rejeu soldé : c1 done → statique", r1?.active === false && r1?.anim === "none",
  JSON.stringify(r1));
check("auto-resume : c3 running orphelin → pas d'animation",
  r3?.active === false && r3?.anim === "none", JSON.stringify(r3));

// Un tool du NOUVEAU cycle (post-frontière seq7) doit, lui, animer :
// la frontière ne doit pas bloquer l'activité légitime.
await emit({ seq: 8, ts: "x", type: "tool_call", call_id: "c4",
  title: "Run npm test", status: "running", excerpt: "" });
await sleep(400);
const r4 = await toolState("c4");
check("post-resume : nouveau tool running → tool-active",
  r4?.active === true && r4?.anim === "pulse", JSON.stringify(r4));
check("post-resume : orphelin c3 toujours statique",
  (await toolState("c3"))?.active === false);

// --- Vue ancrée (saut de recherche) : fenêtre sans la frontière ------
// Journal poussé à ~300 events : TOUS rendus en live (les syslines se
// replient mais chaque seq garde son nœud) — un saut sur un seq déjà
// rendu prendrait le fast-path et ne testerait rien. Deux sauts :
//   A) « gcc » → 1er match = seq4 (tool_call_update, SANS nœud propre)
//      → vrai jumpToSeq → fenêtre seqs 1..44, c5 évincé du DOM ;
//   B) « anchored » → c5 seq150 absent → vrai jumpToSeq → fenêtre
//      seqs 111..190. La frontière seq250 (mort) est HORS fenêtre →
//      toolBoundarySeq=0 → sans suspension, c5 pulserait à tort
//      (status running + session vivante) : le faux signal visé.
// Layout : c4 running seq8 (post-resume) < c5 running seq150 <
// frontière dead seq250 < c6 running seq280 < fin seq299.
const filler = (from, to) =>
  Array.from({ length: to - from + 1 }, (_, i) => ({
    seq: from + i, ts: "x", type: "system", text: `sysline ${from + i}` }));
await emitMany(filler(9, 149));
await emit({ seq: 150, ts: "x", type: "tool_call", call_id: "c5",
  title: "Run anchored shell", status: "running", excerpt: "" });
await emitMany(filler(151, 249));
await emit({ seq: 250, ts: "x", type: "status_changed", state: "dead" });
await emit({ seq: 251, ts: "x", type: "status_changed", state: "working" });
await emitMany(filler(252, 279));
await emit({ seq: 280, ts: "x", type: "tool_call", call_id: "c6",
  title: "Run tail job", status: "running", excerpt: "" });
await emitMany(filler(281, 299));
await sleep(600);
const s5live = await toolState("c5");
check("pré-saut : c5 orphelin (mort seq250) → statique",
  s5live?.active === false, JSON.stringify(s5live));
const s6live = await toolState("c6");
check("pré-saut : c6 post-frontière → tool-active",
  s6live?.active === true && s6live?.anim === "pulse", JSON.stringify(s6live));

// Saut A : « gcc » matche seq4 (tool_call_update sans nœud .ev) →
// jumpToSeq prend le vrai chemin (fetch before/after + clearConv).
await ev(() => document.getElementById("btn-search").click());
await p.type("#search-input", "gcc");
await sleep(1200); // debounce + search_events + jumpToSeq(4)
const evicted = await ev(() =>
  document.querySelector('.ev.tool[data-call-id="c5"]') === null);
check("saut A : fenêtre 1..44 → c5 évincé du DOM", evicted === true);

// Saut B : « anchored » → jumpToSeq(150) → fenêtre 111..190 sans la
// frontière seq250. L'input est vidé puis retapé (auto-goto(0)).
await ev(() => {
  const i = document.getElementById("search-input");
  i.value = "";
  i.dispatchEvent(new Event("input", { bubbles: true }));
});
await sleep(400);
await p.type("#search-input", "anchored");
await sleep(1200);
const a5 = await toolState("c5");
check("vue ancrée : c5 running, fenêtre sans frontière → suspendu",
  a5 != null && a5.active === false && a5.anim === "none", JSON.stringify(a5));
const anchored = await ev(() => ({
  btn: !document.getElementById("btn-bottom")?.hidden,
}));
check("vue ancrée : bouton retour-au-présent affiché", anchored.btn === true,
  JSON.stringify(anchored));

// Preuve comportementale de l'ancrage : un event live (seq300) est
// tamponné dans pendingLive, PAS rendu — hasMoreNewer déroute
// appendEvent. Sans ancrage il apparaîtrait dans le DOM.
await emit({ seq: 300, ts: "x", type: "system", text: "post-jump marker" });
await sleep(400);
const buffered = await ev(() =>
  document.querySelector('.ev[data-seq="300"]') === null);
check("vue ancrée : event live tamponné (seq300 absent)", buffered === true);

// Retour au présent (⇥) : queue complète rechargée — frontière seq250
// connue → c5 orphelin statique ; c6 post-frontière re-pulse ; le
// tampon seq300 est rendu.
await ev(() => document.getElementById("btn-bottom")?.click());
await sleep(1500);
const b5 = await toolState("c5");
const b6 = await toolState("c6");
check("retour présent : c5 orphelin toujours statique",
  b5?.active === false && b5?.anim === "none", JSON.stringify(b5));
check("retour présent : c6 post-frontière → tool-active + pulse",
  b6?.active === true && b6?.anim === "pulse", JSON.stringify(b6));
const flushed = await ev(() =>
  document.querySelector('.ev[data-seq="300"]') !== null);
check("retour présent : tampon seq300 rendu", flushed === true);

// --- Fin de tour : tool sans update terminal → idle = frontière -----
// Le démon solde les tools « en vol » à la fin du dernier prompt :
// un running sans tool_call_update terminal suivi de status_changed
// idle est un RELIQUAT — la clé ne doit plus pulser (live + rejeu).
// idle n'est pas une mort : un tool du tour SUIVANT (seq postérieur)
// doit, lui, animer.
await emit({ seq: 301, ts: "x", type: "tool_call", call_id: "c7",
  title: "Run interrupted job", status: "running", excerpt: "" });
await sleep(400);
const i7a = await toolState("c7");
check("idle-test : tool running live → tool-active",
  i7a?.active === true && i7a?.anim === "pulse", JSON.stringify(i7a));
await emit({ seq: 302, ts: "x", type: "status_changed", state: "idle" });
await sleep(400);
const i7b = await toolState("c7");
check("idle-test : status_changed idle → tool-active retiré",
  i7b?.active === false && i7b?.anim === "none", JSON.stringify(i7b));
await emit({ seq: 303, ts: "x", type: "tool_call", call_id: "c8",
  title: "Run next turn job", status: "running", excerpt: "" });
await sleep(400);
const i8a = await toolState("c8");
check("idle-test : tool post-idle (nouveau tour) → tool-active",
  i8a?.active === true && i8a?.anim === "pulse", JSON.stringify(i8a));

// Rejeu : journal 303 events, page initiale = seqs 104..303 → c7, la
// frontière idle seq302 et c8 sont tous dans la fenêtre.
await p.reload({ waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await ev(() => document.getElementById("btn-connect").click());
await sleep(300);
await p.type("#c-host", "local");
await ev(() => document.getElementById("c-go").click());
await sleep(1200);
await ev(() => document.querySelector(".sess")?.click());
await sleep(2000);
const j7 = await toolState("c7");
const j8 = await toolState("c8");
check("rejeu idle : c7 running orphelin → statique",
  j7?.active === false && j7?.anim === "none", JSON.stringify(j7));
check("rejeu idle : c8 post-frontière → tool-active + pulse",
  j8?.active === true && j8?.anim === "pulse", JSON.stringify(j8));

// --- Fin de tour avec compaction : compacting = même frontière -----
// prompt.rs : fin du dernier prompt → tool_inflight soldé, puis
// `compacting` si une compaction agent-side continue (jusqu'au timeout
// de 10 min) — un running sans update terminal ne doit pas pulser
// pendant ce temps. Un tool postérieur (compaction finie, nouveau
// tour) doit, lui, animer.
await emit({ seq: 304, ts: "x", type: "tool_call", call_id: "c9",
  title: "Run pre-compact job", status: "running", excerpt: "" });
await sleep(400);
const c9a = await toolState("c9");
check("compact-test : tool running live → tool-active",
  c9a?.active === true && c9a?.anim === "pulse", JSON.stringify(c9a));
await emit({ seq: 305, ts: "x", type: "status_changed", state: "compacting" });
await sleep(400);
const c9b = await toolState("c9");
check("compact-test : status_changed compacting → tool-active retiré",
  c9b?.active === false && c9b?.anim === "none", JSON.stringify(c9b));
await emit({ seq: 306, ts: "x", type: "tool_call", call_id: "c10",
  title: "Run post-compact job", status: "running", excerpt: "" });
await sleep(400);
const c10a = await toolState("c10");
check("compact-test : tool post-compacting → tool-active",
  c10a?.active === true && c10a?.anim === "pulse", JSON.stringify(c10a));

// --- Session supprimée : session_deleted → markGone → plus d'anim --
// Éphémère, jamais journalisé : aucune frontière par seq ne couvre ce
// cas — markGone doit éteindre tool-active explicitement (process
// tué côté serveur, vue figée mais lisible). EN DERNIER : après cet
// event app.current est null, plus rien ne rend.
await emit({ seq: 307, ts: "x", type: "session_deleted" });
await sleep(500);
const g8 = await toolState("c10");
check("session supprimée : tool-active retiré (vue figée)",
  g8 != null && g8.active === false && g8.anim === "none", JSON.stringify(g8));

await b.close();
server.kill();
console.log(failures ? `\n${failures} échec(s)` : "\nOK");
process.exit(failures ? 1 : 0);
