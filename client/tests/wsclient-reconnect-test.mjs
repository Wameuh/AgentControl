// Test unitaire — cycle de vie connexion du wsClient (#586) :
// close() pendant un connect() en vol (socket CONNECTING) et upgrade
// WS jamais conclue ne doivent JAMAIS laisser connect() pendante —
// une promesse open() orpheline épinglerait connectPromise à jamais
// et toute reconnexion future dédupliquerait sur une promesse morte
// (« connexion perdue » persistante). wsclient.ts est chargé via Vite
// ssrLoadModule avec WebSocket/location/sessionStorage mockés.
// Usage : node tests/wsclient-reconnect-test.mjs
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

// --- Globals navigateur minimaux (avant l'import du module) -----------
const store = new Map([["ac-web-token", "test-token"]]);
globalThis.window = {};
Object.defineProperty(globalThis, "navigator", {
  value: { userAgent: "node" },
  configurable: true,
});
globalThis.location = {
  protocol: "http:",
  host: "daemon.test",
  href: "http://daemon.test/",
};
globalThis.sessionStorage = {
  getItem: (k) => store.get(k) ?? null,
  setItem: (k, v) => store.set(k, String(v)),
  removeItem: (k) => store.delete(k),
};
globalThis.history = { replaceState() {} };
globalThis.fetch = async () => ({ status: 204 });

// WebSocket factice : le test pilote open/message/close à la main.
class MockWS {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  static instances = [];
  constructor(url) {
    this.url = url;
    this.readyState = MockWS.CONNECTING;
    this.sent = [];
    MockWS.instances.push(this);
  }
  send(d) {
    this.sent.push(JSON.parse(d));
  }
  // Abort côté client (close() pendant CONNECTING comme en OPEN) :
  // le navigateur émet close de façon asynchrone — sauf si les
  // handlers ont été neutralisés (wsClient.close les met à null).
  close() {
    if (this.readyState === MockWS.CLOSED) return;
    this.readyState = MockWS.CLOSED;
    const h = this.onclose;
    queueMicrotask(() => h?.());
  }
  /** Ouvre le handshake puis laisse le test répondre aux requêtes. */
  open() {
    this.readyState = MockWS.OPEN;
    this.onopen?.();
  }
  /** Répond à la dernière requête envoyée (ou à `id` précis). */
  respond(result, id) {
    const rid = id ?? this.sent.at(-1)?.id;
    this.onmessage?.({
      data: JSON.stringify({ id: rid, ok: true, result }),
    });
  }
  /** Meurt spontanément (coupure réseau) : close event immédiat. */
  die() {
    this.readyState = MockWS.CLOSED;
    this.onclose?.();
  }
}
globalThis.WebSocket = MockWS;

const vite = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "silent",
  server: { middlewareMode: true, hmr: false },
});
let wsClient;
try {
  ({ wsClient } = await vite.ssrLoadModule("/src/core/wsclient.ts"));
} finally {
  await vite.close();
}

const tick = () => new Promise((r) => setTimeout(r, 0));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};
const last = () => MockWS.instances.at(-1);

// Connect complet jusqu'à daemon_status répondu : résout le statut.
async function connectOk(version = "9.9") {
  const before = MockWS.instances.length;
  const p = wsClient.connect();
  await tick();
  await tick();
  assert.equal(MockWS.instances.length, before + 1, "nouvelle socket attendue");
  const ws = last();
  ws.open();
  await tick();
  ws.respond({ version });
  return { p, ws, status: await p };
}

// Garde-fou : aucune promesse ne doit rester pendante plus de 2 s.
function mustSettle(p, label) {
  return Promise.race([
    p.then(
      () => "resolved",
      (e) => `rejected:${e?.message ?? e}`,
    ),
    sleep(2000).then(() => "TIMEOUT"),
  ]).then((r) => {
    ok(r !== "TIMEOUT", `${label} — soldée (pas de promesse pendante)`);
    return r;
  });
}

// --- T1 : close() pendant un connect() en vol (#586) -------------------
// Socket CONNECTING, disconnect utilisateur → la promesse open() doit
// être rejetée (avant : pendante à jamais → connectPromise épinglée →
// plus aucune reconnexion possible, notification persistante).
{
  window.__acWsOpenMs = 60_000; // pas de timeout parasite dans ce cas
  const before = MockWS.instances.length;
  const p1 = wsClient.connect();
  await tick();
  await tick();
  ok(MockWS.instances.length === before + 1, "T1 socket CONNECTING créée");
  const ws1 = last();
  ok(ws1.readyState === MockWS.CONNECTING, "T1 handshake en vol");

  wsClient.close(); // « Déconnecter » pendant l'essai de connexion
  const r1 = await mustSettle(p1, "T1 connect() rejeté par close()");
  ok(String(r1).startsWith("rejected:connection lost"), `T1 erreur conn_offline (${r1})`);

  // La reconnexion suivante doit OUVRIR une nouvelle socket — pas
  // dédupliquer sur l'ancienne promesse morte.
  const { p: p2, status } = await connectOk("1.2.3");
  ok(status?.version === "1.2.3", "T1 reconnect aboutit après close() en vol");
  ok(MockWS.instances.length === before + 2, "T1 nouvelle socket (pas de dédup morte)");
  window.__acWsOpenMs = undefined;
}

// --- T2 : upgrade WS jamais conclue → timeout borné --------------------
// Proxy/tunnel qui avale le handshake : sans borne, open() — donc
// connectPromise — resterait pendante à jamais (même symptôme #586).
{
  window.__acWsOpenMs = 30;
  wsClient.close(); // repartir d'une socket neuve (T1 laisse le client connecté)
  let dead = 0;
  const off = wsClient.on("conn-dead", () => dead++);
  const before = MockWS.instances.length;
  const p = wsClient.connect();
  await tick();
  await tick();
  ok(MockWS.instances.length === before + 1, "T2 socket CONNECTING créée");
  const r = await mustSettle(p, "T2 connect() avorté par timeout");
  ok(String(r).startsWith("rejected:connection lost"), `T2 erreur conn_offline (${r})`);
  ok(dead >= 1, "T2 conn-dead émis (socket avortée)");
  ok(last().readyState === MockWS.CLOSED, "T2 socket avortée fermée");

  // Le retry repart sur une socket neuve et aboutit.
  window.__acWsOpenMs = 60_000;
  const { status } = await connectOk("2.0");
  ok(status?.version === "2.0", "T2 reconnect aboutit après timeout");
  off();
  window.__acWsOpenMs = undefined;
}

// --- T3 : mort du transport → appels en vol rejetés, reconnexion OK ---
{
  // État : connecté (T2). Une requête en vol + mort socket → rejet
  // conn_offline pour l'appel, conn-dead pour le manager.
  let dead = 0;
  const off = wsClient.on("conn-dead", () => dead++);
  const inflight = wsClient.call("session_info", { session: "s1" });
  inflight.catch(() => {});
  await tick();
  const live = last();
  ok(live.sent.length > 0, "T3 requête envoyée sur la socket live");
  live.die();
  await assert.rejects(inflight, /connection lost/i);
  ok(dead >= 1, "T3 conn-dead émis à la mort");

  const { status } = await connectOk("3.0");
  ok(status?.version === "3.0", "T3 reconnexion aboutit après mort");
  off();
}

// --- T4 : close() sur socket OPEN → requêtes en vol rejetées ----------
{
  const inflight = wsClient.call("session_info", { session: "s2" });
  inflight.catch(() => {});
  await tick();
  wsClient.close();
  await assert.rejects(inflight, /connection lost/i);
  const { status } = await connectOk("4.0");
  ok(status?.version === "4.0", "T4 reconnect après close() propre");
}

// --- T5 : échec de handshake (close avant open) → retry possible ------
{
  wsClient.close(); // repartir d'une socket neuve (T4 laisse le client connecté)
  const before = MockWS.instances.length;
  const p = wsClient.connect();
  await tick();
  await tick();
  const ws = last();
  ws.die(); // refuse avant open
  await assert.rejects(p, /connection lost/i);
  ok(MockWS.instances.length === before + 1, "T5 une socket pour l'essai raté");
  const { status } = await connectOk("5.0");
  ok(status?.version === "5.0", "T5 retry aboutit après refus");
}

console.log(fails ? `\n${fails} FAIL` : "\nTous les tests passent");
process.exit(fails ? 1 : 0);
