// ---------------------------------------------------------------------------
// Rendu des événements : messages (user/agent/peer), tool calls (bloc
// pliable + expand blob + updates différées), permissions & questions.
// L'état de rendu (toolBlocks/answered/pendingToolUpdates) est swapé par
// le cache de conversation à chaque changement de session.
// ---------------------------------------------------------------------------

import { $, copyText, esc, mkEv, q, showErr } from "../core/dom";
import { linkify, mdRender } from "../core/format";
import { call } from "../core/rpc";
import { blobAll } from "../core/filefetch";
import { currentAccent, isAndroid } from "../core/chrome";
import { app } from "../core/state";
import type { AcEvent, CmdInfo, ConfigOption, RateLimitInfo, SessionConsumption } from "../core/types";
import { gemAccentSVG, gemSVG, type GemShape } from "../crystal";
import { t, type Key } from "../i18n";
import { sysDisplayText, sysFoldable } from "./syslines";
import {
  isExitPlanReq,
  permOptionLabel,
  permOptionTitle,
  permPrimaryIndex,
  sortPermOptions,
  type PermOption,
} from "./perm";
import { icon, qIco } from "../ui/icons";
import { tick } from "../mobile/haptics";

// Seuils au-delà desquels une bulle user est repliée par défaut.
const USER_FOLD_CHARS = 480;
const USER_FOLD_LINES = 5;

/** Run de syslines techniques replié en une ligne « détails » — voir
 *  le champ `sysRun` du renderer. */
export interface SysRun {
  el: HTMLElement;
  items: string[];
  lastSeq: number;
}

/** Statuts ACP « invocation en cours » — SEULE source de l'animation
 *  de la clé outil (`tool-active`). `has-new` (sortie arrivée bloc
 *  replié) reste un signal statique « non lu », jamais animé : deux
 *  sens distincts ne doivent pas partager la même pulse. */
const TOOL_ACTIVE = new Set(["pending", "running"]);

/** Frontières de fin d'invocation : les états de mort/endormissement
 *  du process (le respawn ne rejoue pas les tool calls — `error`
 *  approximé : le process peut survivre à un steer concurrent, mais
 *  un outil de ce tour est de toute façon soldé ou va resynchroniser
 *  sur sa prochaine update), et les fins de tour `idle`/`compacting` :
 *  le démon solde les tools « en vol » à la fin du dernier prompt —
 *  `compacting` garde une compaction agent-side en cours mais le tour
 *  est terminé, un pending/running antérieur est un reliquat (tool
 *  interrompu ou update terminal jamais arrivé). Un agent non conforme
 *  qui continuerait d'émettre des updates verrait son statutSeq
 *  postérieur à la frontière → resynchronisation naturelle. */
const TOOL_BOUNDARY_STATES = new Set([
  "dead", "asleep", "wait-asleep", "interrupted", "error", "idle",
  "compacting",
]);

/** Syscodes journalisés marquant la mort/le remplacement du process
 *  agent — même rôle de frontière que les états ci-dessus (couvre les
 *  kills silencieux de kill_for_respawn sans status_changed dédié). */
const TOOL_BOUNDARY_CODES = new Set([
  "agent_exited",
  "agent_launch",
  "session_asleep",
  "session_asleep_override",
  "daemon_restarted",
  "ctx_fresh_restart",
  "agent_respawned_fresh",
  "native_lost_fresh",
]);

/** En-tête d'une pensée dans le <summary> du <details> : première
 *  ligne tronquée sur une frontière de mot + « … » quand elle
 *  déborde (revue galerie M-14 — avant : coupe en plein mot, sans
 *  ellipsis, impossible à distinguer d'un texte complet). */
function thoughtHead(txt: string): string {
  const line = txt.trim().split("\n")[0];
  if (line.length <= 110) return line;
  const cut = line.slice(0, 110).replace(/\s+\S*$/, "");
  return `${cut || line.slice(0, 109)}…`;
}

/** Badge d'un tool call : le statut ACP (pending/running/done/failed)
 *  est traduit — un statut inconnu retombe sur la valeur brute. */
function toolStatusLabel(status: string): string {
  const k = `tool_st_${status}` as Key;
  const s = t(k);
  return s === k ? status : s;
}

// Types d'events qui ne rendent qu'un nœud hidden (état interne ou
// affiché ailleurs) — ils ne coupent PAS un run de syslines replié.
const SILENT_SYS = new Set([
  "config_options",
  "usage_update",
  "consumption_update",
  "queue_changed",
  "steps",
  "rate_limit",
  "status_changed",
  "commands_available",
]);

/** Peint le `<details>` du run de syslines : résumé = les 3 premières
 *  lignes jointes par « · » (+ « … » au-delà), corps = le détail complet
 *  de chaque event technique (le journal/Logs garde le texte brut). */
function paintSysRun(el: HTMLElement, items: string[]) {
  const shown =
    items.slice(0, 3).join(" · ") + (items.length > 3 ? " …" : "");
  el.innerHTML =
    `<details class="th sysrun-d"><summary>${icon("chev-right", "ic-caret")} ${icon("sys")} ${esc(shown)}</summary>` +
    `<div class="sysrun-list">${items.map((s) => `<div>${esc(s)}</div>`).join("")}</div></details>`;
}

// Dernier excerpt (snapshot cumulatif) reçu par bloc outil — les
// tool_call_update portent la sortie COMPLÈTE à chaque fois : n'ajouter
// que le delta garde le coût total en O(sortie) au lieu de O(n²) dans
// le DOM. WeakMap : libéré avec le nœud.
const lastToolExcerpt = new WeakMap<HTMLElement, string>();

/** Réponse à une question_request : JSON si possible, sinon `{answer: val}`,
 *  `null` si vide. Partagé avec les cartes « À traiter » de l'accueil (N3). */
export function parseAnswer(val: string | null): unknown {
  if (val) {
    try {
      return JSON.parse(val);
    } catch {
      return { answer: val };
    }
  }
  return null;
}

export class EventRenderer {
  // Réassignés au swap de session (cache par conversation) — publics pour
  // que ChatView puisse les stash/restaurer.
  toolBlocks = new Map<string, HTMLElement>();
  /** Seq du dernier événement de frontière de cycle agent rencontre —
   *  un outil dont le dernier statut actif est ANTERIEUR est orphelin
   *  (son process est mort) : tool-active ne se re-pose jamais, même
   *  après un auto-resume. Swapé avec le reste de l'état de rendu. */
  toolBoundarySeq = 0;
  /** Vue ancrée (saut de recherche) : la fenêtre rendue peut ignorer la
   *  frontière de cycle — impossible d'y distinguer un « running »
   *  orphelin d'un vrai. tool-active est suspendu jusqu'au retour au
   *  présent ; chat-view pilote via setToolSuspended. */
  toolActivitySuspended = false;
  answered = new Set<string>();
  /** Réponses dont le RPC `respond` est en vol — verrou anti double-envoi
   *  distinct d'`answered` (rempli par les events *_resolved) : sans lui,
   *  un second clic avant la résolution renverrait un doublon. Vidé en
   *  finally à chaque respond ; swapé avec le reste de l'état de rendu. */
  pending = new Set<string>();
  /** Permissions en attente, indexées par call_id d'outil : le bloc
   *  outil affiche « autorisation requise » au lieu de « en cours »
   *  tant que la demande n'est pas résolue (m-1). `permCall` garde le
   *  call_id par request_id pour lever l'état au *_resolved ; les deux
   *  sont swapés avec le reste de l'état de rendu par conversation. */
  toolWait = new Map<string, Set<string>>();
  permCall = new Map<string, string>();
  // Updates reçues avant leur bloc tool_call (bloc dans une page
  // d'historique pas encore chargée) — flushées quand le bloc est rendu.
  pendingToolUpdates = new Map<string, AcEvent[]>();
  // Pendant un prepend, la compensation de fin de page couvre déjà tout.
  inPrepend = false;
  /** Ancre anti-doublon pensée/message : un agent peut émettre le même
   *  texte dans les deux rôles (observé : bloc 💭 reprenant intégralement
   *  le message qui précède). La comparaison porte sur les blocs texte
   *  — les events intermédiaires (tool_call, status…) n'y coupent pas.
   *  Swapée avec le reste de l'état de rendu. */
  lastText: { thought: boolean; norm: string; el: HTMLElement } | null = null;
  /** Nb de user_message rendus — combiné à `headSeen` pour identifier
   *  le 1er user_message DU JOURNAL (état swapé). */
  userMsgs = 0;
  /** Tête de journal déjà rendue (un event seq 1 est passé). Sans elle,
   *  le 1er user_message *rendu* est quelconque — la page initiale est
   *  la queue du journal (≈200 derniers events), un saut de recherche
   *  ou le replay tailCache rendent une fenêtre arbitraire : un post
   *  service mid-journal ([Backlog] item #N) ne doit pas être pillé. */
  headSeen = false;
  /** Run de syslines techniques replié en UNE ligne « détails » : le
   *  1er event du run crée l'élément `<details>`, les suivants
   *  (consécutifs — aucune ligne visible entre eux) ne produisent
   *  qu'un nœud hidden et alimentent la liste. `lastSeq` garantit
   *  l'ordre : un prepend de page ancienne (seqs inférieures) ou un
   *  trou comblé en milieu de vue ouvre un NOUVEAU run au lieu de
   *  fusionner à tort. */
  sysRun: SysRun | null = null;

  private deps = {
    /** Meta de la session affichée mutée par un event (mode/model/state…) →
     *  re-render du header. */
    metaChanged: () => {},
    ctxChanged: () => {},
    /** Event live status_changed → rafraîchir la sidebar. */
    statusChanged: () => {},
    /** Clic sur un en-tête de message peer → ouvrir la session cible. */
    openSession: (_id: string) => {},
    /** Message agent rendu → le TTS y attache son bouton haut-parleur
     *  (no-op hors Android). */
    agentText: (_el: HTMLElement, _ev: AcEvent) => {},
    /** Sortie `/session-stats` devin → annotation estimation de coût
     *  (#556, no-op si le texte ne matche pas). */
    statsCost: (_el: HTMLElement, _ev: AcEvent) => {},
    /** Sysline catalogue #523 (commands_snapshot / config_snapshot)
     *  reçue en live : le journal ne porte plus le payload — le
     *  client re-sonde session_info pour picker modèle / commandes. */
    catalogsChanged: () => {},
  };

  bind(d: Partial<typeof this.deps>) {
    Object.assign(this.deps, d);
  }

  private normText(t: unknown) {
    return String(t ?? "").replace(/\s+/g, " ").trim();
  }

  /// Dédup pensée/message à l'append (même texte normalisé que le bloc
  /// texte agent précédent, à travers les events non-texte) :
  ///  - "skip" : doublon pur — ne pas rendre ;
  ///  - HTMLElement : la pensée précédente était la redondante — la
  ///    retirer, le message identique la remplace ;
  ///  - null : rendre normalement.
  textDup(ev: AcEvent): "skip" | HTMLElement | null {
    if (ev.type !== "agent_text" && ev.type !== "agent_thought") return null;
    // Event externalisé (#512) : `text` n'est qu'un extrait — deux
    // contenus différents partageant le préfixe seraient dédupliqués
    // à tort. Jamais de comparaison sur un extrait.
    if (ev.externalized) return null;
    const norm = this.normText(ev.text);
    if (!norm) return null;
    const prev = this.lastText;
    if (!prev || prev.norm !== norm) return null;
    if (ev.type === "agent_text" && prev.thought) return prev.el;
    return "skip";
  }

  /// Enregistre le bloc texte réellement rendu — ancre de la dédup
  /// suivante (à appeler après l'insertion du nœud). Un message user/peer
  /// ouvre un nouveau tour : répéter un texte y est légitime → reset.
  noteText(ev: AcEvent, el: HTMLElement) {
    if (ev.type === "user_message" || ev.type === "peer_message") {
      this.lastText = null;
      return;
    }
    if (ev.type !== "agent_text" && ev.type !== "agent_thought") return;
    // Extrait externalisé : pas une ancre de dédup fiable — reset
    // comme une frontière de tour.
    if (ev.externalized) {
      this.lastText = null;
      return;
    }
    const norm = this.normText(ev.text);
    if (norm) this.lastText = { thought: ev.type === "agent_thought", norm, el };
  }

  render(ev: AcEvent, live: boolean): HTMLElement {
    if (ev.seq === 1) this.headSeen = true;
    // Frontière de cycle agent (mort/respawn/endormissement) : tout
    // outil actif antérieur devient orphelin — voir toolBoundarySeq.
    // Vérifié avant le repli sysline : les codes de mort sont souvent
    // techniques (run replié) et ne passent pas par le switch.
    if (
      (ev.type === "system" &&
        typeof ev.code === "string" &&
        TOOL_BOUNDARY_CODES.has(ev.code)) ||
      (ev.type === "status_changed" &&
        TOOL_BOUNDARY_STATES.has(String(ev.state)))
    ) {
      this.noteToolBoundary(ev.seq);
    }
    // Snapshot de catalogue (#523) : le payload n'est plus dans
    // l'event — session_info (catalogs fusionnés) fait foi.
    // Détecté AVANT le repli sysline : ces codes sont foldables et
    // sortent par renderSysFold sans passer par le switch. Hors `live`
    // aussi (page initiale, queue de tail) : un snapshot journalisé
    // entre le session_info d'ouverture et le subscribe ne sera pas
    // rejoué — sa présence dans la page rendue signale justement une
    // meta possiblement plus fraîche que celle déjà chargée. Exclus :
    // le prepend scroll-up (inPrepend) — de l'historique ancien sans
    // rapport avec l'état courant.
    if (
      app.current && ev.type === "system" && !this.inPrepend &&
      (ev.code === "commands_snapshot" || ev.code === "config_snapshot")
    ) {
      this.deps.catalogsChanged();
    }
    // Sysline technique codée → run replié ; tout event visible
    // (hors types « silencieux » qui ne rendent qu'un nœud hidden)
    // referme le run en cours.
    if (ev.type === "system") {
      if (sysFoldable(ev)) return this.renderSysFold(ev);
    } else if (!SILENT_SYS.has(ev.type)) {
      this.sysRun = null;
    }
    switch (ev.type) {
      case "user_message": {
        const txt = ev.text as string;
        // Prompt de spawn d'une session « service » (origin) = le 1er
        // user_message DU JOURNAL : identifiable seulement quand la
        // fenêtre rendue couvre la tête (headSeen — les batches sont
        // des ranges de seq contigus, donc tout event entre la tête et
        // lui a été rendu, spawn prompt compris). Pill d'une ligne
        // plutôt que bulle — le boilerplate ne prime pas sur le post
        // de l'item qui suit (badge « via » conservé, dépliable).
        const servicePrompt =
          !!ev.origin && this.userMsgs === 0 && this.headSeen;
        this.userMsgs += 1;
        const badges =
          (ev.origin
            ? `<span class="origin-badge">${esc(t("via"))} ${esc(ev.origin as string)}</span> `
            : "") +
          (ev.steer ? `<span class="steer-badge">${t("steer_badge")}</span> ` : "");
        const d = this.userBubble(mkEv("msg user", ev.seq), txt, badges, servicePrompt);
        // Message externalisé (#512 — collage > budget frame) :
        // l'extrait est affiché, le complet se charge à la demande.
        const body = d.querySelector<HTMLElement>(".um-body");
        const lb = this.blobLoader(ev, (full) => {
          if (body) body.innerHTML = badges + linkify(esc(full));
        });
        if (lb) d.appendChild(lb);
        return d;
      }
      case "agent_text": {
        const d = mkEv("msg agent", ev.seq);
        const md = document.createElement("div");
        md.className = "md";
        md.innerHTML = mdRender(ev.text as string);
        d.appendChild(md);
        const lb = this.blobLoader(ev, (full) => {
          md.innerHTML = mdRender(full);
          this.codeCopyButtons(d);
        });
        if (lb) d.appendChild(lb);
        this.codeCopyButtons(d);
        this.deps.agentText(d, ev);
        this.deps.statsCost(d, ev);
        return d;
      }
      case "peer_message": {
        // Message agent→agent : journalisé dans les deux sessions — la
        // direction se déduit de from_session vs la session ouverte.
        const outgoing = app.current?.id === ev.from_session;
        const peerId = (outgoing ? ev.to_session : ev.from_session) as string;
        const d = mkEv(`msg peer ${outgoing ? "out" : "in"}`, ev.seq);
        const label = outgoing
          ? `${t("peer_to")} «${ev.to_title}»`
          : `${t("peer_from")} «${ev.from_title}»`;
        d.innerHTML =
          `<div class="peer-head" title="${q(esc(peerId))}">${icon(outgoing ? "arrow-right" : "peer")} ${esc(label)}</div>` +
          `<div class="peer-body">${linkify(esc(ev.text as string))}</div>`;
        const pbody = d.querySelector<HTMLElement>(".peer-body");
        const lb = this.blobLoader(ev, (full) => {
          if (pbody) pbody.innerHTML = linkify(esc(full));
        });
        if (lb) d.appendChild(lb);
        d.querySelector(".peer-head")?.addEventListener("click", () =>
          this.deps.openSession(peerId));
        return d;
      }
      case "agent_thought": {
        const d = mkEv("thought", ev.seq);
        const txt = ev.text as string;
        const head = thoughtHead(txt);
        d.innerHTML = `<details class="th"><summary>${icon("chev-right", "ic-caret")} ${icon("thought")} ${esc(head)}</summary><div class="md th-body">${mdRender(txt)}</div></details>`;
        const tbody = d.querySelector<HTMLElement>(".th-body");
        const lb = this.blobLoader(ev, (full) => {
          if (tbody) tbody.innerHTML = mdRender(full);
          this.codeCopyButtons(d);
        });
        if (lb) d.appendChild(lb);
        this.codeCopyButtons(d);
        return d;
      }
      case "tool_call":
        return this.renderToolCall(ev);
      case "permission_request": {
        const d = this.renderPermission(ev);
        this.genericBlobFallback(d, ev);
        return d;
      }
      case "question_request": {
        const d = this.renderQuestion(ev);
        this.genericBlobFallback(d, ev);
        return d;
      }
      case "permission_resolved":
      case "question_resolved": {
        const d = mkEv("resolved", ev.seq);
        const rid = ev.request_id as string;
        this.answered.add(rid);
        this.clearToolWait(rid);
        const raw = ev.outcome ?? ev.answer;
        d.innerHTML = `${icon("check")} ${esc(t("resolved") + formatResolved(raw))}`;
        const card = $("events").querySelector(`[data-req="${rid}"]`);
        if (card) card.classList.add("done");
        // `answer` externalisé (#512 — réponse JSON/texte volumineuse) :
        // l'extrait est dans la ligne, le complet se charge à la demande.
        this.genericBlobFallback(d, ev);
        return d;
      }
      case "mode_changed": {
        const d = mkEv("sysline", ev.seq);
        d.textContent = t("mode_arrow") + (ev.mode as string);
        if (app.current) {
          app.current.mode = ev.mode as string;
          this.deps.metaChanged();
        }
        return d;
      }
      case "config_options": {
        if (app.current) {
          app.current.config_options = ev.options as ConfigOption[];
          const mo = app.current.config_options.find((o) => o.id === "model" || o.category === "model");
          if (mo) app.current.model = mo.currentValue;
          const md = app.current.config_options.find((o) => o.id === "mode" || o.category === "mode");
          if (md) app.current.mode = md.currentValue;
          this.deps.metaChanged();
        }
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "usage_update": {
        // Jauge contexte — pas rendue comme message ; met à jour le badge
        // du header (replay : la dernière valeur de la page gagne).
        if (app.current) {
          app.current.context_used = ev.used as number;
          app.current.context_size = ev.size as number;
          this.deps.ctxChanged();
        }
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "consumption_update": {
        // Consommation cumulée de session (#520) — état, pas un
        // message : la pastille du header est rafraîchie. Comme
        // rate_limit, appliqué au flux LIVE seulement : au replay
        // les events anciens sont rendus après le plus récent et
        // session_info.meta.consumption porte déjà le snapshot frais.
        if (live && app.current) {
          // `consumption: null` = reset du cycle (/clear, rebind,
          // resume --fresh, fallback load→new) — la pastille se
          // masque comme une session sans source.
          app.current.consumption = (ev.consumption as SessionConsumption | null | undefined) ?? null;
          this.deps.ctxChanged();
        }
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "queue_changed": {
        // Mutation de la file de prompts — signal interne : le
        // bandeau/panneau est rafraîchi en amont (main.ts →
        // refreshQueue). Sysline masquée comme steps/usage_update :
        // conservation du tracking par seq sans bruit dans le chat.
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "steps": {
        // Étapes de tâche (skill ac-steps) : état interne — le panneau
        // est alimenté en amont (main.ts) et la reconstruction passe
        // par session_info.steps. Sysline masquée : conservation du
        // tracking par seq sans bruit dans le chat (comme usage_update).
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "rate_limit": {
        // Instantané quota provider — pas un message : la pastille du
        // header est rafraîchie. Application réservée au flux LIVE :
        // au replay (ouverture, scroll-up) les chunks anciens sont
        // rendus après le plus récent et écraseraient le snapshot
        // frais déjà fourni par session_info.meta.rate_limit — la
        // dernière valeur live gagne, comme usage_update. Sysline
        // masquée pour le tracking par seq ; le fil ne voit que les
        // transitions significatives (sys rate_limited / cleared).
        if (live && app.current) {
          app.current.rate_limit = ev.info as RateLimitInfo;
          this.deps.ctxChanged();
        }
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "commands_available": {
        // L'agent annonce ses commandes une fois par spawn — signal
        // interne comme config_options : la méta est à jour (composer),
        // la ligne nepollue plus le fil.
        if (app.current) {
          app.current.available_commands = ev.commands as CmdInfo[];
          this.deps.metaChanged();
        }
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        return d;
      }
      case "status_changed": {
        // Changement d'état : l'en-tête et la sidebar l'affichent déjà
        // — plus de « state → working » dans le fil (débruitage #435).
        // Nœud hidden conservé pour le tracking par seq.
        const d = mkEv("sysline", ev.seq);
        d.hidden = true;
        // Seul un event LIVE met à jour l'état — rejouer l'historique du
        // journal écraserait alive/meta avec un état périmé ("working"
        // d'une session morte → bouton Reprendre masqué).
        if (live && app.current) {
          app.current.state = ev.state as string;
          // state_since n'est pas porté par l'event : le ts du journal
          // date la transition aussi bien que la meta (session_info ne
          // se rafraîchit pas à chaque changement d'état).
          const sts = Date.parse(ev.ts as string);
          if (!Number.isNaN(sts)) app.current.state_since = sts / 1000;
          app.alive = ev.state !== "dead" && ev.state !== "asleep" &&
            ev.state !== "interrupted" &&
            // error + last_error.kind="dead" = backend agent mort
            // (#518) : le process peut être zombie — Reprendre doit
            // rester proposé (même garde que reconcileOpen).
            !(ev.state === "error" && app.current.last_error?.kind === "dead");
          this.deps.metaChanged();
          this.deps.statusChanged();
        }
        return d;
      }
      case "error": {
        const d = mkEv("errline", ev.seq);
        d.innerHTML = `${icon("warn")} ${esc(ev.message as string)}`;
        this.genericBlobFallback(d, ev);
        return d;
      }
      case "system": {
        this.sysRun = null;
        const d = mkEv("sysline", ev.seq);
        // Code i18n connu → phrase traduite ; sinon texte de repli
        // (vieux démon, notice ACP texte libre).
        d.innerHTML = `${icon("sys")} ${esc(sysDisplayText(ev))}`;
        // Syslines watchdog « tour silencieux » : l'action de
        // déblocage est visible ICI, pas en injonction protocole
        // (« send session/cancel ») — même RPC que le bouton
        // ■ Interrompre du header (#501). Live seulement : un bouton
        // sur un event rejoué viserait une file qui n'existe plus.
        const wcode = typeof ev.code === "string" ? ev.code : "";
        if (
          live && app.current &&
          (wcode === "watchdog_silence" || wcode === "watchdog_escalate" ||
            wcode === "watchdog_stuck")
        ) {
          const b = document.createElement("button");
          b.type = "button";
          b.className = "sysline-act";
          b.textContent = t("hdr_interrupt");
          b.onclick = () => {
            const cur = app.current;
            if (cur)
              void call("cancel", { session: cur.id })
                .catch((e) => showErr(String(e)));
          };
          d.appendChild(document.createTextNode(" "));
          d.appendChild(b);
        }
        // err_rate_limit/err_quota/err_other/err_transient portent
        // {kind,msg,retry_at} — la contrepartie live de
        // meta.last_error : le status_changed vers "error" ne le porte
        // pas et session_info ne se re-sonde pas à chaque transition,
        // donc sans ça le bandeau lifecycle lit un last_error périmé
        // (mauvaise action, rate-limit raté, pas de « Se connecter » —
        // revue PR #561).
        if (live && app.current) {
          const code = ev.code;
          if (code === "agent_process_exited") {
            // Mort du backend agent (#518) : l'adaptateur est zombie —
            // la session passe en error:dead sans retry. Sans cette
            // synchro le client garderait un last_error rate_limit
            // périmé (compte à rebours d'une reprise qui ne peut plus
            // rien livrer) et app.alive=true masquerait le bouton
            // Reprendre — session_info rend déjà alive=false puisque
            // is_alive() tombe côté démon.
            const p =
              ev.params && typeof ev.params === "object" && !Array.isArray(ev.params)
                ? (ev.params as Record<string, unknown>)
                : {};
            const msg = typeof p.msg === "string" ? p.msg : "";
            const prev = app.current.last_error;
            app.current.last_error = {
              message: msg || prev?.message || "",
              kind: "dead",
              at: typeof ev.ts === "string" ? ev.ts : prev?.at ?? "",
              count: prev?.kind === "dead" ? prev.count : 1,
              retry_at: null,
            };
            app.alive = false;
            this.deps.metaChanged();
            this.deps.statusChanged();
          } else if (
            code === "err_rate_limit" || code === "err_quota" ||
            code === "err_other" || code === "err_transient"
          ) {
            const p =
              ev.params && typeof ev.params === "object" && !Array.isArray(ev.params)
                ? (ev.params as Record<string, unknown>)
                : {};
            const kind = typeof p.kind === "string" && p.kind ? p.kind : "other";
            const msg = typeof p.msg === "string" ? p.msg : "";
            const prev = app.current.last_error;
            app.current.last_error = {
              message: msg || prev?.message || "",
              kind,
              at: typeof ev.ts === "string" ? ev.ts : prev?.at ?? "",
              count: typeof p.count === "number" ? p.count : (prev?.count ?? 0) + 1,
              // retry_at vient du démon (null = hold définitif) ; repli
              // sur la valeur précédente pour un vieux démon qui ne
              // l'expose pas encore (rate_limit seul programmé alors).
              retry_at: typeof p.retry_at === "number" ? p.retry_at
                : kind === "rate_limit" ? prev?.retry_at ?? null : null,
            };
            this.deps.metaChanged();
          }
        }
        this.genericBlobFallback(d, ev);
        return d;
      }
      case "history_replayed": {
        // Fin d'un replay session/load « refill » (fork/rebind) : le journal a été reconstruit sans broadcast live —
        // la queue affichée est rechargée en amont (chat-view → open
        // forcé, sauf marqueur rejoué par le subscribe d'ouverture),
        // cet event journalisé marque la fin du contexte
        // rejoué dans l'historique.
        const d = mkEv("sysline", ev.seq);
        d.textContent = t("history_replayed", {
          n: (ev.events as number) ?? 0,
        });
        return d;
      }
      default: {
        const d = mkEv("sysline", ev.seq);
        d.textContent = ev.type;
        this.genericBlobFallback(d, ev);
        return d;
      }
    }
  }

  /// Sysline technique codée : première du run → élément `<details>`
  /// replié ; suivante consécutive → nœud hidden + ligne ajoutée au
  /// run ouvert (le seq reste tracké 1:1 pour dedup/trim/comptage).
  private renderSysFold(ev: AcEvent): HTMLElement {
    const full = sysDisplayText(ev);
    const run = this.sysRun;
    if (run && run.el.parentNode && ev.seq > run.lastSeq) {
      run.items.push(full);
      run.lastSeq = ev.seq;
      // paintSysRun reconstruit l'innerHTML : préserver l'état ouvert
      // du <details> (sinon chaque sysline ajoutée le referme).
      const wasOpen = run.el.querySelector("details")?.open ?? false;
      paintSysRun(run.el, run.items);
      const det = run.el.querySelector("details");
      if (det) det.open = wasOpen;
      const d = mkEv("sysline", ev.seq);
      d.hidden = true;
      return d;
    }
    const d = mkEv("sysline sysrun", ev.seq);
    const items = [full];
    paintSysRun(d, items);
    this.sysRun = { el: d, items, lastSeq: ev.seq };
    return d;
  }

  /// Bulle user commune au rendu confirmé et à l'écho optimiste :
  /// corps (badges + texte linkifié) + repli des prompts longs.
  private userBubble(
    d: HTMLElement,
    txt: string,
    badgesHtml: string,
    servicePrompt = false,
  ): HTMLElement {
    const body = document.createElement("div");
    body.className = "um-body";
    body.innerHTML = badgesHtml + linkify(esc(txt));
    d.appendChild(body);
    // Prompt long → replié par défaut, bouton pour déplier/replier.
    if (
      servicePrompt ||
      txt.length > USER_FOLD_CHARS ||
      txt.split("\n").length > USER_FOLD_LINES
    ) {
      d.classList.add("um-collapsed");
      if (servicePrompt) d.classList.add("um-service");
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "um-toggle";
      const setLabel = (collapsed: boolean) => {
        btn.innerHTML = `${icon("chev-down", "ic-caret")} ${esc(t(collapsed ? "um_expand" : "um_collapse"))}`;
      };
      setLabel(true);
      btn.addEventListener("click", () => {
        setLabel(d.classList.toggle("um-collapsed"));
      });
      d.appendChild(btn);
    }
    return d;
  }

  /// Contenu intégral d'un event externalisé (#512) : `externalized`
  /// = {blob, field, size} — le champ `field` ne porte qu'un extrait
  /// et le complet se relit par tranches via get_blob (blobAll).
  /// Retourne un bouton « charger… » qui appelle `apply(texte intégral)`
  /// puis se retire ; null sans externalized.
  private blobLoader(
    ev: AcEvent,
    apply: (full: string) => void,
  ): HTMLButtonElement | null {
    const ext = ev.externalized as
      | { blob?: string; field?: string; size?: number }
      | undefined;
    if (!ext?.blob || !app.current) return null;
    const blob = ext.blob;
    const b = document.createElement("button");
    b.type = "button";
    b.className = "btn-more";
    b.textContent = t("load_payload");
    b.addEventListener("click", async () => {
      b.disabled = true;
      b.textContent = t("loading");
      try {
        // Le blob peut faire plusieurs Mo — tranches bornées par le
        // cap frame (#415) ; `read` = octets lus (data est du texte
        // lossy, sa longueur ne mesure pas la tranche).
        const r = await blobAll(app.current!.id, app.current!.conn, blob);
        apply(r.data + (r.read < r.total ? `\n… (${r.total} o total)` : ""));
        b.remove();
      } catch (e) {
        showErr(String(e));
        b.disabled = false;
        b.textContent = t("load_payload");
      }
    });
    return b;
  }

  /// Bouton « charger » générique pour les kinds sans rendu dédié du
  /// champ externalisé (system, error, question, permission…) : le
  /// contenu intégral s'affiche dans un <pre> joint — jamais
  /// d'omission définitive.
  private genericBlobFallback(d: HTMLElement, ev: AcEvent) {
    const ext = ev.externalized as { blob?: string } | undefined;
    if (!ext?.blob) return;
    const b = this.blobLoader(ev, (full) => {
      const pre = document.createElement("pre");
      pre.className = "tool-out";
      pre.textContent = full;
      b?.replaceWith(pre);
    });
    if (b) d.appendChild(b);
  }

  /// Bouton « copier » en surimpression de chaque bloc de code markdown.
  /// La copie lit textContent : le HTML coloré (spans syn-*) n'a pas de
  /// texte propre, textContent restitue le code source exact.
  private codeCopyButtons(root: ParentNode) {
    for (const pre of root.querySelectorAll<HTMLElement>("pre.md-code")) {
      const wrap = document.createElement("div");
      wrap.className = "md-codewrap";
      pre.replaceWith(wrap);
      wrap.appendChild(pre);
      const b = qIco("copy", t("copy"));
      b.className = "md-copy";
      b.onclick = () => {
        void copyText(pre.textContent ?? "").then(() => {
          b.innerHTML = icon("check");
          setTimeout(() => { b.innerHTML = icon("copy"); }, 1200);
        });
      };
      wrap.appendChild(b);
      // Mobile (S4) : un <pre> déborde l'écran 390px — bouton « retour à
      // la ligne » à gauche du bouton copier. Android seul : le desktop
      // garde le défilement horizontal comme unique comportement.
      if (isAndroid()) {
        const w = qIco("wrap", t("md_wrap"));
        w.className = "md-wrap";
        w.onclick = () => pre.classList.toggle("wrapped");
        wrap.appendChild(w);
      }
    }
  }

  // -------------------------------------------------------------------------
  // Tool calls : bloc pliable + expand blob
  // -------------------------------------------------------------------------

  /// Synchronise `tool-active` sur tous les blocs outils affichés —
  /// appelé quand `app.alive` bascule (mort/réveil de session, retour
  /// sur une conversation cachée) : l'animation suit le statut ACP
  /// SEUL tant que le process est vivant.
  syncToolActivity() {
    for (const d of this.toolBlocks.values()) this.syncToolHead(d);
  }

  /// Suspended ⇄ : re-synchronise dans les deux sens — suspendre retire
  /// tool-active des blocs déjà rendus (jumpToSeq pose la suspension
  /// APRÈS avoir rendu la fenêtre, clearConv l'ayant levée), lever
  /// recalcule avec la frontière éventuellement connue.
  setToolSuspended(v: boolean) {
    if (this.toolActivitySuspended === v) return;
    this.toolActivitySuspended = v;
    this.syncToolActivity();
  }

  /// Frontière de cycle agent encountered à `seq` : les outils actifs
  /// antérieurs sont orphelins (process mort — le respawn ne rejoue
  /// pas leurs tool calls). Re-synchronise les blocs déjà rendus ; les
  /// pages plus anciennes encore à charger seront couvertes par la
  /// comparaison seq dans syncToolHead au moment de leur rendu.
  private noteToolBoundary(seq: number) {
    if (seq <= this.toolBoundarySeq) return;
    this.toolBoundarySeq = seq;
    this.syncToolActivity();
  }

  /// Pose/retire `tool-active` sur le head d'un bloc outil. Le statut
  /// et son seq sont mémorisés dans le dataset (rejeu, resync alive,
  /// comparaison à la frontière de cycle) ; `app.alive` conditionne
  /// l'animation : un « running » journalisé d'une session morte ne
  /// doit pas promettre une activité. Le badge texte, lui, reflète
  /// toujours le statut ACP brut.
  private syncToolHead(d: HTMLElement, status?: string, statusSeq?: number) {
    if (typeof status === "string") {
      d.dataset.toolStatus = status;
      if (statusSeq) d.dataset.toolStatusSeq = String(statusSeq);
    }
    const st = d.dataset.toolStatus;
    const stSeq = Number(d.dataset.toolStatusSeq ?? 0);
    // Orphelin = dernier statut actif antérieur à la dernière frontière
    // de cycle : le process qui portait l'outil est mort, aucun
    // tool_call_update terminal ne viendra — ne jamais ré-animer.
    const orphan =
      this.toolBoundarySeq > 0 && stSeq > 0 && stSeq < this.toolBoundarySeq;
    // Permission pendante sur ce call : l'outil n'est pas « en cours »,
    // il attend une décision — pas d'animation, badge dédié (m-1).
    const waiting =
      !!d.dataset.callId && !!this.toolWait.get(d.dataset.callId)?.size;
    d.querySelector(".tool-head")?.classList.toggle(
      "tool-active",
      !!st && TOOL_ACTIVE.has(st) && app.alive && !orphan &&
        !this.toolActivitySuspended && !waiting,
    );
    this.syncToolWaitBadge(d, waiting);
  }

  /// Badge « autorisation requise » tant qu'une permission est pendante
  /// sur ce call ; sinon restaure le badge du dernier statut ACP connu.
  private syncToolWaitBadge(d: HTMLElement, waiting: boolean) {
    const badge = d.querySelector<HTMLElement>(".tool-head .badge");
    if (!badge) return;
    const st = d.dataset.toolStatus ?? "";
    if (waiting) {
      if (!badge.classList.contains("st-waitperm")) {
        badge.textContent = t("tool_st_wait_perm");
        badge.className = "badge st-waitperm";
      }
    } else if (badge.classList.contains("st-waitperm") && st) {
      badge.textContent = toolStatusLabel(st);
      badge.className = `badge st-${st}`;
    }
  }

  /// permission_request avec call_id : mémorise le lien et repeint le
  /// bloc outil si déjà rendu. Appelé au rendu de la carte — les events
  /// déjà résolus (answered) ne re-posent pas l'attente.
  private markToolWait(callId: string, rid: string) {
    this.permCall.set(rid, callId);
    let s = this.toolWait.get(callId);
    if (!s) this.toolWait.set(callId, (s = new Set()));
    s.add(rid);
    const blk = this.toolBlocks.get(callId);
    if (blk) this.syncToolHead(blk);
  }

  /// *_resolved : retire la demande de l'attente de l'outil et repeint.
  private clearToolWait(rid: string) {
    const cid = this.permCall.get(rid);
    if (!cid) return;
    this.permCall.delete(rid);
    const s = this.toolWait.get(cid);
    if (s) {
      s.delete(rid);
      if (!s.size) this.toolWait.delete(cid);
    }
    const blk = this.toolBlocks.get(cid);
    if (blk) this.syncToolHead(blk);
  }

  private renderToolCall(ev: AcEvent): HTMLElement {
    const d = mkEv("tool", ev.seq);
    const status = ev.status as string;
    d.dataset.callId = ev.call_id as string;
    d.innerHTML = `
      <div class="tool-head">
        ${icon("chev-right", "ic-caret")}
        <span class="tool-ico">${icon("tool")}</span>
        <span class="tool-title">${esc(ev.title as string)}</span>
        <span class="badge st-${status}">${esc(toolStatusLabel(status))}</span>
      </div>
      <div class="tool-body" hidden>
        ${ev.input ? '<pre class="tool-cmd"></pre>' : ""}
        <pre class="tool-out"></pre>
        ${ev.blob ? '<button class="btn-more">charger la sortie complète…</button>' : ""}
        ${ev.diff ? `<pre class="tool-diff"></pre>` : ""}
        ${ev.diff_blob ? '<button class="btn-diffmore"></button>' : ""}
      </div>`;
    const body = d.querySelector<HTMLElement>(".tool-body")!;
    const cmd = d.querySelector<HTMLElement>(".tool-cmd");
    if (cmd) {
      const full = ev.input as string;
      // Heredocs/scripts longs : tête seule + bouton d'expansion — le
      // journal n'est pas noyé par une commande de 200 lignes.
      const MAXL = 30, MAXC = 3000;
      const lines = full.split("\n");
      if (lines.length > MAXL || full.length > MAXC) {
        cmd.textContent = lines.slice(0, MAXL).join("\n").slice(0, MAXC) + "\n…";
        const exp = document.createElement("button");
        exp.className = "btn-cmd";
        exp.textContent = t("cmd_full");
        exp.addEventListener("click", () => {
          cmd.textContent = full;
          exp.remove();
        });
        cmd.after(exp);
      } else {
        cmd.textContent = full;
      }
    }
    const pre = d.querySelector<HTMLElement>(".tool-out")!;
    if (ev.excerpt) {
      pre.textContent = ev.excerpt as string;
      lastToolExcerpt.set(pre, ev.excerpt as string);
    }
    const diffPre = d.querySelector<HTMLElement>(".tool-diff");
    if (diffPre && ev.diff != null) diffPre.textContent = ev.diff as string;
    this.syncToolHead(d, status, ev.seq);
    d.querySelector(".tool-head")!.addEventListener("click", () => {
      body.hidden = !body.hidden;
      d.classList.toggle("open", !body.hidden);
      // Le bloc déplié a « lu » la sortie : la pastille has-new tombe.
      if (!body.hidden)
        d.querySelector(".tool-head")!.classList.remove("has-new");
    });
    const btn = d.querySelector<HTMLButtonElement>(".btn-more");
    if (btn && ev.blob) {
      btn.addEventListener("click", async () => {
        btn.disabled = true;
        btn.textContent = t("loading");
        // Le démon borne chaque tranche de get_blob sous le cap frame
        // (#415) — boucle offset/size via blobAll.
        const r = await blobAll(app.current!.id, app.current!.conn, ev.blob as string);
        pre.textContent = r.data + (r.read < r.total ? `\n… (${r.total} o total)` : "");
        btn.remove();
      });
    }
    // Diff externalisé (gros Write/Edit, #302) : `diff` ne porte que
    // l'extrait — le patch complet se récupère du blob à la demande.
    const dbtn = d.querySelector<HTMLButtonElement>(".btn-diffmore");
    if (dbtn && diffPre && ev.diff_blob) {
      dbtn.textContent = t("load_diff");
      dbtn.addEventListener("click", async () => {
        dbtn.disabled = true;
        dbtn.textContent = t("loading");
        try {
          // Le blob peut faire plusieurs Mo — tranches bornées par le
          // cap frame (#415) ; `read` = octets lus (data est du texte
          // lossy, sa longueur ne mesure pas la tranche).
          const r = await blobAll(app.current!.id, app.current!.conn, ev.diff_blob as string);
          diffPre.textContent =
            r.data + (r.read < r.total ? `\n… (${r.total} o total)` : "");
        } catch (e) {
          showErr(String(e));
          dbtn.disabled = false;
          dbtn.textContent = t("load_diff");
          return;
        }
        dbtn.remove();
      });
    }
    // Input externalisé par le budget frame (#512 — gros arguments) :
    // `ev.input` ne porte que l'extrait, le complet se charge dans
    // .tool-cmd ; tout autre champ externalisé → repli générique.
    const extField = (ev.externalized as { field?: string } | undefined)?.field;
    if (extField === "input" && cmd) {
      const lb = this.blobLoader(ev, (full) => {
        cmd.textContent = full;
        cmd.parentElement
          ?.querySelector(".btn-cmd")
          ?.remove();
      });
      if (lb) body.appendChild(lb);
    } else {
      this.genericBlobFallback(d, ev);
    }
    return d;
  }

  private stashToolUpdate(ev: AcEvent) {
    const id = ev.call_id as string;
    const l = this.pendingToolUpdates.get(id) ?? [];
    // ré-insertion en fin → l'éviction au cap est LRU, pas FIFO strict
    this.pendingToolUpdates.delete(id);
    this.pendingToolUpdates.set(id, l);
    if (this.pendingToolUpdates.size > 300)
      this.pendingToolUpdates.delete(this.pendingToolUpdates.keys().next().value!);
    if (l.length < 400) l.push(ev);
  }

  /// Les updates du stash sont toujours plus récentes que la page en cours
  /// (live ou pages déjà rendues) → à appeler APRÈS le rendu de la page.
  flushToolUpdates(callId: string) {
    const list = this.pendingToolUpdates.get(callId);
    if (!list?.length) return;
    this.pendingToolUpdates.delete(callId);
    list.sort((a, b) => a.seq - b.seq);
    for (const ev of list) this.updateToolBlock(ev);
  }

  /// Exécute `fn` en compensant le scroll si `d` est entièrement au-dessus
  /// du viewport : sa croissance pousserait sinon le contenu visible.
  /// Pendant un prepend, la compensation de fin de page couvre déjà tout.
  private anchorIfAbove(d: HTMLElement, fn: () => void) {
    const eventsEl = $("events");
    if (this.inPrepend) {
      fn();
      return;
    }
    const r = d.getBoundingClientRect();
    if (r.bottom >= eventsEl.getBoundingClientRect().top) {
      fn();
      return;
    }
    const h = r.height;
    fn();
    eventsEl.scrollTop += d.getBoundingClientRect().height - h;
  }

  updateToolBlock(ev: AcEvent) {
    const d = this.toolBlocks.get(ev.call_id as string);
    if (!d) {
      this.stashToolUpdate(ev);
      return;
    }
    // Idempotent par nœud : un bloc re-rendu (trim → refetch) repart à 0.
    const last = Number(d.dataset.updSeq ?? 0);
    if (ev.seq <= last) return;
    d.dataset.updSeq = String(ev.seq);
    this.anchorIfAbove(d, () => {
      const badge = d.querySelector<HTMLElement>(".tool-head .badge");
      if (ev.status) {
        const st = ev.status as string;
        if (badge) {
          badge.textContent = toolStatusLabel(st);
          badge.className = `badge st-${st}`;
        }
        // Statut terminal → la clé cesse d'animer immédiatement ;
        // pending/running → elle pulse (session vivante requise,
        // hors outil orphelin d'un cycle agent précédent).
        this.syncToolHead(d, st, ev.seq);
      }
      const body = d.querySelector<HTMLElement>(".tool-body")!;
      const pre = d.querySelector<HTMLElement>(".tool-out")!;
      if (ev.excerpt) {
        // L'excerpt d'un update est le snapshot cumulatif de la sortie
        // (plafonné à EXCERPT côté démon) : ajouter le snapshot entier à
        // chaque update dupliquerait tout le passé — O(n²) de texte dans
        // le <pre>. Le préfixe étant stable, n'ajouter que le delta ;
        // appendChild plutôt que textContent = préserve une sélection en
        // cours. Un excerpt non préfixe (agent non cumulatif) remplace.
        const ex = ev.excerpt as string;
        const prev = lastToolExcerpt.get(pre) ?? "";
        let grew = false;
        if (ex.startsWith(prev)) {
          const delta = ex.slice(prev.length);
          if (delta) {
            pre.appendChild(document.createTextNode(delta));
            grew = true;
          }
        } else {
          pre.textContent = ex;
          grew = true;
        }
        lastToolExcerpt.set(pre, ex);
        if (grew && body.hidden) {
          // signaler du nouveau contenu sans ouvrir
          d.querySelector(".tool-head")!.classList.add("has-new");
        }
      }
      if (ev.blob && !d.querySelector(".btn-more")) {
        const b = document.createElement("button");
        b.className = "btn-more";
        b.textContent = t("load_full");
        b.addEventListener("click", async () => {
          b.disabled = true;
          const r = await blobAll(app.current!.id, app.current!.conn, ev.blob as string);
          pre.textContent = r.data + (r.read < r.total ? `\n… (${r.total} o total)` : "");
          b.remove();
        });
        body.appendChild(b);
      }
    });
  }

  // -------------------------------------------------------------------------
  // Permissions & questions
  // -------------------------------------------------------------------------

  /// Envoie la réponse à une permission/question : état « envoi » posé
  /// AVANT le await (carte .pending, boutons désactivés, spinner sur le
  /// bouton cliqué) pour que l'app ne paraisse pas figée pendant le
  /// roundtrip — sur connexion lente il peut prendre des secondes.
  /// `.done` reste réservé à la résolution confirmée ; en cas d'erreur
  /// RPC on retire .pending et on réactive les contrôles (la demande est
  /// peut-être encore vivante côté agent — jamais de .done).
  private respondCard(
    rid: string,
    card: HTMLElement,
    btn: HTMLElement,
    reply: Record<string, unknown>,
  ) {
    if (this.answered.has(rid) || this.pending.has(rid)) return;
    this.pending.add(rid);
    card.classList.add("pending");
    btn.classList.add("spin");
    const controls = card.querySelectorAll<HTMLButtonElement | HTMLInputElement>("button, input");
    for (const c of controls) c.disabled = true;
    void call("respond", {
      session: app.current!.id,
      request_id: rid,
      ...reply,
    })
      .then(() => {
        tick("resolve");
        btn.classList.remove("spin");
        card.classList.remove("pending");
        card.classList.add("done");
      })
      .catch((e) => {
        showErr(String(e));
        btn.classList.remove("spin");
        card.classList.remove("pending");
        for (const c of controls) c.disabled = false;
      })
      .finally(() => this.pending.delete(rid));
  }

  /// État de la carte à la pose : résolue (event reçu avant le rendu)
  /// ou envoi déjà en vol (réponse partie d'une autre surface).
  private applyReqState(d: HTMLElement, rid: string) {
    if (this.answered.has(rid)) {
      d.classList.add("done");
    } else if (this.pending.has(rid)) {
      d.classList.add("pending");
      for (const c of d.querySelectorAll<HTMLButtonElement | HTMLInputElement>("button, input"))
        c.disabled = true;
    }
  }

  private renderPermission(ev: AcEvent): HTMLElement {
    const d = mkEv("perm", ev.seq);
    d.dataset.req = ev.request_id as string;
    const opts = ((ev.options as PermOption[]) ?? []).map((o) => ({
      option_id: o.option_id ?? "",
      name: o.name ?? "",
      kind: o.kind ?? "",
    }));
    const kind = ev.kind as string | undefined;
    const detail = ev.detail as string | undefined;
    // ExitPlanMode : le détail EST le plan proposé (markdown) — le
    // rendre en markdown plutôt qu'en <pre> brute. Même heuristique
    // que le détecteur exit-plan de l'orchestrateur (titre/kind).
    const planMode = isExitPlanReq(ev.title as string, kind);
    // Titre lu par le dock mobile sans le chip kind collé au texte.
    d.dataset.ptitle = (ev.title as string) ?? "";
    // Ordre et libellés normalisés (features/perm) — identiques à la
    // carte « À traiter » et au dock : Refuser · Toujours · Autoriser
    // une fois (principale), quel que soit l'ordre du agent.
    const sorted = sortPermOptions(opts);
    const primaryIdx = permPrimaryIndex(sorted);
    // Lien vers le tool call (m-1) : le bloc outil passe en
    // « autorisation requise » tant que la demande est pendante.
    const callId = ev.call_id as string | undefined;
    const rid = ev.request_id as string;
    if (callId && !this.answered.has(rid)) this.markToolWait(callId, rid);
    d.innerHTML =
      `<div class="perm-title">${icon("lock")} ${esc(ev.title as string)}` +
      (kind ? ` <span class="perm-kind">${esc(kind)}</span>` : "") +
      `</div>` +
      (detail
        ? planMode
          ? `<div class="perm-detail md perm-plan"></div>`
          : `<pre class="perm-detail">${esc(detail)}</pre>`
        : "") +
      `<div class="perm-opts"></div>` +
      `<div class="perm-reminder">${esc(t("perm_dock_remind"))}</div>`;
    if (planMode && detail) {
      d.querySelector<HTMLElement>(".perm-plan")!.innerHTML = mdRender(detail);
    }
    const box = d.querySelector<HTMLElement>(".perm-opts")!;
    sorted.forEach((o, i) => {
      const label = permOptionLabel(o, planMode, sorted);
      const b = document.createElement("button");
      b.textContent = label;
      const tip = permOptionTitle(o, label);
      if (tip) b.title = tip;
      b.className = o.kind.startsWith("reject") ? "btn-reject" : "btn-allow";
      if (i === primaryIdx) b.classList.add("perm-primary");
      // Lus par le dock mobile (perm-dock.ts) : kind pour le tri de
      // repli, oid pour la primaire, texte déjà localisé.
      b.dataset.kind = o.kind;
      b.dataset.oid = o.option_id;
      b.onclick = () =>
        this.respondCard(ev.request_id as string, d, b, {
          option_id: o.option_id,
        });
      box.appendChild(b);
    });
    this.applyReqState(d, ev.request_id as string);
    return d;
  }

  private renderQuestion(ev: AcEvent): HTMLElement {
    const d = mkEv("perm question", ev.seq);
    d.dataset.req = ev.request_id as string;
    // Schéma de formulaire (elicitation ACP — AskUserQuestion de claude,
    // ask_user_question des autres agents) : champs structurés plutôt
    // que la saisie JSON libre.
    const schema = ev.schema as { properties?: Record<string, unknown> } | undefined;
    const props = schema?.properties;
    if (props && typeof props === "object" && Object.keys(props).length > 0) {
      return this.renderQuestionForm(d, ev, props as Record<string, Record<string, unknown>>);
    }
    d.innerHTML = `
      <div class="perm-title">${icon("question")} ${esc(ev.message as string)}</div>
      <div class="q-row">
        <input class="q-input" placeholder='${t("answer_ph")}' />
        <button class="btn-allow">${t("answer_btn")}</button>
        <button class="btn-reject">${t("ignore_btn")}</button>
      </div>
      <div class="perm-reminder">${esc(t("perm_dock_remind"))}</div>`;
    const input = d.querySelector<HTMLInputElement>(".q-input")!;
    const answer = (val: string | null, btn: HTMLElement) =>
      this.respondCard(ev.request_id as string, d, btn, {
        answer: parseAnswer(val),
      });
    d.querySelector<HTMLButtonElement>(".btn-allow")!.onclick = (e) =>
      answer(input.value || "{}", e.currentTarget as HTMLElement);
    d.querySelector<HTMLButtonElement>(".btn-reject")!.onclick = (e) =>
      answer(null, e.currentTarget as HTMLElement);
    this.applyReqState(d, ev.request_id as string);
    return d;
  }

  /// Question avec schéma de formulaire : chaque propriété devient un
  /// champ — `oneOf` → radios, `array`+`items.anyOf` → cases à cocher,
  /// scalaire → saisie libre (string/number/boolean). La réponse est
  /// l'objet `{clé: valeur}` transmis tel quel à l'agent via
  /// `respond --answer` (l'adaptateur le replie dans l'outil).
  private renderQuestionForm(
    d: HTMLElement,
    ev: AcEvent,
    props: Record<string, Record<string, unknown>>,
  ): HTMLElement {
    const msg = (ev.message as string) || t("perm_title");
    d.innerHTML =
      `<div class="perm-title">${icon("question")} ${esc(msg)}</div>` +
      `<div class="q-form"></div>` +
      `<div class="q-row q-actions">` +
      `<button class="btn-allow">${t("answer_btn")}</button>` +
      `<button class="btn-reject">${t("ignore_btn")}</button>` +
      `</div>`;
    const form = d.querySelector<HTMLElement>(".q-form")!;
    // key → {kind, options: consts bruts} pour reconstruire les valeurs
    // JSON exactes (un `const` peut être nombre/booléen, pas seulement
    // une chaîne).
    const metas = new Map<string, { multi: boolean; consts: unknown[] }>();

    for (const [key, pRaw] of Object.entries(props)) {
      // Les schémas JSON admettent des formes inattendues (`true` comme
      // propriété, `null` dans oneOf/anyOf…) : on normalise en objet et
      // on filtre les options non-objet avant de lire .const/.title —
      // sinon un TypeError figerait tout le formulaire.
      const p = (pRaw && typeof pRaw === "object" ? pRaw : {}) as Record<string, unknown>;
      const ptype = p.type as string | undefined;
      const items =
        p.items && typeof p.items === "object"
          ? (p.items as Record<string, unknown>)
          : null;
      const rawOptions = Array.isArray(p.oneOf)
        ? p.oneOf
        : ptype === "array" && items && Array.isArray(items.anyOf)
          ? items.anyOf
          : null;
      const options = rawOptions?.filter(
        (o): o is Record<string, unknown> => !!o && typeof o === "object",
      ) ?? null;
      const field = document.createElement("div");
      field.className = "q-field";
      field.dataset.key = key;
      const title = typeof p?.title === "string" && p.title ? p.title : null;
      const desc = typeof p?.description === "string" && p.description ? p.description : null;
      if (title) field.innerHTML += `<div class="q-label">${esc(title)}</div>`;
      if (desc) field.innerHTML += `<div class="q-desc">${esc(desc)}</div>`;

      if (options?.length) {
        const multi = ptype === "array";
        metas.set(key, { multi, consts: options.map((o) => o.const) });
        const box = document.createElement("div");
        box.className = "q-opts";
        options.forEach((o, i) => {
          const val = o.const;
          const label =
            typeof o.title === "string" && o.title ? o.title : String(val ?? "");
          const od = typeof o.description === "string" && o.description ? o.description : null;
          const lab = document.createElement("label");
          lab.className = "q-opt";
          // Gemme cristal = rendu du choix : ronde (radio, exclusif) ou
          // carrée (checkbox, additif), ardoise au repos, teintée de
          // l'accent du thème une fois cochée. L'input natif reste dans
          // le label (masqué) : collect(), clavier et tests inchangés.
          const shape: GemShape = multi ? "square" : "round";
          lab.innerHTML =
            `<input type="${multi ? "checkbox" : "radio"}" name="${esc(key)}" data-oi="${i}" class="q-sr" />` +
            `<span class="q-gem" data-shape="${shape}" aria-hidden="true"></span>` +
            `<span class="q-opt-t">${esc(label)}` +
            (od ? `<span class="q-opt-d">${esc(od)}</span>` : "") +
            `</span>`;
          lab.querySelector(".q-gem")!.innerHTML = gemSVG("slate", shape);
          box.appendChild(lab);
        });
        field.appendChild(box);
      } else {
        const inp = document.createElement("input");
        inp.className = "q-input q-free";
        if (ptype === "number" || ptype === "integer") inp.type = "number";
        else if (ptype === "boolean") inp.type = "checkbox";
        else inp.type = "text";
        if (typeof p?.placeholder === "string") inp.placeholder = p.placeholder;
        field.appendChild(inp);
        metas.set(key, { multi: false, consts: [] });
      }
      form.appendChild(field);
    }

    // La gemme suit l'état coché : un changement sur une option repeint
    // toutes les gemmes du groupe (.q-opts — les radios décochés par le
    // navigateur n'émettent pas de change, on relit .checked).
    form.addEventListener("change", (e) => {
      const t = e.target;
      if (!(t instanceof HTMLInputElement) || !t.closest(".q-opt")) return;
      const scope = t.closest(".q-opts") ?? form;
      for (const o of scope.querySelectorAll<HTMLInputElement>(".q-opt input")) {
        const opt = o.closest<HTMLElement>(".q-opt")!;
        const gem = opt.querySelector<HTMLElement>(".q-gem");
        if (!gem) continue;
        const shape = (gem.dataset.shape ?? "round") as GemShape;
        opt.classList.toggle("on", o.checked);
        gem.innerHTML = o.checked
          ? gemAccentSVG(currentAccent(), shape)
          : gemSVG("slate", shape);
      }
    });

    const collect = (): Record<string, unknown> => {
      const out: Record<string, unknown> = {};
      for (const [key, meta] of metas) {
        const field = form.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
        if (!field) continue;
        if (meta.consts.length) {
          const checked = [...field.querySelectorAll<HTMLInputElement>("input:checked")];
          if (meta.multi) {
            const vals = checked.map((c) => meta.consts[Number(c.dataset.oi)]);
            if (vals.length) out[key] = vals;
          } else if (checked.length) {
            out[key] = meta.consts[Number(checked[0].dataset.oi)];
          }
          continue;
        }
        const inp = field.querySelector<HTMLInputElement>("input")!;
        if (inp.type === "checkbox") {
          out[key] = inp.checked;
        } else {
          const v = inp.value.trim();
          if (v === "") continue;
          const ptype = (props[key] as Record<string, unknown>)?.type;
          out[key] = ptype === "number" || ptype === "integer" ? Number(v) : v;
        }
      }
      return out;
    };

    const answer = (val: unknown, btn: HTMLElement) =>
      this.respondCard(ev.request_id as string, d, btn, { answer: val });
    d.querySelector<HTMLButtonElement>(".btn-allow")!.onclick = (e) =>
      answer(collect(), e.currentTarget as HTMLElement);
    // « Ignorer » = sauter les questions : accept avec un contenu vide
    // (l'agent voit des réponses vides et poursuit) — pas un cancel,
    // qui interromprait le tour.
    d.querySelector<HTMLButtonElement>(".btn-reject")!.onclick = (e) =>
      answer({}, e.currentTarget as HTMLElement);
    this.applyReqState(d, ev.request_id as string);
    return d;
  }
}

/** Réponse affichée sur la ligne « résolu » : les réponses de
 *  formulaire sont des objets ({question_0: "…", question_1: […]}) —
 *  JSON compact borné plutôt que « [object Object] ». */
function formatResolved(v: unknown): string {
  if (v == null) return "";
  if (typeof v === "string") return v;
  let s: string;
  try {
    s = JSON.stringify(v) ?? String(v);
  } catch {
    s = String(v);
  }
  return s.length > 160 ? `${s.slice(0, 157)}…` : s;
}

