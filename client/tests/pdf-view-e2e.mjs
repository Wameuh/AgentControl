// E2E « viewer PDF » — pdf.js embarqué : rendu canvas des pages dans
// #file-view, scroll continu, zoom +/-, statut « N pages », fallback
// « ouvrir en externe » au-delà du cap. Mock Tauri avec read_file
// par tranches offset/limit (format démon {path,offset,size,data(base64)},
// tranche plafonnée à DL_CHUNK — cap de frame #415).
// Usage : npm run build && node tests/pdf-view-e2e.mjs
//   (chromium via $CHROMIUM ou chrome-headless-shell du cache puppeteer)
import puppeteer from "puppeteer-core";
import { existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { startVitePreview } from "./lib/vite-preview.mjs";

const CHROMIUM = process.env.CHROMIUM ?? (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
})();

// PDF minimal valide : 2 pages « Hello page 1 » / « Page deux » (Helvetica).
const PDF_B64 =
  "JVBERi0xLjQKMSAwIG9iago8PC9UeXBlL0NhdGFsb2cvUGFnZXMgMiAwIFI+PgplbmRvYmoKMiAwIG9iago8PC9UeXBlL1BhZ2VzL0tpZHNbMyAwIFIgNCAwIFJdL0NvdW50IDI+PgplbmRvYmoKMyAwIG9iago8PC9UeXBlL1BhZ2UvUGFyZW50IDIgMCBSL01lZGlhQm94WzAgMCA2MTIgNzkyXS9SZXNvdXJjZXM8PC9Gb250PDwvRjEgNSAwIFI+Pj4+L0NvbnRlbnRzIDYgMCBSPj4KZW5kb2JqCjQgMCBvYmoKPDwvVHlwZS9QYWdlL1BhcmVudCAyIDAgUi9NZWRpYUJveFswIDAgNjEyIDc5Ml0vUmVzb3VyY2VzPDwvRm9udDw8L0YxIDUgMCBSPj4+Pi9Db250ZW50cyA3IDAgUj4+CmVuZG9iago1IDAgb2JqCjw8L1R5cGUvRm9udC9TdWJ0eXBlL1R5cGUxL0Jhc2VGb250L0hlbHZldGljYT4+CmVuZG9iago2IDAgb2JqCjw8L0xlbmd0aCA0Mz4+CnN0cmVhbQpCVCAvRjEgMjQgVGYgNzIgNzIwIFRkIChIZWxsbyBwYWdlIDEpIFRqIEVUCmVuZHN0cmVhbQplbmRvYmoKNyAwIG9iago8PC9MZW5ndGggNDA+PgpzdHJlYW0KQlQgL0YxIDI0IFRmIDcyIDYyMCBUZCAoUGFnZSBkZXV4KSBUaiBFVAplbmRzdHJlYW0KZW5kb2JqCnhyZWYKMCA4CjAwMDAwMDAwMDAgNjU1MzUgZiAKMDAwMDAwMDAwOSAwMDAwMCBuIAowMDAwMDAwMDU0IDAwMDAwIG4gCjAwMDAwMDAxMTEgMDAwMDAgbiAKMDAwMDAwMDIyMyAwMDAwMCBuIAowMDAwMDAwMzM1IDAwMDAwIG4gCjAwMDAwMDAzOTggMDAwMDAgbiAKMDAwMDAwMDQ4OSAwMDAwMCBuIAp0cmFpbGVyCjw8L1NpemUgOC9Sb290IDEgMCBSPj4Kc3RhcnR4cmVmCjU3NwolJUVPRgo=";

const MOCK = `(function () {
  const SESSIONS = [
    { id: "s1", conn: "local", agent: "devin", title: "Refactor API",
      cwd: "/home/agent/api", created_at: "2026-10-20T10:00:00Z",
      available_modes: [], available_models: [], available_commands: [],
      config_options: [], state: "idle" },
  ];
  const PDF_B64 = "${PDF_B64}";
  const DL_CHUNK = 44 * 1024;
  const PDF_BIN = atob(PDF_B64);
  const NOTE = "juste une note\\n";
  const ZERO_CHUNK = btoa("\\0".repeat(DL_CHUNK));
  const FILES = {
    "doc.pdf": { size: PDF_BIN.length, slice: (o, n) => btoa(PDF_BIN.slice(o, o + n)) },
    // Au-delà du cap d'aperçu (PDF_MAX 12 Mio) : contenu sans importance.
    "big.pdf": { size: 20 * 1024 * 1024,
                 slice: (o, n) => (n === DL_CHUNK ? ZERO_CHUNK : btoa("\\0".repeat(n))) },
    "note.txt": { size: NOTE.length, slice: (o, n) => btoa(NOTE.slice(o, o + n)) },
  };
  const DIRS = {
    "": { dir: "/home/agent/api", entries: [
      { name: "doc.pdf", dir: false, size: 797 },
      { name: "big.pdf", dir: false, size: 20 * 1024 * 1024 },
      { name: "note.txt", dir: false, size: 42 },
    ] },
  };
  function rpc(method, args) {
    switch (method) {
      case "list_sessions": return SESSIONS;
      case "list_agents": return [{ id: "devin", name: "Devin" }];
      case "session_info": return { meta: SESSIONS[0], pending: [], alive: true, last_seq: 0 };
      case "events": return { events: [], last_seq: 0 };
      case "list_dir": return DIRS[args.path] ?? { dir: "/home/agent/api/" + args.path, entries: [] };
      case "read_file": {
        // Comme server/files.rs : tranche [offset, offset+min(limit,
        // DL_CHUNK)) en base64, \`size\` = taille totale du fichier.
        const f = FILES[args.path];
        if (!f) throw new Error("no such file " + args.path);
        const off = args.offset ?? 0;
        const n = Math.max(0, Math.min(args.limit ?? DL_CHUNK, DL_CHUNK, f.size - off));
        return { path: "/home/agent/api/" + args.path, offset: off,
                 size: f.size, data: f.slice(off, n), mtime_ms: 1 };
      }
      case "daemon_status": return { version: "9.9.9", sessions: 1 };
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
      if (cmd === "platform") return p.then(() => "linux");
      if (cmd === "app_version") return p.then(() => "9.9.9");
      if (cmd.startsWith("plugin:")) return p.then(() => null);
      switch (cmd) {
        case "connect": return p.then(() => ({ version: "9.9.9", sessions: 1, servers: 1 }));
        case "call": return p.then(() => rpc(args.method, args.params ?? args));
        case "subscribe": return p.then(() => null);
        case "saved_connections": return p.then(() => []);
        case "other_instances": return p.then(() => []);
        case "ssh_hosts": return p.then(() => []);
        case "ssh_pubkey": return p.then(() => "ssh-ed25519 AAAA x");
        default: return p.then(() => null);
      }
    },
  };
})();`;

const { server, base: BASE } = await startVitePreview();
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
const vis = (sel) => p.evaluate((s) => {
  const el = document.querySelector(s);
  return el && !el.hidden && el.getClientRects().length > 0;
}, sel);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const click = (sel) => p.evaluate((s) => document.querySelector(s)?.click(), sel);
const status = () => p.evaluate(() => document.querySelector("#fv-status").textContent);
const openFile = (frag) => p.evaluate((f) =>
  [...document.querySelectorAll(".fnode")].find((n) => n.textContent.includes(f))?.click(), frag);

await p.goto(BASE + "/", { waitUntil: "networkidle0" });
await p.waitForSelector("#btn-connect", { timeout: 15000 });
await click("#btn-connect"); await sleep(300);
await p.type("#c-host", "me@pi5.local"); await click("#c-go"); await sleep(900);
await p.evaluate(() => [...document.querySelectorAll(".sess")].find((s) => s.textContent.includes("Refactor"))?.click());
await sleep(900);
await click("#btn-files"); await sleep(800);

// Ouvre doc.pdf — pdf.js charge (chunk lazy) puis rend les pages.
await openFile("doc.pdf");
await p.waitForSelector(".fv-pdfpage canvas", { timeout: 15000 }).catch(() => {});
await sleep(1200);

check("conteneur .fv-pdf présent", await vis(".fv-pdf"));
const pages = await p.evaluate(() => document.querySelectorAll(".fv-pdfpage").length);
check("2 pages dans le viewer", pages === 2, `pages=${pages}`);
const rendered = await p.evaluate(() =>
  [...document.querySelectorAll(".fv-pdfpage canvas")].filter((c) => c.width > 0).length);
check("≥1 canvas rendu", rendered >= 1, `rendered=${rendered}`);
check("statut « 2 pages »", (await status()).includes("2 pages"), await status());
check("boutons zoom visibles", (await vis("#fv-zin")) && (await vis("#fv-zout")));
check("select encodage masqué", !(await vis("#fv-enc")));

// Zoom avant : le % du statut augmente.
const z0 = parseInt((await status()).match(/(\d+)%/)?.[1] ?? "0", 10);
await click("#fv-zin"); await sleep(900);
const z1 = parseInt((await status()).match(/(\d+)%/)?.[1] ?? "0", 10);
check("zoom + augmente le %", z1 > z0, `${z0}% → ${z1}%`);
await sleep(600);
check("canvas re-rendu après zoom", await p.evaluate(() =>
  [...document.querySelectorAll(".fv-pdfpage canvas")].some((c) => c.width > 0)));

// big.pdf → pas d'aperçu, bouton « ouvrir externe » proposé.
// Le client lit par tranches jusqu'au cap d'aperçu avant de conclure :
// attente sur condition plutôt qu'un délai fixe.
await openFile("big.pdf");
await p.waitForSelector(".fv-pdfext", { timeout: 15000 }).catch(() => {});
check("pas de .fv-pdf pour big.pdf", !(await vis(".fv-pdf")));
check("bouton ouverture externe proposé", await vis(".fv-pdfext"));
check("message « trop volumineux »", await p.evaluate(() =>
  document.querySelector("#file-view").textContent.includes("too large") ||
  document.querySelector("#file-view").textContent.includes("volumineux")));

// Retour à un fichier texte : les contrôles PDF disparaissent.
await openFile("note.txt"); await sleep(800);
check("zoom masqué hors PDF", !(await vis("#fv-zin")));
check("conteneur PDF retiré", !(await p.evaluate(() => document.querySelector(".fv-pdf"))));

server.kill();
await b.close();
console.log(`\n${pass} pass, ${fail} fail`);
process.exit(fail ? 1 : 0);
