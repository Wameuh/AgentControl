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

// ---- Révélation arbre du fichier ouvert (#474) -------------------------
// L'arbre est enraciné sur le cwd canonique (list_dir → resolve_in_cwd)
// mais les chemins manipulés (liens .flink, cwd de session, path renvoyé
// par read_file = cwd.join non canonicalisé) ne le sont pas toujours :
// les helpers ci-dessous comparent en segments normalisés, avec les
// préfixes verbatim Windows et la casse plateforme en moins.

/// Segments d'un chemin pour comparaison à une racine : '\'→'/',
/// préfixe verbatim Windows ('\\\\?\\', '\\\\.\\') retiré, '.'/'..'/''
/// absorbés (pathSegs — '..' au-delà de la racine ignoré, comme partout).
export function rootSegs(p: string): string[] {
  return pathSegs(
    p
      .replace(/\\/g, "/")
      // '\\?\UNC\srv\part' ≡ '\\srv\part' ; '\\?\C:\…' ≡ 'C:\…'.
      .replace(/^\/\/[?.]\/unc\//i, "/")
      .replace(/^\/\/[?.]\//, ""),
  );
}

/// `abs` ramené sous `root` → chemin relatif '/' — null si `abs` est
/// `root` lui-même, sort de `root`, ou si `root` est vide. `ci` =
/// comparaison insensible à la casse (Windows : NTFS + canonicalize
/// verbatim \\?\C:\… vs formes agent C:\…).
export function relUnderRoot(abs: string, root: string, ci = false): string | null {
  if (!root) return null;
  const a = rootSegs(abs);
  const r = rootSegs(root);
  if (a.length <= r.length) return null;
  const eq = ci
    ? (x: string, y: string) => x.toLowerCase() === y.toLowerCase()
    : (x: string, y: string) => x === y;
  for (let i = 0; i < r.length; i++) {
    if (!eq(a[i], r[i])) return null;
  }
  return a.slice(r.length).join("/");
}

/// Segments d'un chemin RELATIF au cwd de l'arbre — null si '..' sort
/// du cwd (pathSegs absorberait le '..' initial et perdrait la sortie).
export function cwdRelPath(path: string): string | null {
  const out: string[] = [];
  for (const s of path.split("/")) {
    if (s === "..") {
      if (!out.length) return null;
      out.pop();
    } else if (s !== "." && s !== "") out.push(s);
  }
  return out.length ? out.join("/") : null;
}
