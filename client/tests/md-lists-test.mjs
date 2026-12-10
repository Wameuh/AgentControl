// Test unitaire — mdRender : listes markdown (#477).
// Régression : le parser historique jetait le numéro source, coupait
// la liste sur chaque ligne vide et aplatait l'imbrication en
// `li.md-sub` — la numérotation affichée repartait à 1 après un saut
// de ligne, `start` ≠ 1 était perdu et les sous-listes consommaient
// la numérotation du parent. Choix de numérotation retenu : le
// `start` du premier item est honoré (<ol start="N">) puis la suite
// est séquentielle — « 1. a / 5. b » affiche 1,2 (sémantique HTML
// usuelle, pas de reprise des numéros sources non contigus).
// Usage : node tests/md-lists-test.mjs   — Node ≥ 22.18 requis
// (type stripping ; globals DOM/localStorage stubbés comme
// md-links-test.mjs).

globalThis.navigator ??= { userAgent: "node" };
globalThis.localStorage ??= {
  _m: new Map(),
  getItem(k) { return this._m.has(k) ? this._m.get(k) : null; },
  setItem(k, v) { this._m.set(k, String(v)); },
};
globalThis.location ??= { origin: "http://localhost" };

const { mdRender } = await import("../src/core/format.ts");

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};
const has = (html, frag, n) => ok(html.includes(frag), `${n} — attendu «${frag}»`);
const notHas = (html, frag, n) => ok(!html.includes(frag), `${n} — absent «${frag}»`);
const count = (html, frag) => html.split(frag).length - 1;

// --- départ ≠ 1 : <ol start="N"> honore le premier numéro ---
let h = mdRender("3. alpha\n4. beta");
has(h, '<ol class="mdl" start="3">', "départ à 3 → start=3");
has(h, "<li>alpha</li><li>beta</li>", "items ordonnés simples");
h = mdRender("1. alpha\n2. beta");
has(h, '<ol class="mdl">', "départ à 1 → pas d'attribut start");
notHas(h, "start=", "start=1 implicite omis");

// --- numéros non contigus : séquentiel après le start (choix documenté) ---
h = mdRender("1. alpha\n5. beta");
has(h, '<ol class="mdl">', "non contigu → une seule <ol>");
ok(count(h, "<li>") === 2, "non contigu → 2 items (affiche 1,2)");

// --- ligne vide simple : loose list, la numérotation continue ---
h = mdRender("1. alpha\n\n2. beta");
ok(count(h, "<ol") === 1, "ligne vide interne → une seule <ol>");
ok(count(h, "<li>") === 2, "ligne vide interne → 2 items (affiche 1,2)");

// --- deux lignes vides : la liste se termine ---
h = mdRender("1. alpha\n\n\n2. beta");
ok(count(h, "<ol") === 2, "deux sauts → deux <ol> séparées");
has(h, '<ol class="mdl" start="2">', "reprise à 2 → start=2 sur la 2e liste");

// --- imbrication : vraies sous-listes, numérotation indépendante ---
h = mdRender("1. alpha\n  1. sous-a\n  2. sous-b\n2. beta");
ok(count(h, "<ol") === 2, "sous-liste ordonnée → 2 <ol> (parent + enfant)");
has(h, "<li>alpha<ol", "sous-liste DANS le <li> parent");
has(h, "<li>beta</li>", "beta reste item du niveau parent");
notHas(h, "md-sub", "plus de aplatissement md-sub");
ok(count(h, "<li>") === 4, "4 items au total (2 parents + 2 sous-items)");

// sous-liste à billes dans une liste ordonnée
h = mdRender("1. alpha\n  - a\n  - b\n2. beta");
has(h, "<li>alpha<ul", "sous-liste <ul> dans le <li>");
has(h, '<ol class="mdl"><li>alpha<ul class="mdl"><li>a</li><li>b</li></ul></li><li>beta</li></ol>', "structure ul imbriquée exacte");

// sous-liste numérotée avec départ ≠ 1
h = mdRender("1. alpha\n  3. sous\n2. beta");
has(h, '<ol class="mdl" start="3"><li>sous</li></ol>', "sous-<ol> honore son propre start");

// imbrication profonde (3 niveaux)
h = mdRender("- a\n  - b\n    - c\n- d");
ok(count(h, "<ul") === 3, "3 niveaux de <ul> imbriquées");

// ordre source dans un item : une continuation placée APRÈS une
// sous-liste doit rester après elle (review #548)
h = mdRender("- parent\n  - enfant\n  conclusion\n- suivant");
has(h, "<li>parent<ul class=" + '"mdl"><li>enfant</li></ul>' + "  conclusion</li>",
  "continuation après sous-liste : ordre source conservé");
has(h, "<li>suivant</li>", "item suivant du parent préservé");

// --- mélange ordonné / non ordonné au même niveau : jamais mélangés ---
h = mdRender("1. alpha\n- bullet\n2. beta");
ok(count(h, "<ol") === 2, "mélange → deux <ol> séparées par le <ul>");
has(h, '<ol class="mdl"><li>alpha</li></ol><ul class="mdl"><li>bullet</li></ul>', "ol/ul/ol en séquence");
has(h, '<ol class="mdl" start="2"><li>beta</li></ol>', "beta reprend à son numéro source (start=2)");
h = mdRender("- a\n1. b\n- c");
ok(count(h, "<ul") === 2 && count(h, "<ol") === 1, "ul/ol/ul : types séparés");

// délimiteurs différents = listes différentes (1. vs 1))
h = mdRender("1. a\n2) b");
ok(count(h, "<ol") === 2, "délimiteurs . et ) → deux <ol>");

// --- continuation indentée : ne coupe ni la liste ni la numérotation ---
h = mdRender("1. alpha\n   suite de la première ligne\n2. beta");
ok(count(h, "<ol") === 1, "continuation → une seule <ol>");
has(h, "<li>alpha<br>   suite de la première ligne</li>", "continuation dans le même <li>");
has(h, "<li>beta</li>", "beta conserve sa place dans la liste");

// continuation après ligne vide (item « loose » multi-lignes)
h = mdRender("1. alpha\n\n   suite\n2. beta");
ok(count(h, "<ol") === 1, "continuation après saut → liste unique");
has(h, "suite", "contenu de continuation conservé");

// ligne non indentée = fin de liste (pas de lazy continuation)
h = mdRender("1. alpha\nparagraphe\n2. beta");
has(h, "<p>paragraphe</p>", "ligne au col 0 → paragraphe hors liste");
ok(count(h, "<ol") === 2, "paragraphe non indenté → liste refermée");

// --- marqueurs multi-chiffres ---
h = mdRender("9. a\n10. b\n11. c");
has(h, '<ol class="mdl" start="9">', "start=9 pour une liste à 2 chiffres");
ok(count(h, "<li>") === 3, "items 9/10/11 dans la même <ol>");

// marqueur à 10 chiffres = pas une liste (limite CommonMark 9 chiffres)
h = mdRender("1234567890. pas une liste");
notHas(h, "<ol", ">9 chiffres → pas de liste ordonnée");

// --- CRLF : les fins de ligne Windows ne doivent pas casser les listes ---
h = mdRender("3. alpha\r\n4. beta\r\n");
has(h, '<ol class="mdl" start="3">', "CRLF : start=3 honoré");
has(h, "<li>alpha</li><li>beta</li>", "CRLF : items reconnus");
h = mdRender("1. alpha\r\n\r\n2. beta\r\n");
ok(count(h, "<ol") === 1, "CRLF : ligne vide = loose list");
h = mdRender("1. parent\r\n  - enfant\r\n2. suite\r\n");
has(h, "<li>parent<ul", "CRLF : sous-liste imbriquée");
h = mdRender("- a\r\n- b\r\n");
has(h, '<ul class="mdl"><li>a</li><li>b</li></ul>', "CRLF : liste à billes");

// --- régressions : autres blocs et inline préservés ---
h = mdRender("Voici **une** liste :\n\n- un\n- deux\n\nEt `code` après.");
has(h, "<strong>une</strong>", "gras inline préservé");
has(h, '<ul class="mdl"><li>un</li><li>deux</li></ul>', "liste à billes simple");
has(h, "<code class=\"md-ic\">code</code>", "code inline préservé");
h = mdRender("- item avec [lien](https://x.y)\n- item `code`");
has(h, 'href="https://x.y"', "lien dans un item de liste");
has(h, '<code class="md-ic">code</code>', "code inline dans un item");
h = mdRender("> citation\n\n1. item\n2. item2");
has(h, "<blockquote>citation</blockquote>", "blockquote préservée");

// liste terminée par un titre / hr / table
h = mdRender("1. a\n2. b\n\n# Titre\n\n| x | y |\n|---|---|\n| 1 | 2 |");
has(h, '<div class="mdh mdh1">Titre</div>', "titre après liste");
has(h, '<table class="mdt">', "table après liste");

// item vide suivi de continuation indentée
h = mdRender("1.\n   contenu différé\n2. b");
has(h, "contenu différé", "item à contenu différé");
ok(count(h, "<li>") === 2, "item vide + continuation = 2 items");

// perf : longue liste streamée — pas de blow-up (linéaire)
{
  const big = Array.from({ length: 4000 }, (_, i) => `${i + 1}. item ${i}`).join("\n");
  const t0 = performance.now();
  const out = mdRender(big);
  const dt = performance.now() - t0;
  ok(count(out, "<li>") === 4000, "liste de 4000 items → 4000 <li>");
  ok(dt < 2000, `rendu 4000 items en ${dt.toFixed(0)}ms (< 2s)`);
}

console.log(fails ? `\n${fails} FAIL` : "\nALL PASS");
process.exit(fails ? 1 : 0);
