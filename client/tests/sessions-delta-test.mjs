// Test unitaire — merge du delta `list_sessions_delta` (#564) :
// inchangé, mutation unitaire, suppression, convergence `more`,
// tri identique au démon, gardes de forme et `total`.
// Usage : node tests/sessions-delta-test.mjs
// (Node ≥ 22.18 — type stripping + ts-ext-loader pour les imports TS).

import { register } from "node:module";
register(new URL("./lib/ts-ext-loader.mjs", import.meta.url));

const {
  applySessionsDelta,
  deltaKnown,
  sortedSessionRows,
  byCreatedDesc,
} = await import("../src/core/sessions-delta.ts");

let fails = 0;
const ok = (c, n) => {
  console.log((c ? "  PASS " : "  FAIL ") + n);
  if (!c) fails++;
};
const row = (id, ts, rev) => ({
  id,
  created_at: ts,
  rev,
  state: "idle",
});
const cache = (...rows) => new Map(rows.map((r) => [r.id, r]));

// --- deltaKnown : seules les lignes avec rev string comptent ----------
{
  const byId = cache(row("s-a", "t", "ra"), { id: "s-b", created_at: "t" });
  const known = deltaKnown(byId);
  ok(known["s-a"] === "ra" && !("s-b" in known), "deltaKnown ignore les rev absentes");
}

// --- Inchangé : diff vide → more=false, tri créé_at décroissant ------
{
  const byId = cache(
    row("s-a", "2026-01-01T00:00:02Z", "ra"),
    row("s-b", "2026-01-01T00:00:01Z", "rb"),
  );
  const v = { sessions: [], removed: [], more: false, total: 2 };
  ok(applySessionsDelta(byId, v) === false, "inchangé → more=false");
  const out = sortedSessionRows(byId, v.total);
  ok(out.length === 2 && out[0].id === "s-a" && out[1].id === "s-b",
    "tri created_at décroissant");
}

// --- Mutation unitaire + suppression + round `more` ------------------
{
  const byId = cache(
    row("s-a", "2026-01-01T00:00:02Z", "ra"),
    row("s-b", "2026-01-01T00:00:01Z", "rb"),
  );
  const v1 = {
    sessions: [row("s-a", "2026-01-01T00:00:02Z", "ra2")],
    removed: ["s-b"],
    more: true,
    total: 1,
  };
  ok(applySessionsDelta(byId, v1) === true, "more=true → round suivant");
  ok(byId.size === 1 && byId.get("s-a").rev === "ra2" && !byId.has("s-b"),
    "upsert + removed appliqués");
  const v2 = { sessions: [], removed: [], more: false, total: 1 };
  ok(applySessionsDelta(byId, v2) === false, "2e round → fin");
  const out = sortedSessionRows(byId, v2.total);
  ok(out.length === 1 && out[0].id === "s-a", "liste finale = 1 session");
}

// --- Création : id inconnu entre via `sessions` ----------------------
{
  const byId = cache(row("s-a", "2026-01-01T00:00:01Z", "ra"));
  const v = {
    sessions: [row("s-c", "2026-01-01T00:00:03Z", "rc")],
    removed: [],
    more: false,
    total: 2,
  };
  applySessionsDelta(byId, v);
  const out = sortedSessionRows(byId, v.total);
  ok(out[0].id === "s-c" && out[1].id === "s-a",
    "nouvelle session en tête (created_at plus récent)");
}

// --- `total` incohérent → erreur, jamais de liste tronquée -----------
{
  const byId = cache(row("s-a", "t", "r"));
  let threw = false;
  try {
    sortedSessionRows(byId, 5);
  } catch {
    threw = true;
  }
  ok(threw, "total mismatch → erreur");
  // total absent → pas de garde (vieux démon tolérant).
  ok(sortedSessionRows(cache(row("s-a", "t", "r")), undefined).length === 1,
    "total absent toléré");
}

// --- Formes malformées → erreur avant toute mutation -----------------
{
  for (const bad of [
    { sessions: "x", removed: [], more: false },
    { sessions: [], removed: [1], more: false },
    { sessions: [1], removed: [], more: false },
    { sessions: [], removed: [] }, // more absent
    null,
  ]) {
    const byId = cache(row("s-a", "t", "r"));
    let threw = false;
    try {
      applySessionsDelta(byId, bad);
    } catch {
      threw = true;
    }
    ok(threw && byId.size === 1, `malformé rejeté intact: ${JSON.stringify(bad)}`);
  }
}

// --- Tri : égalité created_at → id croissant (miroir du démon) -------
{
  const a = { id: "s-b", created_at: "t" };
  const b = { id: "s-a", created_at: "t" };
  ok(byCreatedDesc(a, b) > 0 && byCreatedDesc(b, a) < 0,
    "à created_at égal, id croissant d'abord");
}

if (fails) {
  console.log(`\n${fails} échec(s)`);
  process.exit(1);
}
console.log("\nOK");
