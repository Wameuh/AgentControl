// Analyse de deux jeux de captures : diff, contrôles DOM, juge, findings.
// Chemin unique de visual-check.mjs et de visual-calibration.mjs — ce que
// la calibration mesure est ce que la commande exécute.
import { cellKey } from "../gallery/capture.mjs";
import { VIEW } from "../gallery/contexts.mjs";
import { loadShot } from "./baseline.mjs";
import { diffShots, pickCells } from "./diff.mjs";
import { compareDom, domFindings } from "./dom-checks.mjs";
import { finalize, mergeFindings, visionFindings } from "./findings.mjs";
import { judge } from "./judge.mjs";

const THEME = { dark: "sombre", light: "clair" };

/** Écrans à examiner : modifiés, sans avant, ou tous en audit. Rend aussi
 *  les constats DOM, comparés à la base.
 *
 *  Sans image de référence, un écran n'est « nouveau » que si le harnais de
 *  la base l'ignorait (`known`). Sinon la comparaison n'a pas eu lieu :
 *  trou de couverture. Il est jugé quand même, en entier — c'est souvent
 *  l'écran le plus remanié — mais rien n'y est attribué. */
function examine(cells, { beforeDir, afterDir, known, baseFailed }) {
  const touched = [], raw = [], gaps = [];
  for (const cell of cells) {
    const after = loadShot(afterDir, cell);
    if (!after) continue; // capture en échec : déjà un trou de couverture
    const key = cellKey(cell), dpr = VIEW[cell.view].dpr;
    const before = beforeDir ? loadShot(beforeDir, cell) : null;
    const diff = before ? diffShots(before.shot, after.shot, cell.view) : null;
    if (before && !diff) continue; // mêmes pixels : rien à dire
    const isNew = !!beforeDir && !before && !!known && !known.has(cell.id);
    const lost = !!beforeDir && !before && !isNew;
    if (lost) gaps.push({ capture: key,
      reason: `capture de référence impossible, comparaison non faite${baseFailed?.has(key) ? ` : ${baseFailed.get(key)}` : ""}` });
    const now = domFindings(after, dpr);
    for (const { key: _k, level: _l, slack: _s, measure: _m, ...d } of before ? compareDom(domFindings(before, dpr), now) : now)
      raw.push({ origin: !beforeDir ? "audit" : lost ? "indetermine" : "introduit", ...d,
        source: "dom", capture: key, also: [], grounded: true });
    touched.push({ key, cell, dpr, isNew, dom: after.dom, domBefore: before?.dom ?? null,
      before: before?.shot ?? null, after: after.shot,
      changed: !!diff, tiles: diff?.tiles ?? [], regions: diff?.regions ?? [], diff,
      label: `${VIEW[cell.view].label}, thème ${THEME[cell.theme]}` });
  }
  return { touched, raw, gaps };
}

/** @param {object} o
 *  @param {object[]} o.cells       cellules capturées
 *  @param {string|null} o.beforeDir captures de référence (null = audit)
 *  @param {string} o.afterDir      captures à contrôler
 *  @param {Set<string>|null} [o.known] écrans connus du harnais de la base ;
 *                                  null = inconnu, tout manque est un trou
 *  @param {Map<string,string>} [o.baseFailed] échecs de capture de la base
 *  @param {object|null} o.judging  options de judge() ; null = sans vision */
export async function analyse({ cells, beforeDir, afterDir, judging, known = null, baseFailed }) {
  const compare = !!beforeDir;
  const { touched, raw, gaps } = examine(cells, { beforeDir, afterDir, known, baseFailed });
  // Un appel par écran, tous ses contextes ensemble (les écarts de thème et
  // de largeur se lisent côte à côte). Un changement déjà montré sur un
  // autre écran — barre latérale commune — n'est pas rejugé.
  const { picked, coveredBy } = pickCells(touched.filter((t) => t.changed));
  const groups = new Map();
  for (const t of touched) {
    if (t.changed && !picked.has(t.key)) continue;
    const key = `${t.cell.scen}/${t.cell.agent ?? "-"}/${t.cell.id}`;
    if (!groups.has(key)) groups.set(key, { key, id: t.cell.id, title: t.cell.title, contexts: [] });
    groups.get(key).contexts.push(t);
  }
  let judged = null;
  if (judging && groups.size) {
    judged = await judge([...groups.values()], { ...judging, compare });
    for (const [k, g] of groups) {
      const v = judged.verdicts.get(k);
      if (v) raw.push(...visionFindings(g, v, { compare }));
      else for (const c of g.contexts) gaps.push({ capture: c.key, reason: judged.failed.get(k) ?? "non jugé" });
    }
  }
  return { touched, groups: [...groups.values()], coveredBy, judged, gaps,
    added: touched.filter((t) => t.isNew).map((t) => t.key), findings: finalize(mergeFindings(raw)) };
}
