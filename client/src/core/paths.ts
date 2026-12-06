// ---------------------------------------------------------------------------
// Résolution des chemins .flink du fil de discussion (menu « copier le
// chemin ») — fonctions pures, sans DOM. Sémantique alignée sur le
// `norm` privé de FileExplorer.editable() : les segments '.', '..' et
// '//' sont absorbés, '..' au-delà de la racine est ignoré (bornage
// final côté démon).
// ---------------------------------------------------------------------------

/// Segments normalisés d'un chemin ('..' dépile, '.' et '' sautés).
export function pathSegs(p: string): string[] {
  const out: string[] = [];
  for (const s of p.split("/")) {
    if (s === "..") out.pop();
    else if (s !== "." && s !== "") out.push(s);
  }
  return out;
}

/// Chemin absolu d'un .flink : déjà absolu → normalisé ; relatif →
/// **jonction avec le cwd AVANT normalisation** — un '..' doit d'abord
/// remonter dans le cwd (`../x` depuis /w/p → /w/x, pas /w/p/x) ;
/// `~…` (home du démon inconnu côté client) ou cwd vide → null.
export function flinkAbsPath(raw: string, cwd: string): string | null {
  if (raw.startsWith("~")) return null;
  if (raw.startsWith("/")) return "/" + pathSegs(raw).join("/");
  if (!cwd) return null;
  return "/" + pathSegs(cwd + "/" + raw).join("/");
}

/// Même fichier exprimé relativement au cwd ('..' si le chemin en
/// sort) — null sans cwd. Sert la variante « copier le chemin relatif ».
export function flinkRelPath(abs: string, cwd: string): string | null {
  if (!cwd) return null;
  const a = pathSegs(abs);
  const c = pathSegs(cwd);
  let i = 0;
  while (i < a.length && i < c.length && a[i] === c[i]) i++;
  const rel = [...Array<string>(c.length - i).fill(".."), ...a.slice(i)].join("/");
  return rel || ".";
}
