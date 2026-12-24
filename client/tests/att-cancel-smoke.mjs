// E2E « annulation d'upload en vol » — upload d'un fichier lourd avec
// write_file à latence non nulle (lien lent simulé), clic ✕ à
// mi-parcours : le chip doit passer immédiatement en « annulation… »
// (classe .att-cancel, barre figée) puis disparaître en < 2 s, et le
// fichier partiel doit être supprimé côté démon (delete_path).
// Couvre aussi l'adaptation des tranches : la 1re tranche part à
// CHUNK_START (1 Mio) puis la taille monte quand le lien encaisse.
// Usage : npm run build && node tests/att-cancel-smoke.mjs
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
  window.__UP = { writes: [], deleted: [], created: [] };
  window.__rpc = [];
  // Horloge virtuelle : performance.now() n'avance que via les latences
  // programmées des write_file — le dt mesuré par le calibrage des
  // tranches (CHUNK_TARGET_MS) vaut exactement la latence posée, sans
  // le jitter machine. En CI headless, base64 + scheduling gonflaient
  // le dt réel (~270 ms sur un appel « rapide ») : la 2e tranche ne
  // doublait pas et l'assertion « adaptative » échouait par à-coups
  // (runs 51552816992, 51045125532). Les autres consommateurs de
  // performance.now() (sondes telemetry, mesh-bg via le timestamp rAF)
  // ne sont pas impactés par une horloge figée entre les écritures.
  let vt = 0;
  performance.now = () => vt;
  // Latence virtuelle par appel write_file : le 1er simule un lien
  // rapide (dt=50 ms → la tranche suivante doit croître, bornée à
  // CHUNK_MAX), les suivants un lien lent (dt=2 s → le calibrage
  // redescend — l'upload est de toute façon annulé avant).
  const WRITE_LATENCY_MS = [50, 2000];
  let writeIdx = 0;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  async function rpc(method, args) {
    window.__rpc.push({ method, args });
    const p = args ?? {};
    switch (method) {
      case "list_sessions": return [SESS];
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESS, pending: [], alive: true, last_seq: 1 };
      case "events": return { events: [{ seq: 1, ts: "x", type: "agent_text", text: "hi" }], last_seq: 1 };
      case "queue_list": return { queue: [] };
      case "daemon_status": return CAPS;
      case "create_path":
        window.__UP.created.push(p.path);
        return { path: "/w/" + p.path, dir: !!p.dir };
      case "write_file":
        window.__UP.writes.push({ path: p.path, offset: p.offset, chars: p.data.length });
        vt += WRITE_LATENCY_MS[Math.min(writeIdx++, WRITE_LATENCY_MS.length - 1)];
        // Latence RÉELLE de pacing : sans elle la tranche resolverait en
        // ~1 ms et la fenêtre « annulation… » (classe .att-cancel, le
        // temps de la tranche en vol) serait trop courte pour être
        // observée par le polling du test. Elle ne participe PAS au dt
        // mesuré par le calibrage — celui-ci lit l'horloge virtuelle.
        await sleep(100);
        return { path: "/w/" + p.path, size: 1, mtime_ms: 1 };
      case "delete_path":
        window.__UP.deleted.push(p.path);
        return {};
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

// Drop d'un fichier de 50 Mio — le régime du signalement (gros
// fichier, lien lent : une tranche de 4 Mio y prenait des secondes).
await p.evaluate(() => {
  const buf = new Uint8Array(50 * 1024 * 1024);
  const dt = new DataTransfer();
  dt.items.add(new File([buf], "gros.bin", { type: "application/octet-stream" }));
  document.querySelector("#chat").dispatchEvent(
    new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }),
  );
});

// Upload en cours : au moins 2 tranches parties.
try {
  await p.waitForFunction(
    () => window.__UP.writes.length >= 2,
    { timeout: 10000 },
  );
} catch {
  check("upload démarré", false, "writes=" + await p.evaluate(() => window.__UP.writes.length));
}

// Clic ✕ à mi-parcours — mesure le feedback visuel immédiat.
const tClick = Date.now();
await p.evaluate(() => document.querySelector("#attach-bar .att-chip .x")?.click());

// 1) Feedback immédiat : chip en « annulation… » (att-cancel) vite.
let cancelMs = -1;
try {
  await p.waitForFunction(
    () => !!document.querySelector("#attach-bar .att-chip.att-cancel"),
    { timeout: 1000, polling: 20 },
  );
  cancelMs = Date.now() - tClick;
} catch {}
check("feedback immédiat « annulation… » (<1 s)", cancelMs >= 0 && cancelMs < 1000, `${cancelMs} ms`);

// 2) Le chip disparaît vite après le clic (<2 s du clic au total).
let goneMs = -1;
try {
  await p.waitForFunction(
    () => document.querySelectorAll("#attach-bar .att-chip").length === 0,
    { timeout: 2000, polling: 20 },
  );
  goneMs = Date.now() - tClick;
} catch {}
check("chip retiré <2 s après le clic", goneMs >= 0 && goneMs < 2000, `${goneMs} ms`);

// 3) Reliquat distant supprimé (fichier partiel).
const stats = await p.evaluate(() => ({
  writes: window.__UP.writes.slice(),
  deleted: window.__UP.deleted.slice(),
  created: window.__UP.created.slice(),
}));
const filePath = stats.created.find((x) => /^\.ac-uploads\/s1\/[^/]+$/.test(x));
check("fichier distant créé puis supprimé (delete_path)",
  !!filePath && stats.deleted.includes(filePath),
  JSON.stringify({ created: stats.created, deleted: stats.deleted }));

// 4) Tranches adaptatives : la 1re est petite (1 Mio → ~1,4 M chars
//    base64), les suivantes montent quand le lien encaisse. Le mock
//    pilote une horloge virtuelle (cf. WRITE_LATENCY_MS) : le 1er
//    write_file mesure 50 ms → la 2e tranche vise CHUNK_MAX (4 Mio →
//    ~5,6 M chars) — déterministe, plus de jitter CI.
const chars = stats.writes.map((w) => w.chars);
check("tranche initiale petite puis adaptative",
  chars.length >= 2 && chars[0] < 2_000_000 && Math.max(...chars) > chars[0] * 2,
  JSON.stringify(chars));

await b.close();
server.kill();
console.log(fail ? `\n${fail} FAIL / ${pass + fail}` : `\nall ok (${pass})`);
process.exit(fail ? 1 : 0);
