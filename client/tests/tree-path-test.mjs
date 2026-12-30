// Test unitaire — core/paths : helpers de révélation arbre (#474).
// Couvre les cas de la revue : '..' sortant du cwd, séparateurs
// Windows, préfixes verbatim \\?\ / \\.\, cwd passé par symlink
// (deux bases : canonique treeRootDir + cwd brut) et casse Windows.
// Usage : node tests/tree-path-test.mjs   — Node ≥ 22.18 requis
// (type stripping : paths.ts importé sans transpilation, pur module).

const { cwdRelPath, relUnderRoot, rootSegs } = await import("../src/core/paths.ts");

let fails = 0;
const eq = (got, want, n) => {
  const c = got === want;
  console.log((c ? "  PASS " : "  FAIL ") + n + (c ? "" : ` — attendu «${want}», eu «${got}»`));
  if (!c) fails++;
};

// --- cwdRelPath : relatif → rel, '..' sortant → null ---
eq(cwdRelPath("a/b/c.ts"), "a/b/c.ts", "relatif simple");
eq(cwdRelPath("a/./b/../c.ts"), "a/c.ts", "'.' et '..' internes normalisés");
eq(cwdRelPath("../hors.ts"), null, "'..' en tête → hors cwd");
eq(cwdRelPath("a/../../hors.ts"), null, "'..' qui déborde → hors cwd");
eq(cwdRelPath("a/b/"), "a/b", "slash final ignoré");
eq(cwdRelPath(""), null, "vide → null");
eq(cwdRelPath("."), null, "'.' seul → null");

// --- relUnderRoot : posix ---
eq(relUnderRoot("/w/proj/a/b.ts", "/w/proj"), "a/b.ts", "sous la racine");
eq(relUnderRoot("/w/proj", "/w/proj"), null, "la racine elle-même → null");
eq(relUnderRoot("/w/autre/f.ts", "/w/proj"), null, "hors racine → null");
eq(relUnderRoot("/w/projet2/f.ts", "/w/proj"), null, "préfixe chaîne ≠ segment → null");
eq(relUnderRoot("/w/proj/a/../b.ts", "/w/proj"), "b.ts", "'..' absorbé avant comparaison");
eq(relUnderRoot("/w/proj/f.ts", ""), null, "racine vide → null");

// --- cwd symlinké : deux bases (canonique /real/w, brut /lien/w) ---
// Le démon renvoie cwd.join non canonicalisé → /lien/w/… ; l'arbre est
// enraciné sur /real/w. L'une des deux bases doit matcher.
eq(relUnderRoot("/lien/w/a/b.ts", "/real/w"), null, "brut vs canonique → null");
eq(relUnderRoot("/lien/w/a/b.ts", "/lien/w"), "a/b.ts", "brut vs brut → rel");
eq(relUnderRoot("/real/w/a/b.ts", "/real/w"), "a/b.ts", "canonique vs canonique → rel");

// --- Windows : '\', verbatim \\?\, casse ---
eq(relUnderRoot("C:\\w\\proj\\a.ts", "C:\\w\\proj", true), "a.ts", "backslashes + ci");
eq(relUnderRoot("\\\\?\\C:\\w\\proj\\a.ts", "C:\\w\\proj", true), "a.ts", "verbatim \\\\?\\ vs forme agent");
eq(relUnderRoot("c:\\w\\proj\\a.ts", "C:\\W\\Proj", true), "a.ts", "casse insensible");
eq(relUnderRoot("C:\\w\\proj\\a.ts", "D:\\w\\proj", true), null, "drive différente → null");
eq(relUnderRoot("\\\\?\\UNC\\srv\\w\\f", "\\\\srv\\w", true), "f", "UNC verbatim vs UNC");
eq(relUnderRoot("/w/proj/f", "/w/proj", true), "f", "posix + ci indifférent");

// --- rootSegs unitaire ---
eq(rootSegs("\\\\?\\C:\\a\\.\\b\\..\\c").join("/"), "C:/a/c", "rootSegs verbatim+normalisé");
eq(rootSegs("/a//b/./c").join("/"), "a/b/c", "rootSegs posix");

console.log(fails ? `\n${fails} FAIL` : "\nALL PASS");
process.exit(fails ? 1 : 0);
