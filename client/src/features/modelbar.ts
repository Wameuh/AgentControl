// ---------------------------------------------------------------------------
// Sélecteurs mode/modèle/effort du header : helpers de décomposition des
// identifiants de modèles (effort suffixe ou [params]) et wiring des
// <select>. Le dialogue Fusion reste dans fusion-dialog.ts.
// ---------------------------------------------------------------------------

import { $, showErr } from "../core/dom";
import { call } from "../core/rpc";
import { app } from "../core/state";
import { t } from "../i18n";
import type { CmdInfo, ConfigOption, SessionMeta } from "../core/types";
import { confirmBypass, isBypassMode, sessionMode } from "./bypass";
import { cfgEffortLabel } from "./cfg-i18n";
import { costFor } from "./modelcosts";

export const cmdName = (c: CmdInfo) => (typeof c === "string" ? c.replace(/^\//, "") : c.name);
export const cmdDesc = (c: CmdInfo) => (typeof c === "string" ? "" : (c.description ?? ""));
export const cmdHint = (c: CmdInfo) => (typeof c === "string" ? "" : (c.hint ?? ""));

// Devin : les modèles portent l'effort en suffixe (-medium/-high/...) ;
// Cursor/Codex : variantes `base[param=v,…]` (ex. gpt-6.1-sol[medium]).
const EFF_RE = /-(low|minimal|medium|high|max|xhigh|none|lightning)$/;
const BRACKET_RE = /(\[[^\]]*\])$/;
export const splitModel = (v: string): [string, string] => {
  const b = BRACKET_RE.exec(v);
  if (b) return [v.slice(0, -b[0].length), b[1]];
  const m = EFF_RE.exec(v);
  return m ? [v.slice(0, -m[0].length), m[1]] : [v, ""];
};
// base + variante : "-" pour les efforts suffixe, concat pour les [params]
export const joinModel = (base: string, eff: string) =>
  !eff ? base : eff.startsWith("[") ? base + eff : `${base}-${eff}`;

/** Libellé « plat » d'une valeur modèle — pour les listes SANS
 *  contrôle d'effort dédié : jamais de crochets [params] bruts, et les
 *  variantes d'effort RESTENT distinguables (ici le suffixe d'id ou
 *  les params sont la seule information d'effort — les retirer
 *  afficherait des options identiques envoyant des ids différents). */
export function modelLabel(v: string, name?: string): string {
  if (v.startsWith("fusion-")) return name?.trim() || v;
  const n = name?.trim() ?? "";
  if (n && !n.includes("[")) return n;
  const [b, e] = splitModel(v);
  if (!e.startsWith("[")) return v;
  const inner = e.slice(1, -1).trim();
  return inner ? `${b} · ${inner}` : b;
}

export interface ModelGroup {
  /** Base dédupliquée (splitModel) — clé de regroupement. */
  base: string;
  /** Premier id complet annoncé pour cette base — valeur canonique à
   *  envoyer : les agents à résolution stricte refusent une base nue
   *  ambiguë (ex. devin « glm-5-3 » → glm-5-3-max | glm-5-3-flash-max). */
  id: string;
  label: string;
  /** Variante effort/[params] du premier id — sert aux lookups coût et
   *  à l'envoi historique quand pas de contrôle d'effort dédié. */
  effort: string;
}

/** Options modèle regroupées par base : une entrée par modèle quand
 *  l'effort a son propre contrôle (thought_level) ou pour la vue
 *  « base + select d'effort ». Les combos fusion-* traversent tels
 *  quels — leur effort fait partie de l'identifiant de combo.
 *  `name`/`label` bruts de l'annonce servent au libellé de groupe :
 *  nom informatif, sinon libellé fourni (catalogue badgé), sinon la
 *  base nue — le suffixe/params d'effort ne doit pas fuir dans une
 *  vue groupée (l'effort a son propre contrôle). */
export function groupModelOpts(
  opts: { v: string; name?: string; label?: string }[],
): ModelGroup[] {
  const out = new Map<string, ModelGroup>();
  for (const o of opts) {
    if (o.v.startsWith("fusion-")) {
      if (!out.has(o.v))
        out.set(o.v, { base: o.v, id: o.v, label: o.name?.trim() || o.label || o.v, effort: "" });
      continue;
    }
    const [b, e] = splitModel(o.v);
    const g = out.get(b);
    if (!g) {
      const n = o.name?.trim() ?? "";
      const l = o.label?.trim() ?? "";
      const label =
        n && n !== o.v && !n.includes("[")
          ? n
          : l && l !== o.v && !l.includes("[") && !l.includes("=")
            ? l
            : b;
      out.set(b, { base: b, id: o.v, label, effort: e });
    }
    // effort = première variante non vide de la base (lookup coût /
    // envoi historique) — un id nu annoncé en premier ne doit pas
    // masquer la variante effort du groupe.
    else if (!g.effort && e) g.effort = e;
  }
  return [...out.values()];
}

/** Décompose "fusion-<prim>-<eff>-sidekick-<side>-<eff>" → [pb, pe, sb, se]. */
export function fusionParts(v: string): [string, string, string, string] | null {
  if (!v.startsWith("fusion-")) return null;
  const rest = v.slice("fusion-".length);
  const i = rest.indexOf("-sidekick-");
  if (i < 0) return null;
  const [pb, pe] = splitModel(rest.slice(0, i));
  const [sb, se] = splitModel(rest.slice(i + "-sidekick-".length));
  return [pb, pe, sb, se];
}

/** Retire le suffixe badge catalogue (« · catalogue ») — il qualifie
 *  la SOURCE de la valeur dans les listes de choix, pas l'identité du
 *  modèle dans les résumés (« agent · modèle · effort »). */
export const stripCatalogBadge = (l: string): string => {
  const suf = ` · ${t("catalog_badge")}`;
  return l.endsWith(suf) ? l.slice(0, -suf.length) : l;
};

/** Libellé de l'option sélectionnée d'un select de config — `data-lbl`
 *  posé au remplissage (libellé sans suffixe coût ni badge catalogue) ;
 *  repli sur la valeur brute si le dataset est absent. */
export function selOptionLabel(sel: HTMLSelectElement): string {
  return sel.selectedOptions[0]?.dataset.lbl || sel.value;
}

/** Libellé humain d'une valeur modèle — d'abord la correspondance
 *  EXACTE dans les options annoncées (variante complète « swe-2-1-
 *  medium » → son nom propre, comme les options du dialogue de
 *  création), puis le groupe dédupliqué (base + effort à part),
 *  sinon modelLabel. Jamais l'id brut quand un libellé est connu. */
export function modelValueLabel(v: string): string {
  const opts = modelOpts();
  const exact = opts.find((o) => o.v === v);
  if (exact) {
    return exact.label
      ? stripCatalogBadge(exact.label)
      : modelLabel(exact.v, exact.name);
  }
  const g = groupModelOpts(opts).find(
    (g) => g.base === v || g.id === v || splitModel(v)[0] === g.base,
  );
  return g ? stripCatalogBadge(g.label) : modelLabel(v);
}

/** Résumé « agent · modèle · effort » — source unique du header
 *  desktop (chat-head) et de la barre mobile (session-bar) :
 *  libellés des options sélectionnées (`data-lbl`), jamais d'id
 *  interne brut ni de pseudo-id « modèle-effort » fabriqué
 *  (joinModel). Deux régimes, calqués sur le dialogue de création :
 *  - thought_level orthogonal → « modèle · effort », libellé de
 *    groupe + nom de l'option d'effort ;
 *  - effort = variante du modèle (suffixe/[params]) → libellé de la
 *    variante complète réellement rapportée (meta.model), la même
 *    identité que l'option choisie à la création. */
export function sessionConfigParts(s: SessionMeta): string[] {
  const parts = [s.agent];
  const ms = $("model-select") as HTMLSelectElement;
  const es = $("effort-select") as HTMLSelectElement;
  const mf = $("model-free") as HTMLInputElement;
  if (!ms.hidden && ms.value === "__fusion") {
    if (s.model) parts.push(modelValueLabel(s.model));
  } else if (!ms.hidden && ms.value) {
    if (thoughtLevelOpt(s.config_options)) {
      parts.push(selOptionLabel(ms));
      if (es.value) parts.push(selOptionLabel(es));
    } else {
      // meta.model = variante complète rapportée (vérité agent) ;
      // repli sur la reconstruction select quand absente.
      const full =
        s.model || (es.value ? joinModel(ms.value, es.value) : ms.value);
      parts.push(modelValueLabel(full));
    }
  } else if (!mf.hidden && mf.value) {
    parts.push(mf.value);
  } else if (s.model) {
    parts.push(modelValueLabel(s.model));
  }
  return parts.filter(Boolean);
}

const modelOpts = (): { v: string; name?: string; label?: string }[] =>
  JSON.parse(($("model-select") as HTMLSelectElement).dataset.opts || "[]");

/** Remplit le select d'effort pour une base de modèle donnée. */
export function effortsFor(base: string): string[] {
  const effs = new Set<string>();
  for (const o of modelOpts()) {
    const [b, e] = splitModel(o.v);
    if (b === base && e) effs.add(e);
  }
  return [...effs];
}

/** Valeur complète à envoyer pour `base` : seulement une option annoncée par l'agent
 *  (l'agent refuse une base nue quand elle n'existe qu'avec un suffixe d'effort). */
export function resolveModel(base: string, eff: string): string {
  const effs = effortsFor(base);
  if (eff && effs.includes(eff)) return joinModel(base, eff);
  if (modelOpts().some((o) => o.v === base)) return base;
  return effs.length ? joinModel(base, effs[0]) : base;
}

export function fillEfforts(base: string, cur: string) {
  const es = $("effort-select") as HTMLSelectElement;
  const effs = effortsFor(base);
  es.innerHTML = "";
  for (const e of effs) {
    const o = document.createElement("option");
    o.value = e;
    // "[context=…,effort=…]" → contenu lisible sans les crochets
    // ("[]" de cursor = variante par défaut → garder "[]" plutôt que vide)
    const label = cfgEffortLabel(
      e,
      e.startsWith("[") ? e.slice(1, -1) || e : e,
    );
    // Libellé pur pour les résumés (sessionConfigParts) — sans le
    // suffixe coût ajouté au textContent.
    o.dataset.lbl = label;
    // Coût catalogue du modèle complet (base + effort) quand dispo —
    // suffixe indicatif, absent si le provider n'expose rien.
    const cost = costFor(joinModel(base, e));
    o.textContent = label + (cost ? ` · ${cost.label}` : "");
    if (cost?.detail) o.title = cost.detail;
    es.appendChild(o);
  }
  if (effs.includes(cur)) es.value = cur;
}

/** Re-rendu du header après une meta posée localement — branché par
 *  initModelBar (metaChanged = chat.updateHeader). */
let headerSync: () => void = () => {};

/** #471 — aligne la méta cliente sur la valeur effective rapportée
 *  par le démon (meta post-application, `{"model"|"value": applied}`).
 *  Seule vérité quand l'agent ne renvoie ni configOptions ni
 *  notification : sans ça le résumé « agent · modèle · effort »
 *  garderait la valeur demandée indéfiniment. */
export function noteAppliedModel(applied: string | undefined, sid?: string) {
  if (!applied || !app.current) return;
  // Réponse tardive : n'écrire que si la session affichée est toujours
  // celle pour laquelle le RPC a été lancé — sinon le modèle de A
  // s'afficherait dans B.
  if (sid !== undefined && app.current.id !== sid) return;
  app.current.model = applied;
  const mo = (app.current.config_options ?? []).find(
    (o) => o.id === "model" || o.category === "model",
  );
  if (mo) mo.currentValue = applied;
  headerSync();
}

/** Valeur effective (`model` pour set_model, `value` pour
 *  set_config_option) portée par la réponse RPC. */
function appliedOf(r: unknown): string | undefined {
  const o = (r ?? {}) as { model?: unknown; value?: unknown };
  if (typeof o.model === "string") return o.model;
  if (typeof o.value === "string") return o.value;
  return undefined;
}

export function applyModelValue(v: string) {
  if (!app.current) return;
  const sid = app.current.id;
  const md = $("model-select") as HTMLSelectElement;
  const req = md.dataset.cfgid
    ? call("set_config_option", { session: sid, config_id: md.dataset.cfgid, value: v })
    : call("set_model", { session: sid, model: v });
  req
    .then((r) => noteAppliedModel(appliedOf(r), sid))
    .catch((er) => showErr(String(er)));
}

/** Combinaisons Fusion réellement annoncées par l'agent (liste fermée :
 *  composer librement fusion-A-eff-sidekick-B-eff renvoie Invalid params). */
export function fusionTable() {
  const opts: { v: string; label: string }[] = JSON.parse(
    ($("model-select") as HTMLSelectElement).dataset.opts || "[]",
  );
  const valid = new Set<string>();
  const prims = new Map<string, Set<string>>();               // base primaire → efforts
  const sides = new Map<string, Map<string, Set<string>>>(); // "pb|pe" → sidekick → efforts
  for (const o of opts) {
    const p = fusionParts(o.v);
    if (!p) continue;
    valid.add(o.v);
    const [pb, pe, sb, se] = p;
    if (!prims.has(pb)) prims.set(pb, new Set());
    prims.get(pb)!.add(pe);
    const key = `${pb}|${pe}`;
    if (!sides.has(key)) sides.set(key, new Map());
    const m = sides.get(key)!;
    if (!m.has(sb)) m.set(sb, new Set());
    m.get(sb)!.add(se);
  }
  return { valid, prims, sides };
}

// ---------------------------------------------------------------------------
// thought_level : effort de raisonnement annoncé comme config_option à part
// entière (Devin — « Thinking », valeurs propres à chaque modèle). Quand il
// est annoncé, effort-select se rebinde dessus ; sinon repli sur l'heuristique
// de suffixe des ids de modèles (comportement historique).
// ---------------------------------------------------------------------------

/** config_option « effort de raisonnement » annoncée par l'agent, s'il y en a une. */
export function thoughtLevelOpt(copts: ConfigOption[] | undefined): ConfigOption | undefined {
  return copts?.find((o) => o.id === "thought_level" || o.category === "thought_level");
}

/** Remplit effort-select depuis les options annoncées d'une config_option
 *  (thought_level) — la valeur courante rapportée par l'agent fait foi. */
export function fillThoughtLevels(sel: HTMLSelectElement, opt: ConfigOption) {
  sel.innerHTML = "";
  for (const o of opt.options) {
    const el = document.createElement("option");
    el.value = o.value;
    // Niveaux d'effort connus (low/medium/high/max) → langue de
    // l'interface ; le nom brut de l'agent sinon.
    const label = cfgEffortLabel(o.value, o.name || o.value);
    el.textContent = label;
    el.dataset.lbl = label;
    sel.appendChild(el);
  }
  sel.value = opt.currentValue ?? "";
}

// Effort souhaité mémorisé par (session, modèle) : thought_level est PAR
// MODÈLE — les options et le défaut varient d'un modèle à l'autre, donc un
// choix ne se ré-applique qu'au retour sur le modèle où il a été fait.
// Mémoire UI (volatil) : le replay respawn reste au démon (desired_config,
// dernière valeur posée — le client re-pousse au besoin via la transition).
const effortMem = new Map<string, Map<string, string>>();
const lastModelSeen = new Map<string, string>();

/** Vrai quand `model` diffère du dernier modèle vu pour cette session —
 *  déclencheur unique de la ré-application d'effort (une transition, pas
 *  un état : updateHeader tourne à chaque event méta). */
export function modelTransition(sid: string, model: string): boolean {
  const prev = lastModelSeen.get(sid);
  if (prev === model) return false;
  lastModelSeen.set(sid, model);
  return true;
}

export function rememberEffort(sid: string, model: string, effort: string) {
  let m = effortMem.get(sid);
  if (!m) effortMem.set(sid, (m = new Map()));
  m.set(model, effort);
}

export function rememberedEffort(sid: string, model: string): string | undefined {
  return effortMem.get(sid)?.get(model);
}

export function fillSel(s: HTMLSelectElement, items: [string, string][]) {
  s.innerHTML = "";
  for (const [v, label] of items) {
    const o = document.createElement("option");
    o.value = v;
    o.textContent = label;
    s.appendChild(o);
  }
}

/** Wiring des <select> du header ; `openFusion` injecté (fusion-dialog),
 *  `metaChanged` re-rend le header après une meta rafraîchie. */
export function initModelBar(openFusion: () => void, metaChanged: () => void = () => {}) {
  headerSync = metaChanged;
  ($("mode-select") as HTMLSelectElement).onchange = async (e) => {
    if (!app.current) return;
    const sel = e.target as HTMLSelectElement;
    // « Bypass Permissions » : le mode sans aucune confirmation ne
    // s'active pas d'un simple choix de menu — dialogue dédié, et
    // annulation = sélection restaurée sur le mode courant.
    const cur = sessionMode(app.current);
    if (isBypassMode(sel.value) && !isBypassMode(cur)) {
      // La feuille Session mobile est une <dialog> modale : deux modales
      // ne se recouvrent pas proprement — on la referme avant le nôtre
      // (même motif que la fusion dans session-sheet.pick).
      const sheet = $("dlg-session") as HTMLDialogElement;
      if (sheet.open) sheet.close();
      if (!(await confirmBypass())) {
        sel.value = cur;
        return;
      }
    }
    const req = sel.dataset.cfgid
      ? call("set_config_option", { session: app.current.id, config_id: sel.dataset.cfgid, value: sel.value })
      : call("set_mode", { session: app.current.id, mode: sel.value });
    req.catch((er) => showErr(String(er)));
  };

  ($("model-select") as HTMLSelectElement).onchange = (e) => {
    const sel = e.target as HTMLSelectElement;
    if (sel.value === "__fusion") {
      openFusion();
      return;
    }
    // thought_level annoncé : l'effort est orthogonal au modèle — envoyer
    // la variante annoncée sans joindre de suffixe d'effort (le niveau se
    // règle via effort-select, et le agent ré-annonce SES options pour le
    // nouveau modèle — sa valeur courante fera foi, cf. updateHeader).
    if (thoughtLevelOpt(app.current?.config_options)) {
      applyModelValue(resolveModel(sel.value, ""));
      return;
    }
    fillEfforts(sel.value, "");
    applyModelValue(resolveModel(sel.value, ($("effort-select") as HTMLSelectElement).value));
  };

  ($("effort-select") as HTMLSelectElement).onchange = (e) => {
    const base = ($("model-select") as HTMLSelectElement).value;
    const eff = (e.target as HTMLSelectElement).value;
    const sid = app.current?.id;
    const thought = thoughtLevelOpt(app.current?.config_options);
    // Config_option réelle : set_config_option dedicated, effort mémorisé
    // pour CE modèle (ré-appliqué au prochain retour dessus).
    if (thought && sid && app.current?.model) {
      call("set_config_option", {
        session: sid,
        config_id: thought.id,
        value: eff,
      }).catch((er) => showErr(String(er)));
      rememberEffort(sid, app.current.model, eff);
      return;
    }
    if (base && base !== "__fusion") applyModelValue(resolveModel(base, eff));
  };

  // Advisor : choix persisté par le démon (meta.advisor) — appliqué au
  // prochain spawn via _meta ; le déblocage affiche la valeur voulue
  // sans attendre le respawn.
  ($("advisor-select") as HTMLSelectElement).onchange = (e) => {
    if (!app.current) return;
    const v = (e.target as HTMLSelectElement).value;
    call("set_advisor", { session: app.current.id, advisor: v })
      .then(() => {
        if (app.current) app.current.advisor = v || undefined;
        metaChanged();
      })
      .catch((er) => showErr(String(er)));
  };

  ($("model-free") as HTMLInputElement).addEventListener("keydown", async (e) => {
    if (e.key !== "Enter" || !app.current) return;
    const v = (e.target as HTMLInputElement).value.trim();
    if (!v) return;
    const sid = app.current.id;
    call("set_model", { session: sid, model: v })
      .then((r) => noteAppliedModel(appliedOf(r), sid))
      .catch((er) => showErr(String(er)));
  });

  // ⟳ : probe jetable côté démon (spawn session/new dans un cwd scratch)
  // → cache du profil + meta des sessions du profil rafraîchis (listes
  // mode/modèle/config sans recréer la session — ex. nouveau modèle
  // provider). session_info relit les listes ; la sysline
  // config_snapshot (#523) poussée en parallèle mène au même rendu
  // (idempotent — la re-sonde session_info est debouncée).
  ($("btn-caps-refresh") as HTMLButtonElement).onclick = async (e) => {
    const s = app.current;
    if (!s) return;
    const btn = e.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    btn.classList.add("spin");
    try {
      await call("refresh_agent_caps", { agent: s.agent, conn: s.conn });
      const info = await call<{ meta: SessionMeta }>("session_info", {
        session: s.id,
        conn: s.conn,
      });
      s.available_modes = info.meta.available_modes;
      s.available_models = info.meta.available_models;
      s.config_options = info.meta.config_options;
      s.mode = info.meta.mode;
      s.model = info.meta.model;
      metaChanged();
    } catch (er) {
      showErr(String(er));
    } finally {
      btn.disabled = false;
      btn.classList.remove("spin");
    }
  };

  $("btn-fusion-edit").onclick = () => openFusion();
}
