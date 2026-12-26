// Test unitaire — agrégation paginée list_sessions / pr_list du
// wsClient : callInner est mocké (séquence enregistrée) et wsclient.ts
// est chargé via Vite ssrLoadModule sans navigateur (window stubbé —
// isWeb=true côté bridge). Chemin fusionné : conn:"web" injectée,
// conn_error sur réponse invalide ; conn explicite : lignes brutes,
// erreurs propagées.
// Usage : node tests/pagination-test.mjs
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

globalThis.window = {};
const vite = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "silent",
  server: { middlewareMode: true, hmr: false },
});
let wsClient;
try {
  ({ wsClient } = await vite.ssrLoadModule("/src/core/wsclient.ts"));
} finally {
  await vite.close();
}

const row = (id) => ({ id });
const page = (field, rows, next) => ({ [field]: rows, next_offset: next });
const versionedPage = (rows, next, version) => ({
  prs: rows,
  next_offset: next,
  version,
});
const badConn = [{ conn: "web", conn_error: true }];
const stamped = (...ids) => ids.map((id) => ({ id, conn: "web" }));

// Le singleton conserve sessionsCache/sessionsDeltaOk entre appels
// (#564) : sans remise à zéro, un list_sessions réussi en amont
// enverrait les scénarios suivants sur list_sessions_delta alors que
// leurs mocks servent des pages `*_page`. Chaque mock repart donc
// d'un état delta vierge — les scénarios delta (section dédiée plus
// bas) le remplissent explicitement via keepSessionsDelta.
function resetSessionsDelta() {
  wsClient.sessionsCache.clear();
  wsClient.sessionsDeltaOk = true;
}

function mock(replies, { keepSessionsDelta = false } = {}) {
  if (!keepSessionsDelta) resetSessionsDelta();
  const calls = [];
  const queue = [...replies];
  wsClient.callInner = async (m, p) => {
    calls.push([m, p]);
    const r = queue.shift();
    if (r instanceof Error) throw r;
    return r;
  };
  return calls;
}

// Échec attendu du chemin fusionné : conn_error, N appels, logs [ws]
// neutralisés le temps de l'appel.
async function expectFailure(method, params, replies, count, opts) {
  const calls = mock(replies, opts);
  const log = console.error;
  try {
    console.error = () => {};
    assert.deepEqual(await wsClient.call(method, params), badConn, method);
  } finally {
    console.error = log;
  }
  assert.equal(calls.length, count, method);
}

const unknown = (pageM) =>
  new Error(`parse: unknown variant \`${pageM}\`, expected one of \`x\``);

for (const [method, field, limit] of [
  ["list_sessions", "sessions", 25],
  ["pr_list", "prs", 50],
]) {
  const pageM = method + "_page";
  const params = method === "pr_list" ? { session: "s1" } : {};

  // Deux pages → lignes agrégées + conn:"web", requêtes
  // {limit, offset} + params d'origine.
  {
    const calls = mock([page(field, [row("a"), row("b")], 2), page(field, [row("c")], null)]);
    const out = await wsClient.call(method, params);
    assert.deepEqual(calls, [[pageM, { ...params, limit, offset: 0 }], [pageM, { ...params, limit, offset: 2 }]], method);
    assert.deepEqual(out, stamped("a", "b", "c"), method);
  }

  // Page terminale vide → [].
  mock([page(field, [], null)]);
  assert.deepEqual(await wsClient.call(method, params), [], method);

  // Repli legacy : « variante inconnue » exacte en 1re page →
  // variante unitaire (params d'origine), lignes validées + conn:web.
  for (const err of [unknown(pageM), new Error(`unknown method: ${pageM}`)]) {
    const calls = mock([err, [row("l1"), row("l2")]]);
    const out = await wsClient.call(method, params);
    assert.deepEqual(calls, [[pageM, { ...params, limit, offset: 0 }], [method, params]], method);
    assert.deepEqual(out, stamped("l1", "l2"), method);
  }

  // Legacy malformé → conn_error.
  for (const legacy of [{ not: "array" }, [null], ["row"], 42]) {
    await expectFailure(method, params, [unknown(pageM), legacy], 2);
  }

  // Pages malformées en 2e page (offset=1) → conn_error, 2 appels.
  const badPages = [
    {},                                            // clé absente
    { [field]: [null], next_offset: null },        // ligne non-objet
    { [field]: ["x"], next_offset: null },
    { [field]: [row("b")] },                       // next_offset absent
    { [field]: [row("b")], next_offset: "1" },     // curseur chaîne
    { [field]: [row("b")], next_offset: -1 },      // négatif
    { [field]: [row("b")], next_offset: 1.5 },     // flottant
    { [field]: [row("b")], next_offset: 1 },       // bloqué (offset=1)
    { [field]: [row("b")], next_offset: 0 },       // à rebours
    { [field]: [], next_offset: 3 },               // vide qui continue
    { [field]: [], next_offset: null, unchanged: true },
  ];
  for (const bad of badPages) {
    await expectFailure(method, params, [page(field, [row("a")], 1), bad], 2);
  }

  // Erreurs sans repli : autre variante (nom cité dans les attendues),
  // frame trop grande, malformed, timeout — un seul appel.
  for (const msg of [
    `parse: unknown variant \`other_thing\`, expected one of \`${pageM}\`, \`foo\``,
    `parse: unrecognized variant \`${pageM}_typo\`, expected one of \`x\``,
    `response too large: ${pageM} frame`,
    `${pageM}: malformed response`,
    "daemon timeout",
  ]) {
    await expectFailure(method, params, [new Error(msg)], 1);
  }

  // Pas de repli après la 1re page.
  await expectFailure(method, params, [page(field, [row("a")], 1), unknown(pageM)], 2);

  // Garde-fou : 40 pages non terminales → erreur.
  await expectFailure(
    method,
    params,
    Array.from({ length: 40 }, (_, i) => page(field, [row("r" + i)], i + 1)),
    40,
  );

  // Conn explicite : pagination aussi, lignes brutes, erreurs réelles.
  {
    const explicit = { ...params, conn: "ssh:test" };
    mock([page(field, [row("a"), row("b")], 2), page(field, [row("c")], null)]);
    assert.deepEqual(await wsClient.call(method, explicit), [row("a"), row("b"), row("c")], method);
    mock([{}]);
    await assert.rejects(wsClient.call(method, explicit), undefined, method);
    const calls = mock([unknown(pageM), [row("l")]]);
    assert.deepEqual(await wsClient.call(method, explicit), [row("l")], method);
    assert.deepEqual(calls.map((c) => c[0]), [pageM, method], method);
  }
}

// --- Delta list_sessions_delta (#564) ----------------------------------
// sessionsCache peuplé par une pagination réussie → les list_sessions
// suivants passent par list_sessions_delta : `known` = id→rev, le
// démon ne sert que le diff (sessions/removed/more). Le cache n'est
// remplacé qu'au `more:false` validé — un delta interrompu n'érode
// jamais la dernière liste connue bonne.

const drow = (id, ts, rev) => ({ id, created_at: ts, rev, state: "idle" });
const delta = (sessions, removed, more, total) => ({
  sessions,
  removed,
  more,
  ...(total === undefined ? {} : { total }),
});

// Remplit sessionsCache via le chemin pagination : le mock remet
// l'état delta à zéro, la 1re page part forcément en `*_page` et la
// réponse terminale validée alimente le cache.
async function primeSessionsCache(rows) {
  mock([page("sessions", rows, null)]);
  const out = await wsClient.call("list_sessions", {});
  assert.deepEqual(out.map((r) => r.id), rows.map((r) => r.id));
  assert.ok(out.every((r) => r.conn === "web"));
}

// Delta nominal multi-rounds : `more:true` force un round suivant
// dont `known` porte les rev fraîchement reçues ; tri final identique
// au démon (created_at décroissant).
{
  await primeSessionsCache([
    drow("s1", "2026-01-01T00:00:02Z", "r1"),
    drow("s2", "2026-01-01T00:00:01Z", "r2"),
  ]);
  const calls = mock(
    [
      delta([drow("s3", "2026-01-01T00:00:03Z", "r3")], ["s2"], true, 2),
      delta([], [], false, 2),
    ],
    { keepSessionsDelta: true },
  );
  const out = await wsClient.call("list_sessions", {});
  assert.deepEqual(out.map((r) => r.id), ["s3", "s1"]);
  assert.deepEqual(calls.map((c) => c[0]), ["list_sessions_delta", "list_sessions_delta"]);
  assert.deepEqual(calls[0][1].known, { s1: "r1", s2: "r2" });
  // Round 2 : s2 retiré, s3 déjà servi avec sa rev fraîche.
  assert.deepEqual(calls[1][1].known, { s1: "r1", s3: "r3" });
}

// Vieux démon : « unknown variant » sur list_sessions_delta →
// sessionsDeltaOk=false mémorisé — la pagination prend le relais DANS
// le même appel, puis les suivants ne retentent plus le delta.
{
  await primeSessionsCache([drow("s1", "2026-01-01T00:00:01Z", "r1")]);
  const calls = mock(
    [unknown("list_sessions_delta"), page("sessions", [drow("s1", "2026-01-01T00:00:01Z", "r1")], null)],
    { keepSessionsDelta: true },
  );
  const out = await wsClient.call("list_sessions", {});
  assert.deepEqual(out.map((r) => r.id), ["s1"]);
  assert.deepEqual(calls.map((c) => c[0]), ["list_sessions_delta", "list_sessions_page"]);

  const calls2 = mock([page("sessions", [], null)], { keepSessionsDelta: true });
  assert.deepEqual(await wsClient.call("list_sessions", {}), []);
  assert.deepEqual(calls2.map((c) => c[0]), ["list_sessions_page"]);
}

// Delta malformé → conn_error, jamais de liste partielle ni de cache
// touché (le merge travaille sur une copie, sessionsCache n'est
// remplacé qu'au `more:false` validé).
{
  await primeSessionsCache([drow("s1", "2026-01-01T00:00:01Z", "r1")]);
  await expectFailure(
    "list_sessions",
    {},
    [{ sessions: [], more: false }], // `removed` absent
    1,
    { keepSessionsDelta: true },
  );
  await expectFailure(
    "list_sessions",
    {},
    [{ sessions: [], removed: [] }], // `more` absent
    1,
    { keepSessionsDelta: true },
  );
}

// Delta interrompu après un round `more:true` : l'échec ne doit pas
// empoisonner sessionsCache — le delta suivant repart des rev
// d'origine, pas du diff partiellement appliqué.
{
  await primeSessionsCache([
    drow("s1", "2026-01-01T00:00:02Z", "r1"),
    drow("s2", "2026-01-01T00:00:01Z", "r2"),
  ]);
  await expectFailure(
    "list_sessions",
    {},
    [
      delta([drow("s1", "2026-01-01T00:00:02Z", "r1b")], ["s2"], true, 1),
      { sessions: "oops" },
    ],
    2,
    { keepSessionsDelta: true },
  );
  const calls = mock([delta([], [], false, 2)], { keepSessionsDelta: true });
  const out = await wsClient.call("list_sessions", {});
  assert.deepEqual(out.map((r) => r.id).sort(), ["s1", "s2"]);
  assert.deepEqual(calls[0][1].known, { s1: "r1", s2: "r2" });
}

// Cache versionné de pr_list : une pagination complète et versionnée
// alimente prCache ; `unchanged` exact rend les rows mémorisées.
{
  wsClient.prCache.clear();
  const params = { session: "cache-hit" };
  mock([versionedPage([row("a")], null, "v1")]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("a"));

  const calls = mock([{ unchanged: true, version: "v1" }]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("a"));
  assert.equal(calls.length, 1);
  assert.equal(calls[0][1].if_version, "v1");
}

// `unchanged` sans cache, avec une version différente, ou hors 1re
// page est une erreur — jamais une liste vide ni un cache contourné.
{
  wsClient.prCache.clear();
  const params = { session: "cache-strict" };
  await expectFailure("pr_list", params, [{ unchanged: true, version: "v1" }], 1);

  mock([versionedPage([row("a")], null, "v1")]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("a"));
  await expectFailure("pr_list", params, [{ unchanged: true, version: "v2" }], 1);
  await expectFailure(
    "pr_list",
    params,
    [versionedPage([row("b")], 1, "v1"), { unchanged: true, version: "v1" }],
    2,
  );

  const calls = mock([{ unchanged: true, version: "v1" }]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("a"));
  assert.equal(calls[0][1].if_version, "v1");
}

// Une erreur ou une page malformée pendant un refresh ne remplace pas
// la dernière liste complète connue bonne : le hit suivant repart de
// la version initiale.
{
  wsClient.prCache.clear();
  const params = { session: "cache-poison" };
  mock([versionedPage([row("good")], null, "v1")]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("good"));

  await expectFailure(
    "pr_list",
    params,
    [versionedPage([row("bad")], 1, "v2"), {}],
    2,
  );

  const calls = mock([{ unchanged: true, version: "v1" }]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("good"));
  assert.equal(calls[0][1].if_version, "v1");
}

// Mutation du registre en cours de pagination : une divergence de
// version repagine depuis zéro ; la liste finale et le cache portent
// la nouvelle version, sans mélanger les rows de l'ancienne.
{
  wsClient.prCache.clear();
  const params = { session: "cache-restart" };
  const calls = mock([
    versionedPage([row("old-a")], 1, "v1"),
    versionedPage([row("old-b")], 2, "v2"),
    versionedPage([row("new-a")], 1, "v2"),
    versionedPage([row("new-b")], null, "v2"),
  ]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("new-a", "new-b"));
  assert.deepEqual(calls.map(([, p]) => p.offset), [0, 1, 0, 1]);

  const hit = mock([{ unchanged: true, version: "v2" }]);
  assert.deepEqual(await wsClient.call("pr_list", params), stamped("new-a", "new-b"));
  assert.equal(hit[0][1].if_version, "v2");
}
