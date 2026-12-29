// Contrôles exacts, sans modèle : débordements (lint de la galerie) et
// contraste WCAG. Ils tournent sur les deux côtés d'une comparaison ; seul
// ce qui apparaît côté HEAD est « introduit ».
import { readPng } from "./diff.mjs";

/** Texte calculé → [r,g,b,a] en 0..255/0..1. Chrome sérialise les
 *  color-mix() en `color(srgb …)`. */
export function parseColor(css) {
  const n = (css.match(/-?[\d.]+(e-?\d+)?%?/g) ?? []).map((v) =>
    v.endsWith("%") ? parseFloat(v) / 100 : parseFloat(v));
  if (/^rgba?\(/.test(css) && n.length >= 3) return [n[0], n[1], n[2], n[3] ?? 1];
  if (/^color\(srgb /.test(css) && n.length >= 3) return [n[0] * 255, n[1] * 255, n[2] * 255, n[3] ?? 1];
  return null;
}

const lum = (c) => {
  const [r, g, b] = c.map((v) => {
    const s = Math.min(1, Math.max(0, v / 255));
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
export const contrast = (a, b) => {
  const [hi, lo] = [lum(a), lum(b)].sort((p, q) => q - p);
  return (hi + 0.05) / (lo + 0.05);
};

/** Fond réellement peint sous un texte : la teinte dominante de sa boîte
 *  (les surfaces sont translucides sur un maillage — le CSS seul ne le
 *  dit pas). */
function backdrop(png, el, dpr) {
  const bins = new Map();
  const x1 = Math.min(png.width, (el.x + el.w) * dpr), y1 = Math.min(png.height, (el.y + el.h) * dpr);
  for (let y = el.y * dpr; y < y1; y++) for (let x = el.x * dpr; x < x1; x++) {
    const i = (y * png.width + x) * 4;
    const k = (png.data[i] >> 4) << 8 | (png.data[i + 1] >> 4) << 4 | png.data[i + 2] >> 4;
    const b = bins.get(k) ?? bins.set(k, [0, 0, 0, 0]).get(k);
    b[0] += png.data[i]; b[1] += png.data[i + 1]; b[2] += png.data[i + 2]; b[3]++;
  }
  let best = null;
  for (const b of bins.values()) if (!best || b[3] > best[3]) best = b;
  return best && [best[0] / best[3], best[1] / best[3], best[2] / best[3]];
}

/** Textes sous le seuil AA (4,5:1 ; 3:1 en grand corps). */
export function contrastFaults(dom, shot, dpr) {
  const png = readPng(shot);
  const out = [];
  for (const el of dom) {
    if (!el.own || el.off || el.covered || !/[\p{L}\p{N}]/u.test(el.text)) continue;
    const fg = parseColor(el.color), bg = backdrop(png, el, dpr);
    if (!fg || !bg) continue;
    const a = fg[3] * el.opacity;
    const ratio = contrast([0, 1, 2].map((i) => fg[i] * a + bg[i] * (1 - a)), bg);
    const min = el.px >= 24 || (el.px >= 18.6 && el.bold) ? 3 : 4.5;
    if (ratio < min - 0.05) out.push({ ...el, ratio: Math.round(ratio * 100) / 100, min });
  }
  return out;
}

const KIND = {
  "spill-x": "le contenu sort de sa boîte à droite", "clip-x": "le contenu est coupé à droite sans ellipse",
  "spill-y": "le contenu sort de sa boîte en bas", "clip-y": "le contenu est coupé en bas",
};

/** Constats exacts d'une capture, au format commun des findings (hors
 *  identité, posée par findings.mjs). Pour la comparaison base/HEAD :
 *  `kind`, le sélecteur et le texte identifient le constat, `level` le
 *  mesure (plus haut = pire), `slack` est l'écart de mesure sans
 *  signification, `measure` se lit. */
export function domFindings({ rec, dom, shot }, dpr) {
  const out = [];
  for (const l of rec.lint ?? []) {
    const el = dom.find((e) => e.sel.endsWith(l.sel) || (l.text && e.text.startsWith(l.text)));
    const [need, has] = l.detail.split(">").map(Number);
    out.push({
      kind: l.kind, level: need - has, slack: 2, measure: `${need - has} px`,
      category: "debordement", severity: "majeur",
      title: `Débordement : ${KIND[l.kind]}`, observed: `${l.sel} : ${l.detail} px (${l.kind}).`,
      text: l.text, box: l.box ?? (el && { x: el.x, y: el.y, w: el.w, h: el.h }) ?? null, selector: l.sel, confidence: 1,
    });
  }
  for (const c of contrastFaults(dom, shot, dpr)) {
    const level = c.min / c.ratio, measure = `${String(c.ratio).replace(".", ",")}:1`;
    out.push({
      kind: "contraste", level, slack: level * 0.1, measure,
      category: "contraste", severity: c.ratio < 3 ? "majeur" : "mineur",
      title: `Contraste ${measure} sur « ${c.text.slice(0, 40)} »`,
      observed: `Texte ${c.px} px à ${measure}, minimum attendu ${c.min}:1.`,
      text: c.text, box: { x: c.x, y: c.y, w: c.w, h: c.h }, selector: c.sel, confidence: 1,
    });
  }
  return out;
}

/** Origine de chaque constat de `after` : introduit s'il n'existait pas
 *  dans `before`, ou s'il est nettement pire. Chaque constat d'avant ne
 *  sert qu'une fois, du pire au moins grave : un défaut qui gagne des
 *  éléments n'est pas « préexistant » non plus. */
export function compareDom(before, after) {
  const worstFirst = (l) => [...l].sort((a, b) => b.level - a.level);
  const left = worstFirst(before), list = worstFirst(after), was = new Map();
  const pair = (same) => {
    for (const d of list) {
      const i = was.has(d) ? -1 : left.findIndex((w) => w.kind === d.kind && w.text === d.text && same(w, d));
      if (i >= 0) was.set(d, left.splice(i, 1)[0]);
    }
  };
  pair((w, d) => w.selector === d.selector);
  // Balisage remanié (classe renommée, conteneur ajouté) : même texte,
  // autre sélecteur — le défaut a déménagé, il n'est pas né.
  pair(() => true);
  return list.map((d) => {
    const w = was.get(d);
    if (w && d.level <= w.level + d.slack) return { ...d, origin: "preexistant" };
    return { ...d, origin: "introduit", observed: d.observed + (w ? ` Aggravé : ${w.measure} avant.` : "") };
  });
}

/** Boîtes (px image) des éléments dont l'aspect calculé a changé : texte,
 *  place, couleur, opacité, corps, graisse. Exact et sans bruit, là où les
 *  pixels ont un seuil. Le sélecteur n'est pas un aspect. */
export function restyled(before, after, dpr) {
  const look = (e) => [e.text, e.x, e.y, e.w, e.h, e.color, e.opacity, e.px, e.bold].join("|");
  const missing = (from, ref) => {
    const left = new Map();
    for (const e of ref) left.set(look(e), (left.get(look(e)) ?? 0) + 1);
    return from.filter((e) => {
      const n = left.get(look(e)) ?? 0;
      left.set(look(e), n - 1);
      return n <= 0;
    });
  };
  return [...missing(after, before), ...missing(before, after)].filter((e) => !e.covered)
    .map((e) => ({ x: e.x * dpr, y: e.y * dpr, w: e.w * dpr, h: e.h * dpr }));
}
