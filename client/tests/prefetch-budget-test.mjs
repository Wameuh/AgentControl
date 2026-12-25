// Test unitaire — budget d'octets adaptatif du prefetch (#565).
// Le planner est pur (aucun DOM/Tauri) : on le pilote avec des sessions
// et des tailles de réponse mockées. Vérifie : budget par tick et par
// fenêtre respecté, priorité visible→active→tail, rotation anti-
// starvation des sessions non prioritaires, suspension sur lien
// congestionné ou conn down. Usage : node tests/prefetch-budget-test.mjs
// (Node ≥ 22.18 — type stripping + ts-ext-loader pour les imports TS).

import { register } from "node:module";
register(new URL("./lib/ts-ext-loader.mjs", import.meta.url));

const {
  PrefetchPlanner,
  PrefetchScheduler,
  ConnMeter,
  budgetFactor,
  candidateScore,
  PREFETCH_RUN_BYTES,
  PREFETCH_WINDOW_MS,
  PREFETCH_WINDOW_BYTES,
  PREFETCH_EST_BYTES,
  LINK_SLOW_MS,
  LINK_VERY_SLOW_MS,
} = await import("../src/features/prefetch-budget.ts");
const { isLightRpc } = await import("../src/core/linkq.ts");

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};

const T0 = 1_800_000_000_000;
const iso = (msAgo) => new Date(T0 - msAgo).toISOString();

/** Session mockée — `active` choisit un état de ACTIVE_STATES. */
function sess(id, { conn, active = false, ageMs = 60_000 } = {}) {
  return {
    id,
    conn,
    state: active ? "working" : "idle",
    created_at: iso(86_400_000),
    last_event_ts: iso(ageMs),
  };
}

/** Exécute une passe complète : plan + reserve dans l'ordre, retourne
 *  { launches, deferred, cands } — les fetches sont soldés plus tard
 *  via launch.settle(bytes). */
function pass(planner, now, sessions, currentId) {
  const cands = planner.plan(now, sessions, currentId);
  const launches = [];
  const deferred = { budget: 0, link: 0, congested: 0 };
  for (const c of cands) {
    const r = planner.reserve(c, now);
    if (r.ok) launches.push(r.launch);
    else deferred[r.reason]++;
  }
  return { launches, deferred, cands };
}

// --- Cas 1 : priorité — active > tail chaude > récente > ancienne -----
{
  const tailIds = new Set(["s-tail"]);
  const planner = new PrefetchPlanner({
    inTail: (id) => tailIds.has(id),
    now: () => T0,
  });
  const sessions = [
    sess("s-old", { ageMs: 3_600_000 }), // >15 min inactive, jamais active → dormante
    sess("s-mid", { ageMs: 300_000 }),
    sess("s-act", { active: true, ageMs: 60_000 }),
    sess("s-tail", { ageMs: 600_000 }),
    sess("s-new", { ageMs: 10_000 }),
  ];
  const { cands } = pass(planner, T0, sessions);
  const order = cands.map((c) => c.session.id);
  ok(!order.includes("s-old"), "session dormante exclue du plan");
  ok(order[0] === "s-act", `active en tête (ordre: ${order})`);
  ok(
    order.indexOf("s-tail") < order.indexOf("s-mid") &&
      order.indexOf("s-new") < order.indexOf("s-mid"),
    `tail/récentes avant l'ancienne (ordre: ${order})`,
  );
}

// --- Cas 2 : budget par tick respecté, tailles variées -----------------
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  // 12 sessions actives sur une conn — plus que le budget ne peut
  // absorber en réservations (256 Kio / 32 Kio = 8 vols).
  const sessions = Array.from({ length: 12 }, (_, i) =>
    sess(`s${i}`, { active: true, ageMs: 1000 * (12 - i) }),
  );
  const { launches, deferred } = pass(planner, T0, sessions);
  ok(launches.length === 8, `${launches.length} réservations (attendu 8)`);
  ok(deferred.budget === 4, `${deferred.budget} reportés budget (attendu 4)`);
  // Sell-out avec des tailles variées — la fenêtre doit refléter le
  // réel, pas l'estimation.
  const sizes = [200_000, 5_000, 48_000, 120_000, 10_000, 60_000, 30_000, 90_000];
  let i = 0;
  for (const l of launches) l.settle(sizes[i++ % sizes.length], T0);
  const used = planner.usedBytes("default", T0);
  const expected = sizes.reduce((a, b) => a + b, 0);
  ok(used === expected, `fenêtre = réel soldé (${used} ≠ ${expected}?)`);
  ok(used <= PREFETCH_WINDOW_BYTES, "fenêtre sous le plafond glissant");
}

// --- Cas 3 : rotation anti-starvation — les reportés passent -----------
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const mk = () =>
    Array.from({ length: 12 }, (_, i) =>
      sess(`s${i}`, { active: true, ageMs: 1000 * (12 - i) }),
    );
  const keyOf = (l) => l.candidate.key;
  const p1 = pass(planner, T0, mk(), undefined);
  ok(p1.launches.length === 8 && p1.deferred.budget === 4,
    `passe 1 : 8 lancés / 4 reportés (eu ${p1.launches.length}/${p1.deferred.budget})`);
  const deferredKeys = new Set(
    p1.cands
      .map((c) => c.key)
      .filter((k) => !p1.launches.some((l) => keyOf(l) === k)),
  );
  for (const l of p1.launches) l.settle(2_000, T0);
  // Passe 2 : le run repart à zéro, la fenêtre garde ~16 Kio — les 4
  // reportés ont un bonus de score et doivent passer devant.
  const p2 = pass(planner, T0 + 60_000, mk(), undefined);
  const p2keys = new Set(p2.launches.map(keyOf));
  const rotated = [...deferredKeys].every((k) => p2keys.has(k));
  ok(rotated, "les 4 reportés de la passe 1 passent à la passe 2");
  ok(p2.launches.length === 8, `${p2.launches.length} lancés à la passe 2`);
}

// --- Cas 4 : fenêtre glissante borne les rafales ------------------------
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const mk = () =>
    Array.from({ length: 12 }, (_, i) =>
      sess(`s${i}`, { active: true, ageMs: 1000 * (12 - i) }),
    );
  // Réponses de 90 Kio : 8 vols ≈ 720 Kio remplissent la fenêtre
  // (768 Kio) — la passe suivante doit être refusée par la fenêtre,
  // pas seulement par le budget du tick.
  const p1 = pass(planner, T0, mk(), undefined);
  for (const l of p1.launches) l.settle(90_000, T0);
  const p2 = pass(planner, T0 + 60_000, mk(), undefined);
  ok(
    p2.launches.length <= 2 && p2.deferred.budget >= 10,
    `passe 2 bridée par la fenêtre (${p2.launches.length} lancés, ` +
      `${p2.deferred.budget} reportés)`,
  );
  for (const l of p2.launches) l.settle(90_000, T0 + 60_000);
  // 5 min plus tard la fenêtre a expiré → budget à nouveau disponible.
  const p3 = pass(planner, T0 + PREFETCH_WINDOW_MS + 120_000, mk(), undefined);
  ok(p3.launches.length === 8, `${p3.launches.length} lancés après expiration`);
}

// --- Cas 5 : congestion du lien ------------------------------------------
{
  ok(budgetFactor(undefined) === 1, "pas de mesure → nominal");
  ok(budgetFactor(100) === 1, "lien sain → nominal");
  ok(budgetFactor(LINK_SLOW_MS) === 0.25, "latence ≥ seuil → ×0,25");
  ok(budgetFactor(LINK_VERY_SLOW_MS) === 0, "latence ≥ très lent → suspendu");

  // Lien très lent → reserve refuse tout (congested), les autres
  // conns continuent.
  const planner = new PrefetchPlanner({
    linkLatency: (conn) => (conn === "slow" ? LINK_VERY_SLOW_MS + 1 : 50),
    now: () => T0,
  });
  const sessions = [
    sess("a1", { conn: "slow", active: true }),
    sess("b1", { conn: "fast", active: true }),
    sess("b2", { conn: "fast", active: true, ageMs: 2000 }),
  ];
  const { launches, deferred, cands } = pass(planner, T0, sessions);
  // La conn à latence ≥ LINK_VERY_SLOW est exclue du plan AVANT la
  // borne TAIL_MAX — elle ne peut pas évincer les candidates saines.
  ok(
    cands.every((c) => c.conn !== "slow"),
    "conn très lente absente du plan",
  );
  ok(deferred.congested === 0, `${deferred.congested} reporté congestion`);
  ok(launches.length === 2, `${launches.length} lancés sur la conn saine`);

  // Latence moyenne → budget réduit : 256K×0,25 = 64K → 2 vols d'EST.
  const p2 = new PrefetchPlanner({
    linkLatency: () => LINK_SLOW_MS,
    now: () => T0,
  });
  const many = Array.from({ length: 6 }, (_, i) =>
    sess(`m${i}`, { active: true, ageMs: 1000 * (6 - i) }),
  );
  const r2 = pass(p2, T0, many);
  ok(r2.launches.length === 2, `${r2.launches.length} lancés à ×0,25 (attendu 2)`);
  ok(r2.deferred.budget === 4, `${r2.deferred.budget} reportés budget réduit`);
}

// --- Cas 6 : conn down → skip sans toucher le budget --------------------
{
  const planner = new PrefetchPlanner({
    connState: (conn) => (conn === "dead" ? "down" : undefined),
    now: () => T0,
  });
  const sessions = [
    sess("d1", { conn: "dead", active: true }),
    sess("o1", { conn: "ok", active: true }),
    sess("o2", { conn: "ok", active: true, ageMs: 2000 }),
  ];
  const { launches, deferred, cands } = pass(planner, T0, sessions);
  ok(
    cands.every((c) => c.conn !== "dead"),
    "conn down absente du plan",
  );
  ok(deferred.link === 0, `${deferred.link} reporté lien down`);
  ok(launches.length === 2, "les conns ok continuent");
}

// --- Cas 7 : session courante exclue + active reste candidate -----------
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const sessions = [
    sess("cur", { active: true }),
    sess("other", { active: true, ageMs: 5000 }),
  ];
  const p1 = pass(planner, T0, sessions, "cur");
  ok(p1.cands.every((c) => c.session.id !== "cur"), "session affichée exclue");
  ok(p1.launches.length === 1, "une seule candidate restante");
  const p2 = pass(planner, T0 + 60_000, sessions, "cur");
  ok(p2.launches.length === 1, "active toujours candidate à la passe suivante");
}

// --- Cas 8 : ConnMeter isolé — fenêtre glissante expire -----------------
{
  const m = new ConnMeter();
  m.beginRun(1);
  const old = m.launch(T0, PREFETCH_EST_BYTES);
  m.settle(T0, old, PREFETCH_WINDOW_BYTES); // remplit la fenêtre
  ok(!m.canLaunch(T0 + 1000, PREFETCH_EST_BYTES), "run+fenêtre pleins → pas de launch");
  m.beginRun(1); // passe suivante : le run repart, la fenêtre reste pleine
  ok(!m.canLaunch(T0 + 2000, PREFETCH_EST_BYTES), "fenêtre encore pleine → pas de launch");
  ok(
    m.canLaunch(T0 + PREFETCH_WINDOW_MS + 1, PREFETCH_EST_BYTES),
    "fenêtre expirée → room",
  );
}

// --- Cas 8b : settle tardif d'un vol d'un run précédent ------------------
{
  const m = new ConnMeter();
  m.beginRun(1);
  const cOld = m.launch(T0, 10_000);
  m.beginRun(1); // epoch suivant : le run repart à zéro
  const cNew = m.launch(T0 + 1000, PREFETCH_EST_BYTES);
  m.settle(T0 + 2000, cOld, 50_000);
  // Le réel du vieux vol compte dans la fenêtre…
  ok(
    m.usedBytes(T0 + 2000) === 50_000 + PREFETCH_EST_BYTES,
    `vieux settle visible dans la fenêtre (${m.usedBytes(T0 + 2000)})`,
  );
  // …mais pas dans le runSpent du run courant : un nouveau vol tient.
  ok(m.canLaunch(T0 + 2000, PREFETCH_EST_BYTES), "run courant pas chargé par le vieux settle");
  m.settle(T0 + 2000, cNew, 4_000);
}

// --- Cas 9 : score — les bonus sont visibles -----------------------------
{
  const base = 1_000_000;
  const sActive = candidateScore(base, true, false);
  const sTail = candidateScore(base, false, true);
  const sPlain = candidateScore(base, false, false);
  ok(sActive > sTail && sTail > sPlain, "active > tail > plain");
  ok(
    sActive - sPlain === 30 * 60_000 && sTail - sPlain === 10 * 60_000,
    "bonus de score conformes",
  );
}

// --- Cas 10 : estimation par tail — grosse session réserve sa taille ---
{
  const estimates = { big: 200_000, small: 5_000 };
  const planner = new PrefetchPlanner({
    tailEstimate: (id) => estimates[id],
    now: () => T0,
  });
  const sessions = [
    sess("small", { active: true, ageMs: 500 }),
    sess("big", { active: true, ageMs: 1000 }),
    sess("mid1", { active: true, ageMs: 2000 }),
    sess("mid2", { active: true, ageMs: 3000 }),
    sess("mid3", { active: true, ageMs: 4000 }),
    sess("mid4", { active: true, ageMs: 5000 }),
  ];
  const { launches, deferred } = pass(planner, T0, sessions);
  // « big » réserve 200 Kio : small(32K)+big(200K)=232K ≤ 256K, puis
  // 264K > 256K → plus rien ne rentre dans le run.
  const keys = launches.map((l) => l.candidate.key);
  const bigLaunched = keys.includes("default:big");
  ok(bigLaunched, `grosse session candidate (ordre: ${keys})`);
  ok(launches.length <= 3, `${launches.length} lancés avec big à 200Kio`);
  ok(deferred.budget > 0, `${deferred.budget} reportés à cause de big`);
}

// --- Cas 11 : scheduler — la concurrence ne gaspille plus les reports --
// MAX_INFLIGHT borne les vols : les candidates au-delà des slots
// attendent leur tour et reçoivent leur reserve() (budget + streak)
// au moment du lancement — avant, elles restaient invisibles et les
// mêmes sessions gagnaient à chaque passe (#565 revue).
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const sessions = Array.from({ length: 12 }, (_, i) =>
    sess(`s${i}`, { active: true, ageMs: 1000 * (12 - i) }),
  );
  const launched = [];
  const drains = [];
  const sched = new PrefetchScheduler(
    (c, now) => planner.reserve(c, now),
    (c, l) => launched.push({ key: c.key, l }),
    { maxInflight: 3, now: () => T0, onDrain: (s) => drains.push(s) },
  );
  sched.submit(planner.plan(T0, sessions));
  ok(launched.length === 3, `3 vols max au tick (eu ${launched.length})`);
  // Solde chaque vol terminé → done() libère un slot → la file avance.
  // Settle au montant réservé : le budget reste le facteur limitant.
  const doneKeys = new Set();
  let guard = 0;
  while (guard++ < 50) {
    const f = launched.find((x) => !doneKeys.has(x.key));
    if (!f) break;
    doneKeys.add(f.key);
    f.l.settle(PREFETCH_EST_BYTES, T0);
    sched.done(f.key);
  }
  ok(launched.length === 8, `${launched.length} tentés (budget = 8 vols)`);
  ok(drains.length === 1, `onDrain appelé une fois (eu ${drains.length})`);
  ok(
    drains[0]?.launched === 8 && drains[0]?.deferredBudget === 4,
    `stats exactes : 8 lancés / 4 reportés budget ` +
      `(eu ${drains[0]?.launched}/${drains[0]?.deferredBudget})`,
  );
  // Les 4 reportés ont leur streak → à la passe suivante ils passent
  // devant (rotation de bout en bout, plus de famine).
  const deferredKeys = new Set(
    sessions.map((s) => `default:${s.id}`).filter(
      (k) => !launched.some((x) => x.key === k),
    ),
  );
  // La passe 2 est bornée pareil : on solde pour tout tenter.
  const l2 = [];
  const drains2 = [];
  const sched3 = new PrefetchScheduler(
    (c, now) => planner.reserve(c, now),
    (c, l) => l2.push({ key: c.key, l }),
    { maxInflight: 3, now: () => T0 + 60_000, onDrain: (s) => drains2.push(s) },
  );
  sched3.submit(planner.plan(T0 + 120_000, sessions));
  const done2 = new Set();
  guard = 0;
  while (guard++ < 50) {
    const f = l2.find((x) => !done2.has(x.key));
    if (!f) break;
    done2.add(f.key);
    f.l.settle(PREFETCH_EST_BYTES, T0 + 120_000);
    sched3.done(f.key);
  }
  const l2keys = new Set(l2.map((x) => x.key));
  ok(
    [...deferredKeys].every((k) => l2keys.has(k)),
    "les reportés de la passe 1 passent à la passe 2 (scheduler)",
  );
}

// --- Cas 12 : scheduler — busy conserve la file, rien ne part ---------
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const sessions = [
    sess("b1", { active: true }),
    sess("b2", { active: true, ageMs: 2000 }),
  ];
  let busy = true;
  const launched = [];
  const sched = new PrefetchScheduler(
    (c, now) => planner.reserve(c, now),
    (c) => launched.push(c.key),
    { isBusy: () => busy, now: () => T0 },
  );
  sched.submit(planner.plan(T0, sessions));
  ok(launched.length === 0, "busy → aucun lancement");
  busy = false;
  sched.done("default:b1"); // libère un slot (aucun vol réel) → pump
  ok(launched.length === 2, `file reprise après busy (${launched.length})`);
}

// --- Cas 13 : isLightRpc — seules les lectures réellement légères -----
// Le signal de congestion ne doit pas être pollué par les grosses
// pages events ni les méthodes lourdes (#565 revue).
{
  ok(isLightRpc("daemon_status", {}), "daemon_status léger");
  ok(isLightRpc("session_info", {}), "session_info léger");
  ok(isLightRpc("events", { limit: 5 }), "events limit=5 léger (prefetch)");
  ok(!isLightRpc("events", { limit: 50 }), "events limit=50 exclu (PAGE)");
  ok(!isLightRpc("events", { limit: 200 }), "events limit=200 exclu");
  ok(!isLightRpc("events", {}), "events sans limit exclu");
  ok(!isLightRpc("events", { limit: 0 }), "events limit=0 exclu");
  ok(!isLightRpc("pr_sync", {}), "pr_sync exclu");
  ok(!isLightRpc("list_sessions", {}), "list_sessions exclu");
}

// --- Cas 14 : meter sans candidate — la fenêtre survit -----------------
// active → idle → active dans les 5 min : les octets déjà engagés
// doivent encore compter, sinon le plafond glissant est réinitialisé
// à chaque trou de candidat (#565 revue).
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const mk = (active, ageMs = 60_000) =>
    Array.from({ length: 8 }, (_, i) =>
      sess(`w${i}`, { active, ageMs: ageMs + i }));
  // Passe 1 : actives → 8 vols soldés à 90 Kio → fenêtre ~720 Kio.
  const p1 = pass(planner, T0, mk(true));
  ok(p1.launches.length === 8, `p1 : ${p1.launches.length} vols`);
  for (const l of p1.launches) l.settle(90_000, T0);
  // Passe 2 : transition idle — encore candidates, fenêtre quasi pleine.
  pass(planner, T0 + 60_000, mk(false));
  // Passe 3 : dormantes (>15 min) → ni transition ni report actif
  // (streak exige recentInactive) → plus aucune candidate → purge ?
  pass(planner, T0 + 120_000, mk(false, 20 * 60_000));
  const used = planner.usedBytes("default", T0 + 120_000);
  ok(used > 700_000, `fenêtre préservée sans candidate (${used})`);
  // Passe 4 : réactivation dans la fenêtre → budget toujours saturé.
  const p4 = pass(planner, T0 + 180_000, mk(true));
  ok(
    p4.launches.length === 0 && p4.deferred.budget === 8,
    `p4 : fenêtre encore pleine → 0 lancé/${p4.deferred.budget} reportés`,
  );
}

// --- Cas 15 : inTail réel — la rotation peut demander une passe de plus -
// Les sessions effectivement préfetchées entrent dans la LRU des queues
// → bonus « proche du switch » comparable au bonus de report : la
// rotation des reportées peut prendre une passe de plus, jamais de
// famine (#565 revue, note non bloquante).
{
  const tailIds = new Set();
  const planner = new PrefetchPlanner({
    inTail: (id) => tailIds.has(id),
    now: () => T0,
  });
  const mk = () =>
    Array.from({ length: 12 }, (_, i) =>
      sess(`t${i}`, { active: true, ageMs: 1000 * (12 - i) }));
  const p1 = pass(planner, T0, mk());
  const winners = new Set(
    p1.launches.map((l) => l.candidate.session.id));
  for (const l of p1.launches) l.settle(2_000, T0);
  for (const id of winners) tailIds.add(id); // préfetchées → LRU
  const p2 = pass(planner, T0 + 60_000, mk());
  const deferred = new Set(
    p1.cands
      .map((c) => c.key)
      .filter((k) => !p1.launches.some((l) => l.candidate.key === k)));
  const p2keys = new Set(p2.launches.map((l) => l.candidate.key));
  const p2missed = [...deferred].filter((k) => !p2keys.has(k));
  for (const l of p2.launches) l.settle(2_000, T0 + 60_000);
  const p3 = pass(planner, T0 + 120_000, mk());
  const p3keys = new Set(p3.launches.map((l) => l.candidate.key));
  ok(
    p2missed.every((k) => p3keys.has(k)),
    `reportées passent au plus tard à la passe 3 ` +
      `(${p2missed.length} manquées à p2)`,
  );
}

// --- Cas 16 : reportée inactive reste candidate jusqu'à passer --------
// Une session inactive récente qui perd la passe par budget voyait son
// akey consommé par plan() : à la passe suivante seen.key === akey →
// exclue, le bonus anti-starvation ne jouait que pour les actives.
// Désormais la série de report la maintient candidate (#565 revue).
{
  const planner = new PrefetchPlanner({ now: () => T0 });
  const sessions = [
    ...Array.from({ length: 8 }, (_, i) =>
      sess(`a${i}`, { active: true, ageMs: 1000 * (8 - i) })),
    ...Array.from({ length: 4 }, (_, i) =>
      sess(`i${i}`, { ageMs: 5000 + i })), // idle récentes
  ];
  const p1 = pass(planner, T0, sessions);
  ok(p1.launches.length === 8, `p1 : ${p1.launches.length} actives lancées`);
  const deferredKeys = p1.cands
    .map((c) => c.key)
    .filter((k) => !p1.launches.some((l) => l.candidate.key === k));
  ok(deferredKeys.length === 4, `${deferredKeys.length} inactives reportées`);
  for (const l of p1.launches) l.settle(2_000, T0);
  // Passe 2 : les reportées inactives doivent être de retour candidates
  // (streak > 0 + récentes) — et le streak les fait finir par passer.
  const p2 = pass(planner, T0 + 60_000, sessions);
  const p2cands = new Set(p2.cands.map((c) => c.key));
  ok(
    deferredKeys.every((k) => p2cands.has(k)),
    "reportées inactives toujours candidates à p2",
  );
  for (const l of p2.launches) l.settle(2_000, T0 + 60_000);
  // Le bonus +10 min/passe finit par dépasser le bonus « active »
  // (+30 min). Une fois lancée la série est soldée et la session
  // repasse sous les règles normales — on accumule donc les lancés de
  // chaque passe : chaque reportée doit avoir été tentée au plus tard
  // à la passe 5.
  const got = new Set(p2.launches.map((l) => l.candidate.key));
  for (let p = 3; p <= 5 && !deferredKeys.every((k) => got.has(k)); p++) {
    const r = pass(planner, T0 + p * 60_000, sessions);
    for (const l of r.launches) {
      got.add(l.candidate.key);
      l.settle(2_000, T0 + p * 60_000);
    }
  }
  ok(
    deferredKeys.every((k) => got.has(k)),
    "reportées inactives lancées au plus tard à la passe 5",
  );
}

console.log(fails ? `\n${fails} échec(s)` : "\nTous les tests passent");
process.exit(fails ? 1 : 0);
