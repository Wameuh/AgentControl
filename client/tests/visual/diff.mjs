// Comparaison avant/après, par tuiles. Les captures étant déterministes
// (gallery/freeze.mjs), il ne reste d'une fournée à l'autre qu'un rare
// bruit de rastérisation de Chrome sur des traits fins (≤ 22/255 mesuré).
// Le seuil de pixels est posé au-dessus ; ce qu'il laisse passer — une
// teinte de texte à peine changée — se lit dans le DOM (`restyled`).
import { createHash } from "node:crypto";
import { PNG } from "pngjs";

/** Côté d'une tuile, en px image. */
export const TILE = 16;
/** Écart franc d'un pixel (max des canaux) et nombre requis par tuile. */
const HARD = 32, HARD_MIN = 4;
/** Glissement léger mais étendu (fond, voile) : la moitié de la tuile. */
const SOFT = 3, SOFT_MIN = (TILE * TILE) / 2;

export const readPng = (buf) => PNG.sync.read(Buffer.from(buf));

/** Compare deux captures. `boxes` : zones (px image) à tenir pour modifiées
 *  quoi qu'en disent les seuils, si les images diffèrent.
 *  @returns {null | {tiles: {x:number,y:number,sig:string}[], regions: Box[], ratio: number}}
 *  null = identiques. `sig` identifie le changement (position + pixels
 *  avant/après) : deux écrans qui partagent la même barre latérale
 *  modifiée portent les mêmes signatures. */
export function diffShots(before, after, scope = "", boxes = []) {
  if (Buffer.compare(Buffer.from(before), Buffer.from(after)) === 0) return null;
  const a = readPng(before), b = readPng(after);
  const cols = Math.ceil(b.width / TILE), rows = Math.ceil(b.height / TILE);
  const resized = a.width !== b.width || a.height !== b.height;
  const hard = new Uint16Array(cols * rows), soft = new Uint16Array(cols * rows);
  if (!resized) {
    const stride = b.width * 4;
    for (let y = 0; y < b.height; y++) {
      const o = y * stride;
      if (a.data.compare(b.data, o, o + stride, o, o + stride) === 0) continue;
      const row = ((y / TILE) | 0) * cols;
      for (let x = 0, i = o; x < b.width; x++, i += 4) {
        const d = Math.max(Math.abs(a.data[i] - b.data[i]),
          Math.abs(a.data[i + 1] - b.data[i + 1]), Math.abs(a.data[i + 2] - b.data[i + 2]));
        if (d < SOFT) continue;
        const t = row + ((x / TILE) | 0);
        soft[t]++;
        if (d > HARD) hard[t]++;
      }
    }
  }
  const forced = new Set();
  for (const { x, y, w, h } of boxes)
    for (let ty = Math.floor(y / TILE); ty * TILE < y + h; ty++)
      for (let tx = Math.floor(x / TILE); tx * TILE < x + w; tx++) forced.add(ty * cols + tx);
  const tiles = [];
  for (let ty = 0; ty < rows; ty++) for (let tx = 0; tx < cols; tx++) {
    const t = ty * cols + tx;
    if (!resized && hard[t] < HARD_MIN && soft[t] < SOFT_MIN && !forced.has(t)) continue;
    tiles.push({ x: tx * TILE, y: ty * TILE, sig: tileSig(scope, a, b, tx, ty) });
  }
  if (!tiles.length) return null;
  return { tiles, regions: regionsOf(tiles, b.width, b.height), ratio: tiles.length / (cols * rows) };
}

function tileSig(scope, a, b, tx, ty) {
  const h = createHash("md5").update(`${scope}|${tx},${ty}`);
  for (const p of [a, b])
    for (let y = ty * TILE; y < Math.min((ty + 1) * TILE, p.height); y++) {
      const o = (y * p.width + tx * TILE) * 4;
      h.update(p.data.subarray(o, o + Math.min(TILE, Math.max(0, p.width - tx * TILE)) * 4));
    }
  return h.digest("base64url");
}

/** Boîtes englobantes des amas de tuiles modifiées (voisines à deux
 *  tuiles près), les plus grandes d'abord. */
function regionsOf(tiles, width, height) {
  const left = new Map(tiles.map((t) => [`${t.x / TILE},${t.y / TILE}`, t]));
  const out = [];
  while (left.size) {
    const [k0, t0] = left.entries().next().value;
    left.delete(k0);
    const box = { x0: t0.x, y0: t0.y, x1: t0.x + TILE, y1: t0.y + TILE };
    const todo = [t0];
    while (todo.length) {
      const t = todo.pop();
      for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++) {
        const k = `${t.x / TILE + dx},${t.y / TILE + dy}`;
        const n = left.get(k);
        if (!n) continue;
        left.delete(k);
        todo.push(n);
        box.x0 = Math.min(box.x0, n.x); box.x1 = Math.max(box.x1, n.x + TILE);
        box.y0 = Math.min(box.y0, n.y); box.y1 = Math.max(box.y1, n.y + TILE);
      }
    }
    out.push({ x: box.x0, y: box.y0, w: Math.min(box.x1, width) - box.x0, h: Math.min(box.y1, height) - box.y0 });
  }
  return out.sort((p, q) => q.w * q.h - p.w * p.h);
}

/** Écrans à montrer au juge : un changement identique sur N écrans n'est
 *  jugé qu'une fois. Glouton, du plus modifié au moins modifié ; un écran
 *  n'est écarté que si TOUTES ses tuiles sont déjà couvertes.
 *  @param {{key:string, diff:{tiles:{sig:string}[]}}[]} changed
 *  @returns {{picked: Set<string>, coveredBy: Map<string,string[]>}} coveredBy :
 *  les écrans qui montrent, ensemble, tout le changement de celui-ci */
export function pickCells(changed) {
  const owner = new Map(), picked = new Set(), coveredBy = new Map();
  for (const c of [...changed].sort((p, q) => q.diff.tiles.length - p.diff.tiles.length)) {
    const fresh = c.diff.tiles.filter((t) => !owner.has(t.sig));
    if (!fresh.length) { coveredBy.set(c.key, [...new Set(c.diff.tiles.map((t) => owner.get(t.sig)))]); continue; }
    picked.add(c.key);
    for (const t of fresh) owner.set(t.sig, c.key);
  }
  return { picked, coveredBy };
}

/** Recadrage PNG d'une boîte (px image) avec marge. */
export function cropPng(buf, box, pad = 24) {
  const src = readPng(buf);
  const x = Math.max(0, Math.floor(box.x - pad)), y = Math.max(0, Math.floor(box.y - pad));
  const w = Math.max(1, Math.min(src.width, Math.ceil(box.x + box.w + pad)) - x);
  const h = Math.max(1, Math.min(src.height, Math.ceil(box.y + box.h + pad)) - y);
  const out = new PNG({ width: w, height: h });
  PNG.bitblt(src, out, x, y, w, h, 0, 0);
  return PNG.sync.write(out);
}
