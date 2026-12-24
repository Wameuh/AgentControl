// E2E « menu contextuel des chemins du fil » (#557) — un .flink
// (chemin nu, lien md ou inline-code) offre au clic droit/appui long :
//   Ouvrir     → panneau fichiers AC (viewer — jamais file:// local) ;
//   Télécharger → pipeline de l'explorateur (download_path borné
//                 workspace, progression, save dialog/MediaStore) ;
//   Copier le chemin absolu / relatif (existant, non régressé).
// L'inline-code `` `/abs/f.mp4` `` est rendu .flink stylé md-ic.
// Usage : npm run build && node tests/flink-menu-e2e.mjs
//   (chromium via $CHROMIUM ou /usr/bin/chromium)
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? "/usr/bin/chromium";
const { server, base: BASE } = await startVitePreview();

const MP4 = "/home/agent/api/renders/entreprise_apercu_v10.mp4";
const TXT = "/home/agent/api/notes.txt";

const MOCK = `(function () {
  // Espions : appels RPC journalisés (download_path surtout),
  // presse-papiers remplacé (pas de permission clipboard en headless).
  window.__rpc = [];
  window.__clip = null;
  if (navigator.clipboard) {
    navigator.clipboard.writeText = (t) => {
      window.__clip = String(t);
      return Promise.resolve();
    };
  }
  const SESSIONS = [
    { id: "s1", conn: "local", agent: "devin", title: "Liens fichiers",
      cwd: "/home/agent/api", created_at: "2026-10-20T10:00:00Z",
      available_modes: [], available_models: [], available_commands: [],
      config_options: [], state: "idle" },
  ];
  const EVENTS = [
    { seq: 1, type: "agent_text",
      text: "Le film est prêt : \`${MP4}\` — notes dans ${TXT}." },
  ];
  function rpc(method, args) {
    window.__rpc.push({ method, params: args ?? {} });
    switch (method) {
      case "list_sessions": return SESSIONS;
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESSIONS[0], pending: [], alive: true, last_seq: EVENTS.length };
      case "events": return { events: EVENTS, last_seq: EVENTS.length };
      case "daemon_status": return { version: "9.9.9", sessions: 1 };
      case "pr_list": return [];
      case "download_path":
        return { name: "entreprise_apercu_v10.mp4", dir: false, size: 10 };
      case "read_file":
        return { path: args.path, offset: 0, size: 0, data: "", mtime_ms: 0 };
      case "list_dir": return { entries: [], truncated: false };
      default: return null;
    }
  }
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback(cb) { return ++cbId; },
    runCallback(id, data) {},
    convertFileSrc(p) { return p; },
    invoke(cmd, args) {
      const p = Promise.resolve();
      if (cmd === "platform") return p.then(() => "linux");
      if (cmd === "app_version") return p.then(() => "9.9.9");
      if (cmd === "plugin:event|listen") return p.then(() => ++cbId);
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => ({ version: "9.9.9", sessions: 1, servers: 1 }));
        case "call": return p.then(() => rpc(args.method, args.params ?? args));
        case "call_bg": return p.then(() => rpc(args.method, args.params ?? args));
        case "subscribe": return p.then(() => null);
        case "other_instances": return p.then(() => []);
        case "saved_connections": return p.then(() => []);
        case "ssh_hosts": return p.then(() => []);
        case "ssh_pubkey": return p.then(() => "ssh-ed25519 AAAA x");
        default: return p.then(() => null);
      }
    },
  };
  let cbId = 0;
})();`;

const b = await puppeteer.launch({ executablePath: CHROMIUM, headless: "new", args: ["--no-sandbox"] });
const p = await b.newPage();
await p.setViewport({ width: 1280, height: 860 });
p.on("console", (m) => { if (m.type() === "error") console.log("[page]", m.text()); });
await p.evaluateOnNewDocument(MOCK);

let pass = 0, fail = 0;
const check = (name, ok, extra = "") => {
  if (ok) { pass++; console.log("PASS", name); }
  else { fail++; console.log("FAIL", name, extra); }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const click = (sel) => p.evaluate((s) => document.querySelector(s)?.click(), sel);
const ev = (fn, ...args) => p.evaluate(fn, ...args);

await p.goto(`${BASE}/`, { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await click("#btn-connect"); await sleep(300);
await p.type("#c-host", "me@pi5.local"); await click("#c-go"); await sleep(900);
await p.evaluate(() => [...document.querySelectorAll(".sess")].find((s) => s.textContent.includes("Liens fichiers"))?.click());
await sleep(900);

// --- rendu : inline-code chemin → .flink stylé md-ic ; chemin nu → .flink ---
const flinks = await ev(() => [...document.querySelectorAll("#events .flink")].map((e) => ({
  path: e.dataset.path, ic: e.classList.contains("md-ic"), tag: e.tagName,
})));
check("inline-code mp4 → .flink.md-ic data-path exact",
  flinks.some((f) => f.path === MP4 && f.ic), JSON.stringify(flinks));
check("chemin nu → .flink (pas md-ic)",
  flinks.some((f) => f.path === TXT && !f.ic), JSON.stringify(flinks));

// --- menu contextuel sur le .flink inline-code ---
const ctxOn = (path) => ev((p) => {
  const el = [...document.querySelectorAll("#events .flink")].find((e) => e.dataset.path === p);
  if (!el) return false;
  el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, clientX: 200, clientY: 200 }));
  return true;
}, path);

check("contextmenu sur .flink inline-code ouvre #evctx",
  await ctxOn(MP4) && await ev(() => {
    const m = document.querySelector("#evctx");
    return !m.hidden && m.getClientRects().length > 0;
  }));
const labels = await ev(() => [...document.querySelectorAll("#evctx button")].map((b) => b.textContent));
for (const want of ["Open", "Download", "Copy absolute path", "Copy relative path"]) {
  check(`menu contient « ${want} »`, labels.includes(want), JSON.stringify(labels));
}

// --- « Open » → panneau fichiers AC (viewer vidéo, jamais file://) ---
await ev(() => [...document.querySelectorAll("#evctx button")].find((b) => b.textContent === "Open")?.click());
await sleep(400);
check("Open → panneau fichiers visible",
  await ev(() => !document.querySelector("#file-panel").hidden));
// mp4 → branche lecteur acvideo : <video> posée, ou .fv-msg si le
// navigateur headless ne peut pas streamer le schéma custom (le
// onerror la remplace) — dans les deux cas #file-path = chemin du fil
// et jamais file:// local.
check("Open mp4 → viewer AC sur le chemin du fil (pas file://)",
  await ev((p) => {
    const v = document.querySelector("#file-view video");
    const msg = document.querySelector("#file-view .fv-msg");
    const path = document.querySelector("#file-path")?.textContent;
    return path === p && (!!v ? !v.src.startsWith("file:") : !!msg);
  }, MP4));

// --- « Download » → download_path RPC (même pipeline que l'explorateur) ---
await ctxOn(MP4);
await ev(() => [...document.querySelectorAll("#evctx button")].find((b) => b.textContent === "Download")?.click());
await sleep(500);
check("Download → RPC download_path avec le chemin du fil",
  await ev((p) => window.__rpc.some((r) => r.method === "download_path" && r.params?.path === p), MP4),
  JSON.stringify(await ev(() => window.__rpc.filter((r) => r.method === "download_path"))));

// --- « Copy absolute path » (existant) toujours présent/fonctionnel ---
await ctxOn(TXT);
await ev(() => [...document.querySelectorAll("#evctx button")].find((b) => b.textContent === "Copy absolute path")?.click());
await sleep(300);
check("Copy absolute path → presse-papiers = chemin absolu",
  await ev((p) => window.__clip === p, TXT), String(await ev(() => window.__clip)));

console.log(`\n${pass} PASS, ${fail} FAIL`);
await b.close();
server.kill();
process.exit(fail ? 1 : 0);
