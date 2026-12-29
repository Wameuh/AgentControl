// Table des écrans de la galerie UI : comment atteindre chaque état du
// client depuis le mock. `run(c)` reçoit les helpers stricts du moteur
// (capture.mjs) — un clic sans effet y est un échec, jamais un ✓.
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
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
/** @type {{id:string,title:string,views:string[],scen?:string[],agents?:boolean,key?:boolean,expect?:Record<string,string[]>,run:(c:any)=>Promise<void>}[]} */
// `key: true` = écran clé, périmètre par défaut du contrôle visuel
// (visual-check.mjs). `expect: { <scénario>: [sélecteur, texte?] }` =
// preuve que la capture montre bien l'état de son titre — la cellule
// échoue sinon. Obligatoire sur un écran clé (visual-check-test.mjs) ;
// préférer un contenu du mock à un libellé de l'UI, traduit.
// Doit tenir pour CHAQUE agent : --lint (job ui-lint) les parcourt tous,
// et la fixture varie (sans mode plan, r15 montre une permission simple).
// `agents: true` = écran dépendant de l'agent de la session ouverte
// (fil, sélecteurs mode/modèle/effort, permissions, syslines) — capturé
// une fois par agent de --agents dans le scénario real. Les écrans
// agent-agnostiques (réglages, backlog, repos, diagramme, dialogs)
// restent factorisés une seule fois.
export const SCREENS = [
  // — desktop —
  { id: "accueil", key: true, expect: { real: ["#empty-state"] }, title: "Accueil (aucune session ouverte)", views: D, run: async () => {} },
  // Scénario « old » : démon sans frame_cap ni version courante — la
  // bannière « démon obsolète » de la sidebar est le sujet de la
  // capture (régression layout dédiée, hors matrice nominale).
  { id: "vieux-demon", key: true, expect: { old: ["#daemon-stale"] }, title: "Bannière « démon obsolète »", views: D, scen: ["old"], run: async () => {} },
  { id: "session", key: true, expect: { real: ["#events .ev", "C.est bouclé"] }, title: "Session — bas du fil", views: D, agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("bottom"); } },
  { id: "session-debut", title: "Session — début du fil", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("top"); } },
  { id: "permission", key: true, expect: { real: ["#perm-dock", "cargo test"] }, title: "Demande de permission", views: D, agents: true, run: async (c) => { await c.open(c.s.wait); await c.scroll("bottom"); } },
  { id: "permission-plan", key: true, expect: { real: ["#perm-dock", "plan|docs/maintainer"] }, title: "Sortie de plan (ExitPlanMode)", views: D, agents: true, scen: ["real"], run: async (c) => { await c.open(c.s.plan); await c.scroll("bottom"); } },
  { id: "demarrage", title: "Session en démarrage (reprise longue)", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.starting); } },
  { id: "session-morte", key: true, expect: { real: ["#events .ev", "timer de raid"] }, title: "Session morte", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.dead); await c.scroll("bottom"); } },
  { id: "session-erreur", key: true, expect: { real: ["#events .ev", "429 Too Many"] }, title: "Session en erreur (rate limit)", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.error); await c.scroll("bottom"); } },
  { id: "session-compactage", title: "Session en compactage", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.compact); await c.scroll("bottom"); } },
  { id: "session-veille", title: "Session en veille", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.asleep); } },
  { id: "file-attente", key: true, expect: { real: ["#queue-panel", "items obsolètes"] }, title: "File d'attente (panneau)", views: ["desktop"], agents: true, run: async (c) => {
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
  { id: "nouvel-agent", key: true, expect: { real: ["#f-target", "pi5"] }, title: "Dialogue Nouvel agent", views: ["desktop"], run: async (c) => { await c.hclick("btn-new-session"); } },
  { id: "commandes", title: "Commandes « / »", views: ["desktop"], agents: true, run: async (c) => { await c.open(c.s.main); await c.p.click("#input"); await c.p.keyboard.type("/"); } },
  { id: "recherche", title: "Recherche dans l'historique", views: ["desktop"], agents: true, run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-search"); await c.p.keyboard.type("coût"); await sleep(500); } },
  { id: "etapes", key: true, expect: { real: ["#steps-panel", "cap"] }, title: "Étapes de la tâche", views: ["desktop"], scen: ["real"], agents: true, run: async (c) => { await c.open(c.s.main); await c.hclick("btn-steps"); } },
  { id: "fichiers", key: true, expect: { real: [".fnode", "README"] }, title: "Explorateur de fichiers", views: D, agents: true, run: async (c) => {
    await c.open(c.s.main); await c.hclick("btn-files"); await sleep(600);
    await c.clickText(".fnode", "README"); await sleep(600); } },
  { id: "repos", key: true, expect: { real: ["#pr-list .pr", "road map T1"] }, title: "Onglet Repos (PR)", views: D, run: async (c) => { await c.hclick("sv-repos"); } },
  { id: "backlog", key: true, expect: { real: ["#backlog-list .bl-item", "Panneau backlog"] }, title: "Onglet Backlog", views: D, run: async (c) => { await c.hclick("sv-backlog"); } },
  // Section « Activité » (#541) : le graphe est en bas de la file —
  // scroll du conteneur puis survol au ~62 % → crosshair + tooltip.
  { id: "backlog-graphe", expect: { real: [".bl-m-tip"], demo: [".bl-m-tip"] }, title: "Backlog — activité (axes, survol)", views: D, run: async (c) => {
    await c.hclick("sv-backlog");
    await c.p.waitForSelector("#bl-mcanvas", { timeout: 9000 });
    await c.p.evaluate(() => {
      const el = document.querySelector("#backlog-list");
      el.scrollTop = el.scrollHeight;
    });
    await c.polled();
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
  { id: "diagramme", key: true, expect: { real: ["#map-svg .n-sess", "Orchestrator"] }, title: "Diagramme", views: D, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "parametres", key: true, expect: { real: ["#s-sec-general"] }, title: "Paramètres — Général", views: ["desktop"], run: async (c) => { await c.hclick("tb-settings"); } },
  { id: "parametres-alertes", key: true, expect: { real: ["#s-alerts"] }, title: "Paramètres — Notifications", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-settings");
    const nav = await c.p.evaluate(() => {
      const el = document.querySelector('.s-rail-item[data-sec="s-sec-notif"]');
      if (!el) return false;
      el.click();
      return true;
    });
    if (!nav) throw new Error("parametres-alertes: entrée Notifications absente");
    await sleep(400); } },
  { id: "composants", key: true, expect: { real: [".comp-name", "review-queue"] }, title: "Composants", views: ["desktop"], run: async (c) => { await c.hclick("tb-components"); } },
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
  { id: "orchestrateur", key: true, expect: { real: ["#comp-params .pv-row"] }, title: "Orchestrateur (Configurer)", views: ["desktop"], run: async (c) => {
    await c.hclick("tb-options"); await c.clickText("#tb-menu-pop button", "orchestrat|orchestr");
    await c.p.waitForSelector("#comp-params .pv-row", { visible: true, timeout: 6000 }); } },
  { id: "connexion", key: true, expect: { real: ["#cv-saved .cv-conn", "pi5"] }, title: "Connexion au démon", views: ["desktop"], run: async (c) => { await c.hclick("btn-connect"); } },
  { id: "appairage", title: "Appairer un appareil (QR)", views: ["desktop"], run: async (c) => {
    await c.hclick("btn-connect"); await c.p.waitForSelector(".cv-qr", { visible: true, timeout: 6000 });
    await c.p.click(".cv-qr"); await c.p.waitForSelector("#dlg-qr[open]", { timeout: 6000 });
    await c.p.click("#qr-gen").catch(() => {}); await sleep(800); } },
  { id: "logs", title: "Logs", views: ["desktop"], run: async (c) => { await c.hclick("tb-logs"); } },
  { id: "stats", key: true, expect: { real: [".stats-tip"] }, title: "Stats d'usage", views: D, run: async (c) => {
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
  { id: "m-accueil", key: true, expect: { real: [".mh-card", "cargo test"] }, title: "Accueil Agents", views: A, run: async () => {} },
  { id: "m-session", key: true, expect: { real: ["#events .ev", "C.est bouclé"] }, title: "Session", views: A, agents: true, run: async (c) => { await c.open(c.s.main); await c.scroll("bottom"); } },
  { id: "m-permission", key: true, expect: { real: ["#perm-dock", "cargo test"] }, title: "Demande de permission", views: A, agents: true, run: async (c) => { await c.open(c.s.wait); await c.scroll("bottom"); } },
  { id: "m-feuille-session", key: true, expect: { real: ["#dlg-session"] }, title: "Feuille Session", views: A, agents: true, run: async (c) => { await c.open(c.s.main); await c.tap("#m-sbar-title"); } },
  { id: "m-menu", title: "Menu ⋮", views: A, run: async (c) => { await c.tap("#tb-more"); } },
  { id: "m-connexion", key: true, expect: { real: ["#omenu .cs-conn", "pi5"] }, title: "Feuille connexion", views: A, run: async (c) => { await c.tap("#m-conn"); } },
  { id: "m-repos", key: true, expect: { real: ["#pr-list .pr", "road map T1"] }, title: "Dépôts", views: A, run: async (c) => { await c.hclick("sv-repos"); } },
  { id: "m-backlog", key: true, expect: { real: ["#backlog-list .bl-item", "Panneau backlog"] }, title: "Backlog", views: A, run: async (c) => { await c.hclick("sv-backlog"); } },
  // Tap tactile sur le canvas → même tooltip que le survol souris.
  { id: "m-backlog-tip", expect: { real: [".bl-m-tip"], demo: [".bl-m-tip"] }, title: "Backlog — activité (tap)", views: A, run: async (c) => {
    await c.hclick("sv-backlog");
    await c.p.waitForSelector("#bl-mcanvas", { timeout: 9000 });
    await c.p.evaluate(() => {
      const el = document.querySelector("#backlog-list");
      el.scrollTop = el.scrollHeight;
    });
    await c.polled();
    const box = await c.p.evaluate(() => {
      const r = document.querySelector("#bl-mcanvas").getBoundingClientRect();
      return { x: r.left + r.width * 0.62, y: r.top + r.height / 2 };
    });
    await c.p.touchscreen.tap(box.x, box.y);
    await sleep(300);
  } },
  { id: "m-diagramme", key: true, expect: { real: ["#map-svg .n-sess", "Orchestrator"] }, title: "Diagramme", views: A, run: async (c) => { await c.hclick("sv-map"); await sleep(600); } },
  { id: "m-fichiers", key: true, expect: { real: [".fnode", "AGENTS"] }, title: "Fichiers", views: A, agents: true, run: async (c) => {
    await c.open(c.s.main); await c.tap("#m-sbar-title");
    await c.clickText("#dlg-session .ss-act", "fichier|files|datei|archiv"); await sleep(700); } },
  { id: "m-parametres", key: true, expect: { real: ["#s-sec-general"] }, title: "Paramètres", views: A, run: async (c) => {
    await c.tap("#tb-more"); await c.clickText("#omenu .om-item", "param|settings|einstell|ajustes|régl"); } },
  { id: "m-stats", expect: { real: [".stats-tip"], demo: [".stats-tip"] }, title: "Stats d'usage", views: A, run: async (c) => {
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
  { id: "menu-chat-plus", key: true, expect: { real: ["#ch-more-pop button"] }, title: "Menu ⋮ de la conversation", views: ["desktop"], scen: ["real"], run: async (c) => {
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
  { id: "premier-lancement", key: true, expect: { real: ["#cv-welcome"] }, title: "Premier lancement (aucune connexion)", views: D, scen: ["real"],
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
