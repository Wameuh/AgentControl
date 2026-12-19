// E2E « capture caméra du composer » (#475) — sur Android le « + » ouvre
// une action-sheet (photo / vidéo / fichier) déléguant à trois inputs
// `capture`/picker dédiés ; ailleurs le « + » garde le picker direct.
// La capture simulée (File sans extension → repli `photo-<ts>.jpg`)
// entre dans la pipeline d'upload standard : chip + create_path.
// Usage : npm run build && node tests/att-capture-smoke.mjs
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";

// Même mock que att-dnd-smoke, plateforme paramétrée ("android" ou
// "linux") — le flag isAndroid() se résout via l'invoke `platform`.
const mock = (platform) => `(function () {
  // Clé de conn réelle : sur Android le transport ssh est « natif » →
  // connKeyOf rend ssh-native:… (core/conn.ts) — la session doit porter
  // la même clé pour que les capabilities (cap(k)) matchent.
  const CONN = "${platform}" === "android" ? "ssh-native:local:22" : "ssh:local:22";
  const SESS = { id: "s1", conn: CONN, agent: "devin", title: "Cap",
    cwd: "/w", created_at: "2026-10-20T10:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    config_options: [], state: "idle" };
  const CAPS = { version: "0.10.0", sessions: 1, files: true,
    agents: ["devin"], self_update: false, first_post: false,
    terminal: true, components: false, orchestrator: false,
    pinned: false, queue_steer: true, web: null,
    host: { cpu: 1, mem_used_mb: 100, mem_total_mb: 1024, load1: 0.1, rss_mb: 10 } };
  window.__CLIP = { created: [], written: [] };
  window.__rpc = [];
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
      case "create_path":
        window.__CLIP.created.push(p.path);
        return { path: "/w/" + p.path };
      case "write_file":
        window.__CLIP.written.push(p.path);
        return null;
      case "pr_list": return [];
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
      if (cmd === "platform") return p.then(() => "${platform}");
      if (cmd === "app_version") return p.then(() => "0.10.0");
      if (cmd === "plugin:event|listen") return p.then(() => ++cbId);
      if (cmd === "plugin:event|unlisten") return p.then(() => null);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => CAPS);
        case "call": return p.then(() => rpc(args.method, args.params ?? {}));
        case "subscribe": return p.then(() => null);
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

let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Ouvre une page mockée `platform`, connecte une session et espionne les
// .click() des trois inputs fichier. Renvoie la page prête.
async function sessionPage(platform, mobile) {
  const p = await b.newPage();
  p.on("pageerror", (e) => console.log("[pageerror]", e.message));
  await p.setViewport(mobile
    ? { width: 412, height: 915, deviceScaleFactor: 2, isMobile: true, hasTouch: true }
    : { width: 1280, height: 860 });
  await p.evaluateOnNewDocument(mock(platform));
  await p.goto(BASE + "/", { waitUntil: "networkidle0" });
  await p.waitForSelector("#btn-connect", { timeout: 15000 });
  await sleep(300);
  await p.type("#c-host", "local");
  await p.evaluate(() => document.querySelector("#c-go")?.click());
  await sleep(1200);
  await p.evaluate(() => document.querySelector(".sess")?.click());
  await sleep(1200);
  // Espion : enregistre quel input fichier est cliqué.
  await p.evaluate(() => {
    window.__PICKED = [];
    for (const id of ["attach-pick", "attach-photo", "attach-video"]) {
      const el = document.getElementById(id);
      el.click = () => window.__PICKED.push(id);
    }
  });
  return p;
}

// Injecte un File dans un input puis fire `change` (les inputs capture
// n'ont pas de `multiple` : un seul fichier).
const fireCapture = (p, id, name, type) => p.evaluate(
  ({ id, name, type }) => {
    const dt = new DataTransfer();
    dt.items.add(new File(["fake-media"], name, { type }));
    const el = document.getElementById(id);
    Object.defineProperty(el, "files", { value: dt.files, configurable: true });
    el.dispatchEvent(new Event("change"));
  },
  { id, name, type },
);

// ---------- Android : action-sheet ----------
const pa = await sessionPage("android", true);
await pa.waitForFunction(
  () => !document.getElementById("btn-attach").hidden,
  { timeout: 10000 },
);
await pa.evaluate(() => document.getElementById("btn-attach").click());
await sleep(300);
const sheet = await pa.evaluate(() => ({
  open: !document.getElementById("omenu").hidden,
  items: [...document.querySelectorAll("#omenu .om-item")].map(
    (b) => b.textContent.trim()),
}));
check("A1 « + » ouvre l'action-sheet", sheet.open);
check("A2 trois entrées i18n",
  sheet.items.length === 3 &&
  sheet.items[0].includes("Take a photo") &&
  sheet.items[1].includes("Record a video") &&
  sheet.items[2].includes("Choose a file"),
  JSON.stringify(sheet.items));
// Chaque entrée déclenche son input dédié.
await pa.evaluate(() =>
  [...document.querySelectorAll("#omenu .om-item")][0].click());
await sleep(200);
await pa.evaluate(() => document.getElementById("btn-attach").click());
await sleep(200);
await pa.evaluate(() =>
  [...document.querySelectorAll("#omenu .om-item")][1].click());
await sleep(200);
await pa.evaluate(() => document.getElementById("btn-attach").click());
await sleep(200);
await pa.evaluate(() =>
  [...document.querySelectorAll("#omenu .om-item")][2].click());
await sleep(200);
check("A3 entrées → inputs dédiés",
  JSON.stringify(await pa.evaluate(() => window.__PICKED)) ===
  JSON.stringify(["attach-photo", "attach-video", "attach-pick"]),
  JSON.stringify(await pa.evaluate(() => window.__PICKED)));

// Capture photo au nom générique (« image », pas d'extension) → repli
// `photo-<ts>.jpg` lisible, chip + upload standard.
await fireCapture(pa, "attach-photo", "image", "image/jpeg");
await sleep(900);
const chip = await pa.evaluate(() => ({
  n: document.querySelector("#attach-bar .att-chip .n")?.textContent ?? "",
  created: window.__CLIP.created,
}));
check("A4 nom générique → repli photo-<ts>.jpg",
  /^photo-[a-z0-9]+\.jpg$/.test(chip.n), chip.n);
check("A5 upload via create_path (.ac-uploads)",
  chip.created.some((x) => /\.ac-uploads\/s1\/[a-z0-9]+-photo-[a-z0-9]+\.jpg$/.test(x)),
  JSON.stringify(chip.created));

// Capture vidéo nommée normalement : nom conservé.
await fireCapture(pa, "attach-video", "clip.mp4", "video/mp4");
await sleep(900);
const names = await pa.evaluate(() =>
  [...document.querySelectorAll("#attach-bar .att-chip .n")].map((e) => e.textContent));
check("A6 vidéo nommée conservée", names.includes("clip.mp4"), JSON.stringify(names));

// Annulation de capture : change sans fichier → aucun chip ajouté.
await pa.evaluate(() => {
  const el = document.getElementById("attach-video");
  Object.defineProperty(el, "files", { value: new DataTransfer().files, configurable: true });
  el.dispatchEvent(new Event("change"));
});
await sleep(400);
const nChips = await pa.evaluate(() =>
  document.querySelectorAll("#attach-bar .att-chip").length);
check("A7 capture annulée → pas de chip fantôme", nChips === 2, String(nChips));

// ---------- Desktop : non-régression, picker direct ----------
const pd = await sessionPage("linux", false);
await pd.waitForFunction(
  () => !document.getElementById("btn-attach").hidden,
  { timeout: 10000 },
);
await pd.evaluate(() => document.getElementById("btn-attach").click());
await sleep(300);
const desk = await pd.evaluate(() => ({
  picked: window.__PICKED,
  sheet: !document.getElementById("omenu").hidden,
}));
check("D1 desktop « + » → picker direct, pas d'action-sheet",
  JSON.stringify(desk.picked) === JSON.stringify(["attach-pick"]) && !desk.sheet,
  JSON.stringify(desk));

await b.close();
server.kill();
console.log(fail ? `\n${fail} FAIL / ${pass + fail}` : `\nall ok (${pass})`);
process.exit(fail ? 1 : 0);
