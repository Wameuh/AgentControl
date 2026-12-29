// Moteur de capture de la galerie UI : une cellule (scénario × agent × vue
// × thème × écran) = une page isolée sur un build servi en local, l'écran
// mis en scène, puis audit DOM et image. Consommé par ui-gallery.mjs
// (revue humaine, lint CI) et visual-check.mjs (contrôle automatisé).
import puppeteer from "puppeteer-core";
import { existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { startVitePreview } from "../lib/vite-preview.mjs";
import {
  CLIENT, VIEW, SCEN, MOCK, SCENARIO_JS, VERSION_PATCH, CAPS_PATCH, ORCH_OVERLAY, PLUGIN_PAGE,
} from "./contexts.mjs";
import { SCREENS, sleep } from "./screens.mjs";
import { measure, lintOverflow, sanity, domMap } from "./page-audit.mjs";
import { freezePage, quiet, stableShot, steadyState } from "./freeze.mjs";

/** Binaire Chromium : CHROME / CHROME_BIN / CHROMIUM, sinon le
 *  chrome-headless-shell du cache puppeteer, sinon /usr/bin/chromium. */
export function findChrome() {
  const env = process.env.CHROME ?? process.env.CHROME_BIN ?? process.env.CHROMIUM;
  if (env) return env;
  const dir = join(homedir(), ".cache/puppeteer/chrome-headless-shell");
  if (existsSync(dir)) {
    const v = readdirSync(dir).sort().pop();
    const p = join(dir, v, "chrome-headless-shell-linux64/chrome-headless-shell");
    if (existsSync(p)) return p;
  }
  return "/usr/bin/chromium";
}

/** Clé stable d'une cellule — identique dans le manifeste, les logs et
 *  les findings du contrôle visuel. */
export const cellKey = (r) => `${r.scen}/${r.agent ?? "-"}/${r.view}-${r.theme}/${r.id}`;
/** Chemin relatif de l'image d'une cellule. */
export const cellFile = (r, ext) =>
  `${r.scen}/${r.agent ? `${r.agent}/` : ""}${r.view}-${r.theme}/${r.id}.${ext}`;

/** Matrice des cellules demandées, dans l'ordre d'affichage. */
export function listCells({ scenarios, views, themes, agents, only = [], key = false }) {
  const cells = [];
  for (const scen of scenarios) for (const view of views) for (const theme of themes) {
    // Grand écran et étroit : sombre seulement (les écarts de thème se lisent
    // déjà en 1440) — sauf demande explicite d'un seul thème.
    if ((view === "wide" || view === "narrow") && theme === "light" && themes.length > 1) continue;
    for (const sc of SCREENS) {
      if (!sc.views.includes(view) || (sc.scen && !sc.scen.includes(scen))) continue;
      // « old » est opt-in par écran : sans garde, tout écran sans `scen`
      // tournerait aussi sous le vieux démon et doublerait la matrice.
      if (scen === "old" && !(sc.scen ?? []).includes("old")) continue;
      if (only.length && !only.some((o) => sc.id.includes(o))) continue;
      if (key && !sc.key) continue;
      // Dimension agent : écrans de session × agents connus (scénario
      // real seul — le mock demo a des agents fixes). Un agent inconnu
      // de --agents est simplement ignoré côté scénario.
      for (const agent of scen === "real" && sc.agents ? agents : [null])
        cells.push({ scen, view, theme, agent, id: sc.id, title: sc.title, sc });
    }
  }
  return cells;
}

/** Dans la page : l'écran attendu est-il vraiment affiché ? */
function expectVisible(sel, text) {
  return [...document.querySelectorAll(sel)].some((e) => {
    const r = e.getBoundingClientRect();
    return r.width > 1 && r.height > 1 && r.bottom > 0 && r.top < innerHeight &&
      (!text || new RegExp(text, "i").test(e.textContent));
  });
}

/** Helpers de mise en scène passés à `run(c)`. `pause(ms)` : attente entre
 *  deux gestes (fixe, ou calme du DOM en captures figées). Stricts : un clic sans
 *  effet ne doit plus passer pour un ✓ — l'élément absent ou l'écran
 *  attendu manquant = échec de la capture (retentée une fois, puis ✗). */
function stage(p, scen, pause, freeze) {
  return {
    p, s: SCEN[scen],
    // Avant un geste sur une vue que son sondage redessine (infobulle d'un
    // graphe) : laisse passer les tours anticipés de freeze.mjs.
    polled: () => sleep(freeze ? 1200 : 400),
    hclick: async (id) => {
      const found = await p.evaluate((i) => {
        const e = document.getElementById(i);
        if (!e) return false;
        e.click();
        return true;
      }, id);
      if (!found) throw new Error(`hclick: #${id} absent du DOM`);
      await pause(500);
    },
    tap: async (sel) => { await p.waitForSelector(sel, { visible: true, timeout: 6000 }); await p.tap(sel); await pause(450); },
    clickText: async (sel, re) => {
      const found = await p.evaluate((s, r) => {
        const el = [...document.querySelectorAll(s)].find((e) => new RegExp(r, "i").test(e.textContent));
        if (!el) return false;
        el.click();
        return true;
      }, sel, re);
      if (!found) throw new Error(`clickText: «${re}» introuvable dans ${sel}`);
      await pause(400);
    },
    waitSel: async (sel, ms = 6000) => {
      await p.waitForSelector(sel, { visible: true, timeout: ms });
      await pause(350);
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
      await pause(450);
    },
    key: async (combo) => {
      const [mod, k] = combo.split("+");
      if (mod) await p.keyboard.down(mod === "ctrl" ? "Control" : mod);
      await p.keyboard.press(k);
      if (mod) await p.keyboard.up(mod === "ctrl" ? "Control" : mod);
      await pause(400);
    },
    open: async (sid) => {
      const found = await p.evaluate((id) => {
        const el = document.querySelector(`.sess[data-sid="${id}"]`);
        if (!el) return false;
        el.click();
        return true;
      }, sid);
      if (!found) throw new Error(`open: session ${sid} absente de la sidebar`);
      await pause(1200);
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
      await pause(400);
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
      await pause(350);
    },
  };
}

/** Démarre un preview du build `dist` et un navigateur.
 *  @param {object} o
 *  @param {string} [o.dist]   dossier du build à servir (défaut client/dist)
 *  @param {string} [o.lang]   langue de l'UI
 *  @param {boolean} [o.freeze] captures déterministes (freeze.mjs)
 *  @param {object|null} [o.image] options d'image puppeteer ; null = audit seul
 *  @param {boolean} [o.dom]   joindre la carte DOM (ancrage des findings) */
export async function startCapture({ dist, lang = "fr", freeze = false, image = null, dom = false } = {}) {
  process.chdir(CLIENT); // vite preview résout node_modules depuis cwd
  // Port éphémère via le helper partagé (même infra que les smokes/e2e) —
  // pas de collision avec un autre worktree ou un process local.
  const { server, base } = await startVitePreview({ outDir: dist });
  const launchBrowser = () => puppeteer.launch({
    executablePath: findChrome(), headless: "new",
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

  /** Une cellule → `{ rec, shot, dom }`. Ne rejette jamais : TOUTE erreur
   *  (page qui n'ouvre pas, crash, timeout, état absent) finit dans
   *  `rec.err` — la fournée continue. */
  async function shoot(cell) {
    const { scen, view, theme, agent, sc } = cell;
    const v = VIEW[view];
    const errors = [];
    const rec = { scen, view, theme, agent: agent ?? null, id: sc.id, title: sc.title, ok: true, err: "", errors: [], m: null };
    const fail = (err) => { rec.ok = false; rec.err ||= err; };
    // Preuve d'état : sans elle, un mock désaligné du client rend un autre
    // écran que celui du titre et la cellule reste verte (vécu #619 : fil
    // démo dans toutes les sessions du scénario réaliste).
    const want = sc.expect?.[scen];
    // Contexte de navigation dédié par capture : localStorage (thème,
    // langue, groupes, sessions ouvertes…) est isolé par origine —
    // sans lui, jusqu'à JOBS pages partagent le storage du browser et
    // une capture light peut écraser ac-theme pendant le boot d'une
    // capture dark (matrice thème non déterministe).
    let ctx = null, p = null;
    try {
      ctx = await browser.createBrowserContext();
      p = await ctx.newPage();
    } catch (e) {
      await ctx?.close().catch(() => {});
      fail(`newPage: ${String(e.message ?? e).split("\n")[0]}`);
      return { rec, shot: null, dom: null };
    }
    p.on("pageerror", (e) => errors.push(e.message));
    p.on("error", (e) => errors.push(`page crash: ${e.message}`));
    if (v.mobile) {
      await p.setUserAgent("Mozilla/5.0 (Linux; Android 15; SM-S931B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36");
    }
    await p.setViewport({ width: v.w, height: v.h, deviceScaleFactor: v.dpr, isMobile: !!v.mobile, hasTouch: !!v.mobile });
    if (freeze) await freezePage(p, lang);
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
    }, theme, lang, scen === "old", sc.ls ?? {}, sc.hints === true);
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
        if (r.url().includes("/plugin/"))
          r.respond({ status: 200, contentType: "text/html", body: PLUGIN_PAGE }).catch(() => {});
        else r.continue().catch(() => {});
      });
    }
    await p.evaluateOnNewDocument(ORCH_OVERLAY);
    try {
      const resp = await p.goto(`${base}/${v.hash}`, { waitUntil: "networkidle0", timeout: 20000 });
      // Page d'erreur servie (preview mort, mauvais build, 404) : ne pas
      // capturer — c'est exactement le faux vert « page blanche ✓ » de
      // la revue (port squatté par un preview orphelin).
      if (resp && resp.status() >= 400)
        throw new Error(`HTTP ${resp.status()} sur ${base}`);
      // Défaut volontaire de la calibration (visual-calibration.mjs).
      if (cell.css) await p.addStyleTag({ content: cell.css });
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
      if (freeze) await steadyState(p);
      const pause = freeze ? (ms) => quiet(p, ms) : sleep;
      // Un `settle` déclaré par l'écran est une durée voulue (sonde réseau,
      // dialogue différé) : jamais raccourcie.
      await (sc.settle ? sleep(sc.settle) : pause(700));
      await sc.run(stage(p, scen, pause, freeze));
      await (sc.settle2 ? sleep(sc.settle2) : pause(450));
      if (want) await p.waitForFunction(expectVisible, { timeout: 4000 }, ...want)
        .catch(() => { throw new Error(`état attendu absent : ${want.join(" ~ ")}`); });
    } catch (e) {
      fail(String(e.message).split("\n")[0]);
    }
    let sn = null;
    try {
      // Une seule injection : measure + lintOverflow + sanity sont
      // sérialisées dans la page (fonctions pures, aucun accès node).
      const audit = await p.evaluate(`(() => {
        ${measure.toString()}
        ${lintOverflow.toString()}
        ${sanity.toString()}
        return { m: measure(), lint: lintOverflow(), sanity: sanity() };
      })()`);
      rec.m = audit.m;
      rec.lint = audit.lint;
      sn = audit.sanity;
    } catch { /* page cassée */ }
    // Validation de la capture : une page blanche/quasi-vide ou un
    // thème différent de celui demandé ne peut pas être marquée ✓ —
    // c'est un échec de cellule, pas une entrée de galerie.
    if (rec.ok && sn) {
      const wantLight = theme === "light";
      if (sn.themeLight !== wantLight)
        fail(`thème appliqué ≠ demandé (light=${sn.themeLight}, demandé=${wantLight})`);
      else if (sn.textLen < 40 || (rec.m && rec.m.controls < 3))
        fail(`page quasi vide (${sn.textLen} car., ${rec.m?.controls ?? 0} contrôles)`);
    } else if (rec.ok && !sn) {
      fail("audit impossible (page cassée)");
    }
    let shot = null, map = null;
    if (image) {
      try {
        if (freeze) {
          const r = await stableShot(p, image);
          shot = r.shot;
          rec.stable = r.stable;
        } else shot = await p.screenshot(image);
        // Un état éphémère (infobulle tactile, 4 s) a pu se refermer entre
        // la preuve et la photo : elle doit valoir pour l'image rendue.
        if (rec.ok && want && !(await p.evaluate(expectVisible, ...want)))
          fail(`état attendu perdu avant la photo : ${want.join(" ~ ")}`);
        if (dom) map = await p.evaluate(domMap);
      } catch (e) { fail(e.message); }
      // Garde-fou « page blanche » : une vraie écran rend des dizaines
      // de Ko ; les pages blanches de la revue faisaient ~2,9 Ko.
      if (rec.ok && shot && shot.length < 5000)
        fail(`image quasi uniforme (${shot.length} o)`);
    }
    // ctx.close() ferme aussi la page — libère le storage isolé.
    await ctx.close().catch(() => {});
    rec.errors = errors.slice(0, 5);
    return { rec, shot, dom: map };
  }

  return {
    /** Capture toutes les cellules, `jobs` pages en parallèle. `onShot`
     *  reçoit chaque résultat définitif (après relance éventuelle). */
    async run(cells, { jobs = 4, onShot = async () => {} } = {}) {
      const recs = [];
      let next = 0;
      await Promise.all(Array.from({ length: Math.max(1, jobs) }, async () => {
        while (next < cells.length) {
          const cell = cells[next++];
          try { await ensureBrowser(); } catch { /* relance impossible : shoot rapporte */ }
          // Une relance : sous charge parallèle, la connexion simulée peut
          // dépasser le délai d'attente des sessions (échec sans rapport
          // avec l'écran capturé).
          let r = await shoot(cell);
          if (!r.rec.ok || r.rec.stable === false) r = await shoot(cell);
          await onShot(r, cell);
          recs.push(r.rec);
        }
      }));
      return recs;
    },
    async close() {
      await browser.close().catch(() => {});
      // Le child vite preview (detached, stdio pipé) garderait la boucle
      // d'events vivante.
      try { process.kill(-server.pid, "SIGKILL"); } catch { /* déjà mort */ }
    },
  };
}
