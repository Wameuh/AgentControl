// ---------------------------------------------------------------------------
// Helpers SVG du diagramme : mesure de texte réelle (canvas), troncature à
// la largeur, et boîtes/obstacles pour le placement sans chevauchement des
// libellés (partagé entre map-view, map-groups et le placement des
// libellés de sessions).
// ---------------------------------------------------------------------------

export type Pt = [number, number];

/** Niche un <svg> complet (icon()/gemSVG()) dans le SVG du diagramme. */
export const nest = (svg: string, x: number, y: number, s: number) =>
  svg.replace("<svg ", `<svg x="${x}" y="${y}" width="${s}" height="${s}" `);

export const trunc = (s: string, n: number) =>
  s.length > n ? `${s.slice(0, n - 1)}…` : s;

// Mesure texte réelle (canvas 2d, fonte = stack --sans) pour le
// placement des libellés — les largeurs en dur sous-estimaient les
// titres longs et causaient les chevauchements.
let measCtx: CanvasRenderingContext2D | null = null;
export const textW = (txt: string, px: number) => {
  measCtx ??= document.createElement("canvas").getContext("2d");
  measCtx!.font = `${px}px Instrument, system-ui, sans-serif`;
  return measCtx!.measureText(txt).width;
};
/** Tronque à la largeur max (px) au lieu d'un nombre de caractères —
    un libellé long occupe la place réellement disponible, pas plus. */
export const fitW = (txt: string, px: number, maxW: number) => {
  if (textW(txt, px) <= maxW) return txt;
  let t2 = txt;
  while (t2.length > 1 && textW(`${t2}…`, px) > maxW) t2 = t2.slice(0, -1);
  return `${t2}…`;
};

/** Boîte (unités SVG) — obstacle au placement des libellés. `owner`
    identifie le nœud dont la boîte ne doit pas bloquer son propre
    libellé (test de collision ignoré pour le même owner). */
export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
  owner?: string;
}

/** Intersection de boîtes (avec marge) contre tous les obstacles —
    sauf la boîte du propriétaire lui-même (`owner` partagé). */
export const rectHit = (
  obstacles: Box[],
  b: Box,
  pad: number,
  owner?: string,
) =>
  obstacles.some((o) => {
    if (owner !== undefined && o.owner === owner) return false;
    return (
      b.x - pad < o.x + o.w &&
      b.x + b.w + pad > o.x &&
      b.y - pad < o.y + o.h &&
      b.y + b.h + pad > o.y
    );
  });
