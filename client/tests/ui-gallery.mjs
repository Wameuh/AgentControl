// Galerie UI : rend chaque écran du client dans plusieurs contextes
// (scénario × vue × thème) et produit une page index navigable pour
// relire l'interface d'un coup d'œil — revue UX, avant/après d'un
// changement, vérification d'un écran rarement visité.
//
//   npm run build && node tests/ui-gallery.mjs [options]
//
//   --out DIR          dossier de sortie (défaut ../ui-gallery)
//   --scenarios a,b    demo (mock des tests) · real (tests/fixtures/
//                      ui-scenario.js : parc réaliste) — défaut: real,demo
//   --agents a,b       agents de la dimension agent (scénario real
//                      uniquement — les écrans de session sont capturés
//                      une fois par agent avec ses caps réalistes) —
//                      défaut: tous les agents connus
//   --views a,b        desktop (1440) · wide (2000) · narrow (1100) ·
//                      android (412) — défaut: toutes
//   --themes a,b       dark · light — défaut: dark,light
//   --only a,b         ne garde que les écrans dont l'id contient a ou b
//                      (régénération partielle : fusionnée dans la galerie
//                      existante, les autres captures sont conservées)
//   --lang fr|en|…     langue de l'UI (défaut fr)
//   --lint             mode test : pas de captures ni de manifeste,
//                      parcourt le DOM de chaque écran pour les
//                      débordements de texte et sort en erreur si un
//                      élément déborde (usage CI — voir test.yml)
//   --jobs N           pages en parallèle (défaut 4)
//   CHROME=/chemin     binaire Chromium (sinon chrome-headless-shell du
//                      cache puppeteer, CHROME_BIN/CHROMIUM, /usr/bin/chromium)
//
// Chaque capture est accompagnée de mesures (contrôles visibles, icônes
// sans texte, cibles < 24 px, éléments qui débordent de l'écran) reprises
// dans la galerie. Rien n'est envoyé hors de la machine : le démon est
// simulé (tests/tauri-mock.js), le serveur est un vite preview local.
import puppeteer from "puppeteer-core";
import { startVitePreview } from "./lib/vite-preview.mjs";
import { readFileSync, writeFileSync, mkdirSync, existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";

const arg = (k, d) => {
  const i = process.argv.indexOf(`--${k}`);
  return i > 0 && process.argv[i + 1] ? process.argv[i + 1] : d;
};
const list = (k, d) => arg(k, d).split(",").map((s) => s.trim()).filter(Boolean);
const HERE = new URL(".", import.meta.url).pathname;
const CLIENT = resolve(HERE, "..");
const OUT = resolve(CLIENT, arg("out", "../ui-gallery"));
const SCENARIOS = list("scenarios", "real,demo");
// Agents de la dimension « agent » — must mirror AGENT_DEFS in
// fixtures/ui-scenario.js (labels d'affichage dans l'index).
const AGENT_LABELS = {
  devin: "Devin", claude: "Claude", codex: "Codex", cursor: "Cursor",
  gemini: "Gemini", opencode: "OpenCode", mock: "Mock",
};
const AGENTS = list("agents", Object.keys(AGENT_LABELS).join(","))
  .filter((a) => {
    if (AGENT_LABELS[a]) return true;
    console.error(`agent inconnu « ${a} » — ignoré (connus : ${Object.keys(AGENT_LABELS).join(", ")})`);
    return false;
  });
const VIEWS = list("views", "desktop,wide,narrow,android");
const THEMES = list("themes", "dark,light");
const ONLY = list("only", "");
const LANG = arg("lang", "fr");
const LINT = process.argv.includes("--lint");
const JOBS = Number(arg("jobs", "4"));

if (!existsSync(join(CLIENT, "dist/index.html"))) {
  console.error("dist/ absent — lancer d'abord `npm run build`.");
  process.exit(1);
}
const CHROME = process.env.CHROME ?? process.env.CHROME_BIN ?? process.env.CHROMIUM ?? (() => {
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
})();

// ---------- contextes ----------
const VIEW = {
  desktop: { w: 1440, h: 900, dpr: 1, hash: "#desktop", label: "Desktop 1440" },
  wide: { w: 2000, h: 1100, dpr: 1, hash: "#desktop", label: "Grand écran 2000" },
  narrow: { w: 1100, h: 800, dpr: 1, hash: "#desktop", label: "Desktop étroit 1100" },
  android: { w: 412, h: 915, dpr: 2, hash: "", mobile: true, label: "Android 412" },
};
const SCEN = {
  real: { label: "Réaliste", main: "r5", wait: "r6", dead: "r8", asleep: "r4", starting: "r12", queue: "r3", plan: "r15", compact: "r7", error: "r16" },
  demo: { label: "Démo (mock des tests)", main: "s1", wait: "s4", dead: "s3", asleep: null, starting: null, queue: "s1", plan: null, compact: null, error: null },
};
const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
const SCENARIO_JS = readFileSync(join(HERE, "fixtures/ui-scenario.js"), "utf8");
// Capacités d'un démon COURANT, posées sur toutes les captures (demo
// comme real) : le mock partagé date d'avant frame_cap (#415/#421) —
// sans ce patch le client affiche la bannière « démon obsolète » et
// masque les fonctions récentes (steps, agent_caps, model_costs…).
// Volontairement dans la galerie, pas dans tauri-mock.js : les tests
// legacy gardent leur baseline. Les RPC correspondantes retombent
// sur le mock (null) si jamais sollicitées.
const CAPS_PATCH = `(() => {
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const CUR = {
    frame_cap: true, supervised: true, queue_clear: true, queue_get: true,
    model_costs: true, usage_stats: true, agent_caps: true,
    daemon_logs: true, agent_install: true, model_catalog: true,
    steps: true, rollback: true, auth_agents: true,
  };
  const patch = (r) => {
    if (!r || typeof r !== "object") return r;
    const o = { ...r, ...CUR };
    if (o.local && typeof o.local === "object") o.local = { ...o.local, ...CUR };
    return o;
  };
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    if (cmd === "connect") return inv(cmd, args, opts).then(patch);
    if (cmd === "call" && args?.method === "daemon_status")
      return inv(cmd, args, opts).then(patch);
    return inv(cmd, args, opts);
  };
})();`;
const ORCH = readFileSync(join(HERE, "fixtures/orch-params.json"), "utf8");
const RQ = readFileSync(join(HERE, "fixtures/review-queue.json"), "utf8");
// Schéma complet des params de l'orchestrateur (vue « Configurer »),
// comme tests/readme-shots.mjs — + composant review-queue greffé sur le
// mock (schéma transcrit de rq_cfg.rs) pour couvrir la vue params
// d'un composant interne réel (réglage « Enabled » du signalement).
const ORCH_OVERLAY = `(() => {
  const ORCH = ${ORCH};
  const RQ = ${RQ};
  const ti = window.__TAURI_INTERNALS__; if (!ti) return;
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    const r = inv(cmd, args, opts);
    if (cmd !== "call" || args?.method !== "list_components") return r;
    return r.then((l) => {
      for (const c of l ?? []) {
        if (c.name !== "backlog-orchestrator" || c.spec.params_schema) continue;
        c.spec.params_schema = ORCH.params_schema;
        c.spec.params = { ...ORCH.params, ...c.spec.params };
      }
      l = l ?? [];
      if (!l.some((c) => c.name === "review-queue")) {
        l.push({
          name: "review-queue", kind: "internal", autostart: true,
          description: "File de revue des PR (composant interne)",
          source: "internal",
          spec: { name: "review-queue", kind: "internal",
                  params: RQ.params, params_schema: RQ.params_schema },
          status: { state: "running", health: "ok" },
        });
      }
      return l;
    });
  };
})();`;

// ---------- écrans ----------
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const D = ["desktop", "wide", "narrow"];
const A = ["android"];
/** @type {{id:string,title:string,views:string[],scen?:string[],agents?:boolean,run:(c:any)=>Promise<void>}[]} */
// `agents: true` = écran dépendant de l'agent de la session ouverte
// (fil, sélecteurs mode/modèle/effort, permissions, syslines) — capturé
// une fois par agent de --agents dans le scénario real. Les écrans
// agent-agnostiques (réglages, backlog, repos, diagramme, dialogs)
// restent factorisés une seule fois.
const SCREENS = [
  // — desktop —
  { id: "accueil", title: "Accueil (aucune session ouverte)", views: D, run: async () => {} },
  { id: "session", title: "Session — bas du fil", views: D, agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("bottom"); } },
  { id: "session-debut", title: "Session — début du fil", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("top"); } },
  { id: "permission", title: "Demande de permission", views: D, agents: true, run: async (c) => { await c.open(c.s.wait); await c.scroll("bottom"); } },
  { id: "permission-plan", title: "Sortie de plan (ExitPlanMode)", views: D, agents: true, scen: ["real"], run: async (c) => { await c.open(c.s.plan); await c.scroll("bottom"); } },
  { id: "demarrage", title: "Session en démarrage (reprise longue)", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.starting); } },
  { id: "session-morte", title: "Session morte", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.dead); await c.scroll("bottom"); } },
  { id: "session-erreur", title: "Session en erreur (rate limit)", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.error); await c.scroll("bottom"); } },
  { id: "session-compactage", title: "Session en compactage", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.compact); await c.scroll("bottom"); } },
  { id: "session-veille", title: "Session en veille", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.asleep); } },
  { id: "file-attente", title: "File d'attente (panneau)", views: ["desktop"], agents: true, run: async (c) => {
    await c.open(c.s.queue); await c.scroll("bottom");
    await c.p.evaluate(() => document.querySelector("#queue-bar button")?.click()); await sleep(400); } },
  { id: "menu-options", title: "Menu Options", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.main); await c.hclick("tb-options"); } },
  { id: "menu-session", title: "Clic droit sur une session", views: ["desktop"], run: async (c) => { await c.ctx(`.sess[data-sid="${c.s.main}"]`); } },
  // .grp-conn requis : .grp-head seul matche aussi l'en-tête « À
  // traiter » (sidebar.ts) et le clic droit tomberait à côté.
  { id: "menu-connexion", title: "Clic droit sur la connexion", views: ["desktop"], run: async (c) => { await c.ctx(".grp-head.grp-conn"); } },
  { id: "nouvel-agent", title: "Dialogue Nouvel agent", views: ["desktop"], run: async (c) => { await c.hclick("btn-new-session"); } },
  { id: "commandes", title: "Commandes « / »", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.main); await c.p.click("#input"); await c.p.keyboard.type("/"); } },
  { id: "recherche", title: "Recherche dans l'historique", views: ["desktop"], agents: true, run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-search"); await c.p.keyboard.type("coût"); await sleep(500); } },
  { id: "etapes", title: "Étapes de la tâche", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.main); await c.hclick("btn-steps"); } },
  { id: "fichiers", title: "Explorateur de fichiers", views: D, agents: true, run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-files"); await sleep(600);
    await c.clickText(".fnode", "README"); await sleep(600); } },
  { id: "repos", title: "Onglet Repos (PR)", views: D, run: async (c) => { await c.hclick("sv-repos"); } },
  { id: "backlog", title: "Onglet Backlog", views: D, run: async (c) => { await c.hclick("sv-backlog"); } },
  { id: "diagramme", title: "Diagramme", views: D, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "parametres", title: "Paramètres — Général", views: ["desktop"], run: async (c) => { await c.hclick("tb-settings"); } },
  { id: "parametres-alertes", title: "Paramètres — Notifications", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-settings"); await c.p.evaluate(() => document.querySelector('.s-rail-item[data-sec="s-sec-notif"]')?.click()); } },
  { id: "composants", title: "Composants", views: ["desktop"], run: async (c) => { await c.hclick("tb-components"); } },
  { id: "composant-parametres", title: "Composants — Configurer review-queue", views: ["desktop", "narrow"], run: async (c) => {
    await c.hclick("tb-components"); await sleep(500);
    // review-queue (internal, running, params) n'a qu'une action :
    // « Configurer » — la ligne .comp la contient par son nom.
    await c.p.evaluate(() => {
      const row = [...document.querySelectorAll(".comp")]
        .find((e) => e.querySelector(".comp-name")?.textContent === "review-queue");
      row?.querySelector(".comp-acts button")?.click();
    });
    await c.p.waitForSelector("#comp-params .pv-row", { visible: true, timeout: 6000 }).catch(() => {});
    await sleep(400);
  } },
  { id: "orchestrateur", title: "Orchestrateur (Configurer)", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-options"); await c.clickText("#tb-menu-pop button", "orchestrat");
    await c.p.waitForSelector("#comp-params .pv-row", { visible: true, timeout: 6000 }).catch(() => {}); } },
  { id: "connexion", title: "Connexion au démon", views: ["desktop"], run: async (c) => { await c.hclick("btn-connect"); } },
  { id: "appairage", title: "Appairer un appareil (QR)", views: ["desktop"], run: async (c) => {
    await c.hclick("btn-connect"); await c.p.waitForSelector(".cv-qr", { visible: true, timeout: 6000 });
    await c.p.click(".cv-qr"); await c.p.waitForSelector("#dlg-qr[open]", { timeout: 6000 });
    await c.p.click("#qr-gen").catch(() => {}); await sleep(800); } },
  { id: "logs", title: "Logs", views: ["desktop"], run: async (c) => { await c.hclick("tb-logs"); } },
  { id: "a-propos", title: "À propos", views: ["desktop"], run: async (c) => { await c.hclick("tb-about"); } },
  // — Android —
  { id: "m-accueil", title: "Accueil Agents", views: A, run: async () => {} },
  { id: "m-session", title: "Session", views: A, agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("bottom"); } },
  { id: "m-permission", title: "Demande de permission", views: A, agents: true, run: async (c) => { await c.open(c.s.wait); await c.scroll("bottom"); } },
  { id: "m-feuille-session", title: "Feuille Session", views: A, agents: true, run: async (c) => { await c.open(c.s.main); await c.tap("#m-sbar-title"); } },
  { id: "m-menu", title: "Menu ⋮", views: A, run: async (c) => { await c.tap("#tb-more"); } },
  { id: "m-connexion", title: "Feuille connexion", views: A, run: async (c) => { await c.tap("#m-conn"); } },
  { id: "m-repos", title: "Dépôts", views: A, run: async (c) => { await c.hclick("sv-repos"); } },
  { id: "m-backlog", title: "Backlog", views: A, run: async (c) => { await c.hclick("sv-backlog"); } },
  { id: "m-diagramme", title: "Diagramme", views: A, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "m-fichiers", title: "Fichiers", views: A, agents: true, run: async (c) => {
    await c.open(c.s.main); await c.tap("#m-sbar-title");
    await c.clickText("#dlg-session .ss-act", "fichier|files"); await sleep(700); } },
  { id: "m-parametres", title: "Paramètres", views: A, run: async (c) => {
    await c.tap("#tb-more"); await c.clickText("#omenu .om-item", "param|settings"); } },
];

// ---------- mesures ----------
function measure() {
  const vw = innerWidth;
  const vis = (e) => {
    const r = e.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) return false;
    const s = getComputedStyle(e);
    return s.visibility !== "hidden" && s.display !== "none" && +s.opacity > 0.05;
  };
  const els = [...document.querySelectorAll("button, select, input:not([type=hidden]), textarea, [role=button], [role=tab], a[href]")].filter(vis);
  const name = (e) => (e.innerText || e.value || e.placeholder || "").trim();
  const iconOnly = els.filter((e) => e.tagName === "BUTTON" && !name(e));
  const small = els.filter((e) => { const r = e.getBoundingClientRect(); return r.width < 24 || r.height < 24; });
  // Hors écran = vraiment coupé. Un élément dans une bande à défilement
  // horizontal (overflow-x auto/scroll tenant dans l'écran) est compté à
  // part : voulu, mais sans indice visuel si la barre est masquée.
  const inScroller = (e) => {
    for (let a = e.parentElement; a && a !== document.body; a = a.parentElement) {
      const ox = getComputedStyle(a).overflowX;
      // Bande = rangée basse (puces, cartes). Un conteneur haut qui défile
      // (feuille, panneau) ne rend pas un débordement latéral « voulu ».
      const r = a.getBoundingClientRect();
      if ((ox === "auto" || ox === "scroll") && r.right <= vw + 1 && r.height <= 160) return true;
    }
    return false;
  };
  const beyond = els.filter((e) => e.getBoundingClientRect().right > vw + 1);
  const over = beyond.filter((e) => !inScroller(e));
  const scrolled = beyond.filter(inScroller);
  const lbl = (e) => e.id || e.getAttribute("title") || name(e).slice(0, 30) || e.className;
  return {
    controls: els.length, iconOnly: iconOnly.length, small: small.length, overflow: over.length,
    scrolled: scrolled.length, scrolledList: scrolled.map(lbl),
    iconOnlyList: iconOnly.slice(0, 40).map(lbl),
    smallList: small.slice(0, 40).map((e) => `${lbl(e)} ${Math.round(e.getBoundingClientRect().width)}×${Math.round(e.getBoundingClientRect().height)}`),
    overflowList: over.map(lbl),
  };
}

// Lint d'overflow (#453) : pour chaque écran rendu, parcours du DOM —
// tout élément dont le contenu déborde de sa boîte est une faute, sauf
// cas explicitement voulu :
//   - bande défilante (overflow-x/y auto|scroll) : le contenu y est
//     atteint par scroll, pas perdu ;
//   - troncature déclarée (text-overflow: ellipsis, line-clamp) :
//     l'info est atténuée, pas perdue ;
//   - [data-lint-ok] sur l'élément ou un ancêtre : opt-out explicite.
// Deux formes : « spill » (overflow visible — le texte sort de son
// conteneur et recouvre les voisins) et « clip » (overflow hidden/clip
// sans ellipsis — le texte est coupé sans recours). Le remonte-rapport
// des scrollWidth/Height fait que les ancêtres d'un fautif sont aussi
// fautifs : on ne garde que les fautifs sans fautif descendant (le plus
// précis — la feuille fautive, pas toute sa chaîne d'ancêtres).
function lintOverflow() {
  const TOL = 1;
  const label = (e) => {
    const tag = e.tagName.toLowerCase();
    const id = e.id ? `#${e.id}` : "";
    const cls = typeof e.className === "string"
      ? e.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join(".")
      : "";
    return `${tag}${id}${cls ? "." + cls : ""}`;
  };
  const snippet = (e) =>
    (e.textContent || "").trim().replace(/\s+/g, " ").slice(0, 48);
  const bad = [];
  for (const e of document.querySelectorAll("body *")) {
    if (!(e instanceof HTMLElement)) continue; // SVG et cie
    // [data-lint-ok] : opt-out global, ou scopé par axe
    // (data-lint-ok="x" / "y") — ex. #toasts n'exempte que le débordement
    // horizontal transitoire de son animation d'entrée.
    const okEl = e.closest("[data-lint-ok]");
    const okV = okEl ? okEl.getAttribute("data-lint-ok") || "" : null;
    const okX = okV !== null && (okV === "" || okV.includes("x"));
    const okY = okV !== null && (okV === "" || okV.includes("y"));
    const r = e.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) continue;
    const cs = getComputedStyle(e);
    if (cs.display === "none" || cs.visibility === "hidden" || +cs.opacity <= 0.01)
      continue;
    // « spill » = overflow visible : si un ancêtre défile sur cet axe,
    // le contenu débordant reste atteint par scroll. En x on exige une
    // BANDE courte (table, rangée de puces) : une grande pane qui
    // défile horizontalement pour révéler du texte spilled reste une
    // faute — le scroll y est le mécanisme naturel des flux verticals.
    const scroller = (axis) => {
      for (let a = e.parentElement; a && a !== document.body; a = a.parentElement) {
        const cs2 = getComputedStyle(a);
        const o = axis === "x" ? cs2.overflowX : cs2.overflowY;
        if (o !== "auto" && o !== "scroll") continue;
        if (axis === "y" || a.getBoundingClientRect().height <= 200) return true;
      }
      return false;
    };
    if (!okX && e.scrollWidth > e.clientWidth + TOL) {
      if (cs.overflowX === "visible" && !scroller("x"))
        bad.push({ e, kind: "spill-x", detail: `${e.scrollWidth}>${e.clientWidth}` });
      else if ((cs.overflowX === "hidden" || cs.overflowX === "clip") &&
               cs.textOverflow !== "ellipsis")
        bad.push({ e, kind: "clip-x", detail: `${e.scrollWidth}>${e.clientWidth}` });
      // auto|scroll : bande défilante voulue.
    }
    if (!okY && e.scrollHeight > e.clientHeight + TOL) {
      if (cs.overflowY === "visible" && !scroller("y"))
        bad.push({ e, kind: "spill-y", detail: `${e.scrollHeight}>${e.clientHeight}` });
      else if ((cs.overflowY === "hidden" || cs.overflowY === "clip") &&
               !(cs.webkitLineClamp && cs.webkitLineClamp !== "none"))
        bad.push({ e, kind: "clip-y", detail: `${e.scrollHeight}>${e.clientHeight}` });
    }
  }
  const set = new Set(bad.map((b) => b.e));
  const leaf = bad.filter((b) => {
    for (const d of b.e.querySelectorAll("*")) if (set.has(d)) return false;
    return true;
  });
  // Un fautif dont TOUT le débordement est porté par des sous-arbres
  // [data-lint-ok] (barre d'actions sticky, poignée, calque décoratif)
  // n'est pas une faute de ce conteneur : l'opt-out vise la source du
  // débordement, pas ses ancêtres. Un débordement sans aucun descendant
  // en cause (texte nu) n'est jamais excusé.
  const covered = (b) => {
    const e = b.e;
    const x = b.kind.endsWith("x");
    const limit = x ? e.getBoundingClientRect().right : e.getBoundingClientRect().bottom;
    let exemptCause = false, realCause = false;
    for (const d of e.querySelectorAll("*")) {
      if (!(d instanceof HTMLElement)) continue;
      const dr = d.getBoundingClientRect();
      const over = x ? dr.right > limit + TOL : dr.bottom > limit + TOL;
      if (!over) continue;
      const axis = x ? "x" : "y";
      const dov = d.closest("[data-lint-ok]");
      const dv = dov ? dov.getAttribute("data-lint-ok") || "" : null;
      if (dv !== null && (dv === "" || dv.includes(axis))) exemptCause = true;
      else realCause = true;
    }
    return exemptCause && !realCause;
  };
  return leaf.filter((b) => !covered(b)).map((b) => ({
    kind: b.kind, sel: label(b.e),
    text: snippet(b.e), detail: b.detail,
  }));
}

// ---------- exécution ----------
// Port éphémère via le helper partagé (même infra que les smokes/e2e) —
// pas de collision avec un autre worktree ou un process local.
process.chdir(CLIENT); // vite preview résout node_modules depuis cwd
const { base } = await startVitePreview();
const browser = await puppeteer.launch({
  executablePath: CHROME, headless: "new",
  args: ["--no-sandbox", "--disable-dev-shm-usage", "--font-render-hinting=none"],
});

const jobs = [];
for (const scen of SCENARIOS) for (const view of VIEWS) for (const theme of THEMES) {
  // Grand écran et étroit : sombre seulement (les écarts de thème se lisent
  // déjà en 1440) — sauf demande explicite d'un seul thème.
  if ((view === "wide" || view === "narrow") && theme === "light" && THEMES.length > 1) continue;
  for (const sc of SCREENS) {
    if (!sc.views.includes(view) || (sc.scen && !sc.scen.includes(scen))) continue;
    if (ONLY.length && !ONLY.some((o) => sc.id.includes(o))) continue;
    // Dimension agent : écrans de session × agents connus (scénario
    // real seul — le mock demo a des agents fixes). Un agent inconnu
    // de --agents est simplement ignoré côté scénario.
    const agents = scen === "real" && sc.agents ? AGENTS : [null];
    for (const agent of agents) jobs.push({ scen, view, theme, sc, agent });
  }
}
console.log(`${jobs.length} captures → ${OUT}`);
mkdirSync(OUT, { recursive: true });

async function shoot({ scen, view, theme, sc, agent }) {
  const v = VIEW[view];
  // Contexte de navigation dédié par capture : localStorage (thème,
  // langue, groupes, sessions ouvertes…) est isolé par origine —
  // sans lui, jusqu'à JOBS pages partagent le storage du browser et
  // une capture light peut écraser ac-theme pendant le boot d'une
  // capture dark (matrice thème non déterministe).
  // Tolérance à la cellule : TOUTE erreur de cette capture (page qui
  // n'ouvre pas, crash, timeout) est capturée dans `err` — la fournée
  // continue, l'échec est rapporté dans l'index et le résumé final.
  let ctx = null;
  let p = null;
  const errors = [];
  const fail = (err, m = null) => ({
    scen, view, theme, agent: agent ?? null, id: sc.id, title: sc.title,
    file: agent ? `${scen}/${agent}/${view}-${theme}/${sc.id}.webp` : `${scen}/${view}-${theme}/${sc.id}.webp`,
    ok: false, err, errors: errors.slice(0, 5), m,
  });
  try {
    ctx = await browser.createBrowserContext();
    p = await ctx.newPage();
  } catch (e) {
    await ctx?.close().catch(() => {});
    return fail(`newPage: ${String(e.message ?? e).split("\n")[0]}`);
  }
  p.on("pageerror", (e) => errors.push(e.message));
  p.on("error", (e) => errors.push(`page crash: ${e.message}`));
  if (v.mobile) {
    await p.setUserAgent("Mozilla/5.0 (Linux; Android 15; SM-S931B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36");
  }
  await p.setViewport({ width: v.w, height: v.h, deviceScaleFactor: v.dpr, isMobile: !!v.mobile, hasTouch: !!v.mobile });
  await p.evaluateOnNewDocument((theme, lang) => {
    try {
      localStorage.clear();
      localStorage.setItem("ac-theme", theme);
      localStorage.setItem("ac-lang", lang);
      localStorage.setItem("ac-hint-longpress", "1");
    } catch { /* iframes sandboxées */ }
  }, theme, LANG);
  await p.evaluateOnNewDocument(MOCK);
  await p.evaluateOnNewDocument(CAPS_PATCH);
  if (scen === "real") {
    // L'agent demandé est posé AVANT le scénario : il choisit les caps
    // des sessions ouvertes (AGENT_DEFS de ui-scenario.js).
    await p.evaluateOnNewDocument(
      `window.__GALLERY_AGENT = ${JSON.stringify(agent ?? "")};\n${SCENARIO_JS}`);
  }
  await p.evaluateOnNewDocument(ORCH_OVERLAY);
  const c = {
    p, s: SCEN[scen],
    hclick: (id) => p.evaluate((i) => document.getElementById(i)?.click(), id).then(() => sleep(500)),
    tap: async (sel) => { await p.waitForSelector(sel, { visible: true, timeout: 6000 }); await p.tap(sel); await sleep(450); },
    clickText: (sel, re) => p.evaluate((s, r) => {
      const el = [...document.querySelectorAll(s)].find((e) => new RegExp(r, "i").test(e.textContent));
      el?.click(); return !!el;
    }, sel, re).then(() => sleep(400)),
    open: async (sid) => {
      await p.evaluate((id) => document.querySelector(`.sess[data-sid="${id}"]`)?.click(), sid);
      await sleep(1200);
    },
    scroll: async (where) => {
      await p.evaluate((w) => { const e = document.getElementById("events"); if (e) e.scrollTop = w === "top" ? 0 : 1e9; }, where);
      await sleep(400);
    },
    ctx: async (sel) => {
      const el = await p.waitForSelector(sel, { visible: true, timeout: 6000 });
      const b = await el.boundingBox();
      await p.mouse.click(b.x + Math.min(60, b.width / 2), b.y + b.height / 2, { button: "right" });
      await sleep(350);
    },
  };
  const file = agent ? `${scen}/${agent}/${view}-${theme}/${sc.id}.webp` : `${scen}/${view}-${theme}/${sc.id}.webp`;
  mkdirSync(join(OUT, agent ? `${scen}/${agent}/${view}-${theme}` : `${scen}/${view}-${theme}`), { recursive: true });
  let ok = true, err = "";
  try {
    await p.goto(`${base}/${v.hash}`, { waitUntil: "networkidle0", timeout: 20000 });
    // Connexion auto (saved_connections du mock) ; repli formulaire
    // seulement si le formulaire est réellement affiché.
    await p.waitForSelector(".sess", { visible: true, timeout: 15000 }).catch(async () => {
      if (await p.$("#c-host:not([hidden])")) {
        await p.evaluate(() => { const h = document.getElementById("c-host"); h.value = "me@pi5.local"; document.getElementById("c-go").click(); });
      }
      await p.waitForSelector(".sess", { visible: true, timeout: 15000 });
    });
    await sleep(700);
    await sc.run(c);
    await sleep(450);
  } catch (e) {
    ok = false; err = String(e.message).split("\n")[0];
  }
  let m = null, lint = [];
  try {
    // Une seule injection : measure + lintOverflow sont sérialisées
    // dans la page (fonctions pures, aucun accès node).
    const audit = await p.evaluate(`(() => {
      ${measure.toString()}
      ${lintOverflow.toString()}
      return { m: measure(), lint: lintOverflow() };
    })()`);
    m = audit.m;
    lint = audit.lint;
  } catch { /* page cassée */ }
  // Mode --lint : le parcours du DOM est le test — pas de capture.
  if (!LINT)
    await p.screenshot({ path: join(OUT, file), type: "webp", quality: 82 }).catch((e) => { ok = false; err ||= e.message; });
  // ctx.close() ferme aussi la page — libère le storage isolé.
  await ctx.close().catch(() => {});
  const rec = { scen, view, theme, agent: agent ?? null, id: sc.id, title: sc.title, file, ok, err, errors: errors.slice(0, 5), m, lint };
  console.log(`${ok ? "✓" : "✗"} ${scen}/${agent ?? "-"}/${view}-${theme}/${sc.id}${err ? "  — " + err : ""}${lint.length ? `  (${lint.length} débord.)` : ""}`);
  return rec;
}

const results = [];
let next = 0;
await Promise.all(Array.from({ length: Math.max(1, JOBS) }, async () => {
  while (next < jobs.length) {
    const j = jobs[next++];
    // Une relance : sous charge parallèle, la connexion simulée peut
    // dépasser le délai d'attente des sessions (échec sans rapport
    // avec l'écran capturé). shoot() ne rejette jamais — une cellule
    // en échec est rapportée, jamais fatale pour la fournée.
    let r = await shoot(j);
    if (!r.ok) r = await shoot(j);
    results.push(r);
  }
}));
await browser.close();
// vite preview meurt avec le process (handler du helper startVitePreview).

// Mode --lint : verdict de test — chaque débordement est listé et
// fait échouer la commande (CI). Pas de manifeste : rien à fusionner.
if (LINT) {
  const dirty = results.filter((r) => r.lint?.length);
  const total = results.reduce((n, r) => n + (r.lint?.length ?? 0), 0);
  for (const r of dirty) {
    console.log(`✗ ${r.scen}/${r.agent ?? "-"}/${r.view}-${r.theme}/${r.id} — ${r.title}`);
    for (const l of r.lint)
      console.log(`    ${l.kind} ${l.sel} ${l.detail}${l.text ? ` «${l.text}»` : ""}`);
  }
  console.log(`Lint overflow : ${dirty.length}/${results.length} écrans en faute, ${total} éléments`);
  process.exit(dirty.length || results.some((r) => !r.ok) ? 1 : 0);
}

// Régénération partielle : les captures non refaites restent dans la
// galerie (même clé scénario/agent/vue/thème/écran = remplacée).
const key = (r) => `${r.scen}/${r.agent ?? "-"}/${r.view}-${r.theme}/${r.id}`;
const prev = existsSync(join(OUT, "manifest.json"))
  ? JSON.parse(readFileSync(join(OUT, "manifest.json"), "utf8")) : null;
if (prev && (ONLY.length || SCENARIOS.length < 2 || AGENTS.length < Object.keys(AGENT_LABELS).length ||
    VIEWS.length < 4 || THEMES.length < 2)) {
  const fresh = new Set(results.map(key));
  for (const r of prev.shots ?? []) if (!fresh.has(key(r))) results.push(r);
}
const allScen = [...new Set(results.map((r) => r.scen))];
const allAgents = [...new Set(results.map((r) => r.agent).filter(Boolean))];
const allViews = Object.keys(VIEW).filter((v) => results.some((r) => r.view === v));
const allThemes = ["dark", "light"].filter((t) => results.some((r) => r.theme === t));
const order = (r) => SCREENS.findIndex((s) => s.id === r.id);
const agentIdx = (a) => allAgents.indexOf(a);
results.sort((a, b) => allScen.indexOf(a.scen) - allScen.indexOf(b.scen) || order(a) - order(b) ||
  agentIdx(a.agent) - agentIdx(b.agent) ||
  allViews.indexOf(a.view) - allViews.indexOf(b.view) || allThemes.indexOf(a.theme) - allThemes.indexOf(b.theme));
const manifest = {
  generated_at: new Date().toISOString(), lang: LANG,
  scenarios: Object.fromEntries(allScen.map((s) => [s, SCEN[s].label])),
  agents: Object.fromEntries(allAgents.map((a) => [a, AGENT_LABELS[a] ?? a])),
  views: Object.fromEntries(allViews.map((v) => [v, VIEW[v].label])),
  themes: allThemes, shots: results,
};
writeFileSync(join(OUT, "manifest.json"), JSON.stringify(manifest, null, 1));
writeFileSync(join(OUT, "index.html"), readFileSync(join(HERE, "fixtures/ui-gallery.html"), "utf8")
  .replace("/*__MANIFEST__*/null", JSON.stringify(manifest)));
// Résumé final : X/Y capturées + liste des cellules en échec (une
// capture ratée ne tue pas la fournée — exigence du pipeline).
const failed = results.filter((r) => !r.ok);
console.log(`Terminé : ${results.length - failed.length}/${results.length} captures · ${join(OUT, "index.html")}`);
for (const f of failed) console.log(`  ✗ ${key(f)} — ${f.err}`);
