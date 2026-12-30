// Déterminisme des captures : deux fournées du même build doivent rendre
// les mêmes pixels, sinon aucune comparaison avant/après n'a de sens.
// Sources neutralisées : horloge (âges, comptes à rebours, fixtures datées
// sur Date.now()), Math.random, fuseau et locale du poste, fond animé et
// gemmes, transitions, caret, réseau extérieur.

/** Instant figé des captures — postérieur aux dates en dur des fixtures. */
export const FROZEN_AT = Date.UTC(2026, 11, 15, 9, 0, 0);
export const TIMEZONE = "Europe/Paris";
const LOCALES = { fr: "fr-FR", en: "en-US", de: "de-DE", es: "es-ES" };

/** Injecté AVANT le mock et le scénario : ils datent leurs données sur
 *  Date.now(). Seule la date est figée — setTimeout/rAF/performance
 *  continuent, l'app démarre normalement. */
const FREEZE_JS = `(() => {
  const T0 = ${FROZEN_AT};
  const RealDate = Date;
  const now = () => T0;
  window.Date = new Proxy(RealDate, {
    construct: (t, a, nt) => Reflect.construct(t, a.length ? a : [T0], nt === window.Date ? t : nt),
    apply: () => new RealDate(T0).toString(),
    get: (t, k) => (k === "now" ? now : Reflect.get(t, k)),
  });
  let s = 0x9e3779b9;
  Math.random = () => { // mulberry32, graine fixe
    s = (s + 0x6d2b79f5) | 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const hide = () => {
    const st = document.createElement("style");
    st.textContent = "*,*::before,*::after{caret-color:transparent!important}";
    document.documentElement.append(st);
  };
  if (document.documentElement) hide();
  else document.addEventListener("DOMContentLoaded", hide, { once: true });
  // Sondages de fond (barre d'état 3 s…) : deux tours anticipés en plus de
  // la cadence normale. Le monde est figé, un tour précoce rend le même
  // état — sans attendre 3 s par capture. Les minuteries longues (watchdog
  // 10 s) comptent leurs tours : intactes.
  const every = window.setInterval.bind(window);
  window.setInterval = (fn, ms, ...a) => {
    const id = every(fn, ms, ...a);
    if (typeof fn === "function" && ms >= 2000 && ms <= 5000)
      for (const t of [400, 900]) setTimeout(() => fn(...a), t);
    return id;
  };
  // Dernière mutation du DOM — lue par quiet().
  window.__vcMut = 0;
  new MutationObserver(() => { window.__vcMut = performance.now(); })
    .observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
})();`;

/** À appeler sur la page neuve, avant tout autre script injecté. */
export async function freezePage(page, lang) {
  // Fond mesh statique : le client suit prefers-reduced-motion tant que
  // l'utilisateur n'a pas choisi (ac-bganim absent).
  await page.emulateMediaFeatures([{ name: "prefers-reduced-motion", value: "reduce" }]);
  await page.emulateTimezone(TIMEZONE);
  const cdp = await page.createCDPSession();
  await cdp.send("Emulation.setLocaleOverride", { locale: LOCALES[lang] ?? lang });
  // Le client interroge les releases GitHub : à la prochaine publication,
  // une pastille « mise à jour » apparaîtrait d'un seul côté d'une
  // comparaison. Seul le preview local (http) répond.
  await cdp.send("Network.enable");
  await cdp.send("Network.setBlockedURLs", { urls: ["https://*"] });
  await page.evaluateOnNewDocument(FREEZE_JS);
}

/** Attend que la page se taise : 250 ms sans mutation du DOM, comptés au
 *  plus tôt depuis l'appel. Remplace les pauses fixes du harnais, dont la
 *  durée devient un plafond. */
export async function quiet(page, max) {
  await page.evaluate((max) => new Promise((done) => {
    const t0 = performance.now();
    const id = setInterval(() => {
      const t = performance.now();
      if (t - Math.max(t0, window.__vcMut) < 250 && t - t0 < max) return;
      clearInterval(id);
      done();
    }, 40);
  }), max).catch(() => { /* navigation en cours : la suite tranchera */ });
}

/** Attend le régime établi du client. Barre d'état hôte, bouton des
 *  capacités et compteurs ne se remplissent qu'au premier tour de sondage
 *  abouti : sans attente, une capture sur deux les montre.
 *  Borné : un écran sans démon (premier lancement) n'a jamais ces stats. */
export async function steadyState(page) {
  await page.waitForFunction(
    () => (document.getElementById("sb-stats")?.textContent ?? "").split("·").length >= 5,
    { timeout: 4500, polling: 100 },
  ).catch(() => {});
}

/** Dans la page, juste avant la photo : animations finies menées à leur
 *  terme (état final réel), infinies ramenées à l'état de repos. */
function settleAnimations() {
  for (const a of document.getAnimations()) {
    try {
      if (a.effect?.getComputedTiming().endTime === Infinity) a.cancel();
      else a.finish();
    } catch { /* animation sans effet ou déjà détachée */ }
  }
}

/** Dans la page : polices chargées, et prises en compte partout. Un
 *  <select> affiché avant l'arrivée de la police web (écran de premier
 *  lancement) garde le centrage vertical calculé sur la police de repli,
 *  décalé d'une fraction de pixel selon qui gagne la course. */
async function fontsSettled() {
  await document.fonts.ready;
  const st = document.createElement("style");
  st.textContent = "select{zoom:1.01}";
  document.head.append(st);
  document.body.getBoundingClientRect(); // impose la mise en page
  st.remove();
}

/** Photographie jusqu'à obtenir deux images consécutives identiques : un
 *  rendu tardif (police, RPC lente, mesure différée) ne passe pas.
 *  @returns {Promise<{shot: Uint8Array, stable: boolean}>} */
export async function stableShot(page, options, { tries = 10, gap = 120 } = {}) {
  await page.evaluate(fontsSettled);
  let prev = null;
  for (let i = 0; i < tries; i++) {
    await page.evaluate(settleAnimations);
    const shot = await page.screenshot(options);
    if (prev && Buffer.compare(prev, shot) === 0) return { shot, stable: true };
    prev = shot;
    await new Promise((r) => setTimeout(r, gap));
  }
  return { shot: prev, stable: false };
}
