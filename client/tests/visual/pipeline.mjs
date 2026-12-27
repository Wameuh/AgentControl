// Analyse de deux jeux de captures : diff, contrôles DOM, juge, findings.
// Chemin unique de visual-check.mjs et de visual-calibration.mjs — ce que
// la calibration mesure est ce que la commande exécute.
import { cellKey } from "../gallery/capture.mjs";
import { VIEW } from "../gallery/contexts.mjs";
import { loadShot } from "./baseline.mjs";
import { diffShots, pickCells } from "./diff.mjs";
import { domFindings } from "./dom-checks.mjs";
import { finalize, mergeFindings, visionFindings } from "./findings.mjs";
import { judge } from "./judge.mjs";

const THEME = { dark: "sombre", light: "clair" };

/** Écrans à examiner : modifiés, sans avant, ou tous en audit. Rend aussi
 *  les constats DOM, comparés à la base. */
function examine(cells, { beforeDir, afterDir }) {
  const touched = [], raw = [];
  for (const cell of cells) {
    const after = loadShot(afterDir, cell);
    if (!after) continue; // capture en échec : déjà un trou de couverture
    const key = cellKey(cell), dpr = VIEW[cell.view].dpr;
    const before = beforeDir ? loadShot(beforeDir, cell) : null;
    const diff = before ? diffShots(before.shot, after.shot, cell.view) : null;
    if (before && !diff) continue; // mêmes pixels : rien à dire
    const known = new Set(before ? domFindings(before, dpr).map((d) => d.key) : []);
    for (const { key: k, ...d } of domFindings(after, dpr))
      raw.push({ ...d, source: "dom", capture: key, also: [], grounded: true,
        origin: !beforeDir ? "audit" : known.has(k) ? "preexistant" : "introduit" });
    touched.push({ key, cell, dpr, dom: after.dom, domBefore: before?.dom ?? null,
      before: before?.shot ?? null, after: after.shot,
      changed: !!diff, tiles: diff?.tiles ?? [], regions: diff?.regions ?? [], diff,
      label: `${VIEW[cell.view].label}, thème ${THEME[cell.theme]}` });
  }
  return { touched, raw };
}

/** @param {object} o
 *  @param {object[]} o.cells       cellules capturées
 *  @param {string|null} o.beforeDir captures de référence (null = audit)
 *  @param {string} o.afterDir      captures à contrôler
 *  @param {object|null} o.judging  options de judge() ; null = sans vision */
export async function analyse({ cells, beforeDir, afterDir, judging }) {
  const compare = !!beforeDir;
  const { touched, raw } = examine(cells, { beforeDir, afterDir });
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
  const gaps = [];
  let judged = null;
  if (judging && groups.size) {
    judged = await judge([...groups.values()], { ...judging, compare });
    for (const [k, g] of groups) {
      const v = judged.verdicts.get(k);
      if (v) raw.push(...visionFindings(g, v, { compare }));
      else for (const c of g.contexts) gaps.push({ capture: c.key, reason: judged.failed.get(k) ?? "non jugé" });
    }
  }
  return { touched, groups: [...groups.values()], coveredBy, judged, gaps, findings: finalize(mergeFindings(raw)) };
}
