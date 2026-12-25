// Repro #562 — reprise incrémentale au dernier seq reçu après
// reconnexion. Le curseur after_seq ne doit PAS être le dernier seq
// rendu dans le DOM (data-seq) : les tool_call_update n'ont pas de
// nœud propre et les events tamponnés non plus — s'en servir rejoue
// une queue d'events déjà reçus (79 % du journal = updates).
//
// Scénario :
//  t1 — ouverture à froid : le replay subscribe livre le journal
//       (61 tool_call + 62..72 tool_call_update → data-seq max = 61,
//       curseur = 72).
//  t2 — conn-dead + reconnect : le subscribe suivant doit partir de
//       after_seq=72 (curseur), pas 61 (dernier seq rendu).
//  t3 — marqueur refetch (push géant) + mort en vol pendant le
//       rechargement : la vue est vide → rechargement honnête depuis
//       after_seq=0, aucun event perdu ni dupliqué.
//  t5 — reset de journal (nativeId) : after_seq=0, nouveau cycle seul.
//  t6/t7 — replay `skipped` sur reprise : la borne rxSkipBound empêche
//       le curseur de sauter le trou tant que recoverReplay n'a pas
//       reconstruit la fenêtre ; une fois soldée, le skipped devient
//       de l'historique paginable et la reconnexion repart de la queue
//       (15 puis 20), sans retransmettre le trou à chaque flap.
//
// Usage : npm run build && node tests/incr-resume-e2e.mjs
import puppeteer from "puppeteer-core";
import { existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? process.env.CHROME_BIN
  ?? (() => {
    const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
    try {
      const v = readdirSync(dir).sort().pop();
      const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
      return existsSync(p) ? p : "/usr/bin/chromium";
    } catch { return "/usr/bin/chromium"; }
  })();

const MOCK = `(function () {
  try { localStorage.setItem("ac-bganim", "0"); } catch {}
  const J = [];
  for (let s = 1; s <= 60; s++) {
    J.push({ seq: s, ts: "x", type: s % 2 ? "user_message" : "agent_text",
             text: "hist " + s });
  }
  // 61 = tool_call (seul nœud .ev de la queue), 62..72 = updates
  // cumulés — aucun data-seq au-delà de 61 alors que le curseur
  // reçu monte à 72.
  J.push({ seq: 61, ts: "x", type: "tool_call", call_id: "c1",
           title: "Run", status: "running" });
  for (let s = 62; s <= 72; s++) {
    J.push({ seq: s, ts: "x", type: "tool_call_update", call_id: "c1",
             status: "running", excerpt: "o".repeat(s - 60) });
  }
  window.__J = J;
  window.__lastSeq = J.length; // 72 — session_info le sert
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "Incr",
    cwd: "/x", created_at: "2026-10-20T10:00:00Z",
    native_session_id: "n1",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "working" };
  window.__nativeId = "n1"; // /clear, rebind… → nouveau cycle de journal
  window.__subLog = [];       // "session@afterSeq" de chaque subscribe
  window.__txLog = [];        // "afterSeq:octetsRejeu" — mesure #562
  window.__holdEvents = false;
  window.__held = [];
  window.__releaseEvents = () => {
    window.__holdEvents = false;
    for (const f of window.__held.splice(0)) f();
  };
  function rpc(method, args) {
    switch (method) {
      case "queue_list": return { queue: [] };
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info":
        return { meta: { ...SESS, native_session_id: window.__nativeId },
                 pending: [], alive: true,
                 last_seq: window.__lastSeq };
      case "events": {
        const lim = args.limit ?? 200;
        // Compaction simulée : les seqs < __compactBefore ont été
        // physiquement supprimés du journal (tête compactée).
        const cb = window.__compactBefore ?? 0;
        let pool = J.filter((e) => e.seq >= cb);
        if (args.before_seq) pool = pool.filter((e) => e.seq < args.before_seq);
        else if (args.after_seq) pool = pool.filter((e) => e.seq > args.after_seq);
        const page = { events: pool.slice(-lim), last_seq: window.__lastSeq,
                       more: false };
        // Fenêtre de chargement retenue : le test tue la conn pendant
        // que open() attend ses pages (course marquer→mort).
        return window.__holdEvents && args.session === "s1" &&
               !args.before_seq && !args.after_seq && (args.limit ?? 0) >= 100
          ? new Promise((res) => window.__held.push(() => res(page)))
          : page;
      }
      case "daemon_status": return { version: "9.9.9", sessions: 1,
        subscribe_replay: true };
      case "pr_list": return [];
      default: return null;
    }
  }
  let cbId = 0;
  const callbacks = new Map();
  window.__acListeners = {};
  window.__push = (session, event, replay) => {
    const id = window.__acListeners["session-event"];
    if (id == null) return "no-listener";
    const payload = { session, event };
    if (replay) payload.replay = true;
    window.__TAURI_INTERNALS__.runCallback(id, { event: "session-event", payload });
    return "ok";
  };
  window.__emit = (event, payload) => {
    const id = window.__acListeners[event];
    if (id == null) return "no-listener";
    window.__TAURI_INTERNALS__.runCallback(id, { event, payload });
    return "ok";
  };
  // Tue la conn : rejette les call() en vol puis conn-dead — même
  // contrat que conn-bgload-e2e.
  window.__pendingCalls = [];
  window.__dead = () => {
    for (const p of window.__pendingCalls.splice(0)) p(new Error("connexion fermée"), true);
    const id = window.__acListeners["conn-dead"];
    if (id != null) window.__TAURI_INTERNALS__.runCallback(id,
      { payload: { conn: "local", why: "eof test" } });
  };
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback(cb) { const id = ++cbId; callbacks.set(id, cb); return id; },
    runCallback(id, data) { callbacks.get(id)?.(data); },
    convertFileSrc(p) { return p; },
    invoke(cmd, args) {
      const p = Promise.resolve();
      if (cmd === "platform") return p.then(() => "linux");
      if (cmd === "app_version") return p.then(() => "9.9.9");
      if (cmd === "plugin:event|listen") {
        window.__acListeners[args.event] = args.handler;
        return p.then(() => ++cbId);
      }
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => ({ version: "9.9.9", sessions: 1,
          subscribe_replay: true }));
        case "call": {
          const pr = Promise.resolve().then(() => rpc(args.method, args.params ?? {}));
          // Les appels tenus (events pendant __holdEvents) restent
          // rejouables après mort de conn — leur resolve est déjà
          // chaîné, rien à faire ici.
          return pr;
        }
        case "subscribe": {
          const after = Number(args.afterSeq ?? args.after_seq ?? 0);
          const sid = args.session ?? "s1";
          window.__subLog.push(sid + "@" + after);
          // Rejeu borné simulé : __skipReplay = seq de coupure — les
          // events plus vieux (mais > after) sont « skipped », seul le
          // suffixe est poussé (comme SUBSCRIBE_REPLAY_MAX_BYTES).
          const cut = window.__skipReplay ?? 0;
          const all = J.filter((e) => e.seq > after);
          const evs = cut ? all.filter((e) => e.seq >= cut) : all;
          const skipped = all.length - evs.length;
          window.__txLog.push(after + ":" +
            evs.reduce((a, e) => a + JSON.stringify(e).length, 0));
          setTimeout(() => {
            for (const ev of evs) window.__push(sid, ev, true);
          }, 0);
          return p.then(() => ({ replay_capable: true,
            replay_events: evs.length, replay_bytes: 0, skipped,
            last_seq: window.__lastSeq, replay_after: after,
            replay_to: evs.length ? evs[evs.length - 1].seq : after }));
        }
        case "saved_connections": return p.then(() => [{ kind: "local" }]);
        case "ssh_hosts": return p.then(() => []);
        case "other_instances": return p.then(() => []);
        case "ssh_pubkey": return p.then(() => "ssh-ed25519 AAAA x");
        case "check_update": return p.then(() => { throw new Error("offline"); });
        default: return p.then(() => null);
      }
    },
  };
})();`;

const { server, base: BASE } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: CHROMIUM, headless: true,
  args: ["--no-sandbox"], timeout: 120000 });
const p = await b.newPage();
await p.setViewport({ width: 1280, height: 860 });
p.on("console", (m) => { if (m.type() === "error") console.log("[page]", m.text()); });
p.on("pageerror", (e) => console.log("[pageerror]", e.message));
await p.evaluateOnNewDocument(MOCK);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let pass = 0, fail = 0;
function check(name, ok, extra = "") {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
}
const subLog = () => p.evaluate(() => window.__subLog);
const lastDomSeq = () => p.evaluate(() => {
  const els = [...document.querySelectorAll("#events .ev[data-seq]")];
  return els.length ? Math.max(...els.map((e) => Number(e.dataset.seq))) : 0;
});
// Attend le Nième subscribe (reconnect backoff ~2 s + jitter).
const waitSubs = async (n, timeout = 20000) => {
  const t0 = Date.now();
  while (Date.now() - t0 < timeout) {
    const l = await subLog();
    if (l.length >= n) return l;
    await sleep(120);
  }
  return subLog();
};
const waitFor = async (fn, timeout = 20000) => {
  const t0 = Date.now();
  while (Date.now() - t0 < timeout) {
    if (await fn()) return true;
    await sleep(120);
  }
  return false;
};

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await sleep(800);

// t1 — ouverture : le replay subscribe rend le journal. data-seq max
// reste 61 (tool_call) : les 11 updates n'ont pas de nœud propre.
await p.evaluate(() => document.querySelector('.sess[data-sid="s1"]')?.click());
check("t1 subscribe initial", await waitFor(async () =>
  (await subLog()).length === 1));
check("t1 data-seq max = 61 (updates sans nœud)",
  await waitFor(async () => (await lastDomSeq()) === 61),
  "dom=" + (await lastDomSeq()));

// t2 — reconnexion : after_seq = curseur 72, pas dernier rendu 61.
await p.evaluate(() => window.__dead());
const subs2 = await waitSubs(2);
check("t2 second subscribe après reconnexion",
  subs2.length >= 2, JSON.stringify(subs2));
check("t2 after_seq = 72 (curseur reçu, pas 61)",
  subs2[1] === "s1@72", JSON.stringify(subs2));
// Le backlog du 2e subscribe est vide (rien au-delà de 72) — aucune
// retransmission des 11 updates déjà reçus.
await sleep(400);
check("t2 aucun event dupliqué dans le DOM",
  await p.evaluate(() => {
    const seen = new Set();
    for (const e of document.querySelectorAll("#events .ev[data-seq]")) {
      const s = e.dataset.seq;
      if (seen.has(s)) return false;
      seen.add(s);
    }
    return true;
  }));

// Mesure #562 — octets de replay sur la reconnexion. Avant : le
// curseur était le dernier seq RENDU (61) → les 11 tool_call_update
// (62..72) étaient retransmis. Après : curseur = dernier seq REÇU
// (72) → 0 octet de rejeu.
const tx = await p.evaluate(() => window.__txLog);
const baseline = await p.evaluate(() =>
  window.__J.filter((e) => e.seq > 61 && e.seq <= 72)
    .reduce((a, e) => a + JSON.stringify(e).length, 0));
check("mesure : rejeu reconnexion = 0 octet (avant ≈ " + baseline + ")",
  tx[1] === "72:0", JSON.stringify(tx));

// t3 — trou refetch : seq 73 journalisé, poussé comme marqueur géant
// (contenu retenu). Le marqueur déclenche un open forcé (eventsWindow)
// dont le subscribe ne demande que la queue (after_seq = last_seq) —
// le géant revient par pages events. Mort de conn pendant que ces
// pages sont en vol : la vue a été vidée par l'open forcé (cache jeté),
// donc la reconnexion recharge honnêtement depuis après_seq=0 — le
// curseur ne peut pas aider une vue qui n'existe plus. Le point clé :
// aucun event perdu ni dupliqué au final.
await p.evaluate(() => {
  window.__J.push({ seq: 73, ts: "x", type: "agent_text", text: "geant" });
  window.__lastSeq = 73;
  // Marqueur synthétique de la pompe Tauri (push >256 Kio → refetch).
  window.__push("s1", { seq: 73, ts: "x", type: "history_replayed",
                       events: 1, refetch: true });
  window.__holdEvents = true; // les pages du rechargement restent en vol
});
await sleep(600); // open(force) a consommé eventsWindowFor, attend ses pages
await p.evaluate(() => { window.__holdEvents = false; window.__dead(); });
const subs3 = await waitSubs(3);
check("t3 open forcé refetch : subscribe queue seule (after=73)",
  subs3[2] === "s1@73", JSON.stringify(subs3));
const subs4 = await waitSubs(4);
check("t4 reconnexion après mort en vol : subscribe de rechargement",
  subs4.length >= 4, JSON.stringify(subs4));
// La vue ayant été vidée par l'open forcé, le rechargement repart de
// zéro — les 73 events du journal sont re-servis puis rendus une fois.
check("t4 dernier seq rendu = 73 (rien perdu)",
  await waitFor(async () => (await lastDomSeq()) === 73),
  "dom=" + (await lastDomSeq()));
check("t4 aucun event dupliqué dans le DOM",
  await p.evaluate(() => {
    const seen = new Set();
    for (const e of document.querySelectorAll("#events .ev[data-seq]")) {
      const s = e.dataset.seq;
      if (seen.has(s)) return false;
      seen.add(s);
    }
    return true;
  }));

// t5 — reset de journal (nativeId change, /clear/rebind) : le curseur
// de l'ancien cycle ne doit PAS sauter le nouveau — after_seq=0 et le
// DOM ne montre que le nouveau journal.
await p.evaluate(() => {
  window.__nativeId = "n2";
  window.__J.length = 0;
  for (let s = 1; s <= 5; s++) {
    window.__J.push({ seq: s, ts: "x", type: "agent_text",
                      text: "newcycle " + s });
  }
  window.__lastSeq = 5;
});
await p.evaluate(() => window.__dead());
const subs5 = await waitSubs(5);
check("t5 subscribe après reset de journal", subs5.length >= 5,
  JSON.stringify(subs5));
check("t5 after_seq = 0 (nouveau cycle, curseur pas réutilisé)",
  subs5[4] === "s1@0", JSON.stringify(subs5));
check("t5 DOM = nouveau journal seul (max seq 5)",
  await waitFor(async () => (await lastDomSeq()) === 5),
  "dom=" + (await lastDomSeq()));

// t6 — replay `skipped` sur reprise : curseur 5, journal 6..15, mais
// le rejeu borné ne livre que le suffixe 12..15 (6..11 « skipped »).
// recoverReplay reconstruit la fenêtre 8..15 (6,7 compactés) : le
// skipped devient de l'historique paginable → la borne est soldée et
// la SECONDE reconnexion repart du curseur de la queue (15), pas du
// curseur d'origine — sinon chaque flap re-téléchargerait le trou.
await p.evaluate(() => {
  for (let s = 6; s <= 15; s++) {
    window.__J.push({ seq: s, ts: "x", type: "agent_text", text: "j" + s });
  }
  window.__lastSeq = 15;
  window.__skipReplay = 12;   // subscribe ne rejoue que ≥12
  window.__compactBefore = 8; // seqs 6,7 supprimés du journal
});
await p.evaluate(() => window.__dead());
const subs6 = await waitSubs(6);
check("t6 reprise après_seq = curseur 5", subs6[5] === "s1@5",
  JSON.stringify(subs6));
await sleep(600); // pushes + recoverReplay (pages 8..15) écoulés
await p.evaluate(() => window.__dead());
const subs7 = await waitSubs(7);
check("t6b borne soldée : after_seq = 15 (queue reconstruite)",
  subs7[6] === "s1@15", JSON.stringify(subs7));

// t7 — nouveau skipped sur la suite : borne reposée à 15 puis soldée
// à nouveau par la récupération — le cycle ne fige jamais le curseur.
await p.evaluate(() => {
  for (let s = 16; s <= 20; s++) {
    window.__J.push({ seq: s, ts: "x", type: "agent_text", text: "k" + s });
  }
  window.__lastSeq = 20;
  window.__skipReplay = 18; // rejoue ≥18 seulement → 16,17 skipped
});
await p.evaluate(() => window.__dead());
const subs8 = await waitSubs(8);
check("t7 reprise après_seq = 15 (curseur courant)", subs8[7] === "s1@15",
  JSON.stringify(subs8));
await sleep(600);
await p.evaluate(() => window.__dead());
const subs9 = await waitSubs(9);
check("t7b borne soldée : after_seq = 20", subs9[8] === "s1@20",
  JSON.stringify(subs9));

// t8 — recovery interrompue puis ouverture à froid par replay initial :
// la borne skipped ne doit PAS survivre. Pages events tenues →
// recoverReplay de la reprise reste pendu ; le journal « grandit »
// au-delà de REPLAY_WINDOW → la réouverture n'a plus de cache
// couvrable (gap) et reconstruit la fenêtre via le replay initial —
// même soldure que renderHistory/loadLatest. Sans elle, after_seq
// resterait cloué à 20 et chaque flap re-téléchargerait le trou.
await p.evaluate(() => {
  window.__holdEvents = true; // pages events (limit≥100) retenues
  for (let s = 21; s <= 30; s++) {
    window.__J.push({ seq: s, ts: "x", type: "agent_text", text: "m" + s });
  }
  window.__lastSeq = 30;
  window.__skipReplay = 25;   // reprise : seuls 25..30 poussés → skipped
});
await p.evaluate(() => window.__dead());
const subs10 = await waitSubs(10);
check("t8 reprise après_seq = 20 (borne skipped posée)",
  subs10[9] === "s1@20", JSON.stringify(subs10));
await sleep(500); // pushes 25..30 reçus (rxTop=30), recoverReplay en vol
await p.evaluate(() => {
  for (let s = 31; s <= 600; s++) {
    window.__J.push({ seq: s, ts: "x", type: "agent_text", text: "g" + s });
  }
  window.__lastSeq = 600; // last_seq - curseur > REPLAY_WINDOW → gap → froid
});
await p.evaluate(() => window.__dead());
const subs11 = await waitSubs(11);
check("t8 ouverture à froid : replay initial after_seq = 400",
  subs11[10] === "s1@400", JSON.stringify(subs11));
await sleep(800); // 200 events de replay poussés → rxTop = 600
await p.evaluate(() => window.__dead());
const subs12 = await waitSubs(12);
check("t8b borne soldée par replay initial : after_seq = 600",
  subs12[11] === "s1@600", JSON.stringify(subs12));
await p.evaluate(() => { window.__holdEvents = false; window.__releaseEvents(); });

// t9 — coalescing live : dans la même frame, un tool_call_update
// porteur de sortie suivi d'une transition terminale SANS contenu.
// L'ancien coalescing ne gardait que le dernier → l'excerpt était
// perdu alors que rxTop avait compté son seq comme reçu (perte
// durable). Désormais les règles de journal/coalesce.rs s'appliquent
// aussi au live : dernier porteur de sortie conservé.
await p.evaluate(() => {
  const evs = [
    { seq: 601, ts: "x", type: "tool_call", call_id: "c9",
      title: "Run", status: "running" },
    { seq: 602, ts: "x", type: "tool_call_update", call_id: "c9",
      status: "running", excerpt: "sortie-partielle-42" },
    { seq: 603, ts: "x", type: "tool_call_update", call_id: "c9",
      status: "completed" }, // terminal sans contenu
  ];
  for (const e of evs) { window.__J.push(e); window.__push("s1", e, false); }
  window.__lastSeq = 603;
});
await sleep(500); // frame flush : coalescing appliqué
const excerptC9 = () => p.evaluate(() =>
  document.querySelector('.ev[data-call-id="c9"] .tool-out')
    ?.textContent?.includes("sortie-partielle-42") ?? false);
check("t9 excerpt conservé malgré coalescing live (update+terminal)",
  await excerptC9());
await p.evaluate(() => window.__dead());
const subs13 = await waitSubs(13);
check("t9b reconnexion after_seq = 603 (rien à rejouer)",
  subs13[12] === "s1@603", JSON.stringify(subs13));
await sleep(500);
check("t9c sortie toujours rendue après reconnexion", await excerptC9());

console.log(`${pass} PASS, ${fail} FAIL`);
if (fail) {
  console.log("== subLog ==", JSON.stringify(await subLog()));
}
await b.close();
server.kill();
process.exit(fail ? 1 : 0);
