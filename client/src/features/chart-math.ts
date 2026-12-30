// ---------------------------------------------------------------------------
// Maths de chart pures (sans DOM) — interpolation cubique monotone
// (Fritsch-Carlson) pour les courbes canvas maison et échelle « nice »
// des compteurs, partagée par backlog-chart et usage-chart (#541/#542).
// Abscisses uniformes (index du point) : les séries journalières du
// client sont à pas constant.
// ---------------------------------------------------------------------------

/** Échelle « nice » pour compteurs : pas ∈ {1,2,2.5,5}×10ⁿ giving ≥4
 *  graduations ; labels entiers tant que max ≤ 20 (pas de « 0,25 »
 *  sur des compteurs). Partagée backlog/usage — même besoin, même règle. */
export function countAxisScale(maxV: number): { top: number; step: number } {
  const m = Math.max(maxV, 1);
  let step: number;
  if (m <= 20) {
    step = Math.max(1, Math.ceil(m / 4));
  } else {
    const mag = 10 ** Math.floor(Math.log10(m / 4));
    const n = (m / 4) / mag;
    step = (n <= 1 ? 1 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 5 ? 5 : 10) * mag;
  }
  const top = Math.max(step, Math.ceil(m / step) * step);
  return { top, step };
}

/** Pentes de tangente garantissant une interpolation cubique monotone
 *  (pas d'overshoot au-delà des valeurs réelles). `values` = ordonnées,
 *  l'abscisse est l'index (0, 1, 2…). */
export function monotoneTangents(values: number[]): number[] {
  const n = values.length;
  if (n === 0) return [];
  if (n === 1) return [0];
  const d: number[] = [];
  for (let i = 0; i < n - 1; i++) d.push(values[i + 1] - values[i]);
  const m = new Array<number>(n).fill(0);
  if (n === 2) {
    m[0] = d[0];
    m[1] = d[0];
    return m;
  }
  for (let i = 1; i < n - 1; i++) {
    const a = d[i - 1];
    const b = d[i];
    // Changement de sens ou plateau → tangente nulle (sommet/creux franc).
    m[i] = a === 0 || b === 0 || a * b < 0 ? 0 : (2 * a * b) / (a + b);
  }
  // Extrémités : sécante simple — α=1 sur le segment terminal, β borné
  // par la moyenne harmonique intérieures (≤ 2 en valeur relative), ce qui
  // satisfait le critère de Fritsch-Carlson (α² + β² ≤ 9).
  m[0] = d[0];
  m[n - 1] = d[n - 2];
  return m;
}

/** Valeur Hermite au paramètre t∈[0,1] d'un segment d'abscisse 1
 *  (y0→y1, tangentes m0/m1 en dy/dx). Utilisé par les tests pour échantillonner
 *  la courbe ; le rendu canvas passe par les points de contrôle Bezier. */
export function hermite(y0: number, y1: number, m0: number, m1: number, t: number): number {
  const t2 = t * t;
  const t3 = t2 * t;
  return (
    (2 * t3 - 3 * t2 + 1) * y0 +
    (t3 - 2 * t2 + t) * m0 +
    (-2 * t3 + 3 * t2) * y1 +
    (t3 - t2) * m1
  );
}
