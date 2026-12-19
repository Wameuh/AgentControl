// Galerie UI : rend chaque écran du client dans plusieurs contextes
// (scénario × vue × thème) et produit une page index navigable pour
// relire l'interface d'un coup d'œil — revue UX, avant/après d'un
// changement, vérification d'un écran rarement visité.
//
//   npm run build && node tests/ui-gallery.mjs [options]
//
//   --out DIR          dossier de sortie (défaut ../ui-gallery)
//   --scenarios a,b    demo (mock des tests) · real (tests/fixtures/
//                      ui-scenario.js : parc réaliste) · old (parc
//                      real + démon sans frame_cap : bannière « démon
//                      obsolète » — écrans dédiés seulement) —
//                      défaut: real,demo,old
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
const SCENARIOS = list("scenarios", "real,demo,old");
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
// « old » = même parc que real, mais SANS le patch de capabilities :
// le mock annonce un démon 0.10.0 sans frame_cap → bannière « démon
// obsolète » + dialogues de mise à jour. Réservé aux écrans qui la
// capturent exprès (scen: ["old"]) — jamais mélangé à la matrice
// nominale, où la bannière fausserait toutes les mesures.
SCEN.old = { ...SCEN.real, label: "Réaliste — démon obsolète" };
const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
const SCENARIO_JS = readFileSync(join(HERE, "fixtures/ui-scenario.js"), "utf8");
// Version réelle du client en build (package.json) : le mock fige
// app_version et CAPS.version à 0.10.0 — sans patch, « À propos »
// affiche une version qui n'existe pas et le flux mineur
// client/démon n'est pas celui du build testé.
const VERSION = JSON.parse(
  readFileSync(join(CLIENT, "package.json"), "utf8")).version;
// app_version = identité du client — vraie quelle que soit la version
// du démon simulé (y compris le scénario « old » : client récent +
// démon ancien, exactement le cas que la bannière couvre).
const VERSION_PATCH = `(() => {
  const V = ${JSON.stringify(VERSION)};
  const ti = window.__TAURI_INTERNALS__; if (!ti) return;
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) =>
    cmd === "app_version" ? Promise.resolve(V) : inv(cmd, args, opts);
})();`;
// Capacités d'un démon COURANT, posées sur toutes les captures (demo
// comme real) : le mock partagé date d'avant frame_cap (#415/#421) —
// sans ce patch le client affiche la bannière « démon obsolète » et
// masque les fonctions récentes (steps, agent_caps, model_costs…).
// `version` est aussi alignée sur le client : daemon == client est la
// configuration nominale (le scénario « old » saute ce patch exprès).
// Volontairement dans la galerie, pas dans tauri-mock.js : les tests
// legacy gardent leur baseline. Les RPC correspondantes retombent
// sur le mock (null) si jamais sollicitées.
const CAPS_PATCH = `(() => {
  const V = ${JSON.stringify(VERSION)};
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const CUR = {
    frame_cap: true, supervised: true, queue_clear: true, queue_get: true,
    model_costs: true, usage_stats: true, agent_caps: true,
    daemon_logs: true, agent_install: true, model_catalog: true,
    steps: true, rollback: true, auth_agents: true,
  };
  // Deux formes de daemon_status : avec conn → objet status direct ;
  // sans conn → fusion {local: status, servers, sessions} itérée clé
  // par clé par le watchdog — y greffer des flags au premier niveau
  // créerait des « conns » fantômes (frame_cap, supervised…). On ne
  // patche donc que les objets qui SONT un status (version:string) ou
  // la sous-entrée .local.
  const patchStatus = (s) =>
    s && typeof s === "object" && typeof s.version === "string"
      ? { ...s, ...CUR, version: V } : s;
  const patch = (r) => {
    if (!r || typeof r !== "object") return r;
    if (r.local && typeof r.local === "object")
      return { ...r, local: patchStatus(r.local) };
    return patchStatus(r);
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
/** Section Paramètres par id data-sec — clic rail strict (rail-item
 *  absent = la section n'existe pas pour cet environnement). */
const goSec = (sec) => async (c) => {
  await c.hclick("tb-settings");
  const ok = await c.p.evaluate((s) => {
    const el = document.querySelector(`.s-rail-item[data-sec="${s}"]`);
    if (!el) return false;
    el.click();
    return true;
  }, sec);
  if (!ok) throw new Error(`goSec: rail ${sec} absente`);
  await sleep(500);
};
/** @type {{id:string,title:string,views:string[],scen?:string[],agents?:boolean,run:(c:any)=>Promise<void>}[]} */
// `agents: true` = écran dépendant de l'agent de la session ouverte
// (fil, sélecteurs mode/modèle/effort, permissions, syslines) — capturé
// une fois par agent de --agents dans le scénario real. Les écrans
// agent-agnostiques (réglages, backlog, repos, diagramme, dialogs)
// restent factorisés une seule fois.
const SCREENS = [
  // — desktop —
  { id: "accueil", title: "Accueil (aucune session ouverte)", views: D, run: async () => {} },
  // Scénario « old » : démon sans frame_cap ni version courante — la
  // bannière « démon obsolète » de la sidebar est le sujet de la
  // capture (régression layout dédiée, hors matrice nominale).
  { id: "vieux-demon", title: "Bannière « démon obsolète »", views: D, scen: ["old"], run: async () => {} },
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
    await c.p.evaluate(() => {
      const b = document.querySelector("#queue-bar button");
      if (!b) throw new Error("file-attente: #queue-bar button absent");
      b.click();
    });
    await sleep(400); } },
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
  // Section « Activité » (#541) : le graphe est en bas de la file —
  // scroll du conteneur puis survol au ~62 % → crosshair + tooltip.
  { id: "backlog-graphe", title: "Backlog — activité (axes, survol)", views: D, run: async (c) => {
    await c.hclick("sv-backlog");
    await c.p.waitForSelector("#bl-mcanvas", { timeout: 9000 });
    await c.p.evaluate(() => {
      const el = document.querySelector("#backlog-list");
      el.scrollTop = el.scrollHeight;
    });
    await sleep(400);
    const box = await c.p.evaluate(() => {
      const r = document.querySelector("#bl-mcanvas").getBoundingClientRect();
      return { x: r.left + r.width * 0.62, y: r.top + r.height / 2 };
    });
    await c.p.mouse.move(box.x, box.y);
    await sleep(300);
  } },
  { id: "backlog-graphe-grand", title: "Backlog — activité agrandie", views: ["desktop", "narrow"], run: async (c) => {
    await c.hclick("sv-backlog");
    await c.p.waitForSelector("#bl-m-expand", { timeout: 9000 });
    await c.p.click("#bl-m-expand");
    await sleep(500);
  } },
  { id: "diagramme", title: "Diagramme", views: D, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "parametres", title: "Paramètres — Général", views: ["desktop"], run: async (c) => { await c.hclick("tb-settings"); } },
  { id: "parametres-alertes", title: "Paramètres — Notifications", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-settings");
    const nav = await c.p.evaluate(() => {
      const el = document.querySelector('.s-rail-item[data-sec="s-sec-notif"]');
      if (!el) return false;
      el.click();
      return true;
    });
    if (!nav) throw new Error("parametres-alertes: entrée Notifications absente");
    await sleep(400); } },
  { id: "composants", title: "Composants", views: ["desktop"], run: async (c) => { await c.hclick("tb-components"); } },
  { id: "composant-parametres", title: "Composants — Configurer review-queue", views: ["desktop", "narrow"], run: async (c) => {
    await c.hclick("tb-components"); await sleep(500);
    // review-queue (internal, running, params) n'a qu'une action :
    // « Configurer » — la ligne .comp la contient par son nom.
    const clicked = await c.p.evaluate(() => {
      const row = [...document.querySelectorAll(".comp")]
        .find((e) => e.querySelector(".comp-name")?.textContent === "review-queue");
      const b = row?.querySelector(".comp-acts button");
      if (!b) return false;
      b.click();
      return true;
    });
    if (!clicked) throw new Error("composant-parametres: action « Configurer » de review-queue absente");
    await c.p.waitForSelector("#comp-params .pv-row", { visible: true, timeout: 6000 });
    await sleep(400);
  } },
  { id: "orchestrateur", title: "Orchestrateur (Configurer)", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-options"); await c.clickText("#tb-menu-pop button", "orchestrat|orchestr");
    await c.p.waitForSelector("#comp-params .pv-row", { visible: true, timeout: 6000 }); } },
  { id: "connexion", title: "Connexion au démon", views: ["desktop"], run: async (c) => { await c.hclick("btn-connect"); } },
  { id: "appairage", title: "Appairer un appareil (QR)", views: ["desktop"], run: async (c) => {
    await c.hclick("btn-connect"); await c.p.waitForSelector(".cv-qr", { visible: true, timeout: 6000 });
    await c.p.click(".cv-qr"); await c.p.waitForSelector("#dlg-qr[open]", { timeout: 6000 });
    await c.p.click("#qr-gen").catch(() => {}); await sleep(800); } },
  { id: "logs", title: "Logs", views: ["desktop"], run: async (c) => { await c.hclick("tb-logs"); } },
  { id: "stats", title: "Stats d'usage", views: D, run: async (c) => {
    await c.hclick("tb-stats"); await sleep(700);
    // Déplie le premier jour pour montrer agents/modèles.
    await c.p.evaluate(() => document.querySelector(".stats-day")?.click()); await sleep(300);
    // Survol du graphe : crosshair + tooltip (jour proche du pic mocké).
    const box = await c.p.$eval("#stats-chart", (el) => {
      const r = el.getBoundingClientRect();
      return { x: r.left, y: r.top, w: r.width, h: r.height };
    });
    await c.p.mouse.move(box.x + box.w * 0.74, box.y + box.h * 0.42);
    await sleep(300);
  } },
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
  // Tap tactile sur le canvas → même tooltip que le survol souris.
  { id: "m-backlog-tip", title: "Backlog — activité (tap)", views: A, run: async (c) => {
    await c.hclick("sv-backlog");
    await c.p.waitForSelector("#bl-mcanvas", { timeout: 9000 });
    await c.p.evaluate(() => {
      const el = document.querySelector("#backlog-list");
      el.scrollTop = el.scrollHeight;
    });
    await sleep(400);
    const box = await c.p.evaluate(() => {
      const r = document.querySelector("#bl-mcanvas").getBoundingClientRect();
      return { x: r.left + r.width * 0.62, y: r.top + r.height / 2 };
    });
    await c.p.touchscreen.tap(box.x, box.y);
    await sleep(300);
  } },
  { id: "m-diagramme", title: "Diagramme", views: A, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "m-fichiers", title: "Fichiers", views: A, agents: true, run: async (c) => {
    await c.open(c.s.main); await c.tap("#m-sbar-title");
    await c.clickText("#dlg-session .ss-act", "fichier|files|datei|archiv"); await sleep(700); } },
  { id: "m-parametres", title: "Paramètres", views: A, run: async (c) => {
    await c.tap("#tb-more"); await c.clickText("#omenu .om-item", "param|settings|einstell|ajustes|régl"); } },
  { id: "m-stats", title: "Stats d'usage", views: A, run: async (c) => {
    await c.tap("#tb-more"); await c.clickText("#omenu .om-item", "stats|usage|nutzung|estad"); await sleep(700);
    // Tap tactile sur le graphe → tooltip épinglé (sticky).
    await c.tap("#stats-chart");
  } },
  // ══ Couverture #497 — vues, dialogues et états manquants ══════════
  // — Paramètres : sections au-delà de Général/Notifications —
  { id: "parametres-apparence", title: "Paramètres — Apparence", views: ["desktop"], run: goSec("s-sec-appearance") },
  { id: "parametres-chat", title: "Paramètres — Chat", views: ["desktop"], run: goSec("s-sec-chat") },
  { id: "parametres-fichiers", title: "Paramètres — Fichiers", views: ["desktop"], run: goSec("s-sec-files") },
  { id: "parametres-diag", title: "Paramètres — Diagnostic", views: ["desktop"], run: goSec("s-sec-diag") },
  // Réglages modifiés puis navigation → dialogue « modifications non
  // enregistrées » (askUnsaved, core/unsaved.ts).
  { id: "parametres-non-sauve", title: "Paramètres — modifications non sauvegardées", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-settings"); await sleep(400);
    const toggled = await c.p.evaluate(() => {
      const box = document.querySelector(
        '#s-sec-general .s-sec-body input[type="checkbox"], #s-sec-appearance .s-sec-body input[type="checkbox"]');
      if (!box) return false;
      box.click();
      return true;
    });
    if (!toggled) throw new Error("parametres-non-sauve: aucune case à cocher");
    await sleep(300);
    // requestClose → askUnsaved : la fermeture des Réglages avec des
    // modifications sales est ce qui déclenche dlg-unsaved.
    await c.hclick("tb-settings");
    await c.p.waitForSelector("#dlg-unsaved[open]", { timeout: 6000 });
    await sleep(400);
  } },
  // — Messages épinglés (list_pinned mocké sur r5) —
  { id: "epingles", title: "Messages épinglés", views: D, scen: ["real"], run: async (c) => {
    await c.open("r5"); await c.scroll("bottom");
    await c.hclick("btn-pins");
    await c.waitSel("#pins-panel:not([hidden])");
  } },
  // — Stats d'usage : couverte par « stats » / « m-stats » (#499 —
  //     la refonte a remplacé la série 14 j de #497 par le mock
  //     tauri-mock + scénario real, avec jour déplié) —
  // — Mémoire du client (clic sur #sb-stats → dlg-mem) —
  { id: "memoire", title: "Mémoire client (dlg-mem)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main);
    const ok = await c.p.evaluate(() => {
      // Desktop : segment #sb-mem ; web : #sb-stats entier (meminfo.ts).
      const el = document.getElementById("sb-mem") ?? document.getElementById("sb-stats");
      if (!el) return false;
      el.click();
      return true;
    });
    if (!ok) throw new Error("memoire: #sb-stats absent");
    await c.p.waitForSelector("#dlg-mem[open]", { timeout: 6000 });
    await sleep(400);
  } },
  // — Capacités agents (dlg-agentcaps, bouton header) —
  { id: "capacites-agent", title: "Capacités de l'agent", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open("r15");
    await c.hclick("btn-agent-caps");
    await c.p.waitForSelector("#dlg-agentcaps[open]", { timeout: 6000 });
    await sleep(500);
  } },
  // — Reprise d'une session native (dlg-resume, list_native_sessions) —
  // Le picker s'ouvre via la commande compositeur `/resume`.
  { id: "reprise-native", title: "Reprendre une session native", views: ["desktop"], scen: ["real"], run: async (c) => {
    // r17 (claude, morte) : /resume n'est pas proposé par les agents
    // vivants du mock — sur session morte le composer l'accepte et le
    // picker s'ouvre (list_native_sessions mocké → contenu identique).
    await c.open("r17"); await c.scroll("bottom");
    await c.p.click("#input");
    await c.p.keyboard.type("/resume");
    await sleep(400);
    // sendInput intercepte les builtins (« /resume » → picker natif)
    // — clic #btn-send déterministe (Enter peut être capté par la
    // palette d'autocomplétion #cmd-ac).
    await c.p.evaluate(() => document.getElementById("btn-send")?.click());
    await c.p.waitForSelector("#dlg-resume[open]", { timeout: 8000 });
    await sleep(900); // list_native_sessions mocké → liste rendue
  } },
  // — Premier post (dlg-first, first_post mocké) —
  { id: "premier-post", title: "Premier post (dlg-first)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open("r17");
    const vis = await c.p.evaluate(() => {
      const b = document.getElementById("btn-first");
      if (!b || b.hidden) return false;
      b.click();
      return true;
    });
    if (!vis) throw new Error("premier-post: #btn-first absent ou masqué");
    await c.p.waitForSelector("#dlg-first[open]", { timeout: 6000 });
    await sleep(500);
  } },
  // — Ré-authentification (dlg-auth, session r17 morte sur auth) —
  { id: "reauth", title: "Reconnexion agent (dlg-auth)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open("r17"); await c.scroll("bottom");
    await c.hclick("btn-auth");
    await c.p.waitForSelector("#dlg-auth[open]", { timeout: 6000 });
    await sleep(900); // auth_agent_status/login/get mockés
  } },
  // — Terminal PTY (term_open mocké + trames term-data injectées) —
  { id: "terminal", title: "Terminal PTY", views: D, scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.scroll("bottom");
    await c.hclick("btn-term");
    await c.waitSel("#term-panel:not([hidden])");
    await c.p.evaluate(() => {
      const G = window.__GAL;
      if (G?.emit) {
        // payload.data = base64 (b64dec côté terminal.ts) ; enveloppe
        // {event, payload} exigée par les listeners `listen`.
        const txt = "$ cargo test -p agentcontrol-daemon\n" +
          "   Compiling agentcontrol-daemon v0.3.0\n" +
          "    Finished test profile\n" +
          "     Running unittests src/lib.rs\n\n" +
          "test result: ok. 42 passed; 0 failed\n$ \n";
        G.emit("term-data", { term: "t-gal1", data: btoa(txt) });
      }
    });
    await sleep(600);
  } },
  // — Palette fichiers Ctrl+P (find_files + list_dir mockés) —
  { id: "palette-fichiers", title: "Palette Ctrl+P (fichiers)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.scroll("bottom");
    await c.key("ctrl+p");
    await c.p.keyboard.type("maintainer");
    await c.waitSel("#qo-list .qo-row", 8000);
    await sleep(400);
  } },
  // — Arborescence détachée (ft-float) : fichiers ouverts puis le
  // panneau est détaché par son bouton de flottement.
  { id: "arbre-flottant", title: "Arborescence détachée", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-files"); await sleep(700);
    const ok = await c.p.evaluate(() => {
      // Bouton « détacher » du panneau fichiers (data-i18n tree_float
      // ou icône pop-out) — on cherche parmi les actions du panneau.
      const btns = [...document.querySelectorAll(
        "#file-panel button, #files-panel button, .fp-acts button")];
      const b = btns.find((x) => /float|pop|détach|detach/i.test(
        (x.title || "") + " " + (x.dataset.i18nTitle || "") + " " + x.id));
      if (b) { b.click(); return true; }
      // Repli : double-clic sur l'en-tête du panneau arbre.
      const head = document.querySelector("#file-panel .fp-head, #files-panel .fp-head");
      if (head) { head.dispatchEvent(new MouseEvent("dblclick", { bubbles: true })); return true; }
      return false;
    });
    if (!ok) throw new Error("arbre-flottant: pas de contrôle de détachement");
    await c.waitSel("#ft-float:not([hidden])", 6000);
  } },
  // — Visionneuse : contenus réels (README.md via mock, PDF, image) —
  { id: "visionneuse-md", title: "Visionneuse — Markdown", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-files"); await sleep(700);
    await c.p.evaluate(() => {
      const node = [...document.querySelectorAll(".fnode")]
        .find((e) => /AGENTS\.md|README|maintainer\.md/i.test(e.textContent));
      if (!node) throw new Error("visionneuse-md: fichier introuvable");
      node.click();
    });
    // Le contenu doit être réellement rendu (rendu Markdown), pas un
    // viewer vide — sinon la capture ne couvre rien.
    await c.p.waitForFunction(() => {
      const v = document.querySelector("#file-view, .fv-view, #viewer, .md-view");
      return v && (v.textContent ?? "").trim().length > 60;
    }, { timeout: 10000 });
    await sleep(400);
  } },
  // — Suppression de session (dlg-sessdel via menu contextuel) —
  { id: "suppression-session", title: "Suppression de session (dlg-sessdel)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.ctx(`.sess[data-sid="r16"]`);
    await c.clickText("#sctx *", "supprim|delete|retirer|remove|lösch|entfern|elimin");
    await c.p.waitForSelector("#dlg-sessdel[open]", { timeout: 6000 });
    await sleep(400);
  } },
  // — Dissolution de groupe (dlg-grpdel via menu contextuel du groupe) —
  { id: "suppression-groupe", title: "Dissolution de groupe (dlg-grpdel)", views: ["desktop"], scen: ["real"], run: async (c) => {
    const sel = await c.p.evaluate(() => {
      // Groupes nommés = lignes .grp-sub (en-tête .grp-name) ; les
      // sessions regroupées vivent dessous. On marque la ligne du
      // groupe « AgentControl » pour le clic droit.
      const heads = [...document.querySelectorAll(".grp-sub, .grp")]
        .filter((h) => /AgentControl/i.test(h.textContent));
      if (!heads.length) return null;
      heads[0].setAttribute("data-gal-grp", "1");
      return "[data-gal-grp='1']";
    });
    if (!sel) throw new Error("suppression-groupe: aucun en-tête de groupe");
    await c.ctx(sel);
    await c.clickText("#sctx *", "supprimer le groupe|delete group|gruppe löschen|eliminar grupo|supprimer");
    await c.p.waitForSelector("#dlg-grpdel[open], #dlg-group[open]", { timeout: 6000 });
    await sleep(400);
  } },
  // — Menu ⋮ de la session (chat-more : modèle/mode/effort…) —
  { id: "menu-chat-plus", title: "Menu ⋮ de la conversation", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.scroll("bottom");
    await c.hclick("chat-more");
    await c.waitSel("#ch-more-pop:not([hidden])");
    await sleep(400);
  } },
  // — Fusion de modèles (dlg-fusion via model-select « __fusion ») —
  { id: "fusion-modeles", title: "Fusion de modèles (dlg-fusion)", views: ["desktop"], scen: ["real"], run: async (c) => {
    await c.open(c.s.main); await c.scroll("bottom");
    const ok = await c.p.evaluate(() => {
      const sel = document.getElementById("model-select");
      if (!sel) return false;
      sel.value = "__fusion";
      sel.dispatchEvent(new Event("change", { bubbles: true }));
      return true;
    });
    if (!ok) throw new Error("fusion-modeles: #model-select absent");
    await c.p.waitForSelector("#dlg-fusion[open]", { timeout: 6000 });
    await sleep(600);
  } },
  // — Vue plugin iframe (composant vue:true + cap plugin_views) —
  { id: "vue-plugin", title: "Vue plugin (iframe)", views: ["desktop"], scen: ["real"],
    pluginPage: true,
    env: { pluginComponent: {
      name: "gal-board", kind: "process", autostart: true,
      description: "Tableau de bord plugin (fixture galerie)",
      source: "components.toml", view: true,
      spec: { name: "gal-board", kind: "process",
        command: ["sleep", "infinity"], env: {}, cwd: null,
        autostart: true, restart: "always", restart_sec: 5,
        healthcheck: { kind: "none" }, description: null },
      status: { state: "running", health: "ok", pid: 5150, uptime_s: 8400 },
    } },
    run: async (c) => {
      // connKey = conn de la session courante (components.ts) — sans
      // session ouverte la capability plugin_views n'est pas résolue.
      await c.open(c.s.main);
      await c.hclick("tb-components"); await sleep(1000);
      const probe = await c.p.evaluate(() => {
        const row = [...document.querySelectorAll(".comp")]
          .find((e) => /gal-board/.test(e.textContent));
        return {
          row: !!row,
          btns: row ? [...row.querySelectorAll(".comp-acts button, button")]
            .map((b) => `${b.id}|${b.title}|${b.textContent.trim().slice(0, 20)}|${b.disabled}`) : [],
          comps: document.querySelectorAll(".comp").length,
        };
      });
      if (!probe.row) throw new Error(`vue-plugin: gal-board absent (${probe.comps} comps)`);
      const clicked = await c.p.evaluate(() => {
        const row = [...document.querySelectorAll(".comp")]
          .find((e) => /gal-board/.test(e.textContent));
        const b = [...row.querySelectorAll("button")]
          .find((x) => /vue|view|panel|ouvrir|open/i.test(
            (x.textContent || "") + " " + (x.title || "") + " " + x.id + " " + (x.dataset.icon || "")));
        if (b && !b.disabled) { b.click(); return b.title || b.id || "btn"; }
        return null;
      });
      if (!clicked) throw new Error(`vue-plugin: bouton vue absent (${probe.btns.join(" ; ")})`);
      await sleep(300);
      const opened = await c.p.evaluate(() => ({
        pv: !document.getElementById("plugin-view")?.hidden,
        iframe: !!document.querySelector("#plugin-view iframe"),
      }));
      const dbg = await c.p.evaluate(() => ({
        pvHidden: document.getElementById("plugin-view")?.hidden,
        toasts: [...document.querySelectorAll("#toasts *")]
          .map((e) => e.textContent.trim()).filter(Boolean).slice(-3),
      }));
      if (!opened.pv) throw new Error(
        `vue-plugin: plugin-view non ouvert (clic ${clicked}) ` +
        `pvHidden=${dbg.pvHidden} toasts=${JSON.stringify(dbg.toasts)}`);
      await c.waitSel("#plugin-view:not([hidden]) iframe", 8000);
      await sleep(1500); // token + navigation iframe
    } },
  // — États connexion —
  { id: "premier-lancement", title: "Premier lancement (aucune connexion)", views: D, scen: ["real"],
    env: { noConns: true }, waitSel: "#c-host", settle: 2500, run: async () => {} },
  { id: "etat-deconnecte", title: "Déconnecté / reconnexion", views: ["desktop"], scen: ["real"],
    env: { offline: true }, waitSel: "body", settle: 4000, run: async () => {} },
  // — Mises à jour : panneau #upd-pop via le menu Options (le chip
  // .tb-update n'existe que si remote > app locale — ici remote 0.11
  // > mock 0.10 le fait aussi apparaître dans la titlebar). —
  { id: "maj-panel", title: "Panneau mises à jour", views: ["desktop"], scen: ["real"],
    env: { remoteVersion: "0.11.0" }, settle: 2000,
    run: async (c) => {
      await c.hclick("tb-options");
      await c.clickText("#tb-menu-pop button, #tb-menu-pop *", "update|à jour|maj|mise à jour|actua");
      await c.waitSel("#upd-pop:not([hidden])", 6000);
      // « Vérifier » pour remplir versions locales/distantes.
      await c.p.click("#upd-check").catch(() => {});
      await sleep(1500);
    } },
  // dlg-outdated = démon PLUS RÉCENT que le client (conn-view.ts) —
  // daemonVersion 0.12 > client 0.11 ; un démon plus vieux ouvrirait
  // dlg-dupdate à la place (autre dialogue, autre état).
  { id: "dlg-demo-obsolete", title: "Démon obsolète (dlg-outdated)", views: ["desktop"], scen: ["real"],
    // remoteVersion fixé : showOutdated() sonde les releases avant
    // d'ouvrir — sans stub fetch le réseau réel rend la cellule non
    // hermétique (et installe le stub une fois pour la page).
    env: { daemonVersion: "0.12.0", remoteVersion: "0.12.0" },
    waitSel: "#dlg-outdated[open]", settle: 3500,
    run: async () => {} },
  // ══ Android — états additionnels ══════════════════════════════════
  // Vue Groupes de l'accueil (ac-home-mode=group + seg #m-home-seg).
  { id: "m-groupes", title: "Accueil — vue Groupes", views: A, scen: ["real"],
    ls: { "ac-home-mode": "group" }, settle: 1200, run: async () => {} },
  // Appui long sur un message → menu contextuel msg-actions (#evctx).
  // Le long-press tactile est reconnu par l'OS (contextmenu synthétisé
  // par Chrome) — on dispatche l'événement sur .ev.msg, même chemin
  // que chat-view.ts → openMsgCtx.
  { id: "m-actions-message", title: "Appui long — actions message", views: A, scen: ["real"],
    agents: true, run: async (c) => {
      await c.open(c.s.main); await c.scroll("bottom");
      const ok = await c.p.evaluate(() => {
        const msg = document.querySelector("#events .ev.msg");
        if (!msg) return false;
        const r = msg.getBoundingClientRect();
        msg.dispatchEvent(new MouseEvent("contextmenu", {
          bubbles: true, cancelable: true,
          clientX: r.x + r.width / 2, clientY: r.y + r.height / 2 }));
        return true;
      });
      if (!ok) throw new Error("m-actions-message: aucun .ev.msg dans le fil");
      await c.waitSel("#evctx:not([hidden])", 6000);
      await sleep(400);
    } },
  // Toasts d'aide visibles (harnais : ac-hint-longpress non posé).
  { id: "m-hints", title: "Indices d'aide (toasts)", views: A, scen: ["real"],
    hints: true, agents: true, settle: 2500,
    run: async (c) => { await c.open(c.s.main); await c.scroll("bottom"); } },
  // Pièces jointes : bouton trombone si la capacité write_file est là.
  { id: "m-pieces-jointes", title: "Compositeur — pièces jointes", views: A, scen: ["real"],
    agents: true, run: async (c) => {
      await c.open(c.s.main);
      const ok = await c.p.evaluate(() => {
        const b = document.getElementById("btn-attach");
        if (!b || b.hidden) return false;
        b.click(); return true;
      });
      if (!ok) throw new Error("m-pieces-jointes: #btn-attach masqué");
      await sleep(600);
    } },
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

// Sanity de capture : le thème réellement appliqué (classe .light sur
// <html> — ce que l'utilisateur voit, pas la valeur demandée) et la
// quantité de contenu texte. Utilisé pour refuser les pages blanches
// et les captures au mauvais thème (race localStorage entre pages
// parallèles — régression possible même avec contextes isolés).
function sanity() {
  return {
    themeLight: document.documentElement.classList.contains("light"),
    textLen: (document.body?.innerText ?? "").trim().length,
  };
}

// ---------- exécution ----------
// Port éphémère via le helper partagé (même infra que les smokes/e2e) —
// pas de collision avec un autre worktree ou un process local.
process.chdir(CLIENT); // vite preview résout node_modules depuis cwd
const { server, base } = await startVitePreview();
const launchBrowser = () => puppeteer.launch({
  executablePath: CHROME, headless: "new",
  args: ["--no-sandbox", "--disable-dev-shm-usage", "--font-render-hinting=none"],
});
let browser = await launchBrowser();
// Chrome peut mourir en cours de fournée (OOM, crash GPU under load) :
// sans relance, chaque cellule restante échoue en « Connection
// closed » — bruit sans valeur. Un seul relaunch partagé entre les
// workers ; s'il échoue, les cellules rapportent l'erreur normalement.
let relaunching = null;
const ensureBrowser = async () => {
  if (browser.isConnected()) return;
  relaunching ??= launchBrowser()
    .then((b) => { browser = b; })
    .finally(() => { relaunching = null; });
  await relaunching;
};

const jobs = [];
for (const scen of SCENARIOS) for (const view of VIEWS) for (const theme of THEMES) {
  // Grand écran et étroit : sombre seulement (les écarts de thème se lisent
  // déjà en 1440) — sauf demande explicite d'un seul thème.
  if ((view === "wide" || view === "narrow") && theme === "light" && THEMES.length > 1) continue;
  for (const sc of SCREENS) {
    if (!sc.views.includes(view) || (sc.scen && !sc.scen.includes(scen))) continue;
    // « old » est opt-in par écran : sans garde, tout écran sans `scen`
    // tournerait aussi sous le vieux démon et doublerait la matrice.
    if (scen === "old" && !(sc.scen ?? []).includes("old")) continue;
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
  await p.evaluateOnNewDocument((theme, lang, freeze, ls, hints) => {
    try {
      localStorage.clear();
      localStorage.setItem("ac-theme", theme);
      localStorage.setItem("ac-lang", lang);
      // ac-hint-longpress gèle les toasts d'aide ; l'écran qui veut les
      // montrer (sc.hints) saute ce gel.
      if (!hints) localStorage.setItem("ac-hint-longpress", "1");
      for (const [k, v] of Object.entries(ls ?? {})) localStorage.setItem(k, v);
      // Scénario « old » : gèle les mises à jour pour que le dialogue
      // « mettre à jour le démon » ne recouvre pas la bannière que la
      // capture veut montrer (la bannière reste, elle ne dépend pas
      // du freeze).
      if (freeze) localStorage.setItem("ac-updfreeze", "1");
    } catch { /* iframes sandboxées */ }
  }, theme, LANG, scen === "old", sc.ls ?? {}, sc.hints === true);
  await p.evaluateOnNewDocument(MOCK);
  await p.evaluateOnNewDocument(VERSION_PATCH);
  // « old » garde le mock tel quel : démon 0.10.0 sans frame_cap.
  if (scen !== "old") await p.evaluateOnNewDocument(CAPS_PATCH);
  if (scen === "real" || scen === "old") {
    // L'agent demandé est posé AVANT le scénario : il choisit les caps
    // des sessions ouvertes (AGENT_DEFS de ui-scenario.js). sc.env
    // devient window.__GAL_ENV — monde mutable lu par le mock
    // (connexion, offline, plugin, auth, stats…).
    await p.evaluateOnNewDocument(
      `window.__GALLERY_AGENT = ${JSON.stringify(agent ?? "")};\n` +
      `window.__GAL_ENV = ${JSON.stringify(sc.env ?? {})};\n${SCENARIO_JS}`);
  }
  // Vue plugin iframe : la page /plugin/<name>/ n'existe pas dans le
  // preview — on la remplace par une fixture HTML servie par
  // interception (dashboard sobre, assez de contenu pour valider).
  if (sc.pluginPage) {
    await p.setRequestInterception(true);
    p.on("request", (r) => {
      if (r.url().includes("/plugin/")) {
        r.respond({ status: 200, contentType: "text/html", body:
          `<!doctype html><meta charset="utf-8"><style>
           body{margin:0;background:#14171c;color:#dde3ea;font:14px system-ui;
                display:grid;place-items:center;height:100vh}
           .card{background:#1d232b;border:1px solid #2c3540;border-radius:12px;
                 padding:28px 36px;max-width:420px}
           h1{font-size:18px;margin:0 0 6px}p{margin:4px 0;color:#9aa7b4;font-size:13px}
           .row{display:flex;gap:10px;margin-top:16px}
           button{background:#3b82f6;color:#fff;border:0;border-radius:8px;
                  padding:8px 14px;font:inherit;cursor:pointer}
           button.ghost{background:#2c3540}
           </style>
           <div class="card"><h1>gal-board</h1>
           <p>Tableau de bord du composant plugin — fixture galerie.</p>
           <p>Sessions actives : 3 · File : 2 en attente</p>
           <div class="row"><button>Actualiser</button>
           <button class="ghost">Détails</button></div></div>` })
          .catch(() => {});
      } else r.continue().catch(() => {});
    });
  }
  await p.evaluateOnNewDocument(ORCH_OVERLAY);
  const c = {
    p, s: SCEN[scen],
    // Helpers stricts : un clic sans effet ne doit plus passer pour
    // un ✓ — l'élément absent ou l'écran attendu manquant = échec de
    // la capture (revue retentée une fois par la boucle, puis ✗).
    hclick: async (id) => {
      const found = await p.evaluate((i) => {
        const e = document.getElementById(i);
        if (!e) return false;
        e.click();
        return true;
      }, id);
      if (!found) throw new Error(`hclick: #${id} absent du DOM`);
      await sleep(500);
    },
    tap: async (sel) => { await p.waitForSelector(sel, { visible: true, timeout: 6000 }); await p.tap(sel); await sleep(450); },
    clickText: async (sel, re) => {
      const found = await p.evaluate((s, r) => {
        const el = [...document.querySelectorAll(s)].find((e) => new RegExp(r, "i").test(e.textContent));
        if (!el) return false;
        el.click();
        return true;
      }, sel, re);
      if (!found) throw new Error(`clickText: «${re}» introuvable dans ${sel}`);
      await sleep(400);
    },
    waitSel: async (sel, ms = 6000) => {
      await p.waitForSelector(sel, { visible: true, timeout: ms });
      await sleep(350);
    },
    // Appui long tactile (msg-actions Android) : touchStart → attente
    // → touchEnd via CDP — le tap() de puppeteer est trop court pour
    // les gestes longue-durée.
    hold: async (sel, ms = 700) => {
      const el = await p.waitForSelector(sel, { visible: true, timeout: 6000 });
      const b = await el.boundingBox();
      if (!b) throw new Error(`hold: ${sel} sans bounding box`);
      const x = b.x + b.width / 2, y = b.y + b.height / 2;
      const cdp = await p.createCDPSession();
      await cdp.send("Input.dispatchTouchEvent",
        { type: "touchStart", touchPoints: [{ x, y }] });
      await sleep(ms);
      await cdp.send("Input.dispatchTouchEvent",
        { type: "touchEnd", touchPoints: [] });
      await sleep(450);
    },
    key: async (combo) => {
      const [mod, k] = combo.split("+");
      if (mod) await p.keyboard.down(mod === "ctrl" ? "Control" : mod);
      await p.keyboard.press(k);
      if (mod) await p.keyboard.up(mod === "ctrl" ? "Control" : mod);
      await sleep(400);
    },
    open: async (sid) => {
      const found = await p.evaluate((id) => {
        const el = document.querySelector(`.sess[data-sid="${id}"]`);
        if (!el) return false;
        el.click();
        return true;
      }, sid);
      if (!found) throw new Error(`open: session ${sid} absente de la sidebar`);
      await sleep(1200);
      // L'ouverture pose .active sur la ligne cliquée (setActiveRow,
      // chat-view.openInner) — son absence = la session ne s'est pas
      // ouverte, pas un état à capturer.
      const active = await p.evaluate((id) =>
        !!document.querySelector(`.sess[data-sid="${id}"].active`), sid);
      if (!active) throw new Error(`open: ${sid} n'est pas devenue active`);
    },
    scroll: async (where) => {
      const has = await p.evaluate((w) => {
        const e = document.getElementById("events");
        if (!e) return false;
        e.scrollTop = w === "top" ? 0 : 1e9;
        return true;
      }, where);
      if (!has) throw new Error("scroll: #events absent (aucune session ouverte ?)");
      await sleep(400);
    },
    // Clic droit contextuel : le vrai mouse.right, puis vérification
    // que le menu attendu est bien apparu — sinon repli sur un
    // contextmenu synthétique aux mêmes coordonnées, puis échec franc
    // si le menu ne s'ouvre toujours pas (les actions derrière les
    // menus contextuels ne doivent plus échapper à la revue en silence).
    ctx: async (sel, menu = "#sctx") => {
      const el = await p.waitForSelector(sel, { visible: true, timeout: 6000 });
      const b = await el.boundingBox();
      if (!b) throw new Error(`ctx: ${sel} sans bounding box`);
      const x = b.x + Math.min(60, b.width / 2);
      const y = b.y + b.height / 2;
      const shown = `${menu}:not([hidden])`;
      const opened = async (ms) =>
        p.waitForSelector(shown, { visible: true, timeout: ms })
          .then(() => true).catch(() => false);
      await p.mouse.click(x, y, { button: "right" });
      if (!(await opened(1200))) {
        await p.evaluate((x, y) => {
          const t = document.elementFromPoint(x, y) ?? document.body;
          t.dispatchEvent(new MouseEvent("contextmenu",
            { bubbles: true, cancelable: true, clientX: x, clientY: y }));
        }, x, y);
        if (!(await opened(1500)))
          throw new Error(`ctx: menu ${menu} ne s'est pas ouvert (${sel})`);
      }
      await sleep(350);
    },
  };
  const file = agent ? `${scen}/${agent}/${view}-${theme}/${sc.id}.webp` : `${scen}/${view}-${theme}/${sc.id}.webp`;
  mkdirSync(join(OUT, agent ? `${scen}/${agent}/${view}-${theme}` : `${scen}/${view}-${theme}`), { recursive: true });
  let ok = true, err = "";
  try {
    const resp = await p.goto(`${base}/${v.hash}`, { waitUntil: "networkidle0", timeout: 20000 });
    // Page d'erreur servie (preview mort, mauvais build, 404) : ne pas
    // capturer — c'est exactement le faux vert « page blanche ✓ » de
    // la revue (port squatté par un preview orphelin).
    if (resp && resp.status() >= 400)
      throw new Error(`HTTP ${resp.status()} sur ${base}`);
    // Connexion auto (saved_connections du mock) ; repli formulaire
    // seulement si le formulaire est réellement affiché. sc.waitSel
    // remplace le sélecteur « connecté » pour les écrans d'état
    // (premier lancement, déconnecté) où .sess n'existe jamais.
    const bootSel = sc.waitSel ?? ".sess";
    await p.waitForSelector(bootSel, { visible: true, timeout: 15000 }).catch(async () => {
      if (await p.$("#c-host:not([hidden])")) {
        await p.evaluate(() => { const h = document.getElementById("c-host"); h.value = "me@pi5.local"; document.getElementById("c-go").click(); });
      }
      await p.waitForSelector(bootSel, { visible: true, timeout: 15000 });
    });
    await sleep(sc.settle ?? 700);
    await sc.run(c);
    await sleep(sc.settle2 ?? 450);
  } catch (e) {
    ok = false; err = String(e.message).split("\n")[0];
  }
  let m = null, lint = [], sn = null;
  try {
    // Une seule injection : measure + lintOverflow + sanity sont
    // sérialisées dans la page (fonctions pures, aucun accès node).
    const audit = await p.evaluate(`(() => {
      ${measure.toString()}
      ${lintOverflow.toString()}
      ${sanity.toString()}
      return { m: measure(), lint: lintOverflow(), sanity: sanity() };
    })()`);
    m = audit.m;
    lint = audit.lint;
    sn = audit.sanity;
  } catch { /* page cassée */ }
  // Validation de la capture : une page blanche/quasi-vide ou un
  // thème différent de celui demandé ne peut pas être marquée ✓ —
  // c'est un échec de cellule, pas une entrée de galerie.
  if (ok && sn) {
    const wantLight = theme === "light";
    if (sn.themeLight !== wantLight)
      { ok = false; err = `thème appliqué ≠ demandé (light=${sn.themeLight}, demandé=${wantLight})`; }
    else if (sn.textLen < 40 || (m && m.controls < 3))
      { ok = false; err = `page quasi vide (${sn.textLen} car., ${m?.controls ?? 0} contrôles)`; }
  } else if (ok && !sn) {
    ok = false; err = "audit impossible (page cassée)";
  }
  // Mode --lint : le parcours du DOM est le test — pas de capture.
  if (!LINT) {
    const shot = await p.screenshot({ type: "webp", quality: 82 })
      .catch((e) => { ok = false; err ||= e.message; return null; });
    if (shot) {
      // Garde-fou « page blanche » : une vraie écran rend des dizaines
      // de Ko de webp ; les pages blanches de la revue faisaient ~2,9 Ko.
      if (ok && shot.length < 5000) {
        ok = false;
        err = `image quasi uniforme (${shot.length} o)`;
      }
      writeFileSync(join(OUT, file), shot);
    }
  }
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
    try { await ensureBrowser(); } catch { /* relance impossible : shoot rapporte */ }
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
if (prev && (ONLY.length || SCENARIOS.length < 3 || AGENTS.length < Object.keys(AGENT_LABELS).length ||
    VIEWS.length < 4 || THEMES.length < 2)) {
  const fresh = new Set(results.map(key));
  for (const r of prev.shots ?? []) if (!fresh.has(key(r))) results.push(r);
}
// Les cellules en échec (page blanche, mauvais thème, interaction
// sans effet, timeout) ne sont PAS des entrées de galerie — sinon la
// revue mesurerait des écrans qui ne montrent pas l'état voulu.
const shots = results.filter((r) => r.ok);
const allScen = [...new Set(shots.map((r) => r.scen))];
const allAgents = [...new Set(shots.map((r) => r.agent).filter(Boolean))];
const allViews = Object.keys(VIEW).filter((v) => shots.some((r) => r.view === v));
const allThemes = ["dark", "light"].filter((t) => shots.some((r) => r.theme === t));
const order = (r) => SCREENS.findIndex((s) => s.id === r.id);
const agentIdx = (a) => allAgents.indexOf(a);
shots.sort((a, b) => allScen.indexOf(a.scen) - allScen.indexOf(b.scen) || order(a) - order(b) ||
  agentIdx(a.agent) - agentIdx(b.agent) ||
  allViews.indexOf(a.view) - allViews.indexOf(b.view) || allThemes.indexOf(a.theme) - allThemes.indexOf(b.theme));
const manifest = {
  generated_at: new Date().toISOString(), lang: LANG,
  scenarios: Object.fromEntries(allScen.map((s) => [s, SCEN[s].label])),
  agents: Object.fromEntries(allAgents.map((a) => [a, AGENT_LABELS[a] ?? a])),
  views: Object.fromEntries(allViews.map((v) => [v, VIEW[v].label])),
  themes: allThemes, shots,
};
writeFileSync(join(OUT, "manifest.json"), JSON.stringify(manifest, null, 1));
writeFileSync(join(OUT, "index.html"), readFileSync(join(HERE, "fixtures/ui-gallery.html"), "utf8")
  .replace("/*__MANIFEST__*/null", JSON.stringify(manifest)));
// Résumé final : X/Y capturées + liste des cellules en échec (une
// capture ratée ne tue pas la fournée — exigence du pipeline).
const failed = results.filter((r) => !r.ok);
console.log(`Terminé : ${results.length - failed.length}/${results.length} captures · ${join(OUT, "index.html")}`);
for (const f of failed) console.log(`  ✗ ${key(f)} — ${f.err}`);
// Sortie explicite : le child vite preview (detached, stdio pipé)
// garderait la boucle d'events vivante — sans exit la commande
// « réussie » ne rend jamais la main. Code ≠ 0 si des cellules ont
// échoué : un run avec pages blanches ou écrans manqués est un
// échec visible, pas un succès silencieux.
try { process.kill(-server.pid, "SIGKILL"); } catch {}
process.exit(failed.length ? 1 : 0);
