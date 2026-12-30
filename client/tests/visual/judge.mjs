// Juge visuel : soumet les écrans à un modèle Claude multimodal via la CLI
// `claude -p` (abonnement ou ANTHROPIC_API_KEY, selon la machine) — sans
// outils, sans configuration locale, sortie JSON contrainte par schéma.
// La grille de jugement est rubric.md ; ce module ne porte que le protocole.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export const CATEGORIES = ["troncature", "debordement", "chevauchement", "contraste",
  "alignement", "etat-vide", "theme", "mise-en-page", "regression"];
export const SEVERITIES = ["bloquant", "majeur", "mineur"];
const RUBRIC = readFileSync(new URL("./rubric.md", import.meta.url), "utf8");
const COMPARE = `
## Comparaison

Chaque contexte est montré deux fois : AVANT (version de référence) et APRÈS (modification à contrôler). Les findings portent sur APRÈS, dans les zones modifiées indiquées ; ailleurs les pixels sont identiques, n'en rapporte rien. Un changement voulu et proprement rendu n'est pas un défaut.

- \`avant\` : \`absent\` si le défaut n'existait pas dans AVANT, \`moindre\` s'il y était mais nettement moins grave, \`identique\` s'il y était déjà.
- \`changement\` : en une phrase factuelle, ce qui a visiblement changé sur cet écran.

Un contexte marqué « nouveau » n'a pas d'AVANT : juge-le en entier, \`avant\` vaut \`absent\`.`;
const AUDIT = `
## Audit

Il n'y a pas de version de référence : juge chaque image en entier. \`avant\` vaut toujours \`absent\`, \`changement\` reste vide.`;

const LETTERS = "ABCDEFGHIJ";
function schemaFor(n) {
  const ctx = { type: "string", enum: LETTERS.slice(0, n).split("") };
  const int = { type: "integer" };
  const obj = (properties) => ({ type: "object", additionalProperties: false, required: Object.keys(properties), properties });
  return obj({
    changement: { type: "string" },
    findings: { type: "array", items: obj({
      contexte: ctx, aussi: { type: "array", items: ctx },
      categorie: { type: "string", enum: CATEGORIES }, gravite: { type: "string", enum: SEVERITIES },
      titre: { type: "string" }, constat: { type: "string" }, texte: { type: "string" },
      boite: obj({ x: int, y: int, w: int, h: int }),
      avant: { type: "string", enum: ["absent", "moindre", "identique"] },
      confiance: { type: "number" },
    }) },
  });
}

const fmtBox = (b) => `x=${b.x} y=${b.y} l=${b.w} h=${b.h}`;

/** Message utilisateur d'un écran : consigne, puis images étiquetées. */
function contentFor(group, { intent, compare }) {
  const parts = [];
  const text = (t) => parts.push({ type: "text", text: t });
  const image = (buf) => parts.push({ type: "image",
    source: { type: "base64", media_type: "image/png", data: Buffer.from(buf).toString("base64") } });
  text(`Écran « ${group.title} » (${group.id}).` + (compare
    ? `\nIntention annoncée de la modification :\n${intent || "non précisée"}` : ""));
  group.contexts.forEach((c, i) => {
    const L = LETTERS[i];
    if (!compare || !c.before) {
      text(`Contexte ${L} — ${c.label}${compare ? " (nouveau)" : ""}`);
      image(c.after);
      return;
    }
    const zones = c.regions.slice(0, 8).map(fmtBox).join(" ; ");
    text(`Contexte ${L} — ${c.label}. Zones modifiées : ${zones}\n${L}, AVANT :`);
    image(c.before);
    text(`${L}, APRÈS :`);
    image(c.after);
  });
  return parts;
}

/** Une panne qui frappera tous les appels suivants : inutile d'insister. */
export class JudgeUnavailable extends Error {}

function runClaude({ system, content, schema, model, effort, timeout }) {
  // Lancé depuis une session d'agent, le juge ne doit pas en hériter
  // l'identité ; l'authentification, elle, reste.
  const env = { ...process.env, DISABLE_PROMPT_CACHING: "1" };
  for (const k of Object.keys(env))
    if (/^CLAUDE(CODE$|_CODE_(ENTRYPOINT|CHILD|SESSION|MESSAGING|SSE|EXECPATH)|_EFFORT$|_PID$)/.test(k)) delete env[k];
  return new Promise((resolve, reject) => {
    const p = spawn("claude", ["-p", "--model", model, "--effort", effort,
      "--safe-mode", "--tools", "", "--strict-mcp-config", "--no-session-persistence",
      "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
      "--system-prompt", system, "--json-schema", JSON.stringify(schema)],
    { env, cwd: tmpdir(), stdio: ["pipe", "pipe", "pipe"] });
    let out = "", err = "";
    const timer = setTimeout(() => { p.kill("SIGKILL"); reject(new Error(`délai dépassé (${timeout / 1000} s)`)); }, timeout);
    p.stdout.on("data", (d) => { out += d; });
    p.stderr.on("data", (d) => { err += d; });
    p.stdin.on("error", () => { /* process déjà mort : rapporté par close */ });
    p.on("error", (e) => {
      clearTimeout(timer);
      reject(new JudgeUnavailable(e.code === "ENOENT" ? "commande `claude` introuvable" : e.message));
    });
    p.on("close", (code) => {
      clearTimeout(timer);
      const res = out.split("\n").map((l) => { try { return JSON.parse(l); } catch { return null; } })
        .findLast((m) => m?.type === "result");
      if (res?.structured_output && !res.is_error)
        return resolve({ output: res.structured_output, cost: res.total_cost_usd ?? 0,
          model: Object.keys(res.modelUsage ?? {})[0] ?? model });
      const why = String(res?.result ?? err ?? "").trim().split("\n")[0].slice(0, 300) || `code ${code}`;
      reject(/log ?in|authenticat|api key|credit|usage limit|quota|not have access/i.test(why)
        ? new JudgeUnavailable(why) : new Error(why));
    });
    p.stdin.end(JSON.stringify({ type: "user", message: { role: "user", content } }) + "\n");
  });
}

/** Juge des groupes d'écrans. Un verdict déjà rendu sur les mêmes images,
 *  la même grille et le même modèle est relu du cache.
 *  @param {{key:string,id:string,title:string,contexts:object[]}[]} groups
 *  @returns {Promise<{verdicts: Map<string,object>, failed: Map<string,string>, calls:number, cached:number, cost:number, model:string}>} */
export async function judge(groups, { model = "opus", effort = "medium", compare = true, intent = "",
  maxCalls = 24, parallel = 4, timeout = 240_000, cacheDir = null, onDone = () => {} } = {}) {
  const system = RUBRIC + (compare ? COMPARE : AUDIT);
  const res = { verdicts: new Map(), failed: new Map(), calls: 0, cached: 0, cost: 0, model };
  if (cacheDir) mkdirSync(cacheDir, { recursive: true });
  const todo = [];
  for (const g of groups) {
    const content = contentFor(g, { intent, compare });
    const schema = schemaFor(g.contexts.length);
    const id = createHash("sha256").update(JSON.stringify([system, schema, model, effort, content])).digest("hex").slice(0, 32);
    const file = cacheDir && join(cacheDir, `${id}.json`);
    if (file && existsSync(file)) {
      res.verdicts.set(g.key, JSON.parse(readFileSync(file, "utf8")));
      res.cached++;
      onDone(g, "cache");
    } else todo.push({ g, content, schema, file });
  }
  let next = 0, down = null;
  await Promise.all(Array.from({ length: Math.min(parallel, todo.length) }, async () => {
    while (next < todo.length) {
      const { g, content, schema, file } = todo[next++];
      let error = down;
      for (let i = 0; i < 2 && !down; i++) {
        if (res.calls >= maxCalls) {
          // Relances comprises : c'est le quota consommé qui est plafonné.
          error ??= new Error(`plafond de ${maxCalls} appels atteint (--max-calls)`);
          break;
        }
        try {
          res.calls++;
          const r = await runClaude({ system, content, schema, model, effort, timeout });
          res.cost += r.cost;
          res.model = r.model;
          res.verdicts.set(g.key, r.output);
          if (file) { writeFileSync(`${file}.${process.pid}`, JSON.stringify(r.output)); renameSync(`${file}.${process.pid}`, file); }
          error = null;
          break;
        } catch (e) {
          error = e;
          if (e instanceof JudgeUnavailable) down = e;
        }
      }
      if (error) res.failed.set(g.key, `juge : ${error.message}`);
      onDone(g, error ? "échec" : "jugé");
    }
  }));
  return res;
}
