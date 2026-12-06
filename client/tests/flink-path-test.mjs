// Test unitaire — core/paths : résolution des .flink du fil pour le
// menu « copier le chemin » (#416). Régression revue : les '..' d'un
// chemin relatif doivent être résolus APRÈS la jonction avec le cwd
// (pathSegs(raw) les absorbait à vide → ../README.md copiait
// /cwd/README.md au lieu de /parent/README.md).
// Usage : node tests/flink-path-test.mjs   — Node ≥ 22.18 requis
// (type stripping : paths.ts importé sans transpilation, pur module).

const { flinkAbsPath, flinkRelPath } = await import("../src/core/paths.ts");

let fails = 0;
const eq = (got, want, n) => {
  const c = got === want;
  console.log((c ? "  PASS " : "  FAIL ") + n + (c ? "" : ` — attendu «${want}», eu «${got}»`));
  if (!c) fails++;
};

const CWD = "/workspace/projet";

// --- relatif simple : sous le cwd ---
eq(flinkAbsPath("src/core/x.ts", CWD), "/workspace/projet/src/core/x.ts", "relatif → absolu sous cwd");
eq(flinkRelPath("/workspace/projet/src/core/x.ts", CWD), "src/core/x.ts", "absolu → relatif cwd");

// --- '..' au-dessus du cwd (cas de la revue) ---
eq(flinkAbsPath("../README.md", CWD), "/workspace/README.md", "../ remonte dans le cwd");
eq(flinkRelPath("/workspace/README.md", CWD), "../README.md", "relatif conserve le ..");
eq(flinkAbsPath("a/../../README.md", CWD), "/workspace/README.md", "a/../.. normalisé après jonction");
eq(flinkAbsPath("../../etc/hosts", CWD), "/etc/hosts", "deux niveaux au-dessus du cwd");

// --- '..' au-delà de la racine : borné ---
eq(flinkAbsPath("../../../etc/hosts", "/a"), "/etc/hosts", ".. au-delà de / ignoré");
eq(flinkRelPath("/etc/hosts", "/a"), "../etc/hosts", "hors cwd → .. relatifs");

// --- absolu : normalisé tel quel, cwd ignoré ---
eq(flinkAbsPath("/home/dev/x.rs", CWD), "/home/dev/x.rs", "absolu inchangé");
eq(flinkAbsPath("/a/./b/../c", CWD), "/a/c", "absolu : . et .. absorbés");
eq(flinkRelPath("/home/dev/x.rs", CWD), "../../home/dev/x.rs", "absolu hors cwd → .. relatifs");

// --- non résoluble → null (copie du brut côté UI) ---
eq(flinkAbsPath("~/notes.md", CWD), null, "~ → null");
eq(flinkAbsPath("src/x.ts", ""), null, "cwd vide + relatif → null");
eq(flinkAbsPath("/abs/x", ""), "/abs/x", "cwd vide + absolu → quand même absolu");
eq(flinkRelPath("/abs/x", ""), null, "cwd vide → pas de relatif");

// --- cwd à la racine / rel = "." ---
eq(flinkAbsPath("a/b", "/"), "/a/b", "cwd=/ + relatif");
eq(flinkRelPath("/w", "/w"), ".", "même dossier → .");

console.log(fails ? `\n${fails} FAIL` : "\nALL PASS");
process.exit(fails ? 1 : 0);
