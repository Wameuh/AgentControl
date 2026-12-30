// Smoke DOM — multi-instances : 1 instance = 1 connexion, accent par
// connexion, titre de fenêtre nommé, bouton « nouvelle instance »
// (spawn_instance) et re-bind exclusif (l'ancienne conn est évincée).
// Deux pages Chromium = deux instances, chacune avec sa conn mockée.
// Usage : node tests/multi-inst-smoke.mjs   (après npm run build)
import puppeteer from "puppeteer-core";
import { readFileSync } from "node:fs";
import { startVitePreview } from "./lib/vite-preview.mjs";
import { connLabel } from "../src/core/conn.ts";

const EXE = process.env.CHROME_BIN ?? "/usr/bin/chromium";
// vite preview : port libre + poll HTTP jusqu'à réponse — la sortie
// vite n'est pas un contrat fiable (muette >60 s sur runner GHA) et
// un port fixe squatté piloterait le build d'un autre worktree
// (faux négatifs déjà observés).
const { server, base: BASE } = await startVitePreview();
const b = await puppeteer.launch({ executablePath: EXE, headless: true, args: ["--no-sandbox"] });
const mock = readFileSync("tests/tauri-mock.js", "utf8");

// Patch par « instance » : saved_connections + cli_conn propres à la
// page, sessions retaggées sur les conns encore bindées (connect/disconnect
// trackés — comme le routeur conn du backend), appels enregistrés dans
// window.__calls.
const PATCH = `(() => {
  const inv = window.__TAURI_INTERNALS__.invoke;
  const keyOf = (c) => !c ? "" : c.kind === "ssh" ? \`\${c.native ? "ssh-native" : "ssh"}:\${c.host}:\${c.port ?? 22}\`
    : c.kind === "tcp" ? \`tcp:\${c.addr}\` : c.kind === "web" ? "web" : "local";
  window.__live = new Set(); window.__saved = []; window.__cliConn = null;
  window.__delays = {};
  window.__calls = { spawn: [], disconnect: [] };
  window.__TAURI_INTERNALS__.invoke = (cmd, args) => {
    if (cmd === "saved_connections") return Promise.resolve(window.__saved);
    if (cmd === "cli_conn") return Promise.resolve(window.__cliConn);
    if (cmd === "spawn_instance") { window.__calls.spawn.push(args?.conn); return Promise.resolve(null); }
    if (cmd === "connect") {
      window.__live.add(keyOf(args?.cfg));
      // Latence simulée par conn (__delays) — pour les scénarios de
      // connects croisés (un flux résout longtemps après un autre).
      const d = window.__delays[keyOf(args?.cfg)] ?? 0;
      return new Promise((r) => setTimeout(r, d)).then(() => inv(cmd, args));
    }
    if (cmd === "disconnect") { window.__calls.disconnect.push(args?.conn); window.__live.delete(args?.conn); }
    const ck = () => args?.params?.conn ?? args?.conn ?? [...window.__live].pop() ?? "local";
    return inv(cmd, args).then((r) => {
      if (cmd !== "call") return r;
      // Les objets porteurs d'une clé conn (sessions, métas, entrées du
      // registre PR) sont retaggés sur la conn de la page — list_sessions
      // l'était déjà ; session_info.meta (app.current) et pr_list
      // alimentent capable()/badges sur la même clé, sans ça ils
      // pointaient vers la conn mockée en dur (« ssh:pi5.local:22 »).
      if (args?.method === "list_sessions" && Array.isArray(r))
        return r.map((s) => ({ ...s, conn: ck() }));
      if (args?.method === "session_info" && r?.meta)
        return { ...r, meta: { ...r.meta, conn: ck() } };
      if (args?.method === "pr_list" && Array.isArray(r))
        return r.map((x) => ({ ...x, conn: ck() }));
      return r;
    });
  };
})();`;
const initPage = async (saved, cliConn, delays = {}, vp = null, extraLS = "") => {
  const p = await b.newPage();
  await p.setViewport(vp ?? { width: 1280, height: 860 });
  await p.evaluateOnNewDocument(mock);
  await p.evaluateOnNewDocument(PATCH);
  await p.evaluateOnNewDocument(`window.__saved = ${JSON.stringify(saved)}; window.__cliConn = ${JSON.stringify(cliConn)}; window.__delays = ${JSON.stringify(delays)};`);
  if (extraLS) await p.evaluateOnNewDocument(extraLS);
  await p.goto(BASE + "/#desktop", { waitUntil: "domcontentloaded" });
  await p.waitForSelector("#btn-connect", { timeout: 15000 });
  await sleep(1200);
  return p;
};

let fails = 0;
const ok = (c, n) => { console.log((c ? "  PASS " : "  FAIL ") + n); if (!c) fails++; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------- Instance A : conn "local" couleur violet ----------
const SAVED_A = [{ kind: "local", color: "violet" }, { kind: "ssh", host: "me@pi5.local", remote_port: 7331, port: 22, native: true, color: "gold" }];
const pA = await initPage(SAVED_A, null);

const clsA = () => pA.evaluate(() => [...document.documentElement.classList].join(" "));
const titleA = () => pA.evaluate(() => document.title);
// Headers de CONNEXION uniquement : la section « À traiter » (#437)
// ajoute un .grp-head.sess-todo-head en tête — exclu du comptage.
// Le libellé affiché est connLabel(clé) — lisible, sans préfixe
// transport ni port ssh par défaut (#563, revue m-12).
const connHeaders = (p) => p.evaluate(() => [...document.querySelectorAll(".grp-head.grp-conn .grp-name")].map((n) => n.textContent.trim()));

ok((await clsA()).includes("conn-tinted"), "A1 :root.conn-tinted posé (conn colorée liée)");
ok((await clsA()).includes("theme-violet"), "A2 accent violet appliqué (couleur de la conn)");
ok(!(await pA.evaluate(() => localStorage.getItem("ac-accent"))) || (await pA.evaluate(() => localStorage.getItem("ac-accent"))) === "sage",
  "A3 accent global non pollué (persist=false)");
ok((await titleA()) === "AgentControl — local", `A4 titre fenêtre nommé (${await titleA()})`);
ok((await pA.evaluate(() => document.querySelector("#titlebar-title")?.textContent)) === "AgentControl — local", "A5 titlebar custom nommée");
const headsA = await connHeaders(pA);
ok(headsA.length === 1 && headsA[0] === "local", `A6 une seule conn liée (${headsA})`);
// Lignes de l'arbre uniquement : les sessions inference sont doublées
// dans la section « À traiter » (#437) — un .sess n'appartient à
// l'arbre que s'il suit un header .grp-conn.
ok((await pA.evaluate(() => [...document.querySelectorAll("#session-list .sess")]
  .filter((s) => { for (let n = s.previousElementSibling; n; n = n.previousElementSibling)
    if (n.classList.contains("grp-conn")) return true; return false; }).length)) === 4,
  "A7 sessions de la conn visibles");

// ---------- Instance B : conn ssh-native couleur gold, visée par --conn ----------
const SAVED_B = [{ kind: "local" }, { kind: "ssh", host: "me@pi5.local", remote_port: 7331, port: 22, native: true, color: "gold" }];
const KEY_B = "ssh-native:me@pi5.local:22";
const pB = await initPage(SAVED_B, KEY_B);

const clsB = () => pB.evaluate(() => [...document.documentElement.classList].join(" "));
ok((await clsB()).includes("theme-gold"), "B1 accent gold appliqué (--conn ciblée)");
ok((await pB.evaluate(() => document.title)) === "AgentControl — me@pi5.local", "B2 titre = hôte de la conn ciblée");
const headsB = await connHeaders(pB);
ok(headsB.length === 1 && headsB[0] === connLabel(KEY_B), `B3 une seule conn, = --conn (${headsB})`);
ok(!(await clsB()).includes("theme-violet"), "B4 indépendance des instances (pas l'accent de A)");

// ---------- C : « ouvrir dans une nouvelle instance » depuis la vue ----------
await pA.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(400);
ok(!(await pA.evaluate(() => document.querySelector("#conn-view")?.hidden)),
  "C0 vue connexion ouverte dans #chat (pas un dialog)");
await pA.evaluate(() =>
  document.querySelectorAll("#cv-saved .cv-conn .cv-new")[1]?.click());
await sleep(300);
ok((await pA.evaluate(() => window.__calls.spawn[0])) === "ssh-native:me@pi5.local:22", "C1 spawn_instance avec la clé connKey de la saved conn");

// ---------- D : re-bind exclusif — « connecter ici » évince la 1re conn ----------
await pA.evaluate(() =>
  document.querySelectorAll("#cv-saved .cv-conn .cv-go")[1]?.click());
await sleep(900);
ok((await clsA()).includes("theme-gold"), "D1 re-bind → accent de la nouvelle conn");
ok((await titleA()) === "AgentControl — me@pi5.local", "D2 titre mis à jour au re-bind");
const headsA2 = await connHeaders(pA);
ok(headsA2.length === 1 && headsA2[0] === connLabel(KEY_B), `D3 ancienne conn évincée (${headsA2})`);
ok((await pA.evaluate(() => window.__calls.disconnect)).includes("local"), "D4 disconnect invoqué sur l'ancienne conn");

// ---------- E : garde de génération — deux connects croisés ----------
// --conn vise SLOW dont le connect reste en vol (mock retardé) ; pendant
// l'attente l'utilisateur connecte FAST via le dialogue → FAST se lie.
// Quand SLOW résout enfin, son flux est périmé (gen ≠ connectSeq) : il
// relâche son transport (disconnect SLOW) sans voler le binding.
const SLOW = { kind: "ssh", host: "me@slow.local", remote_port: 7331, port: 22, native: true, color: "red" };
const FAST = { kind: "ssh", host: "me@fast.local", remote_port: 7331, port: 22, native: true, color: "grey" };
const KEY_SLOW = "ssh-native:me@slow.local:22";
const KEY_FAST = "ssh-native:me@fast.local:22";
const pC = await initPage([SLOW, FAST], KEY_SLOW, { [KEY_SLOW]: 2800 });

await pC.evaluate(() => document.querySelector("#btn-connect")?.click());
await sleep(400);
// Vue connexion (#137) : « connecter ici » = le ▶ de la saved conn
// (la vue s'est aussi auto-ouverte en accueil — SLOW n'est pas up).
await pC.evaluate(() =>
  document.querySelectorAll("#cv-saved .cv-conn .cv-go")[1]?.click());
await sleep(600);
const headsC0 = await connHeaders(pC);
ok(headsC0.length === 1 && headsC0[0] === connLabel(KEY_FAST), `E1 FAST liée pendant que SLOW est en vol (${headsC0})`);
await sleep(3200); // SLOW résout → garde de génération doit le faire perdre
const headsC1 = await connHeaders(pC);
ok(headsC1.length === 1 && headsC1[0] === connLabel(KEY_FAST), `E2 le perdant résolu en retard ne vole pas le binding (${headsC1})`);
ok((await pC.evaluate(() => window.__calls.disconnect)).includes(KEY_SLOW), "E3 transport du perdant relâché (disconnect SLOW)");
ok((await pC.evaluate(() => document.title)) === "AgentControl — me@fast.local", "E4 titre = conn gagnante");
ok((await pC.evaluate(() => [...document.documentElement.classList].join(" "))).includes("theme-grey"), "E5 accent = couleur de la conn gagnante");

// ---------- F : vue diagramme — nœuds, arêtes, clic session/composant ----------
// Page liée à la conn "local" : 4 composants mockés (capability
// components:true dans daemon_status — 2 tools : agentbacklog
// installed+version, acctl absent), 4 sessions dont s2 spawnée par s1
// et s4 rattachée au composant backlog-orchestrator via `origin`.
const pD = await initPage([{ kind: "local" }], null);
await pD.evaluate(() => document.querySelector("#sv-map")?.click());
await sleep(900);
const cnt = (sel) => pD.evaluate((s) => document.querySelectorAll(s).length, sel);
ok((await pD.evaluate(() => !document.querySelector("#map-view")?.hidden)), "F1 #sv-map ouvre la vue diagramme");
ok((await pD.evaluate(() => document.querySelector("#sv-map")?.classList.contains("on"))) === true &&
   (await pD.evaluate(() => document.querySelector("#sv-agents")?.classList.contains("on"))) === false,
  "F1b onglet « Diagramme » actif pendant l'ouverture");
ok((await cnt(".n-daemon")) === 1, "F2 nœud démon au centre");
ok((await cnt(".n-comp")) === 4, `F3 4 composants en anneau (${await cnt(".n-comp")})`);
ok((await pD.evaluate(() => document.querySelector("#map-nocomps")?.hidden)) === true,
  "F3b note « aucun composant » masquée (4 présents)");
ok((await pD.evaluate(() => document.querySelector(".n-comp rect.nc") != null)),
  "F3c programme = chip rectangulaire (rôle distinct de l'agent cercle)");
ok((await cnt(".e-dc.e-manage")) + (await cnt(".e-dc.e-know")) === 4,
  "F3d arêtes démon→programme typées (manages/observes)");
ok((await pD.evaluate(() => {
  const t = document.querySelector("#map-legend")?.textContent ?? "";
  return t.includes("program") && t.includes("agent") &&
         t.includes("manages") && t.includes("spawned");
})), "F3e légende explicite : rôles (program/agent) + types d'arêtes");
ok((await cnt(".nl-sub")) === 4, `F4b sous-titre agent sous chaque session (${await cnt(".nl-sub")})`);
ok((await cnt(".n-sess")) === 4, `F4 4 sessions positionnées (${await cnt(".n-sess")})`);
ok((await cnt(".e-dc")) === 4 && (await cnt(".e-s")) === 4,
  `F5 arêtes : 4 démon→composant + 4 parent→session (${await cnt(".e-dc")}+${await cnt(".e-s")})`);
// La refonte sectorisée garantit l'absence de chevauchement — mesuré.
ok((await pD.evaluate(() => {
  const pts = [...document.querySelectorAll(".n-sess")].map((g) => {
    const m = g.getAttribute("transform").match(/translate\(([-\d.]+) ([-\d.]+)\)/);
    return [+m[1], +m[2]];
  });
  for (let i = 0; i < pts.length; i++)
    for (let j = i + 1; j < pts.length; j++)
      if (Math.hypot(pts[i][0] - pts[j][0], pts[i][1] - pts[j][1]) < 30) return false;
  return true;
})), "F5b sessions : aucun nœud ne se chevauche");
ok((await pD.evaluate(() => {
  const boxes = [...document.querySelectorAll(".n-comp")].map((g) => {
    const b = g.getBBox();
    const m = g.getAttribute("transform").match(/translate\(([-\d.]+) ([-\d.]+)\)/);
    return { x: +m[1] + b.x, y: +m[2] + b.y, w: b.width, h: b.height };
  });
  for (let i = 0; i < boxes.length; i++)
    for (let j = i + 1; j < boxes.length; j++) {
      const a = boxes[i], b = boxes[j];
      if (a.x < b.x + b.w - 1 && b.x < a.x + a.w - 1 &&
          a.y < b.y + b.h - 1 && b.y < a.y + a.h - 1) return false;
    }
  return true;
})), "F5c chips programme : aucun chevauchement");
ok((await cnt(".e-s.flow")) >= 1, "F6 flux actif animé (s1 working)");
ok((await cnt(".npr")) >= 1, "F7 badge PR #N sur les sessions du registre");
ok((await pD.evaluate(() => document.querySelector('.n-sess[data-session="s4"]') != null)),
  "F8 s4 (origin component) présente dans le graphe");
// Clic composant → carte info ; clic session → chat ouvert + vue refermée.
await pD.evaluate(() => document.querySelector('[data-comp="backlog-orchestrator"]')
  .dispatchEvent(new MouseEvent("click", { bubbles: true })));
await sleep(300);
ok((await pD.evaluate(() => !document.querySelector("#map-info")?.hidden)) &&
   (await pD.evaluate(() => document.querySelector("#map-info")?.textContent.includes("backlog-orchestrator"))) &&
   (await pD.evaluate(() => document.querySelector("#map-info")?.textContent.includes("running"))),
  "F9 clic composant → carte info (nom + état running)");
// Tools passifs : états installé/absent rendus + version en tooltip/carte.
ok((await cnt(".n-comp.st-installed")) === 1 && (await cnt(".n-comp.st-absent")) === 1,
  `F9b tools passifs : 1 installed + 1 absent (${await cnt(".n-comp.st-installed")}/${await cnt(".n-comp.st-absent")})`);
ok((await pD.evaluate(() => document.querySelector('[data-comp="agentbacklog"] title')?.textContent.includes("agentbacklog 0.3.0"))),
  "F9c tooltip du tool contient la version sondée");
await pD.evaluate(() => document.querySelector('[data-comp="agentbacklog"]')
  .dispatchEvent(new MouseEvent("click", { bubbles: true })));
await sleep(300);
ok((await pD.evaluate(() => document.querySelector("#map-info")?.textContent.includes("agentbacklog 0.3.0"))),
  "F9d carte info du tool → ligne version");
await pD.evaluate(() => document.querySelector('[data-session="s1"]')
  .dispatchEvent(new MouseEvent("click", { bubbles: true })));
await sleep(600);
ok((await pD.evaluate(() => document.querySelector("#map-view")?.hidden)) === true &&
   (await pD.evaluate(() => document.querySelector("#chat-title")?.textContent.includes("Refactor API client"))) === true,
  "F10 clic session → chat ouvert, vue refermée");
await pD.evaluate(() => document.querySelector("#tb-map")?.click());
await sleep(300);
await pD.evaluate(() => window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })));
await sleep(200);
ok((await pD.evaluate(() => document.querySelector("#map-view")?.hidden)) === true, "F11 Échap referme la vue");
ok((await pD.evaluate(() => document.querySelector("#sv-agents")?.classList.contains("on"))) === true &&
   (await pD.evaluate(() => document.querySelector("#sv-map")?.classList.contains("on"))) === false,
  "F12 fermeture → l'onglet de la vue liste reprend l'état actif");
await pD.evaluate(() => document.querySelector("#tb-map")?.click());
await sleep(300);
ok((await pD.evaluate(() => !document.querySelector("#map-view")?.hidden)), "F13 #tb-map (icône titlebar) ouvre aussi la vue");
await pD.evaluate(() => document.querySelector("#map-close")?.click());
await sleep(200);

// ---------- G : panneau composants — états passifs + version des tools ----------
// Même page pD (conn "local", capability components:true). Le panneau
// liste les 4 composants ; les 2 tools affichent leurs états passifs
// traduits, agentbacklog expose sa version sondée dans la méta.
await pD.evaluate(() => document.querySelector("#tb-components")?.click());
await sleep(900);
ok((await pD.evaluate(() => !document.querySelector("#components-view")?.hidden)),
  "G1 #tb-components ouvre le panneau");
ok((await cnt(".comp")) === 4, `G2 4 lignes composants (${await cnt(".comp")})`);
ok((await cnt(".comp-dot.cst-installed")) === 1 && (await cnt(".comp-dot.cst-absent")) === 1,
  `G3 dots passifs : 1 installed + 1 absent (${await cnt(".comp-dot.cst-installed")}/${await cnt(".comp-dot.cst-absent")})`);
const rowMeta = (n) => pD.evaluate((name) =>
  [...document.querySelectorAll(".comp")]
    .find((r) => r.querySelector(".comp-name")?.textContent === name)
    ?.querySelector(".comp-meta")?.textContent ?? null, n);
ok((await rowMeta("agentbacklog"))?.includes("agentbacklog 0.3.0") === true,
  `G4 méta du tool → version sondée (${await rowMeta("agentbacklog")})`);
ok((await pD.evaluate(() =>
    document.querySelector(".comp-dot.cst-installed")?.title === "installed" &&
    document.querySelector(".comp-dot.cst-absent")?.title === "absent")) === true,
  "G5 titres des dots traduits (installed/absent)");
// Tool : pas de cycle de vie ni logs (refusés démon) — seule l'édition reste.
ok((await pD.evaluate(() => {
    const r = [...document.querySelectorAll(".comp")]
      .find((x) => x.querySelector(".comp-name")?.textContent === "agentbacklog");
    return r?.querySelectorAll(".comp-acts button").length === 1;
  })) === true, "G6 tool → une seule action (édition)");
await pD.evaluate(() => window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })));
await sleep(200);
ok((await pD.evaluate(() => document.querySelector("#components-view")?.hidden)) === true,
  "G7 Échap referme le panneau");
// ---------- H : onglet backlog — file via component_query, refresh borné --
// Même page pD (conn "local", components:true) : le mock sert BACKLOG via
// component_query{name:agentbacklog,query:list} ; __BACKLOG/__blHide/
// __qCalls pilotent mutation, absence du composant et comptage de trafic.
await pD.evaluate(() => document.querySelector("#sv-backlog")?.click());
await sleep(900); // fetch initial + rendu
ok((await pD.evaluate(() =>
  document.querySelector("#backlog-view")?.hidden === false &&
  !document.querySelector("#backlog-list")?.hidden &&
  document.querySelector("#sv-backlog")?.classList.contains("on"))) === true,
  "H1 onglet Backlog → panneau plein #chat (desktop), liste visible, sidebar = navigateur");
ok((await pD.evaluate(() => document.querySelectorAll("#backlog-list .bl-item").length)) === 4,
  "H2 4 items rendus (wip+pending+done)");
ok((await pD.evaluate(() => document.querySelector("#backlog-list .bl-sec.wip .bl-agent span")?.textContent)) === "Fix login crash",
  "H3 wip : agent_id=s2 résolu en titre de session");
ok((await pD.evaluate(() => document.querySelectorAll("#backlog-list .bl-blocked").length)) === 1,
  "H4 #34 bloquée (dep_status≠done → cadenas)");
ok((await pD.evaluate(() => document.querySelector("#sv-bcount")?.textContent)) === "3",
  "H5 badge onglet = wip+pending (3)");
ok((await pD.evaluate(() => document.querySelectorAll("#backlog-list .bl-agent.off").length)) === 1,
  "H6 done : agent_id inconnu → pastille non cliquable");
// Mutation live : push d'un item → le poll borné le ramène sans reload.
await pD.evaluate(() => window.__BACKLOG.push(
  { id: 40, title: "[test] item live", status: "pending", agent_id: null,
    created_at: new Date().toISOString(), done_at: null, priority: 0 }));
await sleep(4600);
ok((await pD.evaluate(() => document.querySelector("#backlog-list")?.textContent.includes("item live"))) === true,
  "H7 item ajouté → visible via le poll borné, sans reload");
// Clic pastille agent → chat de la session s2.
await pD.evaluate(() => document.querySelector('#backlog-list .bl-sec.wip .bl-agent[data-sid]')?.click());
await sleep(500);
ok((await pD.evaluate(() => document.querySelector("#chat-title")?.textContent.includes("Fix login crash"))) === true,
  "H8 clic pastille agent → chat de la session ouvert");
// Quitter l'onglet coupe le poll rapide : plus aucun component_query dans
// la fenêtre mesurée (le cycle badge ~60 s continue hors de cette fenêtre —
// c'est voulu : le compteur de l'onglet reste vivant sans clic).
await pD.evaluate(() => document.querySelector("#sv-agents")?.click());
const qN = await pD.evaluate(() => window.__qCalls || 0);
await sleep(4700);
ok((await pD.evaluate(() => window.__qCalls || 0)) === qN,
  "H9 onglet quitté → poll rapide arrêté (0 component_query de plus)");
// Composant masqué → état « non déclaré » + CTA ; Intégrer → install → file.
await pD.evaluate(() => { window.__blHide = true; document.querySelector("#sv-backlog")?.click(); });
await sleep(700);
ok((await pD.evaluate(() => document.querySelector("#bl-install") != null)) === true,
  "H10 composant absent → état propre + CTA Intégrer");
await pD.evaluate(() => document.querySelector("#bl-install")?.click());
await sleep(900);
ok((await pD.evaluate(() => document.querySelectorAll("#backlog-list .bl-item").length)) >= 5,
  "H11 Intégrer → component_install → file visible");

// ---------- I : overlay ouvert DEPUIS une vue plein #chat (desktop) ----------
// La vue backlog est encore ouverte : un overlay de discussion doit
// prendre le pas ET rester interactif — régression « inert collé »
// (la vue pré-inertait les panneaux overlay ; leur setChatInert saute
// leur propre id → ils restaient inertes à l'écran).
await pD.evaluate(() => document.querySelector("#tb-settings")?.click());
await sleep(700);
ok((await pD.evaluate(() =>
  document.querySelector("#settings-view")?.hidden === false &&
  document.querySelector("#backlog-view")?.hidden === true &&
  document.querySelector("#chat")?.classList.contains("sideview-open") === false)) === true,
  "I1 Réglages depuis Backlog → overlay ouvert, panneau refermé");
ok((await pD.evaluate(() =>
  document.querySelector("#settings-view")?.inert === false &&
  document.querySelector("#chat-header")?.inert === true)) === true,
  "I2 settings-view interactif, contenu #chat toujours inert sous l'overlay");
// Le focus doit être pris IMMÉDIATEMENT à l'ouverture (avant que
// l'observer referme la vue) : les overlays/search sont exemptés de
// l'inert et du visibility:hidden du panneau.
ok((await pD.evaluate(() => document.activeElement?.id)) === "settings-view",
  "I2b focus sur settings-view dès l'ouverture depuis Backlog");
await pD.keyboard.press("Escape");
await sleep(400);
ok((await pD.evaluate(() =>
  document.querySelector("#settings-view")?.hidden === true &&
  [...document.querySelectorAll("#chat > [inert]")].length === 0)) === true,
  "I3 Échap referme Réglages, inert entièrement levé");
// Ctrl+F depuis la vue Backlog : la recherche s'ouvre ET prend le
// focus (exemptée d'inert/visibility comme les overlays).
await pD.evaluate(() => document.getElementById("sv-backlog")?.click());
await sleep(700);
await pD.keyboard.down("Control");
await pD.keyboard.press("f");
await pD.keyboard.up("Control");
await sleep(500);
ok((await pD.evaluate(() =>
  document.activeElement?.id === "search-input" &&
  document.getElementById("backlog-view")?.hidden === true &&
  document.getElementById("search-wrap")?.hidden === false)) === true,
  "I4 Ctrl+F depuis Backlog → recherche ouverte et focalisée, vue refermée");
await pD.evaluate(() => document.getElementById("search-close")?.click());
await sleep(300);
// I5 : recherche ouverte PENDANT le diagramme — l'observer ignore les
// ouvertures sous mapOpen ; à la fermeture du diagramme, applyView
// réaffiche le panneau Backlog et doit fermer la recherche restée
// ouverte (sinon search-wrap invisible mais focusable dessous).
await pD.evaluate(() => document.getElementById("sv-backlog")?.click());
await sleep(700);
await pD.evaluate(() => document.getElementById("sv-map")?.click());
await sleep(700);
await pD.keyboard.down("Control");
await pD.keyboard.press("f");
await pD.keyboard.up("Control");
await sleep(400);
await pD.evaluate(() => document.getElementById("map-close")?.click());
await sleep(500);
ok((await pD.evaluate(() =>
  document.getElementById("backlog-view")?.hidden === false &&
  document.getElementById("search-wrap")?.hidden === true)) === true,
  "I5 Ctrl+F sous le diagramme puis fermeture → Backlog réaffiché, recherche refermée");
await pD.evaluate(() => document.getElementById("sv-agents")?.click());
await sleep(300);

// ---------- J : panneau fichiers overlay vs vues plein #chat (narrow) ----------
// Fenêtre ~860 px : sidebar 250 + dispo ~610 < CHAT_MIN_W+FP_MIN_W →
// #file-panel passe en .fp-overlay (z 30, au-dessus des overlays #chat
// z 25). Sans coordination, une vue Dépôts/Backlog la laissait ouverte
// mais invisible dessous — et ouvrir un fichier pendant la vue ne
// montrait rien.
const pN = await initPage(SAVED_A, null, {}, { width: 860, height: 800 });
await pN.evaluate(() => document.querySelector("#session-list .sess")?.click());
await sleep(1200);
await pN.evaluate(() => document.getElementById("btn-files")?.click());
await pN.waitForSelector(".fnode", { visible: true, timeout: 9000 }).catch(() => {});
await sleep(500);
ok((await pN.evaluate(() => {
  const p = document.getElementById("file-panel");
  return !p.hidden && p.classList.contains("fp-overlay");
})) === true, "J1 fenêtre étroite → panneau fichiers en mode overlay");
await pN.evaluate(() => document.querySelector(".fnode:not(.is-dir)")?.click());
await sleep(800);
await pN.evaluate(() => document.getElementById("sv-backlog")?.click());
await sleep(900);
ok((await pN.evaluate(() =>
  document.getElementById("file-panel")?.hidden === true &&
  document.getElementById("backlog-view")?.hidden === false)) === true,
  "J2 vue Backlog → panneau fichiers overlay fermé, vue visible");
// Rouvrir le panneau puis un fichier PENDANT la vue : openFilePanel =
// navigation → la vue cède, le panneau overlay (z 30) reste au premier
// plan. btn-files/.fnode sont inertes pour l'utilisateur mais .click()
// programmatique tire quand même le handler — même chemin que Ctrl+P.
await pN.evaluate(() => document.getElementById("btn-files")?.click());
await sleep(700);
await pN.waitForSelector(".fnode", { visible: true, timeout: 9000 }).catch(() => {});
await pN.evaluate(() => document.querySelector(".fnode:not(.is-dir)")?.click());
await sleep(900);
ok((await pN.evaluate(() =>
  document.getElementById("backlog-view")?.hidden === true &&
  document.getElementById("file-panel")?.hidden === false)) === true,
  "J3 ouverture fichier depuis Backlog → vue refermée, fichier visible");
await pN.close();

// ---------- K : boot avec vue persistée + aucune connexion up ----------
// ac-sideview=backlog restauré alors que chat.init a déjà ouvert
// #conn-view (updateEmptyState, rien de joignable) : le panneau ne doit
// PAS recouvrir l'overlay — la vue cède vers agents, l'accueil reste
// visible et la bascule toggle fonctionne du premier clic.
const pK = await initPage([], null, {}, null,
  'localStorage.setItem("ac-sideview", "backlog")');
await sleep(800);
ok((await pK.evaluate(() =>
  document.getElementById("conn-view")?.hidden === false &&
  document.getElementById("backlog-view")?.hidden === true &&
  document.getElementById("chat")?.classList.contains("sideview-open") === false)) === true,
  "K1 boot sans connexion + ac-sideview=backlog → conn-view visible, panneau cédé");
await pK.evaluate(() => document.getElementById("btn-connect")?.click());
await sleep(300);
ok((await pK.evaluate(() => document.getElementById("conn-view")?.hidden)) === true,
  "K2 toggle « connexion » cohérent (1er clic ferme la vue ouverte)");
await pK.evaluate(() => document.getElementById("btn-connect")?.click());
await sleep(300);
ok((await pK.evaluate(() => document.getElementById("conn-view")?.hidden)) === false,
  "K3 2e clic rouvre conn-view");
await pK.close();

console.log(`\n${fails === 0 ? "SMOKE OK" : "SMOKE FAIL"} — ${fails} échec(s)`);
await b.close();
// SIGKILL sur le groupe : vite preview ignore SIGTERM dans certains runs
// (preview orphelin déjà observé après une fin « propre »).
try { process.kill(-server.pid, "SIGKILL"); } catch {}
process.exit(fails ? 1 : 0);
