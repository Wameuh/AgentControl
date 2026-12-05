// E2E « upload par lot » — un drop de 10 fichiers lance des attachOne
// concurrents : tous frappent create_path sur .ac-uploads/<sid>/ en même
// temps. Le mock répond l'erreur OS réelle d'une course ("File exists
// (os error 17)") au lieu du "already exists" du pré-check : avant le
// fix, les collisions de dossiers et les doublons de nom faisaient
// échouer tout le lot. Après : dédup par suffixe, 10 chips ok.
// Usage : npm run build && node tests/att-upload-dedup-smoke.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

const MOCK = `(function () {
  const SESS = { id: "s1", conn: "ssh:local:22", agent: "devin", title: "Upload",
    cwd: "/w", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "idle" };
  const CAPS = { version: "0.11.0", sessions: 1, files: true,
    agents: ["devin"], self_update: false, first_post: false,
    terminal: true, components: false, orchestrator: false,
    pinned: false, queue_steer: true, web: null,
    host: { cpu: 1, mem_used_mb: 100, mem_total_mb: 1024, load1: 0.1, rss_mb: 10 } };
  window.__UP = { attempts: [], created: [], written: [], seen: new Set() };
  window.__rpc = [];
  // Horodatage figé : les 10 attachOne partagent le même préfixe
  // <ts>- et les doublons tombent sur la même cible (course réelle).
  Date.now = () => 1765000000000;
  function rpc(method, args) {
    window.__rpc.push({ method, args });
    const p = args ?? {};
    switch (method) {
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESS, pending: [], alive: true, last_seq: 1 };
      case "events": return { events: [{ seq: 1, ts: "x", type: "agent_text", text: "hi" }], last_seq: 1 };
      case "queue_list": return { queue: [] };
      case "daemon_status": return CAPS;
      case "create_path": {
        window.__UP.attempts.push(p.path);
        // Même signature qu'un create_new/create_dir perdant la course :
        // pré-check absent des deux côtés, EEXIST du syscall.
        if (window.__UP.seen.has(p.path)) {
          throw new Error("/w/" + p.path + ": File exists (os error 17)");
        }
        window.__UP.seen.add(p.path);
        window.__UP.created.push(p.path);
        return { path: "/w/" + p.path, dir: !!p.dir };
      }
      case "write_file":
        window.__UP.written.push(p.path);
        return { path: "/w/" + p.path, size: 1, mtime_ms: 1 };
      case "pr_list": return [];
      case "list_components": return [];
      case "list_pinned": return { pinned: [] };
      case "other_instances": return [];
      default: return null;
    }
  }
  let cbId = 0;
  const callbacks = new Map();
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback(cb) { const id = ++cbId; callbacks.set(id, cb); return id; },
    runCallback(id, data) { callbacks.get(id)?.(data); },
    convertFileSrc(p) { return p; },
    invoke(cmd, args) {
      const p = Promise.resolve();
      if (cmd === "platform") return p.then(() => "linux");
      if (cmd === "app_version") return p.then(() => "0.11.0");
      if (cmd === "plugin:event|listen") return p.then(() => ++cbId);
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => CAPS);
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

let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await p.waitForFunction(
  () => {
    const v = document.getElementById("conn-view");
    return v && !v.hidden;
  },
  { timeout: 10000 },
);
await sleep(300);
await p.type("#c-host", "local");
await p.evaluate(() => document.querySelector("#c-go")?.click());
await sleep(1200);
await p.evaluate(() => document.querySelector(".sess")?.click());
await sleep(1200);

// Drop de 10 fichiers : 8 noms distincts + 2 fois dup.txt — toutes les
// cibles fichiers partagent le timestamp figé, comme un lot réel.
await p.evaluate(() => {
  const dt = new DataTransfer();
  for (let i = 0; i < 10; i++) {
    const name = i < 8 ? `f${i}.txt` : "dup.txt";
    dt.items.add(new File(["x"], name, { type: "text/plain" }));
  }
  document.querySelector("#chat").dispatchEvent(
    new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }),
  );
});

let okCount = -1;
try {
  await p.waitForFunction(
    () => document.querySelectorAll("#attach-bar .att-chip.att-ok").length === 10,
    { timeout: 8000 },
  );
  okCount = 10;
} catch {
  okCount = await p.evaluate(() =>
    document.querySelectorAll("#attach-bar .att-chip.att-ok").length,
  );
}
const stats = await p.evaluate(() => ({
  ok: document.querySelectorAll("#attach-bar .att-chip.att-ok").length,
  err: document.querySelectorAll("#attach-bar .att-chip.att-err").length,
  up: document.querySelectorAll("#attach-bar .att-chip.att-up").length,
  created: window.__UP.created.slice(),
  written: window.__UP.written.slice(),
}));
check("10 pièces jointes uploadées (ok)", okCount === 10, JSON.stringify(stats));
check("aucune pièce en erreur", stats.err === 0, JSON.stringify(stats));
const files = stats.created.filter((x) => /^\.ac-uploads\/s1\/[^/]+$/.test(x));
check("10 chemins fichiers créés", files.length === 10, JSON.stringify(files));
check("doublon dup.txt dédupliqué par suffixe",
  files.filter((x) => x.includes("-dup.txt")).length === 1 &&
  files.filter((x) => x.includes("-dup-2.txt")).length === 1,
  JSON.stringify(files));
check("10 write_file (un par pièce)", stats.written.length === 10, JSON.stringify(stats.written));

await b.close();
server.kill();
console.log(fail ? `\n${fail} FAIL / ${pass + fail}` : `\nall ok (${pass})`);
process.exit(fail ? 1 : 0);
