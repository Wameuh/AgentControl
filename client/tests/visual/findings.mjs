// Des constats bruts (juge vision, contrôles DOM) aux findings du rapport :
// ancrage sur un élément du DOM, attribution introduit/préexistant,
// dédoublonnage entre écrans, verdict. Fonctions pures — testées sans
// navigateur ni modèle par tests/visual-check-test.mjs.
import { createHash } from "node:crypto";
import { SEVERITIES } from "./judge.mjs";
import { TILE } from "./diff.mjs";

/** En deçà, un finding vision est rapporté « à vérifier », jamais bloquant. */
export const MIN_CONFIDENCE = 0.5;
const BLOCKING = new Set(["bloquant", "majeur"]);

const rank = (s) => SEVERITIES.indexOf(s);
const words = (s) => (s.toLowerCase().normalize("NFKD").replace(/\p{M}/gu, "").match(/[\p{L}\p{N}]{2,}/gu) ?? []);
const area = (b) => b.w * b.h;
const overlap = (a, b) =>
  Math.max(0, Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x)) *
  Math.max(0, Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y));
const iou = (a, b) => { const i = overlap(a, b); return i / (area(a) + area(b) - i || 1); };
const grow = (b, d) => ({ x: b.x - d, y: b.y - d, w: b.w + 2 * d, h: b.h + 2 * d });

/** Rattache une boîte (px CSS) et un texte cité à l'élément du DOM le plus
 *  plausible. `grounded` = faux si le texte cité n'existe nulle part sous la
 *  boîte : le juge a mal lu ou inventé. `scrolled` : l'élément est coupé par
 *  une zone qui défile, ce qu'une image ne dit pas. */
export function anchor(box, text, dom) {
  const cited = words(text);
  const near = dom.filter((e) => overlap(grow(box, 24), e) > 0);
  let best = null, score = 0;
  for (const e of near) {
    const w = new Set(words(e.text));
    const hit = cited.length ? cited.filter((c) => w.has(c)).length / cited.length : 0;
    // Un élément recouvert (derrière un dialogue) ne l'emporte qu'à défaut.
    const s = iou(box, e) + hit * 0.8 + (e.ctl ? 0.05 : 0) - (e.covered ? 0.3 : 0);
    if (s > score) { best = e; score = s; }
  }
  const pool = near.flatMap((e) => words(e.text));
  // Préfixe accepté : un texte tronqué à l'image est cité tronqué (« Ma… »).
  const found = cited.filter((c) => pool.some((p) => p.startsWith(c)));
  return {
    score, selector: score > 0.1 ? best.sel : null,
    scrolled: score > 0.1 && !!best.scrolled,
    grounded: !cited.length || found.length >= cited.length / 2,
  };
}

/** La boîte (px image) touche-t-elle une tuile modifiée ? */
export const touches = (box, tiles) =>
  tiles.some((t) => overlap(grow(box, TILE / 2), { x: t.x, y: t.y, w: TILE, h: TILE }) > 0);

/** Verdicts du juge → findings. Un défaut n'est « introduit » que si le
 *  juge ne l'a pas vu aussi grave dans l'avant ET si ses pixels ont changé,
 *  ou si l'écran est nouveau. Sans image de référence sur un écran connu,
 *  l'origine est `indetermine` : signalé, jamais bloquant.
 *  @param {object} group  groupe jugé (contexts[] : key, dpr, isNew, before,
 *                         tiles, dom, domBefore)
 *  @param {object} out    sortie du juge */
export function visionFindings(group, out, { compare }) {
  return (out.findings ?? []).map((f) => {
    const context = (l) => group.contexts["ABCDEFGHIJ".indexOf(l)];
    const c = context(f.contexte);
    if (!c) return null;
    const box = Object.fromEntries(Object.entries(f.boite).map(([k, v]) => [k, Math.round(v / c.dpr)]));
    let at = anchor(box, f.texte, c.dom);
    if (f.categorie === "regression" && c.domBefore) {
      // Un élément disparu n'existe plus que dans l'avant.
      const was = anchor(box, f.texte, c.domBefore);
      if (was.score > at.score) at = was;
    }
    const { selector, grounded, scrolled } = at;
    // Coupure par une zone défilante : finition, l'utilisateur y accède.
    const reachable = scrolled && ["troncature", "debordement"].includes(f.categorie);
    const origin = !compare ? "audit"
      : c.before ? (f.avant !== "identique" && touches(f.boite, c.tiles) ? "introduit" : "preexistant")
      : c.isNew ? "introduit" : "indetermine";
    return {
      severity: reachable ? "mineur" : f.gravite, category: f.categorie, source: "vision", confidence: f.confiance,
      origin, capture: c.key, also: f.aussi.map((l) => context(l)?.key).filter((k) => k && k !== c.key),
      box, selector, text: f.texte, title: f.titre,
      observed: f.constat + (reachable ? " (Zone défilante : reste accessible.)" : ""), grounded,
    };
  }).filter(Boolean);
}

/** Fusionne les doublons : même défaut vu par les deux sources sur une
 *  capture, puis même défaut (catégorie + élément) d'un écran à l'autre. */
export function mergeFindings(list) {
  const out = [];
  const same = (a, b) => a.category === b.category && a.origin === b.origin && (
    (a.selector && a.selector === b.selector && (a.capture === b.capture || words(a.text).join() === words(b.text).join())) ||
    (a.capture === b.capture && a.source !== b.source && a.box && b.box && iou(a.box, b.box) > 0.4));
  // Le plus grave et le plus sûr d'abord : c'est lui qui porte le finding.
  for (const f of [...list].sort((a, b) => rank(a.severity) - rank(b.severity) || b.confidence - a.confidence)) {
    const dup = out.find((o) => same(o, f));
    if (!dup) { out.push({ ...f, also: [...f.also] }); continue; }
    for (const k of [f.capture, ...f.also]) if (k !== dup.capture && !dup.also.includes(k)) dup.also.push(k);
    if (!dup.source.includes(f.source)) dup.source = "vision+dom";
    dup.confidence = Math.max(dup.confidence, f.confidence);
    dup.grounded ||= f.grounded;
  }
  return out;
}

/** Identité stable d'une fournée à l'autre, et caractère bloquant. */
export function finalize(list) {
  const seen = new Set();
  return list.map((f) => {
    let id, n = 0;
    do {
      id = "vc-" + createHash("sha1").update([f.category, f.selector ?? "", words(f.text).join(" "),
        f.capture.split("/").pop(), n++].join("|")).digest("hex").slice(0, 6);
    } while (seen.has(id));
    seen.add(id);
    return { id, blocking: f.origin === "introduit" && BLOCKING.has(f.severity) &&
      f.grounded && f.confidence >= MIN_CONFIDENCE, ...f };
  }).sort((a, b) => b.blocking - a.blocking || rank(a.severity) - rank(b.severity) || b.confidence - a.confidence);
}

/** `incomplet` prime sur `ok`, jamais sur `echec` : un défaut trouvé reste
 *  un défaut, mais une couverture trouée n'est pas un feu vert. */
export function verdict(findings, gaps) {
  if (findings.some((f) => f.blocking)) return "echec";
  return gaps.length ? "incomplet" : "ok";
}
export const EXIT = { ok: 0, echec: 1, incomplet: 2 };
