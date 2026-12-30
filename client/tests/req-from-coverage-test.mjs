// Garde-fou #478 : chaque méthode de proto::RPC_METHODS doit être
// soit mappée dans req_from (client/src-tauri/src/commands/session.rs
// — le pont `call` desktop/Android), soit explicitement exemptée
// ci-dessous avec sa raison. Avant ce test, usage_stats / queue_get /
// backlog_metrics tombaient dans le bras final « unknown method » —
// erreur LOCALE prise pour un refus du démon (« trop ancien »).
//
// Le test est volontairement statique (regex sur les sources) :
// src-tauri est un workspace cargo séparé, ses tests unitaires ne
// tournent pas en CI — ce fichier, lui, tourne dans le job js.
//
// Usage : node tests/req-from-coverage-test.mjs   (depuis client/)
import { readFileSync, readdirSync } from "node:fs";

let failed = 0;
const ok = (cond, name) => {
  console.log(cond ? "ok  " : "FAIL", name);
  if (!cond) failed++;
};

const root = new URL("../../", import.meta.url).pathname;
const proto = readFileSync(`${root}crates/proto/src/lib.rs`, "utf8");
const sessionRs = readFileSync(
  `${root}client/src-tauri/src/commands/session.rs`,
  "utf8",
);

// RPC_METHODS : la liste entre `pub const RPC_METHODS` et `];`.
const block = proto.split("pub const RPC_METHODS")[1]?.split("];", 1)[0] ?? "";
const methods = [...block.matchAll(/"([a-z_0-9]+)"/g)].map((m) => m[1]);
ok(methods.length > 50, `RPC_METHODS parsée (${methods.length} méthodes)`);

// Bras de req_from : uniquement le corps de la fonction (jusqu'au
// module de tests) — les `=>` des autres matchs ne doivent pas
// compter.
const reqFromBody = sessionRs.split("fn req_from")[1]?.split("#[cfg(test)]")[0] ?? "";
const arms = new Set(
  [...reqFromBody.matchAll(/^\s*"([a-z_0-9]+)"\s*=>/gm)].map((m) => m[1]),
);
ok(arms.size > 50, `req_from parsé (${arms.size} bras)`);

// Exceptions explicites — toute méthode RPC non mappée dans req_from
// DOIT figurer ici avec sa raison. Retirer une entrée quand un bras
// est ajouté ; une exception devenue obsolete (bras ajouté) ou
// inconnue (RPC_METHODS amputée) fait échouer le test.
const EXCEPTIONS = {
  // Authentification de la connexion TCP — émise par client-core
  // (lib.rs), jamais via le pont `call` ni par le frontend.
  auth: "transport auth, couche connexion (client-core)",
  // Pagination encapsulée : le bridge Rust pagine en interne
  // (list_sessions_all / pr_list_all) ; wsclient pagine côté web.
  // Le frontend n'appelle jamais ces variantes via `call`.
  list_sessions_page: "pagination interne du bridge Rust / wsclient web",
  // Delta interne du bridge Rust / wsclient web (#564) : le frontend
  // ne l'appelle jamais via `call` — list_sessions_all /
  // listAll l'orchestrent avec repli sur la pagination.
  list_sessions_delta: "delta interne du bridge Rust / wsclient web",
  pr_list_page: "pagination interne du bridge Rust / wsclient web",
  // Commande Tauri dédiée (commands/connect.rs::subscribe), pas le
  // pont `call` — le push d'événements a son propre canal.
  subscribe: "commande Tauri dédiée (connect.rs)",
  // acctl-only : publiées par les agents via `acctl steps/cwd`, pas
  // par le frontend (le panneau Steps ne fait que LIRE via
  // session_info).
  session_set_steps: "acctl-only",
  session_set_cwd: "acctl-only",
  // Composant externe (quota-autopilot) : sysline injectée via le
  // socket TCP AGENTCONTROL_TCP (#534/#597) — ni pont `call`, ni
  // frontend web.
  session_notice: "RPC composant externe (quota-autopilot)",
  // acctl-only : réglage de l'orchestrateur backlog.
  orchestrator_set: "acctl-only",
  orchestrator_config: "acctl-only",
  // acctl-only : rotation du jeton daemon.
  token_rotate: "acctl-only",
  // acctl-only : file de revue locale (acctl review …).
  review_report: "acctl-only",
  // acctl-only : diagnostic « pourquoi indisponible » des agents
  // (acctl agents doctor — #528) ; le frontend n'a pas d'écran
  // doctor, il lit les champs unavailable de list_agents.
  agents_doctor: "acctl-only",
  pr_review_request: "acctl-only",
  review_queue_request: "acctl-only",
  review_queue_status: "acctl-only",
  review_queue_config: "acctl-only",
  review_queue_reap: "acctl-only",
};

const methodSet = new Set(methods);
const missing = methods.filter((m) => !arms.has(m) && !(m in EXCEPTIONS));
ok(
  missing.length === 0,
  `toute RPC_METHODS est mappée ou exemptée${missing.length ? ` — manquantes: ${missing.join(", ")}` : ""}`,
);

const unknownArms = [...arms].filter((a) => !methodSet.has(a));
ok(
  unknownArms.length === 0,
  `tout bras req_from est une RPC connue${unknownArms.length ? ` — inconnues: ${unknownArms.join(", ")}` : ""}`,
);

const staleExceptions = Object.keys(EXCEPTIONS).filter(
  (e) => !methodSet.has(e) || arms.has(e),
);
ok(
  staleExceptions.length === 0,
  `exceptions à jour (ni RPC inconnue, ni bras existant)${staleExceptions.length ? ` — ${staleExceptions.join(", ")}` : ""}`,
);

const noReason = Object.entries(EXCEPTIONS).filter(([, r]) => !r.trim());
ok(noReason.length === 0, "chaque exception a une raison documentée");

// Les méthodes que le frontend appelle réellement via `call`/`callBg`
// doivent être couvertes — attrape un trou même si la méthode n'est
// pas (encore) dans RPC_METHODS côté parsé. Les wrappers RPC
// (call/callBg/callInner) ne portent QUE des méthodes du protocole :
// un littéral hors RPC_METHODS est une typo qui échouerait au
// runtime — détectée ici. connOp en est EXCLU : sa signature est
// connOp(connKey, op) — le 1er littéral serait une clé de conn, pas
// une méthode (et l'op interne repasse par call() de toute façon).
// call<T>("…") / callBg<T>("…") : les génériques sont fréquents
// (call sites de usage_stats, backlog_metrics, queue_get…).
const srcFiles = [];
const walk = (dir) => {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = `${dir}/${e.name}`;
    if (e.isDirectory()) walk(p);
    else if (e.name.endsWith(".ts")) srcFiles.push(p);
  }
};
walk(`${root}client/src`);
const frontendCalls = new Set();
for (const f of srcFiles) {
  const t = readFileSync(f, "utf8");
  for (const m of t.matchAll(
    /(?:call|callBg|callInner)\w*(?:<[^()]*>)?\(\s*"([a-z_0-9]+)"/g,
  ))
    frontendCalls.add(m[1]);
  // call(`component_${action}`) — actions start/stop/restart.
  if (/`component_\$\{/.test(t))
    for (const a of ["start", "stop", "restart"]) frontendCalls.add(`component_${a}`);
}
const notRpc = [...frontendCalls].filter((m) => !methodSet.has(m));
ok(
  notRpc.length === 0,
  `tout appel frontend vise une RPC connue${notRpc.length ? ` — inconnues: ${notRpc.join(", ")}` : ""}`,
);
const uncovered = [...frontendCalls].filter(
  (m) => methodSet.has(m) && !arms.has(m) && !(m in EXCEPTIONS),
);
ok(
  uncovered.length === 0,
  `méthodes appelées par le frontend couvertes${uncovered.length ? ` — ${uncovered.join(", ")}` : ""}`,
);

console.log(failed ? `${failed} FAIL` : "all ok");
process.exit(failed ? 1 : 0);
