// Test unitaire — mapping des options de permission (#587) à partir de
// payloads `session/request_permission` capturés : devin (`devin acp`)
// et claude (acp-claude). Vérifie que deux choix différents ne portent
// jamais le même libellé, que le rendu claude est inchangé et qu'aucun
// bypass n'est mis en avant.
// Usage : node tests/perm-options-test.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

globalThis.window = {};
globalThis.localStorage = { getItem: () => "fr", setItem: () => {} };
const vite = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "silent",
  server: { middlewareMode: true, hmr: false },
});
let perm, i18n;
try {
  perm = await vite.ssrLoadModule("/src/features/perm.ts");
  i18n = await vite.ssrLoadModule("/src/i18n/index.ts");
} finally {
  await vite.close();
}

/** Rendu tel que carte, dock et accueil le composent. */
function render(name, exitPlan) {
  const { request } = JSON.parse(
    readFileSync(new URL(`fixtures/perm/${name}.json`, import.meta.url)),
  );
  const opts = request.options.map((o) => ({
    option_id: o.optionId,
    name: o.name,
    kind: o.kind,
  }));
  const sorted = perm.sortPermOptions(opts);
  const primary = perm.permPrimaryIndex(sorted);
  return {
    ids: sorted.map((o) => o.option_id),
    labels: sorted.map((o) => perm.permOptionLabel(o, exitPlan, sorted)),
    primary: sorted[primary]?.option_id,
  };
}
const t = i18n.t;

const shell = render("devin-shell", false);
assert.equal(new Set(shell.labels).size, 6, `libellés confondus : ${shell.labels}`);
assert.deepEqual(shell.labels, [
  t("perm_opt_reject"),
  "Yes, allow `touch` commands (this session)",
  "Yes, always allow `touch` commands in `demo`",
  "Yes, always allow `touch` commands in all projects",
  "Yes, switch to bypass mode",
  t("perm_opt_allow_once"),
]);
assert.equal(shell.primary, "allow_once");

const plan = render("devin-plan", true);
assert.deepEqual(plan.labels, [
  t("perm_opt_reject"),
  "Yes, implement plan and accept edits",
  "Yes, implement plan and bypass permissions",
]);
assert.equal(plan.primary, "plan_accept_edits");

// claude : libellés, ordre et principale inchangés.
const cShell = render("claude-shell", false);
assert.deepEqual(cShell.ids, ["reject", "allow_always", "allow"]);
assert.deepEqual(cShell.labels, [
  t("perm_opt_reject"),
  `${t("perm_opt_allow_always")} (${t("perm_scope_session")})`,
  t("perm_opt_allow_once"),
]);
assert.equal(cShell.primary, "allow");

const cPlan = render("claude-exit-plan", true);
assert.deepEqual(cPlan.ids, ["plan", "request_changes", "acceptEdits", "default"]);
assert.deepEqual(cPlan.labels, [
  t("perm_plan_keep"),
  t("perm_plan_changes"),
  t("perm_plan_accept_edits"),
  t("perm_plan_accept"),
]);
assert.equal(cPlan.primary, "default");

// Un bypass seul de son kind garde son vrai nom et n'est jamais principal.
const lone = { option_id: "switch_bypass", name: "Switch to bypass mode", kind: "allow_always" };
assert.equal(perm.permOptionLabel(lone, false, [lone]), lone.name);
assert.equal(perm.permPrimaryIndex([lone]), -1);

console.log("perm-options-test: OK");
