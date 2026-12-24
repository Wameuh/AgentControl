// Repro #61 — « l'historique d'une session disparaît à l'affichage ».
// La session stream un flux mixte (textes, pensées, tool calls, updates,
// usage_update masqués, status) puis des triggers suspects sont injectés
// un à un ; un MutationObserver compte les suppressions de nœuds .ev et
// les attribue au trigger qui les a provoquées.
// Usage : npm run build && node tests/hist-loss-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

// Journal + contrôle total des pushes. window.__push(ev) émet un
// session-event ; __J est le journal servi par events/session_info.
const MOCK = `(function () {
  // Fond animé (mesh-bg) off : sa boucle rAF non cadencée dévie des
  // centaines de tris canvas en software-rendu headless et affame les
  // evaluate/waitForFunction du test — sans rapport avec le scénario.
  try { localStorage.setItem("ac-bganim", "0"); } catch {}
  const J = [];
  for (let s = 1; s <= 60; s++) {
    J.push({ seq: s, ts: "x", type: s % 2 ? "user_message" : "agent_text",
             text: "hist " + s });
  }
  // Marqueur de refill journalisé DANS la fenêtre initiale : le subscribe
  // d'ouverture à froid le rejoue en live — ne doit PAS re-déclencher
  // un open forcé (boucle de rechargement, revue PR #619).
  J[54] = { seq: 55, ts: "x", type: "history_replayed", events: 20 };
  window.__J = J;
  const SESS = { id: "s1", conn: "local", agent: "devin", title: "HistLoss",
    cwd: "/x", created_at: "2026-10-20T10:00:00Z", native_session_id: "n1",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "working" };
  const OTHER = { ...SESS, id: "s2", title: "Autre" };
  window.__missingCurrent = false;
  window.__lastSeq = J.length;
  window.__subscribes = 0;
  // Seq presents dans ce set sont émis comme marqueur synthétique
  // history_replayed{refetch:true} — le contrat de la pompe Tauri
  // pour les pushes >256 Kio (connect.rs PUSH_GIANT_BYTES).
  window.__refetchSeqs = null;
  // ?legacysub=1 → subscribe répond comme un démon pré-#346 : skipped
  // présent mais AUCun champ de borne octet (replay_events/bytes/
  // replay_after) — le client doit retomber sur les pages events.
  window.__legacySub = location.search.includes("legacysub");
  // ?omitreplayto=1 → réponse capable (replay_events/bytes/after) mais
  // SANS replay_to — démon post-#346 pré-#619.
  window.__omitReplayTo = location.search.includes("omitreplayto");
  window.__eventsCalls = 0;
  // Borne octets du démon (bound_events_page) : suffixe de pool
  // tenant dans budget, au moins un event — reflète la troncature
  // réelle des pages events (fenêtre ET scroll before_seq).
  window.__tail = (pool, budget) => {
    let bytes = 0, start = pool.length;
    while (start > 0) {
      const size = JSON.stringify(pool[start - 1]).length + 1; // fixture ASCII
      if (start < pool.length && bytes + size > budget) break;
      bytes += size;
      start--;
    }
    return pool.slice(start);
  };
  function rpc(method, args) {
    // Compteurs d'effets de bord de contrôle — le rejeu subscribe ne
    // doit pas les multiplier (#619 revue r10).
    if (method === "queue_list")
      window.__queueCalls = (window.__queueCalls ?? 0) + 1;
    if (method === "list_sessions")
      window.__listCalls = (window.__listCalls ?? 0) + 1;
    switch (method) {
      case "queue_list": return { queue: [] };
      case "list_sessions":
        return window.__missingCurrent ? [OTHER] : [SESS, OTHER];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": {
        const m = args.session === "s2" ? OTHER : SESS;
        // last_seq ≥ contenu du journal ET ≥ tout seq poussé — sinon
        // staleCache (lastSeq > last_seq) croirait à un reset.
        const r = { meta: m, pending: [], alive: true,
          last_seq: Math.max(J.length, window.__lastSeq) };
        // Délai simulé : fenêtre pendant laquelle des pushes live peuvent
        // s'intercaler dans le rechargement de open().
        return window.__delayInfo
          ? new Promise((res) => setTimeout(() => res(r), 700))
          : r;
      }
      case "events": {
        window.__eventsCalls++;
        // Page « fenêtre » (sans curseur, limit INITIAL_PAGE) =
        // loadInitialWindow — le prefetch tail appelle events sans
        // curseur aussi mais avec une toute petite limite, et le
        // scroll-up porte toujours before_seq.
        if (!args.before_seq && !args.after_seq && (args.limit ?? 0) >= 100)
          window.__eventsHeadCalls = (window.__eventsHeadCalls ?? 0) + 1;
        const lim = args.limit ?? 200;
        let pool = J;
        if (args.before_seq) pool = J.filter((e) => e.seq < args.before_seq);
        else if (args.after_seq) pool = J.filter((e) => e.seq > args.after_seq);
        // __bytePages : borne octets du démon — TOUTE page sans
        // after_seq (fenêtre limit 200 ET scroll before_seq limit 50)
        // tronquée à 48 Kio depuis la fin ; more = suite disponible.
        let page;
        if (window.__bytePages && args.session === "s1" && !args.after_seq) {
          pool = pool.slice(-lim);
          const evs = window.__tail(pool, 48 * 1024);
          page = { events: evs, last_seq: window.__lastSeq,
                   more: pool.length > evs.length };
        } else {
          page = { events: pool.slice(-lim), last_seq: window.__lastSeq };
        }
        // __holdEvents : les pages « fenêtre courante » (limit 200, sans
        // before_seq) peuvent être retenues — T22/T23 pilotent la
        // récupération de rejeu. Chaque appel tenu empile son resolve ;
        // la page est figée à l'appel (la « vieille » réponse reste vieille
        // même si __J change avant le release). Le garde
        // __subscribeCalls ne retient que les requêtes postérieures à un
        // subscribe — la récupération de rejeu — jamais le chargement
        // initial de open().
        return window.__holdEvents && args.session === "s1" &&
               !args.before_seq && lim === 200 &&
               window.__subscribeCalls?.length
          ? new Promise((resolve) => {
              (window.__held ??= []).push(() => resolve(page));
            })
          : page;
      }
      case "daemon_status": return { version: "9.9.9", sessions: 2,
        subscribe_replay: !window.__legacySub };
      case "pr_list": return [];
      default: return null;
    }
  }
  let cbId = 0;
  const callbacks = new Map();
  window.__acListeners = {};
  // 3e arg replay : le démon marque les pushes du rattrapage journal
  // subscribe (backlog) — le client doit coalescer leurs effets de
  // bord de contrôle au lieu d'un RPC par event (#619 revue r10).
  window.__push = (session, event, replay) => {
    const id = window.__acListeners["session-event"];
    if (id == null) return "no-listener";
    const payload = { session, event };
    if (replay) payload.replay = true;
    window.__TAURI_INTERNALS__.runCallback(id, {
      event: "session-event", payload });
    return "ok";
  };
  // Émet n'importe quel event Tauri écouté par le front (ex.
  // session-replay-gap) — même contrat {event, payload} que __push.
  window.__emit = (event, payload) => {
    const id = window.__acListeners[event];
    if (id == null) return "no-listener";
    window.__TAURI_INTERNALS__.runCallback(id, { event, payload });
    return "ok";
  };
  // Résout toutes les pages events tenues et désarme __holdEvents.
  window.__held = [];
  window.__releaseEvents = () => {
    window.__holdEvents = false;
    const fns = window.__held.splice(0);
    for (const f of fns) f();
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
        case "connect": return p.then(() => ({ version: "9.9.9", sessions: 2,
          servers: 1,
          // Capability daemon_status.subscribe_replay (#619) : le
          // démon borne son replay et annonce ses mesures — sauf en
          // mode legacy (?legacysub=1), où le client doit rester sur
          // les pages events.
          subscribe_replay: !window.__legacySub }));
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": {
          if (window.__subscribe) return window.__subscribe(args);
          window.__subscribes++;
          // Tracé aussi dans __subscribeCalls : le garde de __holdEvents
          // exige un subscribe passé — sans ça les tests qui ne
          // surchargent pas __subscribe (t24) ne peuvent retenir les
          // pages de la récupération.
          (window.__subscribeCalls ??= []).push(args);
          (window.__subLog ??= []).push(
            (args.session ?? "s1") + "@" +
            (args.afterSeq ?? args.after_seq ?? 0));
          // Journal < INITIAL_PAGE → after=0 : tout le journal est
          // rejoué par le subscribe (#555), pas de pages events.
          const after = Number(args.afterSeq ?? args.after_seq ?? 0);
          const evs = J.filter((e) => e.seq > after);
          const sid = args.session ?? "s1";
          const giant = window.__refetchSeqs;
          // Surcharge one-shot pour simuler la course refill-pendant-
          // read_tail : replay_to < last_seq (#619 revue r3).
          const replayTo = window.__replayTo ?? null;
          window.__replayTo = null;
          setTimeout(() => {
            for (const ev of evs) {
              // Backlog journal → replay:true. Le marqueur refetch
              // synthétique (géant) repart SANS le flag — la pompe
              // Tauri le reconstruit hors envelople Push.
              if (giant && giant.has(ev.seq)) {
                window.__push(sid, { seq: ev.seq, ts: ev.ts,
                  type: "history_replayed", events: 1, refetch: true });
              } else {
                window.__push(sid, ev, true);
              }
            }
          }, 0);
          const lastSeq = Math.max(window.__lastSeq, 0,
            ...J.map((e) => e.seq ?? 0));
          if (window.__legacySub) {
            // Démon pré-#346 : replay borné en EVENTS seulement —
            // skipped présent, aucun champ de borne octet.
            return p.then(() => ({ subscribed: sid, skipped: 0,
              last_seq: lastSeq }));
          }
          return p.then(() => ({
            replay_capable: true, replay_events: evs.length, replay_bytes: 0,
            skipped: 0,
            last_seq: lastSeq,
            replay_after: after,
            replay_to: window.__omitReplayTo ? null :
              (replayTo ??
                (evs.length ? evs[evs.length - 1].seq : after)) }));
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
// timeout de lancement large : sous forte charge le binaire
// chrome-headless-shell peut mettre >30 s à répondre sur son WS.
const b = await puppeteer.launch({ executablePath: CHROMIUM, headless: true,
  args: ["--no-sandbox"], timeout: 120000 });
const p = await b.newPage();
await p.setViewport({ width: 1280, height: 860 });
p.on("console", (m) => { if (m.type() === "error") console.log("[page]", m.text()); });
p.on("pageerror", (e) => console.log("[pageerror]", e.message));
await p.evaluateOnNewDocument(MOCK);

// Compteur de suppressions de nœuds .ev attribué au trigger courant.
await p.evaluateOnNewDocument(() => {
  window.__removed = {};   // trigger -> [seqs]
  window.__added = {};     // trigger -> nb
  window.__trigger = "boot";
  window.__armed = false;
  const arm = () => {
    if (window.__armed) return;
    const el = document.getElementById("events");
    if (!el) return;
    window.__armed = true;
    new MutationObserver((muts) => {
      const t = window.__trigger;
      for (const m of muts) {
        for (const n of m.removedNodes) {
          if (n.nodeType === 1) {
            if (n.classList?.contains("ev"))
              (window.__removed[t] ??= []).push(n.dataset.seq ?? "?");
            n.querySelectorAll?.(".ev").forEach((x) =>
              (window.__removed[t] ??= []).push(x.dataset.seq ?? "?"));
          }
        }
        for (const n of m.addedNodes) {
          if (n.nodeType === 1) {
            if (n.classList?.contains("ev")) window.__added[t] = (window.__added[t] ?? 0) + 1;
            window.__added[t] = (window.__added[t] ?? 0) +
              (n.querySelectorAll?.(".ev").length ?? 0);
          }
        }
      }
    }).observe(el, { childList: true, subtree: true });
  };
  window.__arm = arm;
});

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};

const st = () => p.evaluate(() => {
  const evs = [...document.querySelectorAll("#events .ev")];
  return {
    n: evs.length,
    visible: evs.filter((e) => !e.hidden).length,
    first: evs[0]?.dataset.seq, last: evs[evs.length - 1]?.dataset.seq,
  };
});
const removed = () => p.evaluate(() => window.__removed);
const added = () => p.evaluate(() => window.__added);
const push = (session, e) => p.evaluate((s, e) =>
  window.__push(s, e), session, e);
const trig = (t) => p.evaluate((t) => { window.__trigger = t; }, t);

await p.goto(BASE + "/", { waitUntil: "networkidle0", timeout: 120000 });
await p.waitForSelector("#btn-connect", { timeout: 60000 });
await p.evaluate(() => window.__arm());
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
// Cliquer la session « HistLoss » (s1) — la sidebar trie par titre,
// « Autre » (s2) passerait sinon en premier.
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("HistLoss"));
  (row ?? rows[0])?.click();
});
await sleep(1500);

let s = await st();
console.log("open:", JSON.stringify(s));
check("open : historique rendu", s.n >= 55, JSON.stringify(s));
// Le history_replayed du journal (seq 55) est rejoué par le subscribe :
// il doit être rendu comme sysline SANS re-déclencher d'open — sinon
// boucle (le reopen redemande la même fenêtre, #555 revue).
const subsOpen = await p.evaluate(() => window.__subscribes);
const m55 = await p.evaluate(() =>
  document.querySelectorAll('#events .ev[data-seq="55"]').length);
check("open : marqueur rejoué → 1 seul subscribe", subsOpen === 1,
  `subscribes=${subsOpen}`);
check("open : marqueur rendu une fois", m55 === 1, `count=${m55}`);

// --- Trigger 1 : burst live mixte (stream actif réaliste) ---
await trig("t1-burst");
for (let i = 0; i < 30; i++) {
  const e = await p.evaluate((i) => ({
    seq: ++window.__lastSeq, ts: "x",
    type: i % 6 === 0 ? "agent_thought" : i % 3 === 0 ? "tool_call" : "agent_text",
    text: "live " + i,
    call_id: i % 3 === 0 ? "c" + i : undefined,
    title: "tool " + i, status: "running",
  }), i);
  await push("s1", e);
}
await sleep(500);
s = await st();
check("t1 : stream appendé", s.n >= 85, JSON.stringify(s));

// --- Trigger 2 : session-event pour une AUTRE session ---
await trig("t2-other");
await push("s2", await p.evaluate(() => ({
  seq: ++window.__lastSeq, ts: "x", type: "agent_text", text: "autre session" })));
await sleep(300);
s = await st();
const r2 = (await removed())["t2-other"];
check("t2 : event autre session ignoré", !r2 && s.n >= 85, JSON.stringify({ r2, n: s.n }));

// --- Trigger 3 : status_changed (refresh sidebar, session présente) ---
await trig("t3-status");
await push("s1", await p.evaluate(() => ({ seq: ++window.__lastSeq, ts: "x",
  type: "status_changed", state: "idle" })));
await sleep(400);
s = await st();
check("t3 : status sysline appendée", s.n >= 86, JSON.stringify(s));

// --- Trigger 4 : session disparue de la liste (flap refresh) → markGone ? ---
await trig("t4-missing");
await p.evaluate(() => { window.__missingCurrent = true; });
await push("s1", await p.evaluate(() => ({ seq: ++window.__lastSeq, ts: "x",
  type: "status_changed", state: "working" })));
await sleep(800); // refresh sidebar async
s = await st();
const r4 = (await removed())["t4-missing"];
check("t4 : session absente liste → vue conservée (markGone)",
  s.n >= 86 && !r4, JSON.stringify({ r4, n: s.n }));

// --- Trigger 5 : events live après markGone (current null) ---
await trig("t5-after-gone");
await push("s1", await p.evaluate(() => ({ seq: ++window.__lastSeq, ts: "x",
  type: "agent_text", text: "apres gone" })));
await sleep(300);
s = await st();
const a5 = (await added())["t5-after-gone"] ?? 0;
console.log("t5 : après markGone — events ajoutés:", a5, "état:", JSON.stringify(s));

// --- Trigger 6 : session_cleared — le wipe « officiel » ---
await trig("t6-cleared");
await push("s1", { seq: 999, ts: "x", type: "session_cleared" });
await sleep(400);
s = await st();
console.log("t6 : après session_cleared:", JSON.stringify(s));

// Le « nouveau cycle » pousse derrière — seqs monotones (le journal
// mocké ne reset jamais : __lastSeq ne doit PAS redescendre sous les
// seqs affichés, sinon session_info devient incohérent et staleCache
// croirait à un reset au prochain open). current étant null (markGone),
// ces pushes sont de toute façon filtrés — observationnel.
await trig("t6b-newcycle");
await p.evaluate(() => { window.__missingCurrent = false; });
for (let i = 1; i <= 5; i++) {
  await push("s1", await p.evaluate(() => ({ seq: ++window.__lastSeq,
    ts: "x", type: "agent_text", text: "new cycle" })));
}
await sleep(400);
s = await st();
console.log("t6b : après nouveau cycle:", JSON.stringify(s));

// --- Trigger 7 : replay/out-of-order (seq déjà rendu) — filtré aussi
// (current null) : observationnel. ---
await trig("t7-replay");
await push("s1", { seq: 10, ts: "x", type: "agent_text", text: "replay 10" });
await sleep(300);
s = await st();
console.log("t7 : après replay:", JSON.stringify(s));

// --- Trigger 8 : re-clic sur la session affichée (même chemin que
// reopenIfConn après une reconnexion) — le DOM vivant ne doit PAS
// être vidé : stash + restore instantané, aucun .ev retiré.
// La session est "gone" depuis t4 : on la remet dans la liste, on la
// rouvre (rechargement légitime), PUIS le re-clic est le vrai test. ---
await trig("t8-recover");
await p.evaluate(() => { window.__missingCurrent = false; });
await push("s2", { seq: await p.evaluate(() => ++window.__lastSeq), ts: "x",
  type: "status_changed", state: "idle" }); // → sidebar.refresh()
await sleep(600);
const clickS1 = () => p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("HistLoss"));
  (row ?? rows[0])?.click();
});
await clickS1();
await sleep(1500);
s = await st();
console.log("t8a : réouverture après gone:", JSON.stringify(s));
await trig("t8-reclick");
const n8a = s.n;
// Marqueur d'identité : le stash détache les nœuds (l'observer compte
// donc des « removals ») mais restore réinstalle les MÊMES nœuds — un
// wipe + rechargement en créerait de nouveaux sans l'attribut.
await p.evaluate(() => {
  document.querySelector("#events .ev")?.setAttribute("data-keep", "1");
});
await clickS1();
await sleep(1500);
s = await st();
const kept = await p.evaluate(() =>
  document.querySelectorAll("#events .ev[data-keep]").length);
check("t8 : re-clic même session → DOM conservé (pas de wipe)",
  kept === 1 && s.n === n8a && s.n > 0,
  JSON.stringify({ kept, n: s.n, n8a }));

// --- Trigger 9 : event live PENDANT un open() (session_info lente) —
// tamponné puis déversé une fois, en fin de vue, pas de doublon. ---
await trig("t9-live-open");
const n9a = (await st()).n;
const seq9 = await p.evaluate(() => ++window.__lastSeq);
await p.evaluate(() => { window.__delayInfo = true; });
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("HistLoss"));
  (row ?? rows[0])?.click();
});
await sleep(250); // open() en vol (session_info 700 ms)
await push("s1", { seq: seq9, ts: "x", type: "agent_text", text: "pendant open" });
await sleep(900); // fin de open()
await p.evaluate(() => { window.__delayInfo = false; });
s = await st();
const dup9 = await p.evaluate((seq) =>
  document.querySelectorAll(`#events .ev[data-seq="${seq}"]`).length, seq9);
check("t9 : event live pendant open → une fois, en queue",
  dup9 === 1 && s.last === String(seq9) && s.n === n9a + 1,
  JSON.stringify({ dup9, last: s.last, n: s.n, n9a }));

// --- Trigger 10 : replay d'un seq déjà rendu → ignoré (pas de doublon).
await trig("t10-replay-dup");
await push("s1", { seq: seq9, ts: "x", type: "agent_text", text: "doublon" });
await sleep(300);
const dup10 = await p.evaluate((seq) =>
  document.querySelectorAll(`#events .ev[data-seq="${seq}"]`).length, seq9);
check("t10 : seq rejoué → pas de doublon", dup10 === 1, `count=${dup10}`);

// --- Trigger 11 : trou de resync — seq manquant inséré à sa place. ---
await trig("t11-hole");
const base11 = await p.evaluate(() => window.__lastSeq);
await push("s1", { seq: base11 + 2, ts: "x", type: "agent_text", text: "newer" });
await sleep(200);
await push("s1", { seq: base11 + 1, ts: "x", type: "agent_text", text: "trou comblé" });
await sleep(300);
await p.evaluate((b) => { window.__lastSeq = b + 2; }, base11);
const order11 = await p.evaluate((b) => {
  const evs = [...document.querySelectorAll("#events .ev")];
  const i2 = evs.findIndex((e) => e.dataset.seq === String(b + 2));
  const i1 = evs.findIndex((e) => e.dataset.seq === String(b + 1));
  return { i1, i2, n: evs.length };
}, base11);
check("t11 : trou resync inséré en position (avant le +2)",
  order11.i1 >= 0 && order11.i1 === order11.i2 - 1, JSON.stringify(order11));

// --- Trigger 13 : refresh forcé (#btn-refresh → open(id, force)) —
// convCache purgé → rejeu depuis tailCache : un seq tamponné puis
// déversé (t9) ou rejoué (t10) n'y figure qu'une fois — la dédup de
// pushTail sonde i-1 (premier ≤ ev.seq), pas i.
await trig("t13-tail-replay");
await p.evaluate(() => document.querySelector("#btn-refresh")?.click());
await sleep(1200);
const dup13 = await p.evaluate((seq) =>
  document.querySelectorAll(`#events .ev[data-seq="${seq}"]`).length, seq9);
s = await st();
check("t13 : refresh → rejeu tail sans doublon",
  dup13 === 1 && s.n >= 40, JSON.stringify({ dup13, n: s.n }));

// --- Trigger 12 : session_cleared alors que le journal a du contenu —
// la vue est vidée puis re-peuplée par le filet (jamais laissée vide). ---
await trig("t12-cleared-belt");
await push("s1", { seq: 9999, ts: "x", type: "session_cleared" });
await sleep(1200);
s = await st();
check("t12 : cleared parasite → vue re-peuplée (journal intact)",
  s.n >= 5, JSON.stringify(s));

// --- Trigger 14 : history_replayed LIVE (vrai refill fork/rebind) —
// journalisé côté démon puis poussé : la file doit être rechargée une
// fois (open forcé → +1 subscribe) et le marqueur rendu une fois depuis
// le journal rejoué. Distinction avec le cas « rejoué par la fenêtre »
// couvert à l'ouverture (seq 55). ---
await trig("t14-refill");
const seq14 = await p.evaluate(() => {
  const s = ++window.__lastSeq;
  window.__J.push({ seq: s, ts: "x", type: "history_replayed", events: 4 });
  return s;
});
const subs14 = await p.evaluate(() => window.__subscribes);
await push("s1", { seq: seq14, ts: "x", type: "history_replayed", events: 4 });
await sleep(1800);
const subs14a = await p.evaluate(() => window.__subscribes);
const dup14 = await p.evaluate((sq) =>
  document.querySelectorAll(`#events .ev[data-seq="${sq}"]`).length, seq14);
check("t14 : refill live → open forcé (+1 subscribe), marqueur ×1",
  subs14a === subs14 + 1 && dup14 === 1,
  JSON.stringify({ subs14, subs14a, dup14, seq14 }));

// --- Trigger 15 : push GÉANT dans le replay (s2) — la pompe Tauri
// émet le marqueur synthétique refetch à la place de l'event : open
// forcé puis relecture de la fenêtre par pages `events` (le replay
// subscribe renverrait le même push géant → re-marqueur, boucle).
// s2 a une queue tail prefetchée (afterSeq=60) → le seul seq du trou
// rejoué est 104 : c'est lui qui est remplacé par le marqueur. On
// vérifie que le VRAI event du journal est relu et rendu, pas le
// marqueur. ---
await trig("t15-giant-refetch");
await p.evaluate(() => {
  window.__refetchSeqs = new Set([104]);
  const e = window.__J.find((x) => x.seq === 104);
  if (e) { e.type = "agent_text"; e.text = "GIANT-REAL-104"; }
});
const subs15 = await p.evaluate(() => window.__subscribes);
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("Autre"));
  (row ?? rows[rows.length - 1])?.click();
});
await sleep(2500);
const subs15a = await p.evaluate(() => window.__subscribes);
const t15 = await p.evaluate(() => ({
  seq104: document.querySelectorAll('#events .ev[data-seq="104"]').length,
  real: document.body.textContent.includes("GIANT-REAL-104"),
}));
check("t15 : refetch dans replay → open forcé puis settle (+2 subscribe)",
  subs15a === subs15 + 2, JSON.stringify({ subs15, subs15a }));
check("t15 : vrai event géant relu via events et rendu",
  t15.seq104 === 1 && t15.real,
  JSON.stringify(t15));
// __refetchSeqs n'est pas one-shot : sans reset, tout replay ultérieur
// de seq 104 ré-émet le marqueur refetch (open#B de t16 → +3 subscribes).
await p.evaluate(() => { window.__refetchSeqs = new Set(); });

// --- Trigger 16 : course refill-pendant-read_tail — le démon annonce
// replay_to < last_seq (un history_replayed journalisé pendant la
// lecture du backlog arrive en live avec seq ≤ last_seq mais n'a PAS
// été rejoué). Un marqueur live dans (replay_to, last_seq] doit
// déclencher l'open forcé, pas être classé « dans la fenêtre ». ---
await trig("t16-replay-to");
const t16 = await p.evaluate(() => {
  const m = Math.max(window.__lastSeq, ...window.__J.map((e) => e.seq ?? 0));
  // Fenêtre armée sur replay_to=m alors que last_seq annoncé = m+10 :
  // le marqueur seq m+5 est postérieur au backlog réellement rejoué.
  window.__replayTo = m;
  window.__lastSeq = m + 10;
  window.__replayMarkerSeq = m + 5;
  window.__subscribes0 = window.__subscribes;
  const rows = [...document.querySelectorAll(".sess")];
  const row = rows.find((r) => r.textContent?.includes("HistLoss"));
  (row ?? rows[0])?.click();
  return { m, subs0: window.__subscribes0 };
});
await sleep(2500); // open#1 (retour sur s1) + armement de la fenêtre
const seq16 = await p.evaluate(() => window.__replayMarkerSeq);
await push("s1", { seq: seq16, ts: "x", type: "history_replayed", events: 7 });
await sleep(1800);
const subs16 = await p.evaluate(() => window.__subscribes);
const subLog16 = await p.evaluate(() => window.__subLog);
check("t16 : marqueur dans (replay_to, last_seq] → open forcé (+2 subscribe)",
  subs16 === t16.subs0 + 2,
  JSON.stringify({ t16, seq16, subs16, subLog16 }));

// --- Trigger 17 : démon pré-#346 — subscribe répond `skipped` seul,
// sans aucun champ de borne octet. `skipped` ne prouve PAS la
// capacité : l'ouverture à froid doit retomber sur les pages events
// (loadInitialWindow), pas sur un replay non borné en octets. ---
await p.goto(BASE + "/?legacysub=1", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await trig("t17-legacy-sub");
const t17 = await p.evaluate(() => {
  const subs0 = window.__subscribes,
        ev0 = window.__eventsHeadCalls ?? 0;
  const row = [...document.querySelectorAll(".sess")]
    .find((r) => r.textContent?.includes("HistLoss"));
  row?.click();
  return { subs0, ev0 };
});
await sleep(2500);
const t17s = await st();
const t17c = await p.evaluate(() => ({
  subs: window.__subscribes, ev: window.__eventsHeadCalls ?? 0 }));
// La décision se prend AVANT le subscribe : sans capability, la fenêtre
// part en pages et le subscribe ne demande que le trou postérieur
// (afterSeq = dernier seq rendu ≈ tête du journal) — jamais afterSeq=0
// qui rejouerait tout le journal non borné en octets.
const t17log = await p.evaluate(() => window.__subLog);
const t17head = await p.evaluate(() =>
  Math.max(...window.__J.map((e) => e.seq ?? 0)));
check("t17 : skipped seul → repli pages events (events RPC appelé)",
  t17c.ev > t17.ev0 && t17c.subs === t17.subs0 + 1,
  JSON.stringify({ t17, t17c }));
check("t17 : subscribe hole-only (afterSeq = tête, pas de replay fenêtré)",
  t17log.length === 1 && t17log[0] === "s1@" + t17head,
  JSON.stringify({ t17log, t17head }));
check("t17 : fenêtre rendue via pages (events visibles)",
  t17s.n >= 50, JSON.stringify(t17s));

// --- Trigger 18 : démon capable SANS replay_to (post-#346, pré-#619).
// La fenêtre est armée sur last_seq, mais le comptage replay_events
// fait office de preuve : le marqueur journalisé seq 55, parmi les
// replay_events premiers pushes, est le backlog → rendu sans refill.
// Puis un VRAI refill live (marqueur au-delà du budget) doit quand
// même forcer l'open — la course read_tail reste couverte. ---
await p.goto(BASE + "/?omitreplayto=1", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await trig("t18-no-replay-to");
const t18 = await p.evaluate(() => {
  const subs0 = window.__subscribes;
  const row = [...document.querySelectorAll(".sess")]
    .find((r) => r.textContent?.includes("HistLoss"));
  row?.click();
  return { subs0 };
});
await sleep(3000);
const t18a = await p.evaluate(() => ({
  subs: window.__subscribes,
  m55: document.querySelectorAll('#events .ev[data-seq="55"]').length }));
check("t18 : sans replay_to → marqueur journalisé = backlog (1 subscribe)",
  t18a.subs === t18.subs0 + 1 && t18a.m55 === 1,
  JSON.stringify({ t18, t18a }));
// Vrai refill live : marqueur journalisé seq 61 poussé APRÈS le drain
// (budget épuisé) — doit forcer l'open, qui relit le journal et rend
// le marqueur une fois sans boucler.
await p.evaluate(() => {
  window.__J.push({ seq: 61, ts: "x", type: "history_replayed",
    events: 3 });
  window.__lastSeq = 61;
});
await push("s1", { seq: 61, ts: "x", type: "history_replayed", events: 3 });
await sleep(2500);
const t18b = await p.evaluate(() => ({
  subs: window.__subscribes,
  m61: document.querySelectorAll('#events .ev[data-seq="61"]').length }));
check("t18 : sans replay_to → refill live = open forcé (+1 subscribe)",
  t18b.subs === t18.subs0 + 2, JSON.stringify({ t18, t18b }));
check("t18 : marqueur refill rendu une fois", t18b.m61 === 1,
  `count=${t18b.m61}`);

// --- Trigger 19 : refill avec events JOURNAL-ONLY (fork/rebind :
// journalisés sans broadcast) — le contenu refilé est dans J mais
// jamais poussé ; seules une sysline et le marqueur arrivent en live.
// La tail asínée ne garde qu'eux (trous) : l'open forcé doit la purger
// et relire le journal, sinon l'historique refilé disparaît — c'était
// le bug bloquant de la revue r7. ---
await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await p.evaluate(() => {
  const row = [...document.querySelectorAll(".sess")]
    .find((r) => r.textContent?.includes("HistLoss"));
  row?.click();
});
await sleep(1500);
await trig("t19-refill-holes");
const t19 = await p.evaluate(() => {
  const base = window.__lastSeq;
  const seqs = [];
  for (let i = 1; i <= 5; i++) {
    const sq = base + i;
    seqs.push(sq);
    window.__J.push({ seq: sq, ts: "x", type: "agent_text",
      text: "refill-content-" + i });
  }
  const sys = base + 6;
  window.__J.push({ seq: sys, ts: "x", type: "agent_text",
    text: "refill-sysline" });
  const marker = base + 7;
  window.__J.push({ seq: marker, ts: "x", type: "history_replayed",
    events: 5 });
  window.__lastSeq = marker;
  return { seqs, sys, marker, subs0: window.__subscribes };
});
// Seuls la sysline et le marqueur sont broadcast — les 5 events de
// contenu restent journal-only : la tail se remplit de trous.
await push("s1", { seq: t19.sys, ts: "x", type: "agent_text",
  text: "refill-sysline" });
await push("s1", { seq: t19.marker, ts: "x", type: "history_replayed",
  events: 5 });
await sleep(2500);
const t19c = await p.evaluate(() => window.__subscribes);
const t19ev = await p.evaluate((seqs) => seqs.map((sq) =>
  document.querySelectorAll(`#events .ev[data-seq="${sq}"]`).length),
  t19.seqs);
check("t19 : refill journal-only → open forcé relit le journal (+1 subscribe)",
  t19c === t19.subs0 + 1, JSON.stringify({ t19, t19c }));
check("t19 : contenu refilé visible (pas de trous dans la queue)",
  t19ev.every((n) => n === 1), JSON.stringify(t19ev));

// --- Trigger 20 : coalescence par frame vs fenêtre replay (#619 r8).
// Le backlog subscribe arrive en pushes live : les tool_call_update
// d'un même call_id ne doivent PAS être coalescés dans la fenêtre —
// le démon conserve le porteur de sortie ET la transition terminale
// (souvent sans contenu). Sans l'exclusion, seule la terminal serait
// appliquée → la sortie de l'outil terminé serait perdue. On force un
// replay_to haut pour que la fenêtre reste armée après le settle, puis
// on pousse tool_call + update(excerpt) + update(terminal) en UN SEUL
// evaluate → même frame → même file liveQueue. ---
await trig("t20-tool-coalesce");
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  (rows.find((r) => r.textContent?.includes("Autre")) ??
    rows[rows.length - 1])?.click();
});
await sleep(1500);
await p.evaluate(() => {
  // Plafond très au-delà de last_seq : la fenêtre (floor, ceil] reste
  // armée après le settle — les pushes live ci-dessous y tombent.
  window.__replayTo = 1000000;
  const rows = [...document.querySelectorAll(".sess")];
  (rows.find((r) => r.textContent?.includes("HistLoss")) ??
    rows[0])?.click();
});
await sleep(2500);
const t20seqs = await p.evaluate(() => {
  const base = window.__lastSeq;
  window.__lastSeq = base + 3;
  return [base + 1, base + 2, base + 3];
});
await p.evaluate((seqs) => {
  window.__push("s1", { seq: seqs[0], ts: "x", type: "tool_call",
    call_id: "ctx20", title: "Ctx tool", status: "running", excerpt: "" });
  window.__push("s1", { seq: seqs[1], ts: "x", type: "tool_call_update",
    call_id: "ctx20", status: "running", excerpt: "OUT-CHUNK-20" });
  window.__push("s1", { seq: seqs[2], ts: "x", type: "tool_call_update",
    call_id: "ctx20", status: "done" });
}, t20seqs);
await sleep(800);
const t20c = await p.evaluate(() => {
  const node = document.querySelector(
    `#events .ev.tool[data-call-id="ctx20"]`);
  return {
    node: !!node,
    out: !!node && node.textContent.includes("OUT-CHUNK-20"),
    done: !!node && !!node.querySelector(".badge.st-done"),
  };
});
check("t20 : fenêtre replay — update de sortie + terminal même call_id",
  t20c.node && t20c.out && t20c.done, JSON.stringify({ t20seqs, t20c }));

// --- Trigger 21 : effets de bord de contrôle pendant le rejeu
// (#619 revue r10). Le backlog subscribe arrive flaggé replay:true —
// queue_changed/status_changed/steps journalisés ne doivent PAS
// tirer un RPC chacun (queue_list, list_sessions) : un seul resync
// coalescé en fin de rafale. Ouverture à froid de s2 → tout le
// journal est rejoué. ---
await trig("t21-replay-ctl");
await p.evaluate(() => {
  const base = window.__lastSeq;
  const mk = (i, e) => window.__J.push({ seq: base + i, ts: "x", ...e });
  for (let i = 1; i <= 6; i++) mk(i, { type: "queue_changed" });
  for (let i = 7; i <= 9; i++)
    mk(i, { type: "status_changed", state: i % 2 ? "idle" : "working" });
  for (let i = 10; i <= 12; i++)
    mk(i, { type: "steps",
      steps: [{ name: "t21-" + i, status: "in_progress" }] });
  mk(13, { type: "agent_text", text: "t21-tail" });
  window.__lastSeq = base + 13;
});
const t21c0 = await p.evaluate(() => ({
  q: window.__queueCalls ?? 0, l: window.__listCalls ?? 0 }));
await p.evaluate(() => {
  const rows = [...document.querySelectorAll(".sess")];
  (rows.find((r) => r.textContent?.includes("Autre")) ??
    rows[rows.length - 1])?.click();
});
await sleep(3000); // > debounce resync (300 ms) après la rafale
const t21c1 = await p.evaluate(() => ({
  q: window.__queueCalls ?? 0, l: window.__listCalls ?? 0 }));
const t21 = { qd: t21c1.q - t21c0.q, ld: t21c1.l - t21c0.l };
// Avec le fix : le coût de base de l'open (~5 queue_list via
// updateHeader) + 1 resync coalescé, ~2 list_sessions. Sans : les 12
// events de contrôle ajoutent ~12 queue / ~9 list — un RPC par event.
check("t21 : rejeu subscribe — RPC de contrôle coalescés",
  t21.qd <= 8 && t21.ld <= 4, JSON.stringify({ t21c0, t21c1, t21 }));

// --- Fixture fraîche pour T22/T23 : page rechargée (le MOCK repart de
// zéro), s1 ouverte — le cache DOM de la réouverture donne afterSeq=60.
// seq 55 remise en message ordinaire : le socle la porte en
// history_replayed pour le test #619 de non-bootstrap, ici les 91 seqs
// doivent toutes être des messages. ---
await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await p.evaluate(() => {
  window.__J[54] = { seq: 55, ts: "x", type: "user_message", text: "hist 55" };
});
await clickS1();
await p.waitForFunction(() =>
  document.querySelectorAll('#events .ev[data-seq="60"]').length === 1,
  { timeout: 60000 });

// --- Trigger 22 : trou de rejeu après reconnexion — le démon borne le
// replay par les octets : subscribe(after_seq=60) ne rejoue que le
// suffixe tenant dans 512 Kio et annonce le skipped correspondant.
// Sans récupération le DOM garderait un trou en tête du journal ;
// avec, la fenêtre est rechargée et chaque seq n'apparaît qu'une
// fois — y compris en scrollant jusqu'à la tête. ---
await trig("t22-replay-gap");
await p.evaluate(() => {
  const J = window.__J;
  for (let s = 61; s <= 90; s++) {
    // padding = charge JSON non rendue : le poids par event reste
    // ~20 Kio (borne octets des pages) sans coût de layout.
    J.push({ seq: s, ts: "x", type: "user_message", text: "hist " + s,
             padding: "x".repeat(20 * 1024) });
  }
  window.__lastSeq = 90;
  window.__subscribeCalls = [];
  window.__subscribe = async (args) => {
    window.__subscribeCalls.push(args);
    if (args.session !== "s1") return null;
    // Replay borné par les octets (512 Kio) depuis after_seq : le
    // suffixe du trou tient dans le budget, le reste est sauté —
    // skipped/replay_events déduits du poids, pas codés en dur.
    const missing = J.filter((e) => e.seq > args.afterSeq);
    const replay = window.__tail(missing, 512 * 1024);
    for (const ev of replay) window.__push("s1", ev, true);
    return { skipped: missing.length - replay.length,
             replay_events: replay.length,
             replay_after: args.afterSeq, replay_to: 90, last_seq: 90,
             replay_capable: true };
  };
  window.__holdEvents = true; // la récupération events sera retenue
  window.__bytePages = true;  // borne octets → pages courtes
});
await clickS1();
// Timeouts larges : marge pour un hôte chargé (le rendu est léger —
// le poids ~20 Kio/event est du padding non affiché).
await p.waitForFunction(() => (window.__subscribeCalls?.length ?? 0) === 1,
  { timeout: 60000 });
// Récupération en vol : la première page events (bornée octets) est
// tenue — attendre qu'elle soit enregistrée avant le push live pour
// prouver le chevauchement récupération/push.
await p.waitForFunction(() => (window.__held?.length ?? 0) === 1,
  { timeout: 60000 });
await push("s1", { seq: 91, ts: "x", type: "user_message", text: "live 91" });
// Le push doit être tamponné avant le release : double rAF = la file
// liveQueue a été déversée dans pendingLive (pas de sleep).
await p.evaluate(() => new Promise((r) =>
  requestAnimationFrame(() => requestAnimationFrame(r))));
await p.evaluate(() => window.__releaseEvents?.());
await p.waitForFunction(() =>
  document.querySelectorAll('#events .ev[data-seq="91"]').length === 1,
  { timeout: 60000 });
// Fenêtre de récupération avant tout scroll : les pages bornées octets
// (10 fills × ~2 events sur les gros textes) + le push live 91 —
// contiguë [71..91], le trou 61..70 reste à paginer.
const win22 = await p.evaluate(() =>
  [...document.querySelectorAll("#events .ev")]
    .map((e) => Number(e.dataset.seq)).filter((n) => n > 0));
check("t22 : fenêtre récupérée contiguë [71..91]",
  JSON.stringify(win22) ===
    JSON.stringify(Array.from({ length: 21 }, (_, i) => 71 + i)),
  JSON.stringify({ n: win22.length, first: win22[0], last: win22.at(-1) }));
// Scroll-up : chaque page before_seq est bornée à 48 Kio — ~2 events
// par page sur les gros textes, les petites ensemble ; on attend la
// progression du premier seq à chaque tour (max 6).
for (let i = 0; i < 6; i++) {
  const first = Number((await st()).first);
  if (first === 1) break;
  await p.evaluate(() => { document.querySelector("#events").scrollTop = 0; });
  await p.waitForFunction(
    (prev) => Number(document.querySelector("#events .ev")?.dataset.seq) < prev,
    { timeout: 60000 }, first);
  // Le premier seq est visible : 2 rAF pour réarmer l'IntersectionObserver
  // avant de rescroller.
  await p.evaluate(() => new Promise((r) =>
    requestAnimationFrame(() => requestAnimationFrame(r))));
}
const seqs22 = await p.evaluate(() =>
  [...document.querySelectorAll("#events .ev")]
    .map((e) => Number(e.dataset.seq)).filter((n) => n > 0));
const sub22 = await p.evaluate(() => window.__subscribeCalls);
check("t22 : rejeu tronqué → fenêtre rechargée, seqs 1..91 une fois en ordre",
  JSON.stringify(seqs22) ===
    JSON.stringify(Array.from({ length: 91 }, (_, i) => i + 1)),
  JSON.stringify({ n: seqs22.length, first: seqs22[0], last: seqs22.at(-1) }));
check("t22 : un seul subscribe (after_seq=60), 91 rendu une fois",
  sub22.length === 1 && sub22[0].afterSeq === 60 &&
    seqs22.filter((s) => s === 91).length === 1,
  JSON.stringify(sub22));

// --- Trigger 23 : session_cleared pendant une récupération — la réponse
// events périmée (ancien journal) est jetée : le nouveau cycle prime,
// les anciens events ne reviennent pas. ---
await trig("t23-clear-during-recovery");
await p.evaluate(() => {
  window.__holdEvents = true;
  window.__emit("session-replay-gap",
    { session: "s1", conn: window.__subscribeCalls[0].conn });
});
// Sans listener session-replay-gap (ancien code) aucune récupération ne
// part → pas de page tenue : le check final doit FAIL, pas crasher.
let held23 = false;
try {
  await p.waitForFunction(() => (window.__held?.length ?? 0) >= 1,
    { timeout: 60000 });
  held23 = true;
} catch { /* pas de récupération → held23 reste faux */ }
// Nouveau cycle : __J remplacé AVANT le cleared — la réponse tenue de la
// récupération reste l'ancienne page, le filet de convCleared lit le
// nouveau journal.
await p.evaluate(() => {
  // __J est le const J de la closure du mock — mutation en place,
  // une réassignation laisserait le mock servir l'ancien journal.
  window.__J.splice(0, window.__J.length,
    { seq: 1, ts: "x", type: "user_message", text: "new cycle" });
  window.__lastSeq = 1;
  window.__push("s1", { seq: 2, ts: "x", type: "session_cleared" });
  window.__push("s1", { seq: 1, ts: "x", type: "user_message",
                       text: "new cycle" });
});
await sleep(400);
await p.evaluate(() => window.__releaseEvents?.());
await sleep(800);
const seqs23 = await p.evaluate(() =>
  [...document.querySelectorAll("#events .ev")]
    .map((e) => Number(e.dataset.seq)).filter((n) => n > 0));
const texts23 = await p.evaluate(() =>
  [...document.querySelectorAll("#events .ev")].map((e) => e.textContent ?? ""));
check("t23 : cleared pendant recovery → ancien journal ne revient pas",
  held23 && JSON.stringify(seqs23) === "[1]" &&
    texts23.some((x) => x.includes("new cycle")),
  JSON.stringify({ held23, seqs23 }));

// --- Trigger 24 : events live reçus pendant une récupération de
// rejeu — rendus exactement une fois, dans l'ordre, contigus au
// journal (revue PR #596, constat 1). Le double-comptage ⇥ soupçonné
// par la revue est un faux positif : renderHistory se termine par un
// scrollBottom synchrone qui remet unseenBelow à zéro (dist = 0) avant
// flushPendingLive — le comptage à la mise en tampon est donc toujours
// effacé avant le flush, seule source de comptage final ; et la vue
// vidée pendant la récupération n'est pas scrollable, l'utilisateur ne
// peut pas se retrouver « haut » au flush. Reste l'invariant réel à
// épingler : ni perte ni duplication des events tamponnés. ---
await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(300);
await p.select("#c-kind", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await clickS1();
await p.waitForFunction(() =>
  document.querySelectorAll('#events .ev[data-seq="60"]').length === 1,
  { timeout: 60000 });

await trig("t24-recovery-live-render");
await p.evaluate(() => {
  window.__holdEvents = true;
  window.__emit("session-replay-gap",
    { session: "s1", conn: window.__subscribeCalls[0]?.conn });
});
// Sans listener (régression) aucune récupération ne part → le check
// final doit FAIL proprement, pas crasher le fichier en timeout
// (même motif que t23 — revue de confirmation PR #596).
let held24 = false;
try {
  await p.waitForFunction(() => (window.__held?.length ?? 0) >= 1,
    { timeout: 60000 });
  held24 = true;
} catch { /* pas de récupération → held24 reste faux */ }
// 8 events live pendant la récupération tenue — tamponnés dans
// pendingLive (hasMoreNewer déroute appendEvent de façon synchrone).
await p.evaluate(() => {
  window.__lastSeq = 68;
  for (let s = 61; s <= 68; s++) {
    window.__push("s1", { seq: s, ts: "x", type: "user_message",
                          text: "live " + s });
  }
});
// Les pushes doivent être tamponnés avant le release : double rAF =
// la file liveQueue a été déversée dans pendingLive.
await p.evaluate(() => new Promise((r) =>
  requestAnimationFrame(() => requestAnimationFrame(r))));
await p.evaluate(() => window.__releaseEvents?.());
if (held24) {
  try {
    await p.waitForFunction(() =>
      document.querySelectorAll('#events .ev[data-seq="68"]').length === 1,
      { timeout: 60000 });
  } catch { /* rendu cassé → les checks remontent missing/dups */ }
}
// Laisser les rendus en file (rAF) se stabiliser avant la mesure.
await sleep(500);
// Invariant réel de la récupération sous flux live concurrent : les
// events reçus pendant le rechargement sont rendus exactement une
// fois chacun, dans l'ordre, contigus au journal rejoué — ni perdus
// ni dupliqués. (Le compteur ⇥ n'est PAS mesuré ici : la revue #596
// suggérait un double-comptage buffer+flush — impossible, le
// scrollBottom final de renderHistory remet unseenBelow à zéro de
// façon synchrone avant le flush, qui est donc la seule source de
// comptage ; le scénario émulé exigeait en outre un scroll pendant
// une vue vidée, non scrollable en réalité.)
const render24 = await p.evaluate(() => {
  const seqs = [...document.querySelectorAll("#events .ev")]
    .map((n) => Number(n.dataset.seq ?? 0));
  const counts = {};
  for (const s of seqs) counts[s] = (counts[s] ?? 0) + 1;
  const dups = Object.entries(counts).filter(([, n]) => n > 1)
    .map(([s]) => s);
  const missing = [];
  for (let s = 61; s <= 68; s++) if (!counts[s]) missing.push(s);
  // Ordre croissant sur la plage 60→68 (contiguïté au journal).
  const tail = seqs.filter((s) => s >= 60);
  const ordered = tail.every((v, i) => i === 0 || v > tail[i - 1]);
  const contiguous = tail.length >= 9 &&
    tail.slice(0, 9).every((v, i) => v === 60 + i);
  return { dups, missing, ordered, contiguous, tail: tail.slice(0, 12) };
});
check("t24 : events live pendant récupération rendus exactement une fois",
  held24 && render24.dups.length === 0 && render24.missing.length === 0,
  JSON.stringify({ held24, ...render24 }));
check("t24 : ordre 60→68 contigu après récupération",
  render24.ordered && render24.contiguous, JSON.stringify(render24.tail));

console.log("\nremoved:", JSON.stringify(await removed()));
console.log(`${pass} PASS, ${fail} FAIL`);
await b.close();
server.kill();
process.exit(fail ? 1 : 0);
