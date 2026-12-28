// Sonde navigateur : une vraie SPA dans un vrai Chrome, contre un vrai démon.
// Pilotée par scn_web.py — une commande JSON par ligne sur stdin, une
// réponse JSON par ligne sur stdout. Volontairement mince : les verdicts
// sont rendus côté Python.
//
// Usage : node web_probe.mjs <dossier client/> <binaire chrome>
import { createRequire } from "node:module";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

const [clientDir, chrome] = process.argv.slice(2);
const { default: puppeteer } = await import(
  pathToFileURL(createRequire(`${clientDir}/x.js`).resolve("puppeteer-core")).href);
const browser = await puppeteer.launch({
  executablePath: chrome, headless: true, args: ["--no-sandbox"] });
const tabs = new Map();

// Un onglet et ce qui passe sur son WebSocket : quelles requêtes le démon ne
// connaît pas, lesquelles il refuse, quelles tailles de trame.
const blank = () => ({ errors: [], unknown: {}, refused: {}, maxFrame: 0 });
async function open(name, url) {
  const page = await browser.newPage();
  await page.setViewport({ width: 1400, height: 900 });
  const tab = { page, sent: new Map(), ext: "", ...blank() };
  tabs.set(name, tab);
  page.on("pageerror", (e) => tab.errors.push(String(e.stack || e.message).slice(0, 400)));
  const cdp = await page.createCDPSession();
  await cdp.send("Network.enable");
  cdp.on("Network.webSocketHandshakeResponseReceived", ({ response }) => {
    const h = Object.entries(response.headers).find(([k]) => /^sec-websocket-extensions$/i.test(k));
    tab.ext = h ? h[1] : "";
  });
  cdp.on("Network.webSocketFrameSent", ({ response }) => {
    for (const m of parse(response.payloadData)) tab.sent.set(m.id, m.req);
  });
  cdp.on("Network.webSocketFrameReceived", ({ response }) => {
    tab.maxFrame = Math.max(tab.maxFrame, Buffer.byteLength(response.payloadData));
    for (const m of parse(response.payloadData)) {
      if (m.ok !== false) continue;
      // Le démon répond id=0 à une requête qu'il ne sait pas lire.
      const req = /unknown variant `(\w+)`/.exec(m.error ?? "")?.[1];
      if (req) tab.unknown[req] = (tab.unknown[req] ?? 0) + 1;
      else tab.refused[tab.sent.get(m.id) ?? "?"] = String(m.error).slice(0, 160);
    }
  });
  await page.goto(url, { waitUntil: "domcontentloaded" });
}

const parse = (s) => s.split("\n").filter(Boolean).flatMap((l) => {
  try { return [JSON.parse(l)]; } catch { return []; }
});

const OPS = {
  open: ({ tab, url }) => open(tab, url),
  // Modale de jeton : le démon en régénère un à chaque boot. Elle se ferme
  // avant que la connexion soit rétablie, et un envoi fait entre-temps est
  // refusé (le texte reste dans le champ) : attendre, comme on le ferait
  // devant l'écran, que la pastille de reconnexion disparaisse.
  async token({ tab, token }) {
    const { page } = tabs.get(tab);
    await page.waitForSelector("#web-auth:not([hidden]) #wa-input", { timeout: 45000 });
    await page.$eval("#wa-input", (e) => (e.value = ""));
    await page.type("#wa-input", token);
    await page.click("#wa-go");
    await page.waitForFunction(() => ["web-auth", "conn-chip"].every(
      (id) => document.getElementById(id)?.hidden), { timeout: 30000 });
  },
  // Attend `text` dans `sel` ; rend le texte vu, trouvé ou non.
  async text({ tab, sel, text, timeout = 20000 }) {
    const { page } = tabs.get(tab);
    const found = await page.waitForFunction(
      (s, t) => document.querySelector(s)?.textContent.includes(t),
      { timeout, polling: 100 }, sel, text).then(() => true, () => false);
    const seen = await page.$eval(sel, (e) => e.textContent.slice(-300)).catch(() => "");
    return { found, seen };
  },
  // Clique l'élément le plus profond de `sel` qui porte `text`.
  async click({ tab, sel, text }) {
    const ok = await tabs.get(tab).page.evaluate((s, t) => {
      const has = (x) => !t || x.textContent.includes(t);
      const e = [...document.querySelectorAll(s)]
        .find((x) => has(x) && !(t && [...x.children].some((c) => c.matches(s) && has(c))));
      e?.scrollIntoView({ block: "center" });
      e?.click();
      return !!e;
    }, sel, text);
    if (!ok) throw new Error(`rien à cliquer : ${sel} « ${text ?? ""} »`);
  },
  async send({ tab, text }) {
    const { page } = tabs.get(tab);
    await page.focus("#input");
    await page.type("#input", text);
    await page.keyboard.press("Enter");
  },
  // Remonte l'historique jusqu'à `until`, à la vraie molette. Une position
  // forcée par script revient en haut sans que le navigateur, s'il est
  // chargé, ait vu la page bouger : plus rien ne se charge alors.
  async scrollUp({ tab, sel, until, timeout = 60000 }) {
    const { page } = tabs.get(tab);
    await (await page.$(sel)).hover();
    const end = Date.now() + timeout;
    let steps = 0;
    while (Date.now() < end) {
      if (await page.$eval(sel, (e, t) => e.textContent.includes(t), until)) return { found: true, steps };
      await page.mouse.wheel({ deltaY: -1500 });
      await new Promise((r) => setTimeout(r, 60));
      steps++;
    }
    return { found: false, steps };
  },
  count: ({ tab, sel }) => tabs.get(tab).page.$$eval(sel, (es) => es.length),
  shot: async ({ tab, path }) => void (await tabs.get(tab).page.screenshot({ path })),
  // Rend le relevé et le remet à zéro : chaque phase est jugée pour elle-même.
  net({ tab }) {
    const { errors, unknown, refused, maxFrame, ext } = tabs.get(tab);
    Object.assign(tabs.get(tab), blank());
    return { errors, unknown, refused, maxFrame, ext };
  },
};

for await (const line of createInterface({ input: process.stdin })) {
  const cmd = JSON.parse(line);
  try {
    console.log(JSON.stringify({ ok: true, value: (await OPS[cmd.op](cmd)) ?? null }));
  } catch (e) {
    console.log(JSON.stringify({ ok: false, error: String(e.message ?? e).slice(0, 400) }));
  }
}
await browser.close();
