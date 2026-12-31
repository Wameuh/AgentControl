// Repro #586 — la notif « connexion perdue — reconnecter » (#conn-chip)
// ne doit pas survivre au rétablissement. Couvre les ordres non testés
// par conn-flap-e2e : sonde guérie PENDANT le connect en vol, conn-dead
// arrivant en plein retry, et visibilité réelle du chip (pas seulement
// la classe du segment statusbar).
// Usage : npm run build && node tests/conn-reconnect-e2e.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

const MOCK = `(function () {
  window.__acWdMs = 300;
  window.__logs = [];
  window.__connectCalls = 0;
  const OK = { version: "9.9.9", sessions: 1, _ac_gen: 1 };
  window.__ds = { local: OK, servers: 1, sessions: 1 };
  window.__listSessions = [];
  window.__pendingConnects = [];
  window.__connectHang = false;
  window.__connectResult = OK;
  window.__connectReject = false;
  function rpc(method, args) {
    switch (method) {
      case "daemon_status":
        return args.conn ? OK : window.__ds;
      case "list_sessions": return window.__listSessions;
      case "pr_list": return [];
      case "events": return { events: [], last_seq: 0 };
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
      if (cmd === "app_version") return p.then(() => "9.9.9");
      if (cmd === "plugin:event|listen") {
        window.__acListeners[args.event] = args.handler;
        return p.then(() => ++cbId);
      }
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect":
          window.__connectCalls++;
          window.__logs.push("evt|connect-call #" + window.__connectCalls);
          if (window.__connectHang)
            return new Promise((res, rej) =>
              window.__pendingConnects.push(
                window.__connectReject ? () => rej(new Error("ssh: timeout")) : () => res(window.__connectResult)));
          if (window.__connectReject) return p.then(() => { throw new Error("ssh: timeout"); });
          return p.then(() => window.__connectResult);
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": return p.then(() => null);
        case "saved_connections": return p.then(() => [{ kind: "local" }]);
        case "cli_conn": return p.then(() => null);
        case "other_instances": return p.then(() => []);
        case "ssh_hosts": return p.then(() => []);
        case "ssh_pubkey": return p.then(() => "ssh-ed25519 AAAA x");
        case "check_update": return p.then(() => { throw new Error("offline"); });
        case "log_write":
          window.__logs.push(args.level + "|" + args.msg);
          return p.then(() => null);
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

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let pass = 0, fail = 0;
function check(name, ok, extra = "") {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
}
const segCls = () => p.evaluate(() =>
  document.querySelector(".conn-seg .conn-st")?.className ?? "none");
const st = async () => (await segCls()).replace("conn-st ", "");
const chip = () => p.evaluate(() => {
  const c = document.getElementById("conn-chip");
  return { hidden: c.hidden, text: c.textContent.trim(), title: c.title };
});
const setDs = (local) => p.evaluate((v) => {
  window.__ds = { local: v, servers: 1, sessions: 1 };
}, local);
const OK = { version: "9.9.9", sessions: 1, _ac_gen: 1 };
const DEAD = { error: "connexion fermée", kind: "error", rtt_ms: 5, gen: 1 };
const connDead = (gen = 1, why = "eof test") => p.evaluate((g, w) => {
  const id = window.__acListeners["conn-dead"];
  window.__TAURI_INTERNALS__.runCallback(id, { payload: { conn: "local", why: w, gen: g } });
}, gen, why);
const drain = async () => p.evaluate(() => {
  for (const r of window.__pendingConnects.splice(0)) r(window.__connectResult);
});
const waitPendingConnect = async (timeout = 8000) => {
  const t0 = Date.now();
  while (Date.now() - t0 < timeout) {
    if (await p.evaluate(() => window.__pendingConnects.length) > 0) return true;
    await sleep(80);
  }
  return false;
};
const waitSeg = async (want, timeout = 6000) => {
  const t0 = Date.now();
  while (Date.now() - t0 < timeout) {
    if ((await st()) === want) return true;
    await sleep(60);
  }
  return false;
};
const waitChipHidden = async (timeout = 6000) => {
  const t0 = Date.now();
  while (Date.now() - t0 < timeout) {
    if ((await chip()).hidden) return true;
    await sleep(60);
  }
  return false;
};
const logs = (sub) => p.evaluate((s) => window.__logs.filter((l) => l.includes(s)), sub);

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await sleep(700);
await p.evaluate(() => { window.__connectHang = true; });

// t1 — mort transport (conn-dead gen1) → down + chip visible ; connect
// en vol ; la sonde repasse en échec (vieille gen morte) ; drain → ok.
check("t1 boot ok", (await st()) === "ok", await segCls());
await setDs(DEAD);
await connDead(1);
check("t1 down", await waitSeg("bad"));
const c1 = await chip();
check("t1 chip visible", !c1.hidden, JSON.stringify(c1));
check("t1 chip tip « connexion perdue »",
  /connexion perdue|connection lost|perdue|lost/.test(c1.title + " " + c1.text),
  JSON.stringify(c1));
check("t1 retry lancé", await waitPendingConnect());
await setDs(OK); // démon guéri pendant le connect
await drain();
check("t1 reconnect → ok", await waitSeg("ok"));
check("t1 chip MASQUÉ après retour", await waitChipHidden());
const c1b = await chip();
check("t1 chip titre vide", c1b.title === "", JSON.stringify(c1b));

// t2 — ordre inverse : la sonde guérit PENDANT que connect est en vol
// (transport guéri avant la fin du handshake) → ok, PUIS le connect
// se résout → doit rester ok (pas de « post-ok throw » down).
// __ds=DEAD d'abord : avec une sonde déjà saine, le watchdog guérirait
// la conn ~300 ms après le down — bien avant le retry de ~2 s — et le
// « connect en vol » n'existerait jamais.
await setDs(DEAD);
await connDead(1, "eof t2");
check("t2 down", await waitSeg("bad"));
check("t2 retry en vol", await waitPendingConnect());
await setDs(OK); // sonde guérie pendant le connect
await sleep(500); // ≥1 tick watchdog à 300 ms
check("t2 sonde guérit pendant connect → ok", await waitSeg("ok"));
await drain(); // connect se résout après coup
await sleep(400);
check("t2 reste ok après résolution connect", (await st()) === "ok", await segCls());
check("t2 chip masqué", (await chip()).hidden);

// t3 — conn-dead de la VIEILLE gen pendant/après reconnect : filtré ;
// mort fraîche → down → reconnect → ok + chip masqué.
await p.evaluate(() => {
  window.__connectResult = { version: "9.9.9", sessions: 1, _ac_gen: 2 };
});
await connDead(1, "eof stale t3"); // gen 1 < gens=2 → ignoré
await sleep(300);
await setDs({ error: "connexion fermée", kind: "error", rtt_ms: 5, gen: 2 });
await connDead(2, "eof frais t3");
check("t3 down", await waitSeg("bad"));
check("t3 chip visible", !(await chip()).hidden);
check("t3 retry en vol", await waitPendingConnect());
await setDs(OK);
await drain();
check("t3 reconnect → ok", await waitSeg("ok"));
check("t3 chip masqué", await waitChipHidden());

// t4 — échec de reconnect : la notif doit RESTER puis disparaître au
// vrai retour (cas inverse exigé).
await p.evaluate(() => { window.__connectReject = true; });
await connDead(2, "eof t4");
await sleep(300);
await setDs({ error: "connexion fermée", kind: "error", rtt_ms: 5, gen: 2 });
await connDead(2, "eof t4b");
check("t4 down", await waitSeg("bad"));
check("t4 chip visible", !(await chip()).hidden);
await waitPendingConnect();
await drain(); // rejette tous les connects en vol
await sleep(300);
await p.evaluate(() => { window.__connectReject = false; window.__connectResult = { version: "9.9.9", sessions: 1, _ac_gen: 3 }; });
await setDs(OK);
check("t4 retry suivant → ok", await waitSeg("ok", 12000));
check("t4 chip masqué après vrai retour", await waitChipHidden(12000));

console.log(`${pass} PASS, ${fail} FAIL`);
if (fail) {
  const all = await p.evaluate(() => window.__logs);
  console.log("== logs =="); for (const l of all) console.log(l);
  console.log("== chip ==", JSON.stringify(await chip()));
  console.log("== seg ==", await segCls());
}
await b.close();
server.kill();
process.exit(fail ? 1 : 0);
