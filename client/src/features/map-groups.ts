// ---------------------------------------------------------------------------
// Zones de groupe du diagramme (champ `group` des sessions) — extrait de
// map-view.ts. Cadre labellé = hull convexe paddé autour des membres
// placés : les racines portant le même groupe sont adjacentes (ordre de
// layout) → la zone reste compacte ; un groupe couvrant plusieurs arbres
// les englobe où qu'ils tombent. Sessions sans groupe : pas de cadre
// (zone à part par exclusion). Clic sur le cadre ou le label → repli en
// chip « nom · N » (les nœuds et arêtes des membres sont masqués, l'espace
// angulaire reste réservé → pas de saut de layout au repli).
//
// Sortie : fragments SVG par couche (groupes sous les arêtes, libellés et
// chips dans la couche supérieure/nœuds) + les ensembles d'état que le
// reste du rendu consomme (membres masqués, position des chips).
// ---------------------------------------------------------------------------

import { esc, q } from "../core/dom";
import { t } from "../i18n";
import type { SessionMeta } from "../core/types";
import { icon } from "../ui/icons";
import { nest, rectHit, textW, trunc, type Box, type Pt } from "./map-svg";

const GRP_PAD = 34; // R_SESS + label en dessous du nœud

export interface GroupZones {
  /** Cadres (hulls/capsules) — couche sous les arêtes. */
  groups: string[];
  /** Libellés de groupes — couche au-dessus des nœuds (sinon les chips
   *  de sessions les masquaient). Chaque libellé garde son `data-group`
   *  pour le clic de repli. */
  top: string[];
  /** Chips des groupes repliés — couche nœuds. */
  grpChips: string[];
  /** Sessions masquées (membres de groupes repliés). */
  hiddenIds: Set<string>;
  /** Position de la chip de chaque groupe replié — les arêtes « spawned »
   *  vers un parent masqué en partent (au lieu du point fantôme). */
  grpChipPos: Map<string, Pt>;
  /** session id → groupe (résolution des parents masqués). */
  sessGrp: Map<string, string>;
}

export function groupZones(opts: {
  sess: SessionMeta[];
  pos: Map<string, Pt>;
  collapsed: Set<string>;
  /** Hauteur des chips (programmes et groupes repliés). */
  chipH: number;
  /** Rayon des nœuds session — demi-taille des obstacles. */
  sessR: number;
  /** Demi-tail du viewBox — les libellés de groupe restent dedans. */
  bound: number;
  /** Obstacles partagés du placement : les nœuds sessions visibles et
   *  les libellés de groupes committés y sont ajoutés. */
  obstacles: Box[];
}): GroupZones {
  const { sess, pos, collapsed, chipH, sessR, bound, obstacles } = opts;
  const byGrp = new Map<string, Pt[]>();
  const sessGrp = new Map<string, string>(); // session id → groupe
  for (const s of sess) {
    if (!s.group) continue;
    const sp = pos.get(`s:${s.id}`);
    if (!sp) continue;
    sessGrp.set(s.id, s.group);
    const a = byGrp.get(s.group) ?? [];
    a.push(sp);
    byGrp.set(s.group, a);
  }
  const groups: string[] = [];
  const top: string[] = [];
  const grpChips: string[] = [];
  const hiddenIds = new Set<string>();
  // Membres des groupes repliés — pré-calculé : leurs nœuds ne sont
  // pas des obstacles (masqués) et leurs sessions ne sont pas rendues.
  for (const s of sess)
    if (s.group && collapsed.has(s.group)) hiddenIds.add(s.id);
  const grpChipPos = new Map<string, Pt>();
  // Nœuds sessions visibles = obstacles, posés avant les libellés de
  // groupe pour qu'un libellé précoce ne recouvre pas un nœud tardif.
  for (const s of sess) {
    const sp = pos.get(`s:${s.id}`);
    if (!sp || hiddenIds.has(s.id)) continue;
    obstacles.push({
      x: sp[0] - sessR - 6,
      y: sp[1] - sessR - 6,
      w: 2 * (sessR + 6),
      h: 2 * (sessR + 6),
      owner: s.id,
    });
  }
  const centroid = (pts: Pt[]): Pt => {
    let x = 0;
    let y = 0;
    for (const p of pts) {
      x += p[0];
      y += p[1];
    }
    return [x / pts.length, y / pts.length];
  };
  // Monotone chain — hull convexe des positions (≥3 points).
  const hull = (pts: Pt[]): Pt[] => {
    const p = [...pts].sort((a, b) => a[0] - b[0] || a[1] - b[1]);
    const cross = (o: Pt, a: Pt, b: Pt) =>
      (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
    const scan = (arr: Pt[]): Pt[] => {
      const h: Pt[] = [];
      for (const pt of arr) {
        while (h.length >= 2 && cross(h[h.length - 2], h[h.length - 1], pt) <= 0)
          h.pop();
        h.push(pt);
      }
      return h;
    };
    const lo = scan(p);
    const hi = scan([...p].reverse());
    lo.pop();
    hi.pop();
    return [...lo, ...hi];
  };
  // Padding approché : chaque sommet est repoussé radialement depuis
  // le centroïde — suffisant pour un cadre visuel (pas un offset).
  const padded = (h: Pt[], c: Pt, pad: number): Pt[] =>
    h.map(([x, y]) => {
      const dx = x - c[0];
      const dy = y - c[1];
      const d = Math.hypot(dx, dy) || 1;
      return [x + (dx / d) * pad, y + (dy / d) * pad];
    });
  // Cadre capsule commun : 2 membres, ou hull dégénéré (≥3 membres
  // colinéaires — chaîne spawned_by linéaire = même angle, rayons
  // croissants → hull réduit à ses 2 extrémités).
  const capsule = (x1: number, y1: number, x2: number, y2: number) =>
    `<line class="grp-caps" x1="${x1.toFixed(1)}" y1="${y1.toFixed(1)}" ` +
    `x2="${x2.toFixed(1)}" y2="${y2.toFixed(1)}" stroke-width="${2 * GRP_PAD}"/>`;
  const grpLabel = (
    g: string,
    lx: number,
    ly: number,
    lbl: string,
    tip: string,
  ) => {
    const w = Math.min(240, textW(lbl, 11) + 10);
    // Glissement horizontal le long du haut du cadre si le libellé
    // déborde sur un nœud voisin (le texte est plus large que le
    // cadre pour les petits groupes) — sans sortir du viewBox.
    const B = bound - 4;
    for (const dx of [0, 30, -30, 60, -60, 90, -90, 120, -120]) {
      const b: Box = { x: lx + dx - w / 2 - 2, y: ly - 13, w: w + 4, h: 17 };
      const inside =
        Math.abs(b.x) <= B &&
        Math.abs(b.x + b.w) <= B &&
        Math.abs(b.y) <= B &&
        Math.abs(b.y + b.h) <= B;
      if (!inside || rectHit(obstacles, b, 3)) continue;
      lx += dx;
      break;
    }
    obstacles.push({
      x: lx - w / 2 - 2,
      y: ly - 13,
      w: w + 4,
      h: 17,
    });
    top.push(
      `<g class="grp-lbl" data-group="${q(esc(g))}">` +
        `<title>${esc(tip)}</title>` +
        `<text class="grp-label" x="${lx.toFixed(1)}" y="${ly.toFixed(1)}">${lbl}</text></g>`,
    );
  };
  for (const [g, pts] of [...byGrp].sort((a, b) => a[0].localeCompare(b[0]))) {
    const [cx, cy] = centroid(pts);
    if (collapsed.has(g)) {
      for (const s of sess) if (s.group === g) hiddenIds.add(s.id);
      grpChipPos.set(g, [cx, cy]);
      const w = Math.max(86, trunc(g, 16).length * 7.2 + 66);
      obstacles.push({
        x: cx - w / 2 - 5,
        y: cy - chipH / 2 - 5,
        w: w + 10,
        h: chipH + 10,
      });
      grpChips.push(
        `<g class="n n-grp" transform="translate(${cx.toFixed(1)} ${cy.toFixed(1)})" ` +
          `data-group="${q(esc(g))}" role="button" tabindex="0">` +
          `<title>${esc(pts.length === 1 ? t("map_grp_expand_1") : t("map_grp_expand", { n: String(pts.length) }))}</title>` +
          `<rect class="nc" x="${(-w / 2).toFixed(1)}" y="${-chipH / 2}" ` +
          `width="${w.toFixed(1)}" height="${chipH}" rx="9"/>` +
          nest(icon("folder"), -w / 2 + 7, -8, 16) +
          `<text class="nt" x="${(-w / 2 + 28).toFixed(1)}" y="4.5">` +
          `${esc(trunc(g, 16))} · ${pts.length}</text></g>`,
      );
      continue;
    }
    const lbl = esc(trunc(g, 20));
    const tip = t("map_grp_collapse");
    const head =
      `<g class="grp" data-group="${q(esc(g))}" role="button" tabindex="0">` +
      `<title>${esc(tip)}</title>`;
    if (pts.length === 1) {
      // Membre unique : cadre circulaire autour du nœud.
      const [x, y] = pts[0];
      groups.push(
        `${head}<circle class="grp-hull" cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="${GRP_PAD}"/></g>`,
      );
      grpLabel(g, x, y - GRP_PAD - 7, lbl, tip);
    } else {
      const h = padded(hull(pts), [cx, cy], GRP_PAD);
      if (h.length < 3) {
        const [[x1, y1], [x2, y2]] = h;
        // Tous les membres confondus → ligne nulle = rien de rendu :
        // fallback cercle, même gabarit que le membre unique.
        if (x1 === x2 && y1 === y2)
          groups.push(
            `${head}<circle class="grp-hull" cx="${x1.toFixed(1)}" cy="${y1.toFixed(1)}" ` +
              `r="${GRP_PAD}"/></g>`,
          );
        else groups.push(`${head}${capsule(x1, y1, x2, y2)}</g>`);
        grpLabel(g, (x1 + x2) / 2, Math.min(y1, y2) - GRP_PAD - 7, lbl, tip);
      } else {
        // Cadre ovoïde : ellipse orientée sur l'axe principal de la
        // covariance 2×2 des positions (direction propre de λmax —
        // atan2(0,0)=0 → cas isotrope : axe arbitraire). Demi-axes =
        // étendue projetée + GRP_PAD, puis scale uniforme jusqu'à
        // containment de tous les membres (un fit naïf peut exclure
        // un point excentrique).
        let sxx = 0;
        let sxy = 0;
        let syy = 0;
        for (const [x, y] of pts) {
          const dx = x - cx;
          const dy = y - cy;
          sxx += dx * dx;
          sxy += dx * dy;
          syy += dy * dy;
        }
        const tr = (sxx + syy) / 2;
        const rt = Math.sqrt(Math.max(0, tr * tr - (sxx * syy - sxy * sxy)));
        const th = Math.atan2(tr + rt - sxx, sxy);
        const ca = Math.cos(th);
        const sa = Math.sin(th);
        const prj: Pt[] = pts.map(([x, y]) => {
          const dx = x - cx;
          const dy = y - cy;
          return [dx * ca + dy * sa, -dx * sa + dy * ca];
        });
        let ea = GRP_PAD;
        let eb = GRP_PAD;
        for (const [u, v] of prj) {
          ea = Math.max(ea, Math.abs(u) + GRP_PAD);
          eb = Math.max(eb, Math.abs(v) + GRP_PAD);
        }
        let k = 0;
        for (const [u, v] of prj)
          k = Math.max(k, (u * u) / (ea * ea) + (v * v) / (eb * eb));
        if (k > 1) {
          const f = Math.sqrt(k) + 1e-3;
          ea *= f;
          eb *= f;
        }
        // Label en haut de la bounding box de l'ellipse orientée :
        // demi-hauteur = √((a·sinθ)² + (b·cosθ)²).
        const hb = Math.hypot(ea * sa, eb * ca);
        const deg = (th * 180) / Math.PI;
        groups.push(
          `${head}<ellipse class="grp-hull" cx="${cx.toFixed(1)}" ` +
            `cy="${cy.toFixed(1)}" rx="${ea.toFixed(1)}" ry="${eb.toFixed(1)}" ` +
            `transform="rotate(${deg.toFixed(1)} ${cx.toFixed(1)} ${cy.toFixed(1)})"/></g>`,
        );
        grpLabel(g, cx, cy - hb - 7, lbl, tip);
      }
    }
  }
  return { groups, top, grpChips, hiddenIds, grpChipPos, sessGrp };
}
