// Côté « avant » d'une comparaison : build de la merge-base et captures,
// gardés en cache local par SHA. Aucune image de référence n'est commitée —
// la base est reconstruite sur la même machine, avec le même navigateur,
// les mêmes polices et le harnais de HEAD : un écart vient de l'app.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, statSync,
  symlinkSync, utimesSync, writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, join, relative } from "node:path";
import { CLIENT, HERE } from "../gallery/contexts.mjs";
import { cellFile, cellKey, findChrome, startCapture } from "../gallery/capture.mjs";

export const CACHE = join(process.env.XDG_CACHE_HOME || join(homedir(), ".cache"), "agentcontrol-visual-check");

const git = (...a) => execFileSync("git", a, { cwd: CLIENT, encoding: "utf8", maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "pipe"] }).trim();

/** Merge-base de HEAD avec `ref`, plus l'identité de HEAD et l'intention que
 *  le juge confrontera à ce qu'il voit : les messages de commit entiers —
 *  un compromis assumé (« le libellé cède la place à une icône ») y est
 *  écrit, pas dans le sujet. */
export function resolveRange(ref) {
  let base;
  try { base = git("merge-base", "HEAD", ref); }
  catch { throw new Error(`base « ${ref} » introuvable — git fetch origin, ou --base <ref>`); }
  return {
    base, head: git("rev-parse", "HEAD"),
    dirty: git("status", "--porcelain", "--", ".") !== "",
    intent: git("log", "--format=- %B", "--max-count=12", `${base}..HEAD`)
      .replace(/^(Co-Authored-By|Generated with|Signed-off-by).*$/gim, "").replace(/\n{2,}/g, "\n").trim().slice(0, 4000),
  };
}

/** Premier fichier source plus récent que le build, ou null. Un dist/ périmé
 *  ferait conclure « rien n'a changé ». */
export function staleBuild(client) {
  const built = statSync(join(client, "dist/index.html")).mtimeMs;
  const files = ["index.html", ...["src", "public"].flatMap((d) =>
    readdirSync(join(client, d), { recursive: true, withFileTypes: true }).filter((e) => e.isFile())
      .map((e) => relative(client, join(e.parentPath, e.name))))];
  return files.find((f) => statSync(join(client, f)).mtimeMs > built) ?? null;
}

/** Identifiants d'écrans déclarés dans le source d'une table SCREENS. */
export const screenIds = (src) => new Set([...src.matchAll(/^\s*\{ id: "([\w-]+)"/gm)].map((m) => m[1]));

/** Écrans que le harnais connaissait au commit `sha` : ce qui n'y figure
 *  pas est réellement nouveau. null si la liste est illisible (commit
 *  antérieur à la galerie). ui-gallery.mjs portait la table avant son
 *  découpage. */
export function screensAt(sha) {
  for (const f of ["tests/gallery/screens.mjs", "tests/ui-gallery.mjs"]) {
    try {
      const ids = screenIds(git("show", `${sha}:./${f}`));
      if (ids.size) return ids;
    } catch { /* fichier absent à ce commit */ }
  }
  return null;
}

/** Build du client au commit `sha` (≈ 15 s la première fois). */
export function baseDist(sha, log) {
  const dir = join(CACHE, "dist", sha);
  if (existsSync(join(dir, "index.html"))) { touch(dir); return dir; }
  log(`build de la base ${sha.slice(0, 8)}…`);
  mkdirSync(join(CACHE, "dist"), { recursive: true });
  const tmp = mkdtempSync(join(CACHE, "build-"));
  try {
    const tar = execFileSync("git", ["archive", sha, "--", "."], { cwd: CLIENT, maxBuffer: 1 << 30 });
    execFileSync("tar", ["-x", "-C", tmp], { input: tar });
    // Mêmes dépendances → node_modules partagé ; lockfile différent →
    // installation propre, sinon la base serait bâtie avec les libs de HEAD.
    const lock = "package-lock.json";
    if (readFileSync(join(tmp, lock), "utf8") === readFileSync(join(CLIENT, lock), "utf8"))
      symlinkSync(join(CLIENT, "node_modules"), join(tmp, "node_modules"));
    else execFileSync("npm", ["ci", "--ignore-scripts", "--no-audit", "--no-fund"], { cwd: tmp, stdio: "pipe" });
    execFileSync("node", ["node_modules/vite/bin/vite.js", "build", "--outDir", join(tmp, "out"), "--logLevel", "error"],
      { cwd: tmp, stdio: "pipe" });
    try { renameSync(join(tmp, "out"), dir); }
    catch (e) { if (!existsSync(join(dir, "index.html"))) throw e; /* bâti entre-temps par un autre worker */ }
  } catch (e) {
    throw new Error(`build de la base ${sha.slice(0, 8)} impossible : ${String(e.stderr || e.message).trim().split("\n").slice(-3).join(" ")}`);
  } finally { rmSync(tmp, { recursive: true, force: true }); }
  prune(join(CACHE, "dist"), 4);
  return dir;
}

/** Empreinte de tout ce qui, hors de l'app, peut changer les pixels. */
function harnessId(lang) {
  const h = createHash("sha256").update(`${lang}|`);
  const files = [...readdirSync(join(HERE, "gallery")).sort().map((f) => `gallery/${f}`), "tauri-mock.js",
    "fixtures/ui-scenario.js", "fixtures/orch-params.json", "fixtures/review-queue.json"];
  for (const f of files) h.update(readFileSync(join(HERE, f)));
  h.update(JSON.parse(readFileSync(join(CLIENT, "package.json"), "utf8")).version);
  h.update(execFileSync(findChrome(), ["--version"], { encoding: "utf8" }));
  return h.digest("hex").slice(0, 12);
}

export const shotsDir = (sha, lang) => join(CACHE, "shots", `${sha.slice(0, 12)}-${harnessId(lang)}`);

/** Fichier d'une cellule sous `dir`. `cell.sub` sépare les variantes d'une
 *  même cellule (cas de calibration). */
const at = (dir, cell, ext) => join(dir, cell.sub ?? "", cellFile(cell, ext));

/** Lit une capture rangée par captureTo. */
export function loadShot(dir, cell) {
  const png = at(dir, cell, "png"), meta = at(dir, cell, "json");
  if (!existsSync(png) || !existsSync(meta)) return null;
  return { shot: readFileSync(png), ...JSON.parse(readFileSync(meta, "utf8")) };
}

/** Capture `cells` dans `dir` (image + carte DOM). `reuse` : ne refait pas
 *  celles qui y sont déjà. Rend les échecs — seules les captures saines et
 *  stables sont rangées.
 *  @returns {Promise<Map<string,string>>} clé de cellule → raison */
export async function captureTo(dir, cells, { dist, lang, jobs, reuse = false, log }) {
  const failed = new Map();
  const todo = reuse ? cells.filter((c) => !existsSync(at(dir, c, "json"))) : cells;
  if (reuse && existsSync(dir)) touch(dir);
  if (!todo.length) return failed;
  const engine = await startCapture({ dist, lang, freeze: true, image: { type: "png" }, dom: true });
  let done = 0;
  await engine.run(todo, {
    jobs,
    onShot: async ({ rec, shot, dom }, cell) => {
      done++;
      if (rec.ok && rec.stable === false) { rec.ok = false; rec.err = "rendu instable (image jamais deux fois identique)"; }
      if (rec.ok) {
        const png = at(dir, cell, "png");
        mkdirSync(dirname(png), { recursive: true });
        writeFileSync(png, shot);
        writeFileSync(png.replace(/png$/, "json"), JSON.stringify({ rec, dom }));
      } else failed.set(cellKey(rec), rec.err);
      if (!rec.ok || done % 25 === 0 || done === todo.length)
        log(`  ${done}/${todo.length}${rec.ok ? "" : ` ✗ ${cellKey(rec)} — ${rec.err}`}`);
    },
  });
  await engine.close();
  if (reuse) prune(join(CACHE, "shots"), 4);
  return failed;
}

const touch = (dir) => { const t = new Date(); try { utimesSync(dir, t, t); } catch { /* cache concurrent */ } };

/** Ne garde que les `keep` entrées les plus récentes d'un dossier du cache. */
export function prune(dir, keep) {
  if (!existsSync(dir)) return;
  readdirSync(dir).map((f) => ({ f: join(dir, f), t: statSync(join(dir, f)).mtimeMs }))
    .sort((a, b) => b.t - a.t).slice(keep)
    .forEach(({ f }) => rmSync(f, { recursive: true, force: true }));
}
