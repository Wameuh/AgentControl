// Contextes de rendu de la galerie UI : vues, scénarios, agents et scripts
// injectés dans la page (mock Tauri, version/capacités courantes, schéma
// d'orchestrateur, scénario réaliste). Partagé par ui-gallery.mjs et
// visual-check.mjs — aucune logique d'exécution ici.
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";

/** Dossier client/tests (fixtures) et racine du client. */
export const HERE = resolve(new URL("..", import.meta.url).pathname);
export const CLIENT = resolve(HERE, "..");

// Agents de la dimension « agent » — must mirror AGENT_DEFS in
// fixtures/ui-scenario.js (labels d'affichage dans l'index).
export const AGENT_LABELS = {
  devin: "Devin", claude: "Claude", codex: "Codex", cursor: "Cursor",
  gemini: "Gemini", opencode: "OpenCode", mock: "Mock",
};
export const VIEW = {
  desktop: { w: 1440, h: 900, dpr: 1, hash: "#desktop", label: "Desktop 1440" },
  wide: { w: 2000, h: 1100, dpr: 1, hash: "#desktop", label: "Grand écran 2000" },
  narrow: { w: 1100, h: 800, dpr: 1, hash: "#desktop", label: "Desktop étroit 1100" },
  android: { w: 412, h: 915, dpr: 2, hash: "", mobile: true, label: "Android 412" },
};
export const SCEN = {
  real: { label: "Réaliste", main: "r5", wait: "r6", dead: "r8", asleep: "r4", starting: "r12", queue: "r3", plan: "r15", compact: "r7", error: "r16" },
  demo: { label: "Démo (mock des tests)", main: "s1", wait: "s4", dead: "s3", asleep: null, starting: null, queue: "s1", plan: null, compact: null, error: null },
};
// « old » = même parc que real, mais SANS le patch de capabilities :
// le mock annonce un démon 0.10.0 sans frame_cap → bannière « démon
// obsolète » + dialogues de mise à jour. Réservé aux écrans qui la
// capturent exprès (scen: ["old"]) — jamais mélangé à la matrice
// nominale, où la bannière fausserait toutes les mesures.
SCEN.old = { ...SCEN.real, label: "Réaliste — démon obsolète" };
export const MOCK = readFileSync(join(HERE, "tauri-mock.js"), "utf8");
export const SCENARIO_JS = readFileSync(join(HERE, "fixtures/ui-scenario.js"), "utf8");
// Version réelle du client en build (package.json) : le mock fige
// app_version et CAPS.version à 0.10.0 — sans patch, « À propos »
// affiche une version qui n'existe pas et le flux mineur
// client/démon n'est pas celui du build testé.
export const VERSION = JSON.parse(
  readFileSync(join(CLIENT, "package.json"), "utf8")).version;
// app_version = identité du client — vraie quelle que soit la version
// du démon simulé (y compris le scénario « old » : client récent +
// démon ancien, exactement le cas que la bannière couvre).
export const VERSION_PATCH = `(() => {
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
export const CAPS_PATCH = `(() => {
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
export const ORCH_OVERLAY = `(() => {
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

// Vue plugin iframe : page servie par interception sur /plugin/<name>/.
export const PLUGIN_PAGE = `<!doctype html><meta charset="utf-8"><style>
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
  <button class="ghost">Détails</button></div></div>`;
