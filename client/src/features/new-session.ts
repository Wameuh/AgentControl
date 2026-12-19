// ---------------------------------------------------------------------------
// Dialogue "nouvelle session" (ou attache d'une session native) : choix du
// serveur, de l'agent, workspace, modèle, assignation de groupe.
// ---------------------------------------------------------------------------

import { $, dlgErr, notify, showErr } from "../core/dom";
import { call } from "../core/rpc";
import { connLabel } from "../core/conn";
import { app } from "../core/state";
import type { AgentCaps, AgentOpt, SessionMeta } from "../core/types";
import { t } from "../i18n";
import { confirmBypass, isBypassMode } from "./bypass";
import { installCandidate, listAgentOpts, unavailableText } from "./agentlist";
import { costFor, ensureCosts } from "./modelcosts";
import { catalogFor, ensureCatalog } from "./modelcatalog";
import { groupModelOpts, modelLabel, splitModel } from "./modelbar";
import { cfgEffortLabel, cfgModeLabel } from "./cfg-i18n";
import type { GroupStore } from "./groups";

/** Valeur sentinelle des selects mode/modèle : saisie libre. */
const CUSTOM = "__custom";

export class NewSessionDialog {
  /** Rafraîchit la sidebar après création (injecté). */
  refresh: () => void = () => {};
  /** Ouvre la session fraîchement créée (injecté) — l'utilisateur voit le
   *  spawn se dérouler dans le chat (events « agent started », erreurs). */
  openSession: (id: string, conn: string) => void = () => {};
  /** Connexions connues (clés) pour le select serveur (injecté). */
  knownConns: () => string[] = () => [];
  private groups!: GroupStore;

  bind(groups: GroupStore) {
    this.groups = groups;
  }

  // Groupe cible d'une création lancée par le "+" d'un groupe — la session
  // créée y est assignée automatiquement. conn = clé de routage (undefined =
  // connexion par défaut).
  private pendingGroup: { conn?: string; name: string } | null = null;
  setPendingGroup(g: { conn?: string; name: string } | null) {
    this.pendingGroup = g;
  }

  /** Ligne « cible » du dialogue : serveur (libellé lisible) + groupe
   *  d'affectation quand la création vient du « + » d'un groupe —
   *  sans elle la connexion choisie restait invisible (revue m-14). */
  private syncTarget() {
    const el = $("f-target");
    const conn = ($("f-conn") as HTMLSelectElement).value;
    const grp = this.pendingGroup;
    if (!conn && !grp) {
      el.hidden = true;
      return;
    }
    el.textContent = t("new_target", {
      conn: conn ? connLabel(conn) : "",
      grp: grp ? ` · ${grp.name}` : "",
    });
    el.hidden = false;
  }

  /** Agents disponibles sur une connexion (`conn` vide = défaut côté Rust). */
  private async listAgents(conn: string) {
    return listAgentOpts(conn || undefined);
  }

  /** Agents du dernier chargement — `caps` alimente les selects par profil. */
  private agents: AgentOpt[] = [];

  /** Valeurs annoncées par le profil choisi pour `kind` ("mode"|"model") :
   *  options de config (id|category, portent des labels) en priorité,
   *  complétées par la liste brute modes/models du cache. `cur` = la
   *  valeur courante rapportée par l'agent (présélection). */
  private capValues(kind: "mode" | "model"): {
    vals: { v: string; label: string }[];
    cur?: string;
  } {
    const agent = this.agents.find(
      (a) => a.id === ($("f-agent") as HTMLSelectElement).value,
    );
    const caps: AgentCaps | undefined = agent?.caps;
    const co = caps?.config_options?.find((o) => o.id === kind || o.category === kind);
    const vals: { v: string; name?: string; label: string }[] = (
      co?.options ?? []
    ).map((o) => ({
      v: o.value,
      name: o.name,
      label: modelLabel(o.value, o.name),
    }));
    for (const o of (kind === "mode" ? caps?.modes : caps?.models) ?? []) {
      if (!vals.some((x) => x.v === o.value))
        vals.push({
          v: o.value,
          name: o.name,
          label: modelLabel(o.value, o.name),
        });
    }
    // extra_models du profil (ex. opus de claude, hors annonce ACP) :
    // sélectionnables au spawn — le handshake les fusionne dans
    // available_models et session/set_model les accepte tels quels.
    let cur =
      co?.currentValue ||
      (kind === "mode" ? caps?.current_mode : caps?.current_model) ||
      undefined;
    if (kind === "model") {
      for (const e of agent?.extra_models ?? []) {
        if (!vals.some((x) => x.v === e.value))
          vals.push({
            v: e.value,
            name: e.label,
            label: modelLabel(e.value, e.label),
          });
      }
      // thought_level dédié annoncé : une entrée par modèle (base
      // dédupliquée) — le niveau de pensée ne se choisit plus que dans
      // le select « Thinking », jamais en variante d'effort du modèle.
      // Les combos fusion-* portent leurs efforts dans l'id (deux
      // selects d'effort à la création = le doublon rapporté) : ils
      // sortent du picker — la fusion se configure via son dialogue
      // dédié après création, ou en saisie libre. Valeur = variante
      // annoncée canonique : une base nue peut être ambiguë côté
      // agent (« glm-5-3 » → glm-5-3-max | glm-5-3-flash-max).
      const thought = caps?.config_options?.some(
        (o) => o.id === "thought_level" || o.category === "thought_level",
      );
      if (thought && vals.length) {
        const groups = groupModelOpts(vals.filter((x) => !x.v.startsWith("fusion-")));
        vals.splice(0, vals.length, ...groups.map((g) => ({ v: g.id, label: g.label })));
        if (cur) {
          const cur0 = cur;
          const g =
            groups.find((x) => x.id === cur0) ??
            groups.find((x) => x.base === splitModel(cur0)[0]);
          if (g) cur = g.id;
        }
      }
    }
    // Modes : ids techniques annoncés par l'agent (bypassPermissions…)
    // → libellés produit localisés ; le nom brut reste le repli.
    if (kind === "mode")
      for (const x of vals) x.label = cfgModeLabel(x.v, x.label);
    return { vals, cur };
  }

  /** Valeur effective d'un champ mode/model : le select quand il est
   *  visible (hors entrée « custom »), sinon la saisie libre. */
  private fieldValue(kind: "mode" | "model"): string {
    const sel = $(`f-${kind}-sel`) as HTMLSelectElement;
    const inp = $(`f-${kind}`) as HTMLInputElement;
    return sel.hidden || sel.value === CUSTOM ? inp.value : sel.value;
  }

  /** configId de la config_option « thought_level » du profil choisi
   *  (id announced, pas nécessairement la chaîne littérale). */
  private thoughtCfgId: string | null = null;

  /** Bascule f-mode/f-model en <select> alimenté par les capacités de
   *  l'agent choisi — l'entrée « custom » du select rend la saisie
   *  libre ; agent sans annonce → input tel quel (comportement inchangé). */
  private applyAgentCaps() {
    const conn = ($("f-conn") as HTMLSelectElement).value;
    const agent = ($("f-agent") as HTMLSelectElement).value;
    for (const kind of ["mode", "model"] as const) {
      const inp = $(`f-${kind}`) as HTMLInputElement;
      const sel = $(`f-${kind}-sel`) as HTMLSelectElement;
      const prev = this.fieldValue(kind);
      const { vals, cur } = this.capValues(kind);
      sel.innerHTML = "";
      if (!vals.length) {
        sel.hidden = true;
        inp.hidden = false;
        continue;
      }
      // Option « défaut » en tête : valeur vide = laisser l'agent
      // décider — jamais availableModes[0] imposé à la place du défaut.
      const curLabel = cur ? vals.find((it) => it.v === cur)?.label : undefined;
      const d = document.createElement("option");
      d.value = "";
      d.textContent = curLabel ? `${t("opt_default")} (${curLabel})` : t("opt_default");
      sel.appendChild(d);
      for (const it of vals) {
        const o = document.createElement("option");
        o.value = it.v;
        const cost = kind === "model" ? costFor(it.v, conn, agent) : undefined;
        o.textContent = it.label + (cost ? ` · ${cost.label}` : "");
        if (cost?.detail) o.title = cost.detail;
        sel.appendChild(o);
      }
      const c = document.createElement("option");
      c.value = CUSTOM;
      c.textContent = t("opt_custom");
      sel.appendChild(c);
      sel.hidden = false;
      // Conserver la valeur déjà saisie : dans la liste → option ; hors
      // liste mais non vide → « custom » (le texte reste visible).
      // Vide → « défaut » (première option), rien n'est envoyé.
      if (vals.some((it) => it.v === prev)) sel.value = prev;
      else if (prev) sel.value = CUSTOM;
      inp.hidden = sel.value !== CUSTOM;
    }
    // thought_level : borné par l'annonce du profil (valeurs propres à
    // chaque modèle — l'agent tranchera au spawn), option « défaut » =
    // ne rien envoyer. Masqué quand le profil n'annonce rien.
    const tsel = $("f-thought-sel") as HTMLSelectElement;
    const twrap = $("f-thought-wrap") as HTMLElement;
    const tcaps: AgentCaps | undefined = this.agents.find(
      (a) => a.id === ($("f-agent") as HTMLSelectElement).value,
    )?.caps;
    const topt = tcaps?.config_options?.find(
      (o) => o.id === "thought_level" || o.category === "thought_level",
    );
    tsel.innerHTML = "";
    this.thoughtCfgId = topt?.id ?? null;
    if (!topt?.options?.length) {
      twrap.hidden = true;
    } else {
      twrap.hidden = false;
      const d = document.createElement("option");
      d.value = "";
      const curOpt = topt.options.find((o) => o.value === topt.currentValue);
      const curLabel = curOpt
        ? cfgEffortLabel(curOpt.value, curOpt.name || curOpt.value)
        : undefined;
      d.textContent = curLabel
        ? `${t("opt_default")} (${curLabel})`
        : t("opt_default");
      tsel.appendChild(d);
      for (const o of topt.options) {
        const el = document.createElement("option");
        el.value = o.value;
        el.textContent = cfgEffortLabel(o.value, o.name || o.value);
        tsel.appendChild(el);
      }
    }
    // Coûts du profil affiché — re-render des selects à l'arrivée
    // (suffixe « · coût » des options modèle, cf. renderModelList).
    ensureCosts(conn, agent, () => {
      if (($("dlg-new") as HTMLDialogElement).open) this.applyAgentCaps();
    });
  }

  /** Placeholder unique dans le select agent (chargement / erreur). */
  private agentPlaceholder(msg: string) {
    const sel = $("f-agent") as HTMLSelectElement;
    sel.innerHTML = "";
    const o = document.createElement("option");
    o.textContent = msg;
    o.disabled = true;
    sel.appendChild(o);
  }

  private renderAgents(agents: AgentOpt[], keep?: string) {
    this.agents = agents;
    const sel = $("f-agent") as HTMLSelectElement;
    sel.innerHTML = "";
    for (const a of agents) {
      const o = document.createElement("option");
      o.value = a.id;
      o.textContent = a.name + (a.available === false ? ` (${t("agent_missing")})` : "");
      o.disabled = a.available === false;
      // Pourquoi indisponible : raison + outils détectés + commande
      // d'install + binaires recherchés + hint, en tooltip de
      // l'option grisée.
      if (a.available === false && a.unavailable) {
        const txt = unavailableText(a);
        if (txt) o.title = txt;
      }
      sel.appendChild(o);
    }
    if (!agents.length) this.agentPlaceholder(t("agents_failed"));
    if (keep && [...sel.options].some((o) => o.value === keep)) sel.value = keep;
    this.applyAgentCaps();
    // L'agent affiché a pu changer sans événement `change` (keep d'un
    // refresh ou ref.agent) — le datalist suit la sélection effective.
    this.renderModelList();
    this.renderMissingAgents();
  }

  /** Agents indisponibles mais installables en un clic (#528) :
   *  listés SOUS le select (une option désactivée n'est pas
   *  sélectionnable — le bouton « installer » serait inaccessible
   *  sinon). Le clic appelle install_agent_adapter côté démon puis
   *  recharge la liste : le rescan PATH rend le profil available
   *  sans restart. */
  private installing = new Set<string>();

  private renderMissingAgents() {
    const box = $("f-agent-missing") as HTMLElement;
    box.innerHTML = "";
    const missing = this.agents.filter(installCandidate);
    box.hidden = missing.length === 0;
    for (const a of missing) {
      const chip = document.createElement("div");
      chip.className = "f-missing-agent";
      const why = unavailableText(a);
      const label = document.createElement("span");
      label.className = "f-missing-why";
      label.textContent = `${a.name} — ${why}`;
      if (why) label.title = why;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "f-install";
      btn.textContent = this.installing.has(a.id)
        ? t("agent_installing")
        : t("agent_install");
      btn.disabled = this.installing.has(a.id);
      btn.onclick = () => void this.installAgent(a.id);
      chip.append(label, btn);
      box.appendChild(chip);
    }
  }

  /** install_agent_adapter (npm i -g déclaré par le registre, #277)
   *  puis rechargement de la liste — l'install peut dépasser le
   *  timeout RPC 60 s (gros paquet) : on recharge QUAND MÊME après
   *  une erreur, le binaire a pu atterrir entre-temps. Le probe caps
   *  post-install tourne côté démon en tâche de fond (plusieurs
   *  secondes) : pollAgentCaps racole les caps à leur arrivée pour
   *  que la « première session » ne garde pas la saisie libre. */
  private async installAgent(agent: string) {
    if (this.installing.has(agent)) return;
    this.installing.add(agent);
    this.renderMissingAgents();
    dlgErr("f-err", null);
    // Conn figée pour tout l'install : le RPC peut durer ~60 s+ et
    // l'utilisateur peut changer de serveur entre-temps — le probe
    // caps doit suivre la conn qui a reçu l'install, pas la nouvelle.
    const connKey = this.dlgConn();
    const conn = connKey || undefined;
    try {
      await call("install_agent_adapter", {
        agent,
        ...(conn ? { conn } : {}),
      });
    } catch (e) {
      dlgErr("f-err", String(e));
    }
    this.installing.delete(agent);
    // L'utilisateur a pu changer de serveur pendant l'install (RPC
    // long) : ne JAMAIS laisser le rechargement de la conn d'origine
    // prendre le contrôle d'une UI qui montre une autre connexion —
    // loadAgents volterait agentsReq et rendrait les agents de A
    // pendant que f-conn affiche B (revue #600). On ne rend la liste
    // que si le dialogue montre encore connKey ; sinon on rafraîchit
    // le cache de connKey en arrière-plan (le prochain affichage de
    // cette connexion le verra frais).
    if (this.dlgConn() === connKey) {
      this.loadAgents(connKey);
    } else {
      void this.refreshAgentsCache(connKey);
    }
    void this.pollAgentCaps(agent, connKey);
  }

  /** Recharge `agentsCache[conn]` en tâche de fond SANS toucher au
   *  select affiché — utilisé quand une opération partie sur `conn`
   *  (install d'adaptateur) se termine alors que le dialogue montre
   *  une autre connexion. */
  private async refreshAgentsCache(conn: string) {
    try {
      this.agentsCache.set(conn, await this.listAgents(conn));
    } catch {
      // Cache périmé conservé — le prochain affichage de cette conn
      // refera un fetch normal de toute façon.
    }
  }

  /** Sonde `agent_caps` jusqu'à ce que le probe post-install ait
   *  écrit le snapshot (borné ~80 s, silencieux) — puis patch l'entrée
   *  agents en place et re-rend le dialogue. Sans ça, la liste
   *  rechargée juste après l'install figeait `caps` absent : le
   *  dialogue restait en saisie libre jusqu'à fermeture/réouverture
   *  (#537 revue). Un probe en échec laisse le sweep périodique
   *  finir le travail — on ne poll pas indéfiniment. */
  private async pollAgentCaps(agent: string, conn: string) {
    // Caps déjà connues (re-install, snapshot pré-existant) → rien à faire.
    const known = this.agentsCache.get(conn)?.find((a) => a.id === agent)?.caps;
    if (known) return;
    for (let i = 0; i < 20; i++) {
      await new Promise((r) => setTimeout(r, 4000));
      if (!($("dlg-new") as HTMLDialogElement).open) return;
      try {
        const d = await call<{
          caps?: AgentCaps | null;
          caps_bounded?: boolean;
        }>("agent_caps", {
          agent,
          ...(conn ? { conn } : {}),
        });
        if (!d?.caps) continue;
        this.patchAgentCaps(agent, conn, d.caps, d.caps_bounded);
        return;
      } catch {
        // Vieux démon sans agent_caps ou profil retiré entre-temps :
        // la saisie libre reste le repli prévu — on arrête de poller.
        return;
      }
    }
  }

  /** Injecte des caps fraîchement sondées dans le cache de LA
   *  connexion ciblée et dans la liste affichée — re-render des
   *  selects seulement si le dialogue montre encore cette conn
   *  (sinon this.agents est la liste d'une autre connexion, où un
   *  même id d'agent capterait des caps étrangères). */
  private patchAgentCaps(
    agent: string,
    conn: string,
    caps: AgentCaps,
    capsBounded?: boolean,
  ) {
    const cached = this.agentsCache.get(conn)?.find((a) => a.id === agent);
    if (cached) {
      cached.caps = caps;
      cached.caps_bounded = capsBounded || undefined;
    }
    if (this.dlgConn() !== conn) return;
    const cur = this.agents.find((a) => a.id === agent);
    if (cur) {
      cur.caps = caps;
      cur.caps_bounded = capsBounded || undefined;
    }
    if (!($("dlg-new") as HTMLDialogElement).open) return;
    this.applyAgentCaps();
    this.renderModelList();
  }

  /** Remplit le select agent : cache de la connexion d'abord
   *  (instantané à la réouverture), squelette « chargement… » + spinner
   *  sinon, fetch en fond — la réponse ne remplace le select que si
   *  sa requête est encore la plus récente (token `agentsReq`). */
  private loadAgents(conn: string, keep?: string) {
    const req = ++this.agentsReq;
    const spin = $("f-agent-spin") as HTMLElement;
    spin.hidden = false;
    const cached = this.agentsCache.get(conn);
    if (cached) this.renderAgents(cached, keep);
    else {
      this.agentPlaceholder(t("agents_loading"));
      // Chips « installer » de la connexion PRÉCÉDENTE : masquées tant
      // que la liste de CETTE connexion n'est pas connue — un clic
      // ne doit jamais viser le mauvais démon (review #592).
      const box = $("f-agent-missing") as HTMLElement;
      box.innerHTML = "";
      box.hidden = true;
    }
    const settle = () => {
      if (req === this.agentsReq) spin.hidden = true;
    };
    this.listAgents(conn).then(
      (agents) => {
        this.agentsCache.set(conn, agents);
        if (req !== this.agentsReq) return settle();
        // keep explicite (ref.agent d'un groupe « + ») prime ; sinon
        // une sélection déjà faite sur le cache survit au refresh si
        // l'agent existe toujours dans la liste fraîche.
        const cur = ($("f-agent") as HTMLSelectElement).value;
        const keepNow =
          keep ?? (this.agents.some((a) => a.id === cur) ? cur : undefined);
        this.renderAgents(agents, keepNow);
        settle();
      },
      (e) => {
        settle();
        if (req !== this.agentsReq) return;
        // Échec d'un refresh sur cache affiché → silencieux (la liste
        // des agents change peu) ; premier chargement → erreur dans
        // la zone du dialogue (un toast passerait sous le modal).
        if (!cached) {
          this.agentPlaceholder(`⚠ ${t("agents_failed")}`);
          dlgErr("f-err", String(e));
        }
      },
    );
  }

  /** Derniers agents chargés par connexion — affichés instantanément
   *  à la réouverture du dialogue puis rafraîchis en fond. */
  private agentsCache = new Map<string, AgentOpt[]>();

  /** Dialogue "nouvelle session". `conn` route list_agents/new_session vers le
   *  bon serveur (groupe "+" → imposé, select désactivé) ; `ref` préremplit
   *  agent + workspace (1er membre du groupe). */
  async open(conn?: string, ref?: SessionMeta) {
    // Serveur cible : connexions actives ; présélection = conn du contexte,
    // sinon celle de la session affichée, sinon la première. Masqué si < 2.
    const cs = $("f-conn") as HTMLSelectElement;
    const conns = this.knownConns();
    cs.innerHTML = "";
    for (const k of conns) {
      const o = document.createElement("option");
      o.value = k;
      o.textContent = connLabel(k);
      cs.appendChild(o);
    }
    const want = conn ?? app.current?.conn ?? conns[0] ?? "";
    cs.value = conns.includes(want) ? want : (conns[0] ?? "");
    cs.disabled = conn !== undefined;
    ($("f-conn-wrap") as HTMLElement).hidden = conns.length < 2;
    this.syncTarget();
    dlgErr("f-err", null); // chaque ouverture repart d'une zone propre
    $("f-status").hidden = true; // bandeau d'attente d'un appel encore en vol
    if (ref) ($("f-cwd") as HTMLInputElement).value = ref.cwd;
    // Ouverture immédiate : list_agents et list_sessions partent en
    // parallèle APRÈS showModal — sur un lien SSH congestionné, les
    // awaits en série coûtaient 2 RTT (sinon plus) avant le modal.
    const dlg = $("dlg-new") as HTMLDialogElement;
    if (!dlg.open) dlg.showModal();
    const effConn = cs.disabled ? (conn ?? "") : cs.value;
    this.forcedConn = cs.disabled ? effConn : null;
    this.loadAgents(effConn, ref?.agent);
    // Suggestions de modèles : union des config_options connues des
    // sessions — le datalist se remplit à l'arrivée, sans bloquer.
    void call<SessionMeta[]>("list_sessions")
      .then((sessions) => {
        this.modelSessions = sessions;
        this.renderModelList();
      })
      .catch(() => {});
  }

  /** Sessions sources des suggestions de modèles (union des
   *  config_options « model »), mémorisées pour renderModelList. */
  private modelSessions: SessionMeta[] = [];

  /** Conn imposée à l'ouverture (select f-conn désactivé par le « + »
   *  d'un groupe) : cs.value peut alors afficher un repli sans rapport
   *  avec la conn ciblée — le filtrage des suggestions doit suivre la
   *  conn effective, pas la valeur affichée. Null = select libre. */
  private forcedConn: string | null = null;

  /** Conn effective du dialogue : select, ou conn forcée quand il est
   *  désactivé — même résolution que loadAgents/new_session. */
  private dlgConn(): string {
    return this.forcedConn ?? ($("f-conn") as HTMLSelectElement).value;
  }

  /** Remplit le datalist #model-list : dédup par valeur, libellé
   *  « nom · coût » quand le catalogue du profil de la session source
   *  est connu (model_costs). Re-rendu à l'arrivée des coûts.
   *  Suggestions strictement filtrées sur l'agent et la connexion du
   *  dialogue (#537) : le vocabulaire des modèles est propre à chaque
   *  CLI (cf. peers.rs) — proposer les modèles d'un autre agent
   *  (ex. devin pour une session codex) était le bug. */
  private renderModelList() {
    const dl = $("model-list");
    dl.innerHTML = "";
    const seen = new Set<string>();
    const pairs = new Set<string>();
    const agent = ($("f-agent") as HTMLSelectElement).value;
    const conn = this.dlgConn();
    for (const s of this.modelSessions) {
      if (s.agent !== agent || (s.conn ?? "") !== conn) continue;
      for (const co of s.config_options ?? []) {
        if (co.id !== "model" && co.category !== "model") continue;
        for (const o of co.options) {
          if (seen.has(o.value)) continue;
          seen.add(o.value);
          const cost = costFor(o.value, s.conn ?? "", s.agent);
          const el = document.createElement("option");
          el.value = o.value;
          el.label = modelLabel(o.value, o.name) + (cost ? ` · ${cost.label}` : "");
          if (cost?.detail) el.title = cost.detail;
          dl.appendChild(el);
        }
      }
      if (s.agent) pairs.add(`${s.conn ?? ""} ${s.agent}`);
    }
    // Variantes catalogue-only des profils représentés (model_catalog) —
    // badgées, applicables via le side-channel démon à la création.
    for (const p of pairs) {
      const i = p.indexOf(" ");
      const conn = p.slice(0, i);
      const agent = p.slice(i + 1);
      const cat = catalogFor(conn, agent);
      if (cat) {
        for (const e of Object.values(cat)) {
          if (seen.has(e.value)) continue;
          seen.add(e.value);
          const el = document.createElement("option");
          el.value = e.value;
          el.label = `${e.label} · ${t("catalog_badge")}`;
          dl.appendChild(el);
        }
      }
    }
    // Coûts + catalogues des profils représentés — re-render du datalist
    // à l'arrivée (dialogue encore ouvert seulement).
    for (const p of pairs) {
      const i = p.indexOf(" ");
      const conn = p.slice(0, i);
      const agent = p.slice(i + 1);
      const rerender = () => {
        if (($("dlg-new") as HTMLDialogElement).open) this.renderModelList();
      };
      ensureCosts(conn, agent, rerender);
      ensureCatalog(conn, agent, rerender);
    }
  }

  /** Session créée côté démon dont la réponse RPC s'est perdue
   *  (timeout 60 s / tunnel coupé APRÈS l'insert — le démon répond
   *  dès l'insertion, le spawn tourne en tâche de fond) : retrouvée
   *  par agent (+ sid natif pour un attach), cwd compatible et
   *  création de moins de 5 min. La plus récente gagne ; `conn`
   *  filtrée quand elle est connue (multi-serveurs). */
  private async findLateCreation(
    agent: string,
    cwd: string,
    conn: string | undefined,
    nativeId?: string,
  ): Promise<string | null> {
    const metas = await call<SessionMeta[]>("list_sessions").catch(
      () => [] as SessionMeta[],
    );
    const now = Date.now();
    // cwd saisi « ~… » ou relatif : le démon stocke le chemin expansé —
    // comparaison par suffixe pour ne pas rater la session créée.
    const tail = cwd.replace(/^~(?=\/|$)/, "").replace(/^\/+/, "");
    const cands = metas
      .filter(
        (m) =>
          m.agent === agent &&
          (!nativeId || m.native_session_id === nativeId) &&
          (!conn || !m.conn || m.conn === conn) &&
          (m.cwd === cwd ||
            (!!tail && (m.cwd === tail || m.cwd.endsWith("/" + tail)))) &&
          now - Date.parse(m.created_at) < 5 * 60_000,
      )
      .sort((a, b) => b.created_at.localeCompare(a.created_at));
    return cands[0]?.id ?? null;
  }

  // Jeton de séquence des chargements d'agents (open + changement de
  // serveur) : une réponse plus ancienne n'écrase jamais la plus
  // récente, et le spinner ne s'arrête que sur la dernière en vol.
  private agentsReq = 0;

  init() {
    $("f-conn").addEventListener("change", () => {
      this.loadAgents(($("f-conn") as HTMLSelectElement).value);
      this.syncTarget();
      this.renderModelList();
    });

    $("f-agent").addEventListener("change", () => {
      this.applyAgentCaps();
      this.renderModelList();
    });
    for (const kind of ["mode", "model"] as const) {
      ($(`f-${kind}-sel`) as HTMLSelectElement).onchange = (e) => {
        const sel = e.target as HTMLSelectElement;
        ($(`f-${kind}`) as HTMLInputElement).hidden = sel.value !== CUSTOM;
      };
    }

    $("btn-new-session").onclick = () => {
      this.pendingGroup = null;
      void this.open();
    };

    // type=button → Enter dans le form valide via f-create (seul submit restant).
    $("f-cancel").onclick = () => ($("dlg-new") as HTMLDialogElement).close("cancel");

    $("f-create").addEventListener("click", async (e) => {
      e.preventDefault();
      const cwd = ($("f-cwd") as HTMLInputElement).value.trim();
      if (!cwd) return;
      const btn = e.currentTarget as HTMLButtonElement;
      const attach = ($("f-attach") as HTMLInputElement).value.trim();
      const grp = this.pendingGroup;
      // « Bypass Permissions » à la création : même confirmation que le
      // sélecteur de mode en session — le mode le plus risqué ne part
      // pas d'un simple choix de menu. Le dialogue est refermé le temps
      // de la confirmation (deux modales ne se recouvrent pas proprement)
      // puis rouvert si l'utilisateur annule.
      const dlg = $("dlg-new") as HTMLDialogElement;
      if (!attach && isBypassMode(this.fieldValue("mode"))) {
        dlg.close();
        if (!(await confirmBypass())) {
          dlg.showModal();
          return;
        }
      }
      // Serveur cible : le select (désactivé = conn imposée par le groupe).
      const selConn = ($("f-conn") as HTMLSelectElement).value || undefined;
      // Le spawn peut durer (agent npm, premier prompt) : bouton occupé +
      // erreur visible DANS le dialogue (un toast passerait sous le modal).
      btn.disabled = true;
      btn.classList.add("spin");
      const label0 = btn.textContent;
      btn.textContent = t("creating_agent");
      dlgErr("f-err", null);
      // L'appel peut durer sur un démon distant (spawn/attach synchrone,
      // timeout RPC 60 s) — l'utilisateur doit savoir qu'Échap détache
      // plutôt que croire à un gel.
      const fst = $("f-status");
      fst.textContent = t("create_wait");
      fst.hidden = false;
      // Attente bornée à 60 s côté RPC : le compteur rend l'attente
      // visible au lieu de 60 s de silence après create_wait.
      const t0 = Date.now();
      const tick = setInterval(() => {
        fst.textContent = `${t("create_wait")} (${Math.round((Date.now() - t0) / 1000)} s)`;
      }, 1000);
      // L'erreur est capturée, pas affichée tout de suite : le démon a
      // pu créer la session puis perdre la réponse (timeout, tunnel
      // coupé) — une sonde list_sessions la retrouve avant de déclarer
      // l'échec (un échec de création ne doit jamais être muet).
      let callErr: unknown = null;
      let res = await (attach
        ? call<{ session: string }>("attach_session", {
            agent: ($("f-agent") as HTMLSelectElement).value,
            cwd,
            conn: grp?.conn ?? selConn,
            native_id: attach,
            title: ($("f-title") as HTMLInputElement).value || cwd.split("/").pop(),
          })
        : call<{ session: string }>("new_session", {
            agent: ($("f-agent") as HTMLSelectElement).value,
            cwd,
            conn: grp?.conn ?? selConn,
            title: ($("f-title") as HTMLInputElement).value || cwd.split("/").pop(),
            mode: this.fieldValue("mode") || undefined,
            model: this.fieldValue("model") || undefined,
            prompt: ($("f-prompt") as HTMLTextAreaElement).value || undefined,
          })
      ).catch((er) => {
        callErr = er;
        return null;
      });
      clearInterval(tick);
      fst.hidden = true;
      btn.disabled = false;
      btn.classList.remove("spin");
      btn.textContent = label0;
      if (!res && callErr != null) {
        fst.textContent = t("create_probe");
        fst.hidden = false;
        const late = await this.findLateCreation(
          ($("f-agent") as HTMLSelectElement).value,
          cwd,
          grp?.conn ?? selConn,
          attach || undefined,
        );
        fst.hidden = true;
        if (late) {
          res = { session: late };
          notify("warn", t("create_late"));
        }
      }
      if (!res) {
        // Dialogue détaché (Échap) pendant l'appel : une erreur dans
        // f-err serait invisible — basculer en toast.
        if (dlg.open) dlgErr("f-err", String(callErr));
        else showErr(String(callErr));
        return;
      }
      // thought_level choisi à la création : la session vient d'être
      // insérée (spawn en tâche de fond) — set_config_option tombe en
      // pending_config et est rejoué post-handshake, APRÈS le modèle
      // (ordonné model→options côté démon). Ordre imposé : model PUIS
      // thought_level, jamais l'inverse.
      const thought = attach
        ? ""
        : ($("f-thought-sel") as HTMLSelectElement).value;
      if (thought && this.thoughtCfgId) {
        call("set_config_option", {
          session: res.session,
          conn: grp?.conn ?? selConn ?? "",
          config_id: this.thoughtCfgId,
          value: thought,
        }).catch((er) => showErr(String(er)));
      }
      if (grp) {
        // conn "" = connexion par défaut côté routage — la même que celle qui
        // vient de créer la session (évite l'injection de current.conn).
        const gconn = grp.conn ?? selConn ?? "";
        await call("set_session_group", {
          session: res.session,
          conn: gconn,
          group: grp.name,
        }).catch((er) => showErr(String(er)));
        this.groups.add(gconn || "default", grp.name);
        this.pendingGroup = null;
      }
      // Le démon a répondu dès l'insert : le spawn tourne en tâche de fond.
      // Suivi pour le toast d'échec + ouverture directe — le chat montre le
      // boot en direct (« agent started », erreur éventuelle) et un envoi
      // pendant le spawn s'enfile côté démon.
      app.spawnWatch.set(res.session, Date.now());
      ($("dlg-new") as HTMLDialogElement).close();
      await this.refresh();
      this.openSession(res.session, grp?.conn ?? selConn ?? "");
    });
  }
}
