// Contrat du wiring `session-replay-gap` (revue PR #596, constat 2) :
// la chaîne « resync Lagged → émission Tauri (connect.rs) → listener
// (main.ts) → recoverReplay » casse silencieusement si l'événement est
// renommé d'un côté ou si le payload dérive. La pompe Tauri n'est pas
// couverte par les tests navigateur (t23/t24 émettent l'événement
// synthétiquement — le listener et la machinerie, eux, y sont testés).
//
// Le test est volontairement statique (regex sur les sources), même
// motif que req-from-coverage-test.mjs : src-tauri est un workspace
// cargo séparé dont les tests unitaires ne tournent pas en CI — ce
// fichier, lui, tourne dans le job js.
//
// Usage : node tests/replay-gap-contract-test.mjs   (depuis client/)
import { readFileSync } from "node:fs";

let failed = 0;
const ok = (cond, name) => {
  console.log(cond ? "ok  " : "FAIL", name);
  if (!cond) failed++;
};

const root = new URL("../../", import.meta.url).pathname;
const connectRs = readFileSync(
  `${root}client/src-tauri/src/commands/connect.rs`,
  "utf8",
);
const mainTs = readFileSync(`${root}client/src/main.ts`, "utf8");

// --- Côté émission (connect.rs) --------------------------------------
// L'émission doit nommer exactement `session-replay-gap` et porter les
// clés session+conn — un rename ou une clé perdue coupe la chaîne.
const emit = connectRs.match(
  /app\.emit\("session-replay-gap",\s*serde_json::json!\(\{[^}]*\}\)\)/s,
);
ok(!!emit, 'connect.rs émet app.emit("session-replay-gap", json!({…}))');
ok(
  !!emit && /"session"/.test(emit[0]) && /"conn"/.test(emit[0]),
  'payload d\'émission porte "session" et "conn"',
);
// L'émission ne doit arriver que sur un resync qui annonce des events
// sautés — sinon recoverReplay rechargerait sans trou réel. Le test
// vérifie que la branche qui émit lit bien `skipped` dans l'ack.
const emitIdx = connectRs.indexOf('"session-replay-gap"');
const ctx = emitIdx >= 0 ? connectRs.slice(Math.max(0, emitIdx - 700), emitIdx) : "";
ok(
  /skipped/.test(ctx) && /Lagged/.test(connectRs),
  "émission conditionnée par skipped>0 dans le resync Lagged",
);

// --- Côté réception (main.ts) ----------------------------------------
// Le listener doit écouter le même nom exact et passer les deux champs
// du payload à recoverReplay — la garde de cohérence conn en dépend.
const listener = mainTs.match(
  /listen<[^>]*>\(\s*"session-replay-gap",\s*\(\{ payload \}\)\s*=>\s*\{[^}]*\}/s,
);
ok(!!listener, 'main.ts écoute "session-replay-gap"');
ok(
  !!listener && /recoverReplay\(payload\.session,/.test(listener[0]) &&
    /payload\.conn/.test(listener[0]),
  "listener → recoverReplay(payload.session, payload.conn …)",
);

// --- Cohérence du nom des deux côtés ----------------------------------
// Les regex ci-dessus pinnent chaque côté séparément ; ce dernier
// contrôle vérifie qu'il n'existe pas une SECONDE orthographe de
// l'événement dans les sources (renommage partiel, coquille).
const variants = new Set();
for (const src of [connectRs, mainTs]) {
  for (const m of src.matchAll(/"(session-replay-[a-z]+)"/g)) variants.add(m[1]);
}
ok(
  variants.size === 1 && variants.has("session-replay-gap"),
  `une seule orthographe de l'événement (${[...variants].join(", ") || "aucune"})`,
);

console.log(failed ? `${failed} FAIL` : "ok — contrat session-replay-gap");
process.exit(failed ? 1 : 0);
