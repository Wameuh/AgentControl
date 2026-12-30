// ---------------------------------------------------------------------------
// Vue conversation : ouverture d'une session (session_info + dernière page +
// subscribe), cache mémoire des conversations, pagination au scroll,
// header (titre, état, jauge contexte, selects) et ligne système.
// Le rendu des events eux-mêmes est délégué à EventRenderer.
// ---------------------------------------------------------------------------

import { invoke } from "../core/bridge";
import { $, copyText, esc, showErr } from "../core/dom";
import { expandImgPh, fmtDur, fmtTok, formatConsumption } from "../core/format";
import { flinkAbsPath, flinkRelPath } from "../core/paths";
import { bgErr, call, callBg, connOp } from "../core/rpc";
import { app } from "../core/state";
import type { AcEvent, RateLimitWindow, SessionMeta } from "../core/types";
import { gemSVG } from "../crystal";
import { t } from "../i18n";
import { icon, type IconName } from "../ui/icons";
import { hideMenu, menuBtn, placeMenu } from "../ui/ctxmenu";
import { nav } from "../ui/nav";
import { isAndroid, shellOpen } from "../core/chrome";
import { msgMenuItems, openMsgCtx } from "../mobile/msg-actions";
import {
  fillEfforts,
  fillThoughtLevels,
  groupModelOpts,
  joinModel,
  modelLabel,
  modelTransition,
  rememberedEffort,
  splitModel,
  stripCatalogBadge,
  thoughtLevelOpt,
} from "./modelbar";
import { cfgModeLabel, cfgOptTitle, cfgValueLabel } from "./cfg-i18n";
import { sessionBypass } from "./bypass";
import { costFor, ensureCosts } from "./modelcosts";
import { notifications } from "./notifications";
import { catalogFor, ensureCatalog } from "./modelcatalog";
import { dotCls, errorAutoRetry, sessionDisplayTitle, sessionNeedsAction, sessionStateLabel } from "./status";
import type { EventRenderer, SysRun } from "./event-renderers";
import {
  probeDomFlush,
  probeOpen,
  probeCache,
  telemetryActive,
} from "./telemetry";
import { wireBytes } from "../core/probe";
import { TailCache } from "./tail-cache";
import { SessionPrefetch } from "./session-prefetch";

const MAX_RENDERED = 400;
const PAGE = 50; // paquets au scroll
const INITIAL_PAGE = 200; // base d'historique à l'ouverture
const WINDOW_FILLS = 10; // pages max pour reconstituer la fenêtre initiale
const JUMP_BEFORE = 40; // contexte rendu avant un résultat de recherche
const JUMP_AFTER = 40; // … et après
// Fenêtre de rattrapage du subscribe — doit matcher SUBSCRIBE_REPLAY_MAX
// côté démon : un trou plus grand n'est pas rejoué (cache jeté + dernière
// page rechargée, l'historique restant paginable via events/before_seq).
const REPLAY_WINDOW = 500;
// Borne du drain de replay pour la suspension du prefetch (#565) : le
// replay subscribe est borné (~512 Kio côté démon) — 2 min couvre même
// un lien très lent ; au-delà on considère le drain soldé (ou mort)
// pour ne pas couper le préchargement indéfiniment.
const REPLAY_DRAIN_MAX_MS = 120_000;
const CACHE_TTL = 10 * 60_000;
const CACHE_MAX = 6;

// Cache mémoire des conversations : le DOM détaché + l'état de rendu sont
// conservés à la sortie d'une session → réaffichage instantané au retour,
// puis subscribe(after_seq) rejoue le trou (read_after du journal démon).
// Expiré (TTL) ou évincé (LRU) → rechargement complet derrière la gemme.
interface ConvCache {
  conn: string;
  /** Session native au moment du stash : un reset de journal (/clear,
   *  /new, rebind) en crée une nouvelle → l'entrée devient invalide. */
  nativeId?: string;
  frag: DocumentFragment;
  toolBlocks: Map<string, HTMLElement>;
  /** Frontière de cycle agent de la conversation (orphans outils) —
   *  vit avec le fragment comme toolBlocks. */
  toolBoundarySeq: number;
  pendingToolUpdates: Map<string, AcEvent[]>;
  answered: Set<string>;
  pending: Set<string>;
  /** Attentes d'autorisation des outils (call_id → rids, rid → call_id)
   *  — vit avec le fragment comme toolBlocks. */
  toolWait: Map<string, Set<string>>;
  permCall: Map<string, string>;
  lastText: { thought: boolean; norm: string; el: HTMLElement } | null;
  userMsgs: number;
  headSeen: boolean;
  /** Run de syslines replié ouvert à la queue du fil (null sinon). */
  sysRun: SysRun | null;
  /** Seqs des events actuellement rendus — dédup anti-double-push. */
  renderedSeqs: Set<number>;
  minRendered: number;
  renderedCount: number;
  hasMoreHistory: boolean;
  /** Vue ancrée en plein journal (saut de recherche) : du contenu plus
   *  récent existe après le dernier seq rendu. En vue ancrée le
   *  sticky-bottom est INERTE : l'utilisateur y navigue explicitement,
   *  les events live sont tamponnés (pendingLive) et ⇥ ramène au
   *  présent — le retour au bas réarme le stick (scrollBottom). */
  hasMoreNewer: boolean;
  /** Events live tamponnés pendant que la vue est ancrée. */
  pendingLive: AcEvent[];
  unseenBelow: number;
  lastSeq: number;
  /** Curseur de reprise (#562) — see rxTop/rxHoles côté vue : plus haut
   *  seq observé et seqs reçus sans contenu récupérable (marqueurs
   *  refetch, tête d'un replay `skipped`). */
  rxTop: number;
  rxHoles: number[];
  /** Borne du trou `skipped` non récupéré (#562) — after_seq à ne pas
   *  dépasser tant que recoverReplay n'a pas reconstruit la fenêtre ;
   *  soldée par une récupération réussie (le skipped devient alors de
   *  l'historique paginable, plus un trou à rejouer). */
  rxSkipBound: number;
  scrollTop: number;
  /** « Stuck » au moment du stash : l'utilisateur était collé en bas —
   *  la restauration réépingle (et guérit l'écart de croissance async). */
  atBottom: boolean;
  ts: number;
}

export class ChatView {
  private renderer!: EventRenderer;
  private eventsEl = $("events");
  private sentinel = $("scroll-sentinel");
  private selCtx = $("evctx");

  private openSeq = 0;
  private convCache = new Map<string, ConvCache>();
  // Queue brute des derniers events par session — alimentée par le rendu
  // live ET par le prefetch d'arrière-plan (sessions jamais visitées
  // comprises, #419) ; voir tail-cache.ts.
  private tails = new TailCache();
  private prefetch = new SessionPrefetch(this.tails, () => this.prefetchBusy());
  private minRendered = Number.MAX_SAFE_INTEGER;
  private maxRendered = 0;
  /** Curseur de reprise incrémentale (#562) — par conversation affichée
   *  (swapé avec ConvCache comme renderedSeqs) : `rxTop` = plus haut seq
   *  observé via appendEvent (rendu, tamponné, coalescé — tout chemin) ;
   *  `rxHoles` = seqs dont le contenu n'est PAS reçu mais reste
   *  récupérable : marqueur `refetch` (push >256 Kio remplacé) — le
   *  curseur reste borné sous eux jusqu'à ce qu'une page events les
   *  livre. `rxSkipBound` = borne du trou `skipped` d'un replay borné
   *  sur reprise : soldée par recoverReplay (le skipped devient de
   *  l'historique paginable). PAS de détection de sauts de seq : la
   *  continuité n'est pas un invariant (replay coalescé, compaction du
   *  journal) — un « trou » ainsi détecté pourrait ne jamais se combler
   *  et gelerait le curseur. after_seq à la réouverture = rxCursor(),
   *  pas le dernier seq rendu : les tool_call_update et les events
   *  tamponnés ne laissent aucune trace dans data-seq — s'en servir
   *  rejouerait inutilement une queue d'events déjà reçus. */
  private rxTop = 0;
  private rxHoles = new Set<number>();
  private rxSkipBound = 0;
  private renderedCount = 0;
  // Seqs des events présents dans le DOM — dédup anti re-rendu (voir
  // appendEvent) ; swapé avec ConvCache comme le reste de l'état de vue.
  private renderedSeqs = new Set<number>();
  private loadingPage = false;
  private hasMoreHistory = true;
  // Vue ancrée : le sticky-bottom est inerte (navigation explicite de
  // l'utilisateur, events live tamponnés) — ⇥ ramène au présent et
  // réarme le stick via scrollBottom.
  private hasMoreNewer = false;
  private pendingLive: AcEvent[] = [];
  /** Events live en attente de rendu — flushés groupés sur le prochain
   *  rAF : une rafale de stream (tool_call_update, agent_text) ne doit
   *  pas monopoliser le main thread entre deux frappes du composer. */
  private liveQueue: AcEvent[] = [];
  private liveRaf = 0;
  /** Batch du flushLive en cours : position lue une fois par frame
   *  (stick/scrollBottom par event = un layout synchrone chacun),
   *  comptage des bulles ajoutées pour le badge « nouveaux ». */
  private liveBatch: { near: boolean; appended: number } | null = null;
  /** « Stuck » — l'utilisateur est collé en bas et veut y rester
   *  (comportement chat/Slack). Posé quand le scroll atteint le bas,
   *  levé dès que la position affichée n'est plus en bas (scroll
   *  volontaire vers le haut, saut de recherche, pagination). C'est un
   *  FLAG et non un nearBottom() réévalué : une croissance async du
   *  contenu (image lazy, <details> ouvert, highlight différé) après le
   *  dernier append ne doit pas décoller le suivi — le ResizeObserver
   *  réépingle tant que le flag tient. */
  private stickBottom = true;
  /** Enfants de #events suivis par le ResizeObserver du sticky-bottom
   *  (un RO sur le scrollport ne tire pas sur scrollHeight). Synchronisé
   *  par MutationObserver — aucune liste manuelle à tenir à jour. */
  private stickObserved = new Set<Element>();
  private stickRO: ResizeObserver | null = null;
  private jumpSeq = 0; // invalidation des sauts de recherche en vol
  private loadSeq = 0; // propriété du load en cours : un finally périmé ne doit pas libérer le flag d'un load plus récent
  /** open() en vol : les events live sont tamponnés (pendingLive) —
   *  intercalés entre la page rechargée et le replay du subscribe, ils
   *  casseraient l'ordre affiché et se dupliqueraient (le replay démon
   *  les renvoie). */
  private opening = false;
  /** Récupération de rejeu en vol (recoverReplay) : les pushes live
   *  tamponnés ne remplissent pas tails — une récupération abandonnée
   *  (navigation, clear) laisserait une queue trouée. Reset par
   *  clearConv comme le reste de l'état de vue. */
  private replayRecovering = false;
  private unseenBelow = 0;
  private convLoadingEl: HTMLElement | null = null;
  /** Indicateur « chargement de l'historique… » — un seul élément
   *  repositionné : en BAS du fil pendant le remplissage de fenêtre à
   *  l'ouverture derrière une queue préfetchée (#419), en TÊTE du fil
   *  pendant la pagination scroll-up (#503). Sans .ev : hors comptage
   *  rendu/trim, et jamais confondu avec un event par les requêtes
   *  « premier .ev » (minRendered…). */
  private histLoadingEl: HTMLElement | null = null;
  /** Marqueur « début de l'historique » en tête du fil — posé quand la
   *  tête du journal est atteinte (plus rien à paginer, #503). Vit dans
   *  le fragment stashé comme le reste du contenu, retiré par clearConv. */
  private histEndEl: HTMLElement | null = null;
  /** Hôtes en cours d'auto-connexion (écran vide "connexion à…"). */
  private connectingHosts: string[] = [];
  /** Callback stable pour ensureCosts — dédupliqué côté modelcosts. */
  private readonly costsReady = () => this.updateHeader();
  /** Tick 1 s de la durée « compacting » affichée dans le badge —
   *  armé tant que la session courante est en compact, sinon null. */
  private compactTick: number | undefined;
  private retryTick: number | undefined;
  /** Vue figée « session supprimée » (markGone) : sans session mais
   *  avec fil + marqueur — l'en-tête NE doit PAS se masquer comme sur
   *  l'accueil vide (revue PR #561). Soldé par clearConv. */
  private goneFrozen = false;
  /** Télémétrie #554 — fenêtre du replay `subscribe` : plafond =
   *  last_seq annoncé par la réponse, plancher = afterSeq ; les events
   *  live reçus dans (floor, ceil] sont le rattrapage — comptés en
   *  nombre et en octets estimés pour la ligne d'ouverture. */
  private replayCeil = 0;
  private replayFloor = 0;
  /** La fenêtre est adossée à `replay_to` exact (démon ≥ #619) : seule
   *  alors un history_replayed live dans (floor, ceil] est sûr d'avoir
   *  été rejoué. Sans replay_to (démon post-#346 pré-#619), last_seq
   *  est relu après read_tail — un refill journalisé pendant la lecture
   *  a un seq ≤ last_seq sans être dans le backlog : il doit rester un
   *  vrai refill (open forcé), comme avant cette PR. */
  private replayExact = false;
  /** Preuve côté client pour les démons sans replay_to : les
   *  `replay_events` premiers pushes live après le subscribe SONT le
   *  backlog (le démon l'envoie avant de passer en live). Un
   *  history_replayed dans ce budget est journalisé/rejoué ; au-delà,
   *  c'est un vrai refill — la course read_tail est couverte sans
   *  attendre replay_to. */
  private replayBudget = 0;
  /** La réponse subscribe a annoncé `replay_events` : le nombre exact
   *  de pushes du backlog est connu → inBacklog fait foi pour distinguer
   *  backlog et live postérieur dans la fenêtre (démon sans replay_to).
   *  Faux sur démons pré-#346 (aucun champ de mesure) : la fenêtre seq
   *  seule ne peut rien prouver → classification legacy conservative
   *  (replayEv = fenêtre, history_replayed = refill). */
  private replayCounted = false;
  private replayFirstNoted = false;
  /** Ouverture à froid soldée par le replay subscribe jusqu'à la tête
   *  du journal (after=0, skipped=0) : le marqueur « début » est posé
   *  quand le drain atteint le plafond — pas avant, le fil peut être
   *  encore en file rAF. */
  private replayHeadPending = false;
  private replayAnn = 0;
  private replayRxN = 0;
  private replayRxBytes = 0;
  private replayDoneSent = false;
  /** Fenêtre armée : la réponse subscribe est arrivée — les events
   *  live suivants sont comptés directement à appendEvent. */
  private replayArmed = false;
  /** Drain du replay `subscribe` en cours (#565) : armé par la réponse
   *  (plafond > plancher), soldé au premier event ≥ plafond ou après
   *  REPLAY_DRAIN_MAX_MS — alimente la suspension du prefetch pour que
   *  le lien serve d'abord la session visible. Indépendant de la
   *  télémétrie (replayDoneSent n'existe que si elle est ON). */
  private replayDraining = false;
  private replayDrainAt = 0;
  /** Plus haut seq poussé depuis l'émission du subscribe COURANT —
   *  highwater propre à l'open (#565 revue) : rxTop seul ne suffit pas,
   *  il survit aux réouvertures et ses trous rxHoles le rendent non
   *  contigu — un rxTop ≥ ceil peut masquer un replay à retélécharger
   *  (force reload, trou refetch comblé par after_seq). Réinitialisé à
   *  chaque openInner, soldé à la réponse subscribe. */
  private subRxTop = 0;
  /** Events live reçus pendant l'open AVANT l'armement — course Tauri :
   *  la pompe subscribe émet le replay avant que la réponse invoke ne
   *  resolve. Réconciliés une fois à l'arm (seq ∈ (afterSeq, ceil]). */
  private openPendingRx: AcEvent[] = [];
  /** Un marqueur `refetch` (push géant remplacé par la pompe Tauri) a
   *  demandé la prochaine ouverture DE CETTE SESSION : elle saute tail
   *  ET replay subscribe — le replay renverrait le même push géant que
   *  la pompe remplace à nouveau. La fenêtre est relue par pages
   *  `events`, qui rendent l'event entier. Par session : un open
   *  concurrent d'une autre session ne doit pas le consommer. */
  private eventsWindowFor: string | null = null;
  /** Prochaine ouverture DE CETTE SESSION : sauter la queue tail —
   *  le refill journal-only l'a empoisonnée de trous et les events
   *  post-marqueur du flush la repeuplent partiellement (contiguë mais
   *  incomplète) avant que l'open ne la lise. Consommé par openInner. */
  private skipTailFor: string | null = null;

  private deps = {
    /** Marque la ligne de session active dans la sidebar. */
    setActiveRow: (_id: string) => {},
    /** Rafraîchit la sidebar. */
    refresh: (): Promise<void> => Promise.resolve(),
    /** Barre de file (prompts en attente) — rafraîchie par updateHeader. */
    refreshQueue: () => {},
    /** Bouton d'envoi alternatif (steer ↔ file selon la préférence) —
     *  icône + visibilité resynchronisés par updateHeader. */
    syncAltBtn: () => {},
    /** Barre de session mobile (S1) — resynchronisée à la fin de
     *  updateHeader + setChatTitle (no-op hors Android). */
    afterHeader: () => {},
    /** Bouton « premier post » affiché seulement si le démon de la conn
     *  connaît first_post. */
    firstPostCapable: (_conn: string) => false,
    /** Bouton « épinglés » + actions pin sur les messages — même gate
     *  capability (daemon_status.pinned). */
    pinCapable: (_conn: string) => false,
    /** Marque l'état épinglé d'un nœud rendu (feature pins). */
    pinsMark: (_el: HTMLElement) => {},
    /** Bouton « étapes » affiché seulement si le démon de la conn
     *  connaît session_set_steps (daemon_status.steps). */
    stepsCapable: (_conn: string) => false,
    /** L'arbre fichiers suit le workspace de la session ouverte. */
    onSessionOpened: () => {},
    /** Navigation UTILISATEUR vers une session (open(nav=true)) —
     *  tiré au DÉBUT de open(), avant tout chargement : les vues plein
     *  #chat (Dépôts/Backlog) doivent céder immédiatement, pas après un
     *  session_info qui peut échouer. Les réouvertes techniques
     *  (reopenIfConn, rechargements) passent nav=false et n'y passent
     *  pas — consulter Dépôts pendant une reconnexion ne doit pas
     *  éjecter l'utilisateur. */
    onSessionNav: () => {},
    /** Session affichée changée ou disparue (suppression, conn coupée,
     *  journal vidé) — la recherche ferme, ses résultats sont d'un
     *  autre journal. */
    onSessionChanged: () => {},
    /** Session affichée disparue pour de bon (markGone — toutes
     *  origines confondues) : purge de son état volatil (brouillon du
     *  composer, pièces garées). */
    onSessionGone: (_id: string) => {},
    /** Nb de connexions connues — pour l'écran d'accueil (injecté). */
    connCount: (): number => 0,
    /** Aucune conn bound, ou toutes hors ligne/déconnectées → la vue
     *  connexion devient l'écran d'accueil (empty-state + CTA derrière). */
    connsDownOrNone: (): boolean => true,
    /** Demande à la vue connexion de s'auto-ouvrir en accueil (respecte
     *  son flag « repoussée par l'utilisateur »). */
    connHome: () => {},
    /** ⌨ affiché seulement si le démon de la conn connaît term_open. */
    termCapable: (_conn: string) => false,
    /** Bouton refresh mode/modèle — capability `agent_caps` du démon
     *  (champ `caps` de list_agents + RPC refresh_agent_caps). */
    capsCapable: (_conn: string) => false,
    /** Bouton « Ré-authentifier » — capability `auth_agents` du
     *  démon (RPC auth_agent_* — auth guidée, item #402). */
    authCapable: (_conn: string) => false,
    /** Fenêtre initiale par replay `subscribe` — capability
     *  `subscribe_replay` du démon (daemon_status) : son replay est
     *  borné en octets ET annonce ses champs de mesure. Sans elle, un
     *  subscribe(after_seq=fenêtre) sur un démon plus vieux recevrait
     *  un replay non borné avant même que la réponse ne puisse
     *  constater l'incapacité → la fenêtre reste sur les pages events. */
    replayCapable: (_conn: string) => false,
    /** agent_text live réellement rendu en queue (ni trou comblé ni
     *  replay) → candidat à la lecture auto TTS (#138). */
    onAgentText: (_ev: AcEvent) => {},
    /** Une étape de tâche est « in_progress » (skill ac-steps) : le
     *  badge d'état « au repos » d'une session idle serait contradictoire
     *  — on affiche « étape en cours » à la place (revue galerie m-3). */
    stepsActive: (): boolean => false,
    /** « Ouvrir » du menu .flink : même action que le clic gauche —
     *  viewer/panneau fichiers (jamais file:// local : le chemin vit
     *  côté démon). */
    openFile: (_path: string) => {},
    /** « Télécharger » du menu .flink : pipeline de l'explorateur
     *  (download_path borné workspace, progression, zip dossier,
     *  MediaStore Android / /download web / save dialog desktop). */
    downloadFile: (_path: string) => {},
  };

  bind(renderer: EventRenderer, d: Partial<typeof this.deps>) {
    this.renderer = renderer;
    Object.assign(this.deps, d);
  }

  /** Grande gemme centrée dans la zone de discussion pendant le chargement. */
  private showConvLoading(v: boolean) {
    if (!this.convLoadingEl) {
      this.convLoadingEl = document.createElement("div");
      this.convLoadingEl.id = "conv-loading";
      this.convLoadingEl.innerHTML =
        `<span class="load-gem" data-lint-ok>${gemSVG("agent")}</span>` +
        `<span class="cl-ico" hidden>${icon("warn")}</span>` +
        `<span class="cl-txt">${esc(t("loading"))}</span>` +
        `<button class="cl-retry" hidden>${esc(t("retry"))}</button>`;
    }
    if (v) {
      // Mode chargement : gemme visible, état d'erreur masqué.
      this.convLoadingEl.querySelector(".load-gem")!.removeAttribute("hidden");
      this.convLoadingEl.querySelector(".cl-ico")!.setAttribute("hidden", "");
      const txt = this.convLoadingEl.querySelector(".cl-txt")!;
      txt.textContent = t("loading");
      this.convLoadingEl.querySelector(".cl-retry")!.setAttribute("hidden", "");
      this.eventsEl.appendChild(this.convLoadingEl);
    } else {
      this.convLoadingEl.remove();
    }
  }

  /** Élément « chargement de l'historique… » — créé à la demande,
   *  repositionné par showHistLoading (bas) / showTopHistLoading (tête). */
  private histLoading(): HTMLElement {
    if (!this.histLoadingEl) {
      this.histLoadingEl = document.createElement("div");
      this.histLoadingEl.className = "sysline hist-loading";
      this.histLoadingEl.innerHTML = `${icon("loader")} ${esc(t("history_loading"))}`;
    }
    return this.histLoadingEl;
  }

  /** Ligne « chargement de l'historique… » en BAS du fil, visible tant
   *  qu'une fenêtre d'historique se complète derrière une queue déjà
   *  rendue (prefetch #419). */
  private showHistLoading(v: boolean) {
    // appendChild repositionne aussi un élément connecté ailleurs (ex.
    // tête du fil) — la garantie « en bas » ne dépend pas de l'état.
    if (v) this.eventsEl.appendChild(this.histLoading());
    else this.histLoadingEl?.remove();
  }

  /** Vrai si `el` est entièrement au-dessus du scrollport — même test
   *  que dropRendered : la compensation ne s'applique qu'alors. */
  private aboveViewport(el: Element) {
    return el.getBoundingClientRect().bottom < this.eventsEl.getBoundingClientRect().top;
  }

  /** Même indicateur en TÊTE du fil — là où la pagination scroll-up fait
   *  apparaître le contenu et où se trouve le regard (#503). PAS de
   *  compensation à l'insertion dans le cas courant : la sentinelle
   *  n'est visible qu'en tout début de scrollport, donc compenser
   *  pousserait l'indicateur hors du viewport — le léger décalage vers
   *  le bas EST le feedback. On ne compense que s'il était déjà au-dessus
   *  du viewport ; symétriquement au retrait. */
  private showTopHistLoading(v: boolean) {
    const el = this.histLoading();
    if (v) {
      if (el.isConnected && el.previousElementSibling === this.sentinel) return;
      const sh = this.eventsEl.scrollHeight;
      this.eventsEl.insertBefore(el, this.sentinel.nextSibling);
      if (this.aboveViewport(el)) {
        this.eventsEl.scrollTop += this.eventsEl.scrollHeight - sh;
      }
    } else {
      if (!el.isConnected) return;
      const above = this.aboveViewport(el);
      const sh = this.eventsEl.scrollHeight;
      el.remove();
      if (above) this.eventsEl.scrollTop -= sh - this.eventsEl.scrollHeight;
    }
  }

  /** Marqueur « début de l'historique » en tête du fil : l'utilisateur
   *  qui remonte sait qu'il n'y a plus rien à charger (#503). Posé une
   *  fois ; compensation seulement s'il atterrit au-dessus du viewport
   *  (scroll lointain) — visible en tête sinon. */
  private showHistEnd() {
    // Le marqueur vit dans le fragment stashé : après une restauration il
    // peut être dans le DOM sans que histEndEl le référence (singleton
    // écrasé par une autre conversation) — le DOM fait foi.
    const existing =
      this.histEndEl?.isConnected
        ? this.histEndEl
        : this.eventsEl.querySelector<HTMLElement>(".sysline.hist-end");
    if (existing || !this.eventsEl.querySelector(".ev")) {
      if (existing) this.histEndEl = existing;
      return;
    }
    const d = document.createElement("div");
    d.className = "sysline hist-end";
    d.innerHTML = `${icon("dot")} ${esc(t("history_end"))}`;
    const anchor =
      Array.from(this.eventsEl.children).find(
        (n) => n !== this.sentinel && n !== this.histLoadingEl,
      ) ?? null;
    const sh = this.eventsEl.scrollHeight;
    this.eventsEl.insertBefore(d, anchor);
    if (this.aboveViewport(d)) {
      this.eventsEl.scrollTop += this.eventsEl.scrollHeight - sh;
    }
    this.histEndEl = d;
  }

  /** Échec de chargement sans cache : message centré + bouton Réessayer. */
  private showConvError(msg: string) {
    this.showConvLoading(true);
    const el = this.convLoadingEl!;
    el.querySelector(".load-gem")!.setAttribute("hidden", "");
    el.querySelector(".cl-ico")!.removeAttribute("hidden");
    el.querySelector(".cl-txt")!.textContent = `${t("conv_load_fail")} — ${msg}`;
    const retry = el.querySelector<HTMLButtonElement>(".cl-retry")!;
    retry.removeAttribute("hidden");
    retry.onclick = () => {
      const id = app.current?.id;
      if (id) void this.open(id, true, "", true);
    };
  }

  /** Écran d'accueil dans #events : aucune session affichée → gemme +
   *  contexte (connexion en cours / aucun serveur / aucune session) et
   *  l'action qui débloque (Connecter / Nouvel agent). Re-rendu par
   *  sidebar.refresh() et les transitions de connexion. */
  updateEmptyState() {
    const el = $("empty-state");
    const hasConv =
      !!app.current || this.eventsEl.querySelector(".ev") != null;
    if (hasConv || this.convLoadingEl?.isConnected) {
      el.hidden = true;
      return;
    }
    const nConns = this.deps.connCount();
    const nSess = app.lastSessions.length;
    const h = $("empty-h");
    const txt = $("empty-txt");
    const cta = $("empty-cta") as HTMLButtonElement;
    el.classList.remove("spin");
    cta.hidden = true;
    if (this.connectingHosts.length) {
      el.hidden = false;
      el.classList.add("spin");
      h.textContent = t("empty_connecting", { host: this.connectingHosts.join(", ") });
      txt.textContent = "";
    } else if (!nConns || this.deps.connsDownOrNone()) {
      // Aucune conn joignable (rien de bound ou toutes down/gone) → la vue
      // connexion est l'écran d'accueil (mono-connexion) : elle s'auto-ouvre
      // si l'utilisateur ne l'a pas repoussée ; l'empty-state derrière
      // garde le rappel + le CTA.
      this.deps.connHome();
      el.hidden = false;
      h.textContent = t("empty_h");
      txt.textContent = nConns ? t("empty_conn_down") : t("empty_no_conn");
      cta.hidden = false;
      cta.textContent = nConns ? t("open_conns") : t("new_conn");
      cta.onclick = () => {
        nav.closeDrawer();
        $("btn-connect").click();
      };
    } else if (!nSess) {
      el.hidden = false;
      h.textContent = t("empty_h");
      txt.textContent = t("empty_no_sess");
      cta.hidden = false;
      cta.textContent = t("new_session");
      cta.onclick = () => {
        nav.closeDrawer();
        $("btn-new-session").click();
      };
    } else {
      // Des sessions existent mais aucune n'est ouverte : le centre vide
      // n'est pas une impasse — proposer d'ouvrir la plus urgente
      // (action requise) ou la première de la liste (revue m-7).
      el.hidden = false;
      h.textContent = t("empty_pick_h");
      txt.textContent = t("empty_pick_txt");
      const pick =
        app.lastSessions.find((s) => sessionNeedsAction(s.state, s.last_error)) ??
        app.lastSessions[0];
      if (pick) {
        cta.hidden = false;
        cta.textContent = t("empty_open", { title: sessionDisplayTitle(pick) });
        const pid = pick.id;
        const pconn = pick.conn ?? "";
        cta.onclick = () => {
          nav.closeDrawer();
          void this.open(pid, false, pconn, true);
        };
      } else {
        cta.hidden = true;
      }
    }
  }

  /** Auto-connexion au boot : les hôtes en cours apparaissent sur l'écran
   *  vide ; [] = terminé (retour à l'état calculé). */
  setConnecting(hosts: string[]) {
    this.connectingHosts = hosts;
    this.updateEmptyState();
  }

  /** Éléments décoratifs conservés au vidage/stash (sentinelle + accueil). */
  private isDecor(n: Element) {
    return n === this.sentinel || n.id === "empty-state";
  }

  /** Vide la zone (sentinelle + empty-state conservés) et réinitialise
   *  l'état de rendu. */
  clearConv() {
    this.goneFrozen = false;
    for (const n of [...this.eventsEl.children]) {
      if (!this.isDecor(n)) n.remove();
    }
    this.renderer.toolBlocks = new Map();
    this.renderer.toolBoundarySeq = 0;
    this.renderer.setToolSuspended(false);
    this.renderer.pendingToolUpdates = new Map();
    this.renderer.answered = new Set();
    this.renderer.pending = new Set();
    this.renderer.toolWait = new Map();
    this.renderer.permCall = new Map();
    this.renderer.lastText = null;
    this.renderer.userMsgs = 0;
    this.renderer.headSeen = false;
    this.renderer.sysRun = null;
    this.renderedSeqs = new Set();
    this.minRendered = Number.MAX_SAFE_INTEGER;
    this.maxRendered = 0;
    // PAS de reset rxTop/rxHoles ici : le curseur de reprise est un
    // état de CYCLE DE JOURNAL, pas de vue — il doit survivre aux
    // rechargements same-cycle (clearConv) pour ne pas perdre la
    // trace d'un trou refetch ou d'events reçus-puis-jetés. Reset
    // explicite via resetRx() : changement de conversation
    // (openInner), reset de journal (convCleared, journalReset).
    this.renderedCount = 0;
    this.hasMoreHistory = true;
    this.hasMoreNewer = false;
    this.pendingLive = [];
    this.replayRecovering = false;
    // Events live pas encore rendus : ils appartiennent à la conversation
    // quittée — les rendre dans la nouvelle vue serait un trou de seq.
    this.liveQueue = [];
    if (this.liveRaf) {
      cancelAnimationFrame(this.liveRaf);
      this.liveRaf = 0;
    }
    this.loadingPage = false;
    this.unseenBelow = 0;
    this.stickBottom = true; // conversation neuve → collée en bas
    this.jumpSeq++; // un saut de recherche en vol ne doit plus réinjecter sa fenêtre
    $("btn-bottom").hidden = true;
  }

  /** Détache la conversation affichée dans le cache (session quittée). */
  private stashConv(id: string, conn: string) {
    // Events live en file rAF : les rendre AVANT le détachement, tant que
    // app.current pointe encore sur cette session — sinon le rAF
    // partirait sous la session suivante et y injecterait des events
    // étrangers (pendingLive/renderedSeqs de la mauvaise conv).
    // opening=true ici → appendEventNow les range dans pendingLive,
    // qui est justement stashé/restauré avec le fragment.
    this.flushLive();
    const frag = document.createDocumentFragment();
    let lastSeq = 0;
    let n0 = 0;
    // Le flag « stuck » est stashé, pas un nearBottom() instantané :
    // une croissance async post-append peut laisser un écart > 120 px
    // sans que l'utilisateur ait rien demandé — il reste collé en bas.
    const atBottom = this.stickBottom;
    const scroll = this.eventsEl.scrollTop; // lu avant détachement (clamp après)
    for (const n of [...this.eventsEl.children]) {
      if (this.isDecor(n) || n === this.convLoadingEl || n === this.histLoadingEl) continue;
      const s = Number((n as HTMLElement).dataset.seq ?? 0);
      if (s > lastSeq) lastSeq = s;
      frag.appendChild(n);
      n0++;
    }
    if (!n0) return; // rien d'affiché → rien à garder
    this.convCache.delete(id); // re-set = touche LRU
    this.convCache.set(id, {
      conn,
      nativeId: app.current?.native_session_id ?? undefined,
      frag,
      toolBlocks: this.renderer.toolBlocks,
      toolBoundarySeq: this.renderer.toolBoundarySeq,
      pendingToolUpdates: this.renderer.pendingToolUpdates,
      answered: this.renderer.answered,
      pending: this.renderer.pending,
      toolWait: this.renderer.toolWait,
      permCall: this.renderer.permCall,
      lastText: this.renderer.lastText,
      userMsgs: this.renderer.userMsgs,
      headSeen: this.renderer.headSeen,
      sysRun: this.renderer.sysRun,
      renderedSeqs: this.renderedSeqs,
      minRendered: this.minRendered,
      renderedCount: this.renderedCount,
      hasMoreHistory: this.hasMoreHistory,
      hasMoreNewer: this.hasMoreNewer,
      pendingLive: this.pendingLive,
      unseenBelow: this.unseenBelow,
      lastSeq,
      rxTop: this.rxTop,
      rxHoles: [...this.rxHoles],
      rxSkipBound: this.rxSkipBound,
      scrollTop: scroll,
      atBottom,
      ts: Date.now(),
    });
    while (this.convCache.size > CACHE_MAX) {
      this.convCache.delete(this.convCache.keys().next().value!);
    }
  }

  /** Entrée de cache exploitable (connexion identique + pas expirée).
   *  Consommée au hit : le fragment est transféré au DOM par restoreConv —
   *  laisser l'entrée dans la map laisserait un fragment vide réutilisable. */
  private cachedConv(id: string, conn: string): ConvCache | undefined {
    const c = this.convCache.get(id);
    if (!c) return;
    this.convCache.delete(id);
    if (c.conn !== conn || Date.now() - c.ts > CACHE_TTL) return;
    return c;
  }

  /** Réinstalle une conversation cachée : contenu + position de scroll. */
  private restoreConv(c: ConvCache) {
    // Pas de clearConv sur ce chemin : le flag de récupération est
    // remis ici comme dans clearConv — une récupération périmée ne doit
    // pas bloquer les pushes de la vue restaurée.
    this.replayRecovering = false;
    for (const n of [...this.eventsEl.children]) {
      if (!this.isDecor(n)) n.remove();
    }
    this.eventsEl.appendChild(c.frag);
    this.renderer.toolBlocks = c.toolBlocks;
    this.renderer.toolBoundarySeq = c.toolBoundarySeq;
    this.renderer.toolWait = c.toolWait;
    this.renderer.permCall = c.permCall;
    // Vue ancrée restaurée : la fenêtre peut ignorer la frontière de
    // cycle — tool-active reste suspendu jusqu'au retour au présent.
    this.renderer.setToolSuspended(c.hasMoreNewer);
    // Le fragment peut porter des tool-active posés quand la session
    // était vivante : resynchroniser tout de suite sur l'app.alive
    // déduit de listMeta — session_info (plus tard, ou en échec)
    // refera la passe sur l'état réel.
    this.renderer.syncToolActivity();
    this.renderer.pendingToolUpdates = c.pendingToolUpdates;
    this.renderer.answered = c.answered;
    this.renderer.pending = c.pending;
    this.renderer.lastText = c.lastText;
    this.renderer.userMsgs = c.userMsgs;
    this.renderer.headSeen = c.headSeen;
    this.renderer.sysRun = c.sysRun;
    this.renderedSeqs = c.renderedSeqs;
    this.minRendered = c.minRendered;
    this.maxRendered = c.lastSeq; // dernier seq rendu = borne haute du cache
    this.rxTop = c.rxTop;
    this.rxHoles = new Set(c.rxHoles);
    this.rxSkipBound = c.rxSkipBound;
    this.renderedCount = c.renderedCount;
    this.hasMoreHistory = c.hasMoreHistory;
    this.hasMoreNewer = c.hasMoreNewer;
    this.pendingLive = c.pendingLive;
    this.loadingPage = false;
    this.unseenBelow = c.unseenBelow;
    this.stickBottom = c.atBottom;
    if (c.atBottom) this.scrollBottom();
    else this.eventsEl.scrollTop = c.scrollTop;
    this.updateBottomBtn();
  }

  /** Oublie la conversation cachée d'une session (suppression, journal
   *  vidé). */
  dropConv(id: string) {
    this.convCache.delete(id);
    this.tails.delete(id);
  }

  /** Purge les conversations cachées des sessions d'une connexion. */
  dropConvsForConn(conn: string) {
    for (const [k, c] of this.convCache) if (c.conn === conn) this.convCache.delete(k);
    this.tails.deleteConn(conn);
  }

  /** La session affichée vivait sur `conn` (supprimée) → zone vidée. */
  closeIfConn(conn: string) {
    if (app.current && (app.current.conn ?? "default") === conn) {
      app.current = null;
      this.clearConv();
      this.deps.onSessionChanged();
      this.updateEmptyState();
      // La barre de session mobile lit app.current via afterHeader —
      // sans ce hook, m-in-session resterait posé sur une vue vide.
      // updateHeader masque aussi le squelette d'en-tête « — » (m-7)
      // sur ce chemin de fermeture, pas seulement open/markGone.
      this.updateHeader();
      this.deps.afterHeader();
    }
  }

  /** Réouvre la session affichée si elle vivait sur `conn` (reconnexion). */
  reopenIfConn(conn: string) {
    if (app.current && (app.current.conn ?? "default") === conn) {
      void this.open(app.current.id);
    }
  }

  async open(id: string, force = false, conn = "", nav = false) {
    // Sortie de vue immédiate pour les ouvertures demandées par
    // l'utilisateur — avant le chargement : si session_info échoue,
    // l'écran d'erreur n'est pas masqué derrière un panneau plein #chat.
    if (nav) this.deps.onSessionNav();
    // Ouverture dans l'app = notifs done/error vues : les retirer du
    // shade OS (équivalent du clic autoCancel, sans le clic — #184).
    // Point d'entrée unique : sidebar, backlog, map, lien peer et clic
    // notif convergent tous ici.
    notifications.sessionOpened(id);
    const seq = ++this.openSeq;
    // Les events live arrivant pendant le chargement (le sub précédent
    // tourne encore jusqu'au subscribe) sont tamponnés : intercalés entre
    // la page rechargée et le replay, ils casseraient l'ordre — et le
    // replay démon les renverrait une seconde fois.
    this.opening = true;
    try {
      await this.openInner(id, force, conn, seq);
    } finally {
      // Seul le dernier open vide le tampon — un open périmé laisse la
      // file (et le flag) à celui qui lui a succédé. Vue ancrée : les
      // tamponnés restent en attente, la sortie d'ancre les déversera.
      if (seq === this.openSeq) {
        this.opening = false;
        if (!this.hasMoreNewer) this.flushPendingLive();
      }
    }
  }

  private async openInner(id: string, force: boolean, conn: string, seq: number) {
    const stale = () => seq !== this.openSeq; // un open plus récent a pris le relais
    // Télémétrie #554 : début de la timeline d'ouverture — la ligne
    // « telemetry open » est soldée à la fin du subscribe/replay.
    probeOpen("start", { sid: id });
    // Fenêtre de comptage du replay réinitialisée à chaque open — une
    // continuation périmée ne doit ni sonder ni compter pour la
    // timeline de la suivante (openRec et ces champs sont partagés).
    this.replayAnn = 0;
    this.replayArmed = false;
    this.replayDraining = false;
    this.replayDrainAt = 0;
    this.replayCeil = 0;
    this.replayFloor = 0;
    this.replayExact = false;
    this.replayBudget = 0;
    this.replayCounted = false;
    this.replayFirstNoted = false;
    this.replayHeadPending = false;
    this.openPendingRx = [];
    this.subRxTop = 0;
    const prevId = app.current?.id;
    const prevConn = app.current?.conn ?? "default";
    // La meta démon ne porte pas sa conn (notion client) — la reprendre de
    // la liste (stampée par le merge) pour router session_info sur le bon
    // serveur ; "" → connexion par défaut.
    const listMeta = app.lastSessions.find((s) => s.id === id);
    const connHint = listMeta?.conn ?? conn;

    // Feedback immédiat : la ligne cliquée passe active tout de suite.
    this.deps.setActiveRow(id);
    // La session quittée garde son DOM en mémoire (réaffichage instantané).
    // Même chose à la réouverture de la session affichée (reconnexion,
    // re-clic, refresh) : le DOM vivant est stashé puis restauré comme un
    // cache — pas de vidage visible, le subscribe rejoue juste le trou.
    if (app.current) {
      this.stashConv(
        app.current.id,
        app.current.id === id ? connHint || "default" : app.current.conn || "default",
      );
    }
    if (force) this.convCache.delete(id);

    // Bascule immédiate sur la meta connue de la liste — titre + header
    // changent sans attendre session_info (qui la rafraîchit ensuite).
    // Pas de meta → current = null d'emblée : sans ça les pushes de
    // l'ancienne session (sub encore vivante) s'injecteraient dans la zone
    // de la nouvelle pendant le chargement.
    app.current = listMeta ? { ...listMeta } : null;
    // Changement de conversation ou de connexion : le curseur de
    // reprise du couple (prevId, prevConn) ne vaut plus — il a été
    // stashé avec sa conv ; la nouvelle repart de zéro (restoreConv
    // réinstalle le sien le cas échéant).
    if (prevId !== id || prevConn !== (connHint || "default")) this.resetRx();
    app.alive = !!app.current && !app.current.offline &&
      app.current.state !== "dead" && app.current.state !== "interrupted" &&
      app.current.state !== "asleep" && app.current.state !== "wait-asleep";
    // Session affichée différente → la recherche se ferme : ses résultats
    // indexent le journal de l'ancienne session, pas celui de la nouvelle.
    if (app.current?.id !== prevId) this.deps.onSessionChanged();
    this.setChatTitle();
    this.updateHeader();
    // L'écran d'accueil disparaît dès qu'une session est ouverte.
    $("empty-state").hidden = true;

    // Cache frais → conversation réaffichée d'emblée ; sinon zone vidée +
    // grande gemme le temps du rechargement.
    const cached = this.cachedConv(id, connHint || "default");
    probeCache("conv", !!cached);
    if (cached) {
      this.restoreConv(cached);
    } else {
      this.clearConv();
      this.showConvLoading(true);
    }

    let lastErr: unknown = null;
    const info = await callBg<{
      meta: SessionMeta; pending: string[]; alive: boolean; last_seq: number;
    }>("session_info", { session: id, conn: connHint }).catch((e) => {
      lastErr = e;
      bgErr("session_info", e, connHint);
      return null;
    });
    if (stale()) return;
    if (!info) {
      // Échec : le cache restauré reste affiché ; sans rien à l'écran,
      // état d'erreur centré + bouton Réessayer (plutôt qu'une zone vide).
      if (cached) this.showConvLoading(false);
      else this.showConvError(String(lastErr));
      return;
    }
    app.alive = info.alive;
    // Télémétrie #554 : phase info soldée (la réponse fusionne déjà
    // les catalogues côté bridge/web) + verdict du cache catalogues
    // quand le démon le sert (`catalogs_cache` posé par la fusion).
    const catCache = (info as { catalogs_cache?: unknown }).catalogs_cache;
    probeOpen("info", {
      ...(telemetryActive() ? { rx: wireBytes(info) } : {}),
      ...(catCache === "hit" || catCache === "miss"
        ? { note: `cat=${catCache}` }
        : {}),
    });
    if (catCache === "hit" || catCache === "miss")
      probeCache("catalogs", catCache === "hit");
    // Le fragment restauré du cache peut porter des tool-active posés
    // quand la session était vivante — resynchroniser sur l'état réel.
    this.renderer.syncToolActivity();
    // listMeta absente → current était null pendant le chargement : la
    // session affichée ne devient celle-ci qu'ici — refire le
    // changement (brouillon du composer, recherche, chips garés).
    const shownId = app.current?.id;
    app.current = info.meta;
    if (!app.current.conn && connHint) app.current.conn = connHint;
    if (app.current.id !== shownId) this.deps.onSessionChanged();
    this.setChatTitle();
    this.updateHeader();

    // Auto-resume : agent mort (ex. restart démon) → reprise silencieuse
    // plutôt qu'un "interrupted" qui demande un clic. Sauf "asleep" :
    // consulter l'historique d'une session endormie ne doit pas réveiller
    // l'agent — le prochain envoi le fera (h_send → respawn côté démon).
    // Ni "starting" : le spawn est déjà en vol — un resume ici ne ferait
    // qu'attendre le spawn_lock derrière lui (sysline « reprise »
    // trompeuse pendant le boot normal).
    if (!app.alive && app.current.native_session_id &&
        app.current.state !== "asleep" && app.current.state !== "wait-asleep" &&
        app.current.state !== "starting") {
      const sys = document.createElement("div");
      sys.className = "sysline";
      sys.innerHTML = `${icon("loader")} ${esc(t("resume_wait"))}`;
      this.eventsEl.appendChild(sys);
      try {
        await callBg("resume_session", { session: id });
        if (stale()) { sys.remove(); return; }
        const info2 = await callBg<{ meta: SessionMeta; alive: boolean }>("session_info", {
          session: id,
        });
        if (stale()) { sys.remove(); return; }
        app.alive = info2.alive;
        // Pas de syncToolActivity ici : le respawn a tué les outils
        // « running » du journal — les animer serait une promesse
        // trompeuse (leurs events n'avaient pas de statut terminal).
        app.current = info2.meta;
        if (!app.current.conn && connHint) app.current.conn = connHint;
        // Le RPC ne signifie plus « agent reparti » mais « spawn armé »
        // (#575) : sur une longue session le session/load continue en
        // tâche de fond — « agent resumed » serait un mensonge. État
        // déjà idle → reprise effective ; sinon la bannière lifecycle
        // et les syslines du journal (« N events rejoués ») suivent la
        // progression, un échec arrive en event Error.
        sys.innerHTML = info2.meta.state === "idle"
          ? `${icon("check")} ${esc(t("resume_ok"))}`
          : `${icon("clock")} ${esc(t("resume_armed"))}`;
        this.updateHeader();
      } catch (e) {
        sys.innerHTML = `${icon("warn")} ${esc(`${t("resume_fail")} ${e}`)}`;
      }
    }

    // Journal réinitialisé depuis la prise du cache (/clear, /new,
    // rebind) : l'entrée contient un AUTRE cycle. Détection : l'id de
    // session native a changé (le respawn en recrée une) ou le seq
    // connu dépasse la fin du journal actuel. Sans ça l'ancien
    // contenu était restauré et le subscribe(afterSeq obsolète)
    // restait muet — le symptôme « /clear ne change rien ».
    const nativeId = info.meta.native_session_id ?? undefined;
    const staleCache = (e?: { nativeId?: string; lastSeq: number; rxTop?: number }) =>
      !!e && (e.nativeId !== nativeId ||
        Math.max(e.lastSeq, e.rxTop ?? 0) > info.last_seq);
    // Trou énorme entre le cache et le journal (session qui a tourné
    // fermée) : rejouer ce trou via subscribe saturerait le lien — le
    // démon borne déjà le rattrapage à REPLAY_WINDOW events, mais sans
    // ça la vue garderait un gap au milieu. On jette le rendu restauré
    // et on repart sur la dernière page : tout ce qui précède reste
    // atteignable par la pagination scroll-up (events/before_seq).
    // NB : cachedConv consomme l'entrée — la décision se prend sur
    // `cached`, pas sur un second appel qui ne peut rien retourner.
    let journalReset = staleCache(cached);
    // Le curseur de reprise (rxCursor) est ≥ lastSeq dès que des events
    // ont été reçus sans nœud propre (tool_call_update, tampons) — le
    // trou réel à rejouer est plus petit que last_seq → last_seq ne
    // doit pas faire rejeter un cache encore couvrable.
    const gap = cached != null && !journalReset &&
      info.last_seq - this.rxCursor() > REPLAY_WINDOW;
    if (gap || journalReset) {
      this.clearConv();
      // Reset de journal (nativeId changé ou seqs au-delà de la fin) :
      // nouveau cycle — le curseur de l'ancien sauterait le nouveau.
      // Le « gap » seul (même cycle) le conserve : tout ≤ curseur a
      // été reçu, le reload par pages ne fait que compléter la vue.
      if (journalReset) this.resetRx();
      this.showConvLoading(true);
    }
    const fresh = gap || journalReset ? undefined : cached;
    // Avec cache, le trou depuis lastSeq est rejoué par le subscribe ; sans
    // cache, on recharge la dernière page — un échec (journal absent/corrompu)
    // ne doit PAS tuer le subscribe ni la vue live derrière.
    // Curseur de reprise (#562) : plus haut seq reçu en continu — pas
    // le dernier seq rendu (data-seq), qui sous-estime tout ce qui
    // n'a pas de nœud propre (tool_call_update, coalescés, tampons).
    // Le subscribe ne rejoue que le trou réel ; un trou rxHoles non
    // comblé borne le curseur sous lui (event géant refetch).
    let afterSeq = fresh ? this.rxCursor() : 0;
    // Ouverture à froid sans cache ni queue tail : la première fenêtre
    // est demandée au replay `subscribe` (borné par le démon) au lieu de
    // N pages `events` séquentielles — le premier event visible arrive
    // après une seule réponse courte. Si le démon est trop vieux pour
    // rejouer (pas de `skipped`/`replay_*` dans la réponse), on retombe
    // sur le chargement par pages dans loadInitialWindow.
    let initialReplay = false;
    // Refetch d'un push géant (marqueur synthétique `refetch`) : la
    // fenêtre est relue par pages events — voir eventsWindowFor.
    const eventsWindow = this.eventsWindowFor === id;
    if (eventsWindow) this.eventsWindowFor = null;
    const skipTail = this.skipTailFor === id;
    if (skipTail) this.skipTailFor = null;
    if (!fresh) {
      let tail = (eventsWindow || skipTail) ? undefined : this.tails.get(id);
      const tailLastSeq = tail?.evs.length ? tail.evs[tail.evs.length - 1].seq : 0;
      const wantConn = (app.current?.conn ?? connHint) || "default";
      if (tail && tail.conn !== wantConn) {
        this.tails.delete(id);
        tail = undefined;
      }
      if (tail && staleCache({ nativeId: tail.nativeId, lastSeq: tailLastSeq })) {
        this.tails.delete(id);
        tail = undefined;
        journalReset = true;
        // Reset de journal détecté via la queue tail seule (cache
        // absent ou déjà traité) : le curseur de l'ancien cycle
        // sauterait le nouveau — même remise à zéro que le chemin
        // cache ci-dessus (idempotent si déjà appliquée).
        this.resetRx();
      }
      if (tail && tailLastSeq && info.last_seq - tailLastSeq <= REPLAY_WINDOW) {
        // Queue brute encore fraîche → réaffichage instantané ; le
        // subscribe rejoue le trou (borné) depuis le dernier seq connu.
        // Une queue née du prefetch n'a jamais été rendue : on complète
        // la fenêtre d'historique en arrière-plan derrière l'indicateur.
        const fillOlder = tail.prefetchOnly === true;
        const firstSeq = tail.evs[0]?.seq ?? 0;
        for (const ev of tail.evs) this.appendEvent(ev, false);
        // Le curseur borne after_seq : un trou refetch (marker dans la
        // queue, contenu jamais arrivé) ne doit pas être sauté — sinon
        // son contenu ne serait plus jamais redemandé. Sans trou,
        // rxCursor ≥ tailLastSeq → min() = tailLastSeq inchangé ;
        // curseur 0 (autre conv/conn) → queue seule fait foi.
        const rxCur = this.rxCursor();
        afterSeq = rxCur > 0 ? Math.min(tailLastSeq, rxCur) : tailLastSeq;
        probeCache("tail", true);
        probeOpen("tail", telemetryActive()
          ? { n: tail.evs.length, rx: wireBytes(tail.evs) }
          : {});
        this.showConvLoading(false);
        if (fillOlder && firstSeq) {
          this.showHistLoading(true);
          this.fillInitialBefore(id, firstSeq, wantConn, seq);
        }
        this.scrollBottom();
      } else if (eventsWindow) {
        // Refetch géant : afterSeq = fin du journal → le subscribe ne
        // rejoue que le trou apparu pendant l'open ; la fenêtre
        // d'historique est chargée par pages events après le subscribe
        // (loadInitialWindow), où l'event géant revient entier.
        afterSeq = info.last_seq;
        this.hasMoreHistory = true;
        probeCache("tail", false);
        probeOpen("pages", { n: 0, rx: 0, note: "mode=events-refetch" });
      } else if (this.deps.replayCapable(wantConn)) {
        // Fenêtre initiale = les INITIAL_PAGE derniers seqs : le replay
        // subscribe les borne déjà en events ET en octets (512 Kio), donc
        // une seule réponse streaming remplace la cascade events/before_seq.
        // L'antérieur reste paginé par scroll-up (events/before_seq).
        afterSeq = Math.max(0, info.last_seq - INITIAL_PAGE);
        initialReplay = true;
        // Conservateur jusqu'à la réponse subscribe : `skipped` affine
        // ensuite (0 + after=0 = tête déjà rendue → marqueur de début).
        this.hasMoreHistory = afterSeq > 0;
        probeCache("tail", false);
        probeOpen("pages", { n: 0, rx: 0, note: "mode=replay" });
      } else {
        // Démon sans capability subscribe_replay : la fenêtre reste sur
        // les pages events, AVANT le subscribe — un subscribe
        // (after_seq=INITIAL_PAGE) y recevrait un replay non borné en
        // octets avant même que la réponse ne puisse constater
        // l'incapacité (#619 revue). Le subscribe ne rejoue que le
        // trou postérieur aux pages, comme avant #555.
        const win = await this.loadInitialWindow(id, connHint, seq);
        if (stale()) return;
        afterSeq = win != null && win.headSeq > 0
          ? win.headSeq
          : Math.max(0, info.last_seq - REPLAY_WINDOW);
        if (win?.histHead) {
          this.hasMoreHistory = false;
          this.showHistEnd();
        }
        probeCache("tail", false);
        probeOpen("pages", { n: 0, rx: 0, note: "mode=pages" });
      }
    }

    // Télémétrie #554 : le contenu initial est posé (cache restauré,
    // queue tail ou pages events) — phase « render » soldée.
    probeOpen("render");

    // Subscribe live à partir du dernier event connu
    if (stale()) return;
    const subConn = app.current?.conn ?? connHint;
    const jump = this.jumpSeq;
    this.subRxTop = 0; // highwater du drain — les pushes pré-réponse comptent
    const subRes = await connOp(subConn, () =>
      invoke<Record<string, unknown>>("subscribe", {
        session: id,
        afterSeq,
        conn: subConn,
      }),
    ).catch((e) => {
      // Transitoire → silence (reopenIfConn rejoue l'open au retour) ;
      // flux live mort (ex. restart démon) → erreur visible.
      bgErr("subscribe", e, subConn);
      return null;
    });
    if (stale() || app.current?.id !== id || this.jumpSeq !== jump) return;
    // Fenêtre initiale demandée au replay subscribe : la réponse prouve
    // la capacité — champs `skipped`/`replay_*` bruts en web, flag
    // `replay_capable` explicite côté Tauri (sa réponse est normalisée).
    // Démon trop vieux pour rejouer → repli immédiat sur les pages
    // events, le même chemin que before_seq/scroll-up.
    if (initialReplay && !stale()) {
      const r = subRes as Record<string, unknown> | null;
      // `skipped` seul ne prouve PAS la capacité : il existait avant la
      // borne octet du replay (#346) — un démon pré-#346 ne borne qu'en
      // events et renverrait ~INITIAL_PAGE events non bornés en octets
      // (plusieurs Mo de pushes, la saturation #269 que ce chemin évite).
      // La preuve = un champ introduit avec la borne octet : replay_events
      // / replay_bytes (#346) ou replay_after (#554, postérieur).
      const capable = !!r && (r.replay_capable === true ||
        (r.replay_capable !== false &&
          (r.replay_events != null || r.replay_bytes != null ||
            r.replay_after != null)));
      if (capable) {
        const skipped = Number(r?.skipped ?? 0);
        // Plancher effectif : `replay_after` (0 si le démon a vu un reset
        // de journal pendant l'open) prime sur l'afterSeq calculé.
        const effAfter = r?.replay_after != null
          ? Number(r.replay_after)
          : afterSeq;
        this.hasMoreHistory = effAfter > 0 || skipped > 0;
        this.replayHeadPending = effAfter === 0 && skipped === 0;
        this.showConvLoading(false);
      } else {
        await this.loadInitialWindow(id, connHint, seq);
        if (stale()) return;
      }
    }
    // Refetch d'un push géant : la fenêtre est relue par pages events
    // (afterSeq=last_seq → le subscribe ne rejoue que le trou apparu
    // pendant l'open). Le replay subscribe renverrait le même push
    // géant que la pompe remplace à nouveau par un marqueur.
    if (eventsWindow && !stale()) {
      await this.loadInitialWindow(id, connHint, seq);
      if (stale()) return;
    }
    // Télémétrie #554 : volume de replay annoncé (events + octets du
    // journal) et fenêtre de comptage du rattrapage — les events live
    // dans (afterSeq, last_seq] sont le replay (appendEvent les
    // compte) ; l'ouverture n'est soldée qu'au drain (« replay_done »)
    // ou tout de suite s'il n'y a rien à rattraper.
    const annEv = Number(subRes?.replay_events ?? 0);
    const annBytes = Number(subRes?.replay_bytes ?? 0);
    // Un open plus récent a pris le relais pendant l'await : openRec,
    // replay* et openPendingRx sont des singletons partagés — les
    // phases et compteurs de CETTE ouverture n'ont plus le droit de
    // parler (elles solderaient la timeline de la suivante).
    const liveOpen = !stale();
    if (liveOpen && (annEv > 0 || annBytes > 0))
      probeOpen("replay", { replayEv: annEv, replayBytes: annBytes });
    if (liveOpen) {
      // La phase subscribe est soldée AVANT l'armement : une
      // réconciliation peut émettre replay_done sitôt, ce qui solde
      // l'openRec — subscribe doit déjà y figurer.
      probeOpen("subscribe", telemetryActive() && subRes
        ? { rx: wireBytes(subRes) }
        : {});
      this.replayArmed = true;
      // Fenêtre de replay effective pour TOUT subscribe qui a du retard
      // à couvrir — pas seulement quand le démon annonce le volume
      // (#554) : les events du trou ne doivent jamais partir en TTS et
      // le premier d'entre eux sert de marque « first visible ». Le
      // plancher suit `replay_after` (0 après reset de journal), sinon
      // afterSeq ; un vieux démon sans ces champs retombe sur afterSeq.
      // Plafond = `replay_to` (dernier seq réellement poussé dans le
      // rattrapage), pas `last_seq` : celui-ci est relu après read_tail
      // — un event journalisé pendant la lecture (refill fork/rebind)
      // a un seq ≤ last_seq sans avoir été rejoué ; le classer « dans
      // la fenêtre » manquerait le rechargement. Démon sans replay_to
      // → repli sur last_seq (comportement précédent).
      const ceil = subRes?.replay_to != null
        ? Number(subRes.replay_to)
        : Number(subRes?.last_seq ?? info.last_seq);
      const floor = Number(subRes?.replay_after ?? afterSeq);
      if (subRes && ceil > floor) {
        this.replayCeil = ceil;
        this.replayFloor = floor;
        // Drain de replay en cours → prefetch suspendu (#565) : soldé
        // au plafond dans appendEvent ou borné par REPLAY_DRAIN_MAX_MS.
        // Déjà écoulé ? Les pushes émis pendant l'open (la pompe
        // subscribe émet avant la réponse invoke — course Tauri
        // documentée plus bas) ont déjà passé subRxTop : ≥ plafond =
        // tout le rattrapage de CETTE ouverture est reçu — ne pas
        // suspendre le prefetch jusqu'à la borne pour rien. Le
        // highwater est propre à l'open : rxTop survivrait à un
        // force reload ou masquerait un trou rxHoles.
        this.replayDraining = this.subRxTop < ceil;
        this.replayDrainAt = Date.now();
        this.replayExact = subRes.replay_to != null;
        this.replayBudget = Number(subRes.replay_events ?? 0);
        this.replayCounted = subRes.replay_events != null;
        this.replayFirstNoted = false;
        // Fenêtre initiale = replay subscribe : reconstruction de queue
        // à part entière — même soldure que renderHistory/loadLatest.
        // Sans ça, une borne skipped ou des trous rxHoles survivant à
        // une recovery interrompue gèleraient after_seq à chaque flap
        // suivant. Plancher = replay_after : ≤ plancher = historique
        // paginable ; les marqueurs dans la fenêtre (floor..ceil]
        // restent bornants jusqu'à ce que leur contenu arrive.
        if (initialReplay) this.settleRxThrough(floor);
      }
      if (telemetryActive() && annEv > 0) {
        this.replayAnn = annEv;
        this.replayRxN = 0;
        this.replayRxBytes = 0;
        this.replayDoneSent = false;
        // Réconcilie les events de replay reçus pendant l'open avant
        // l'arm (course Tauri : la pompe émet avant la réponse invoke)
        // — une fois seulement, ils ne repassent plus par appendEvent.
        let drained = false;
        for (const ev of this.openPendingRx) {
          if (ev.seq > this.replayFloor && ev.seq <= this.replayCeil) {
            this.replayRxN++;
            this.replayRxBytes += wireBytes(ev);
          }
          if (ev.seq >= this.replayCeil) drained = true;
        }
        this.openPendingRx = [];
        if (drained) {
          this.replayDoneSent = true;
          probeOpen("replay_done", { n: this.replayRxN, rx: this.replayRxBytes });
        }
      } else {
        this.replayAnn = 0;
        this.openPendingRx = [];
      }
      if (this.replayAnn <= 0) probeOpen("done");
    }
    // Rejeu tronqué sur une reprise (aprèsSeq > 0) : les `skipped`
    // events les plus vieux du trou n'ont PAS été reçus — le suffixe
    // seul ne suffit pas. Si recoverReplay est abandonné (open périmé,
    // changement de session), le curseur ne doit pas avoir franchi ce
    // manque : borne explicite à afterSeq — le prochain after_seq
    // rejoue tout le trou (dédup au rendu), borné par la fenêtre de
    // rattrapage du démon. Une récupération RÉUSSIE solde la borne :
    // le skipped devient de l'historique paginable (comme avant la
    // fenêtre reconstruite), plus un trou à rejouer à chaque flap.
    const skippedResume = !initialReplay && !eventsWindow && afterSeq > 0 &&
      Number(subRes?.skipped ?? 0) > 0;
    if (skippedResume && (!this.rxSkipBound || afterSeq < this.rxSkipBound))
      this.rxSkipBound = afterSeq;
    // À froid, le suffixe borné EST la fenêtre initiale (#619). Seul
    // un suffixe ajouté à un historique existant laisserait un trou.
    if (skippedResume && this.jumpSeq === jump) {
      await this.recoverReplay(id, subConn);
    }
    if (stale() || app.current?.id !== id) return;
    // Journal réinitialisé (native changé) → les résultats de recherche
    // indexent l'ancien journal (seqs reparties à 1) → fermer la recherche.
    if (journalReset) this.deps.onSessionChanged();
    void this.deps.refresh();
    // L'arbre suit le workspace de la session nouvellement ouverte
    this.deps.onSessionOpened();
  }

  /** Journal vidé côté démon (/clear, /new, rebind — poussé via
   *  session_cleared) : la vue affichait l'ancien cycle. Elle est
   *  vidée ; les events du nouveau cycle (seqs reparties à 1)
   *  arrivent derrière et remplissent la conversation neuve. La méta
   *  est rechargée au mieux : tant que le respawn n'a pas abouti,
   *  `native_session_id` peut rester absent — la queue repoussée
   *  serait alors estampillée du mauvais id et jetée à la prochaine
   *  ouverture (repli conservateur, contenu toujours correct). */
  async convCleared() {
    this.clearConv();
    // Journal réinitialisé : les seqs repartent à 1 — la fenêtre de
    // replay de l'ancien cycle ne veut plus rien dire (un event du
    // nouveau cycle sous l'ancien plafond serait classé « rejeu » et
    // ne partirait jamais en TTS).
    this.replayCeil = 0;
    this.replayFloor = 0;
    this.replayExact = false;
    this.replayBudget = 0;
    this.replayCounted = false;
    this.replayHeadPending = false;
    this.replayDraining = false;
    this.replayDrainAt = 0;
    // Nouveau cycle de journal : le curseur de reprise de l'ancien ne
    // vaut plus (seqs reparties à 1).
    this.resetRx();
    // Un clear pendant une récupération (recoverReplay) a montré la
    // gemme de chargement — elle ne doit pas survivre au clear.
    this.showConvLoading(false);
    this.scrollBottom();
    this.deps.onSessionChanged(); // les résultats pointent vers l'ancien journal
    if (!app.current) return;
    const { id: sid, conn } = app.current;
    // Clear pendant un open/saut ou un autre clear : la réponse events
    // ou session_info est périmée — ne pas réinstaller l'ancien journal.
    const js = this.jumpSeq, os = this.openSeq;
    const stale = () =>
      js !== this.jumpSeq || os !== this.openSeq || app.current?.id !== sid;
    const info = await callBg<{ meta: SessionMeta; last_seq: number }>("session_info", {
      session: sid,
    }).catch(() => null);
    if (!info || stale()) return;
    // La meta du démon ne porte pas sa conn — la conserver pour router
    // les RPC suivants sur le bon serveur.
    app.current = { ...info.meta, conn: info.meta.conn ?? conn };
    this.updateHeader();
    // Filet de secours : un cleared parasite (resubscribe avec after_seq
    // périmé) ou un cleared sans live derrière ne doit pas laisser la vue
    // vide alors que le journal a du contenu — recharger la queue si rien
    // n'a été rendu ni tamponné entre-temps (le doublon est dédoublonné
    // par seq à l'arrivée des events live).
    if (
      info.last_seq > 0 &&
      !this.eventsEl.querySelector(".ev") &&
      this.pendingLive.length === 0
    ) {
      const page = await callBg<{ events: AcEvent[] }>("events", {
        session: sid,
        limit: INITIAL_PAGE,
      }).catch(() => null);
      if (page && !stale()) {
        // Des events live du nouveau cycle ont pu arriver pendant le RPC
        // — renderedSeqs les déduplique à l'arrivée, appel direct.
        for (const ev of page.events) this.appendEvent(ev, false);
        this.scrollBottom();
      }
    }
  }

  /** Fenêtre rechargée après un trou de rejeu (`skipped` du subscribe ou
   *  resync Lagged) : le flux live n'est PAS recassé — la fenêtre est
   *  relue depuis le journal et les pushes reçus entre-temps restent
   *  tamponnés (pendingLive), dédupliqués par seq au rendu. */
  async recoverReplay(id: string, conn: string) {
    if (
      app.current?.id !== id ||
      (app.current.conn || "default") !== (conn || "default")
    ) {
      return;
    }
    const os = this.openSeq;
    // Abandonner le cache troué mais conserver les pushes reçus avant
    // la réponse d'abonnement.
    this.hasMoreNewer = true;
    this.flushLive();
    const pending = this.pendingLive;
    this.dropConv(id);
    // clearConv remplace renderer.pending par un Set neuf — les demandes
    // de permission en attente survivent à la récupération.
    const requests = this.renderer.pending;
    this.clearConv();
    this.renderer.pending = requests;
    this.pendingLive = pending;
    this.hasMoreNewer = true;
    this.replayRecovering = true;
    const js = this.jumpSeq;
    const stale = () =>
      os !== this.openSeq || js !== this.jumpSeq || app.current?.id !== id;
    this.showHistLoading(false);
    this.showConvLoading(true);
    try {
      const { chunks, head } = await this.historyChunks(id, conn);
      if (stale()) return;
      this.hasMoreNewer = false;
      // renderHistory solde rxSkipBound/rxHoles via settleRxThrough.
      this.renderHistory(chunks, head);
      if (!this.opening) this.flushPendingLive();
    } catch (e) {
      if (stale()) return;
      // Échec : la vue est vide — les pushes restent tamponnés et ⇥
      // actif pour réessayer (même repli que loadLatest).
      this.unseenBelow = this.pendingLive.length;
      this.updateBottomBtn();
      bgErr("events", e, conn);
    } finally {
      // Un finally périmé ne doit pas désarmer la récupération suivante :
      // stale → l'état appartient au flux qui a pris le relais (son
      // clearConv/restoreConv ou son propre finally a déjà remis le flag).
      if (!stale()) {
        this.replayRecovering = false;
        this.showConvLoading(false);
      }
    }
  }

  /** La session courante a été supprimée (autre client / janitor) :
   *  vue figée avec marqueur, `current` libéré — les events affichés
   *  restent lisibles mais plus rien ne partira. */
  markGone() {
    if (!app.current) return;
    this.sysline(t("session_gone"), "warn");
    const goneId = app.current.id;
    this.dropConv(goneId);
    app.current = null;
    // Process tué côté serveur : plus rien ne tourne — couper
    // tool-active (session_deleted est éphémère, jamais journalisé :
    // aucune frontière par seq ne couvre ce cas).
    app.alive = false;
    this.renderer.syncToolActivity();
    this.deps.onSessionChanged();
    this.deps.onSessionGone(goneId);
    this.unseenBelow = 0;
    this.goneFrozen = true;
    $("btn-bottom").hidden = true;
    $("chat-gem").hidden = true;
    for (const b of ["btn-resume", "btn-fresh", "btn-cancel", "btn-alt", "btn-auth"])
      $(b).hidden = true;
    const st = $("chat-state");
    st.textContent = sessionStateLabel("gone");
    st.className = "badge st-dead";
    this.updateHeader();
  }

  /** Session courante disparue alors que sa connexion répond encore
   *  (sessions du même serveur présentes) → supprimée côté serveur. */
  markGoneIfMissing(list: SessionMeta[]) {
    if (
      app.current &&
      !list.some((s) => s.id === app.current!.id) &&
      list.some((s) => (s.conn ?? "") === (app.current!.conn ?? ""))
    ) {
      this.markGone();
    }
  }

  /** Sonde session_info en vol — dédupliquée : tant qu'elle n'est pas
   *  rentrée, un nouveau poll ne relance pas de requête (la réponse
   *  applique déjà la vérité la plus fraîche connue). */
  private resyncProbe: Promise<void> | null = null;

  /** Resynchronise l'état affiché de la session ouverte (#545) : les
   *  events live manqués — reconnexion websocket, vue ancrée en
   *  recherche, trou de fenêtre subscribe — ne doivent jamais laisser
   *  un état transitoire (« Error — dead ») figé alors que le démon a
   *  repris entre-temps.
   *
   *  La liste ne fait que DÉTECTER la divergence (state, last_error
   *  quand la clé est présente, alive quand le démon l'expose) : son
   *  snapshot peut être plus vieux qu'un event live, et deux des trois
   *  signaux ne se copient pas tels quels — `alive` est une vérité
   *  runtime (ni state ni last_error ne suffisent à le redéduire : un
   *  état "error" sans last_error peut avoir un process mort) et
   *  `last_error` mute à état constant (hold_error réarme sans
   *  transition). La valeur appliquée vient donc d'un session_info
   *  frais — jamais de la liste, jamais déduite. Le journal n'est PAS
   *  retouché : la protection anti-rejeu des events (live-only dans
   *  event-renderers) reste intacte. */
  reconcileOpen(list: SessionMeta[]) {
    const cur = app.current;
    if (!cur || this.resyncProbe) return;
    const s = list.find(
      (x) =>
        x.id === cur.id &&
        (x.conn ?? "default") === (cur.conn ?? "default"),
    );
    // Entrée offline = cache local d'une conn down : son état peut être
    // plus vieux que le live — ne jamais réconcilier dessus.
    if (!s || s.offline) return;
    const errEq = (
      a: SessionMeta["last_error"],
      b: SessionMeta["last_error"],
    ) =>
      (a?.kind ?? "") === (b?.kind ?? "") &&
      (a?.message ?? "") === (b?.message ?? "") &&
      (a?.count ?? 0) === (b?.count ?? 0) &&
      (a?.at ?? "") === (b?.at ?? "") &&
      (a?.retry_at ?? null) === (b?.retry_at ?? null);
    // Une entrée de liste dégradée (minimal_session_json, page
    // surchargée) ne porte PAS la clé last_error quand elle existe —
    // absent ≠ null : ne pas comparer dessus (revue #608).
    const sErrKnown = Object.hasOwn(s, "last_error");
    const diverged =
      s.state !== cur.state ||
      (sErrKnown && !errEq(s.last_error, cur.last_error)) ||
      // alive absent = vieux démon : pas de signal, pas de divergence.
      (typeof s.alive === "boolean" && s.alive !== app.alive);
    if (!diverged) return;
    const sid = cur.id;
    const sconn = cur.conn;
    this.resyncProbe = callBg<{ meta: SessionMeta; alive: boolean }>(
      "session_info",
      { session: sid, conn: sconn },
    )
      .then((info) => {
        const c = app.current;
        // L'utilisateur a pu ouvrir une autre session pendant la sonde —
        // n'appliquer que si la session sondée est toujours affichée.
        if (!c || c.id !== sid || (c.conn ?? "") !== (sconn ?? "")) return;
        // Champs lifecycle seulement : les autres (rate_limit,
        // consumption, catalogues…) restent ceux des events live —
        // les re-sonder ici écraserait des updates plus fraîches.
        c.state = info.meta.state;
        c.state_since = info.meta.state_since;
        c.last_error = info.meta.last_error
          ? { ...info.meta.last_error }
          : undefined;
        app.alive = info.alive;
        this.updateHeader();
      })
      .catch(() => {
        // Best-effort : un échec ne doit pas spammer — le prochain
        // poll réarmera la sonde si la divergence persiste.
      })
      .finally(() => {
        this.resyncProbe = null;
      });
  }

  /** Tooltip du sélecteur auto-compact : état effectif, portée
   *  (session vs hérité) et seuil effectif — la donnée vient de
   *  session_info.meta.compact (politique déjà résolue côté démon). */
  private compactTitle(c: NonNullable<SessionMeta["compact"]>): string {
    const th =
      [
        c.at_tokens != null ? `≥ ${fmtTok(c.at_tokens)}` : null,
        c.at_pct != null ? `≥ ${Math.round(c.at_pct * 100)} %` : null,
      ]
        .filter(Boolean)
        .join(" · ") || "—";
    return t("compact_title", {
      state: c.enabled ? t("compact_opt_on") : t("compact_opt_off"),
      scope:
        c.override?.enabled !== undefined
          ? t("compact_src_session")
          : t("compact_src_inherit"),
      threshold: th,
    });
  }

  /** Jauge de contexte dans le header : « Contexte 60 % » + mini-barre
   *  (seuil >80 % coloré) — les tokens exacts restent dans l'infobulle
   *  et dans .ctx-tok (lu par la barre/sous-titre mobile). */
  updateCtx() {
    const el = $("chat-ctx");
    const used = app.current?.context_used;
    const size = app.current?.context_size;
    if (used == null || !size) {
      // Aucun usage rapporté (agent sans usage_update — vieil
      // adaptateur codex, providers tiers) : pastille honnête
      // « non rapporté » plutôt que rien ou une valeur inventée (#538).
      // .ctx-na n'est pas masqué par les paliers container (contrairement
      // à .ctx-pct).
      if (!app.current) {
        el.hidden = true;
        return;
      }
      el.hidden = false;
      el.classList.add("ctx-na");
      el.classList.remove("ctx-hot");
      el.innerHTML = `<span class="ctx-na-txt">${esc(t("ctx_none"))}</span>`;
      el.title = t("ctx_none_title");
      return;
    }
    el.classList.remove("ctx-na");
    const pct = Math.round((used / size) * 100);
    el.hidden = false;
    el.innerHTML =
      `<span class="ctx-pct">${esc(t("ctx_pct", { pct }))}</span>` +
      `<span class="ctx-bar"><i style="width:${Math.min(100, pct)}%"></i></span>` +
      `<span class="ctx-tok">${esc(fmtTok(used))}/${esc(fmtTok(size))}</span>`;
    // Seuil compact franchi alors que l'auto-compact est coupé : la
    // jauge le signale — le démon n'enrôle plus /compact et
    // l'utilisateur doit voir qu'il est dans la zone à risque (#423).
    const cp = app.current?.compact;
    const overOff =
      !!cp &&
      !cp.enabled &&
      ((cp.at_tokens != null && used >= cp.at_tokens) ||
        (cp.at_pct != null && used >= cp.at_pct * size));
    el.title =
      t("ctx_title", {
        used: used.toLocaleString(),
        size: size.toLocaleString(),
        pct,
      }) + (overOff ? ` — ${t("ctx_over_off")}` : "");
    el.classList.toggle("ctx-hot", pct >= 80 || overOff);
  }

  /** Pastille consommation de session dans le header (#520) :
   *  montant cumulé dans l'unité native du provider — devise ISO
   *  (« $13.61 » pour le coût USD équivalent-API de claude, pas la
   *  facturation abonnement) ou unité provider (« 2,3 ACU »,
   *  « 57 credits »). L'état vit dans app.current.consumption
   *  (session_info à l'ouverture, event `consumption_update` en
   *  live ; absent = aucune source n'a rapporté → rien affiché). */
  updateConsumption() {
    const el = $("chat-cost");
    const c = app.current?.consumption;
    if (!c || !Number.isFinite(c.amount)) {
      el.hidden = true;
      return;
    }
    el.hidden = false;
    el.textContent = formatConsumption(c.amount, c.unit);
    el.title = t("cost_title", {
      amount: formatConsumption(c.amount, c.unit),
    });
  }

  /** Pastille rate limit provider dans le header (#460) : pire
   *  utilisation des fenêtres + statut — l'état vit dans
   *  app.current.rate_limit (session_info à l'ouverture, event
   *  `rate_limit` dédupliqué en live ; le rejeu d'historique ne
   *  l'écrase pas — session_info porte déjà le snapshot frais).
   *  Classes calquées sur le démon : allowed/vide = ok,
   *  allowed_warning/inconnu = warn, rejected/limited = severe ;
   *  le statut global prime sur les fenêtres, et l'overage ne
   *  compte que réellement utilisé (is_using_overage) — un
   *  overageStatus "rejected" avec isUsingOverage false est
   *  l'état normal, pas un blocage. Teint warn ≥ warn ou
   *  utilisation ≥ 80 %, severe = limited ; le détail (par
   *  fenêtre, reset) est en infobulle. */
  updateRateLimit() {
    const el = $("chat-rl");
    const rl = app.current?.rate_limit;
    if (!rl) {
      el.hidden = true;
      return;
    }
    const wins = rl.windows ?? [];
    const worst = wins.reduce<RateLimitWindow | undefined>(
      (a, b) => ((b.utilization ?? 0) > (a?.utilization ?? -1) ? b : a),
      undefined,
    );
    const pct = worst ? Math.round((worst.utilization ?? 0) * 100) : null;
    // 0 ok / 1 warn / 2 limited — même priorité que snapshot_class
    // côté démon (statut global > fenêtres > overage utilisé).
    const cls = (s?: string | null) =>
      !s || s === "allowed" ? 0 : s === "rejected" || s === "limited" ? 2 : 1;
    let sev = rl.status
      ? cls(rl.status)
      : Math.max(
          0,
          ...wins.map((w) => cls(w.status)),
          rl.is_using_overage === true ? cls(rl.overage_status) : 0,
        );
    // « rejected » couvert par l'overage (extra usage actif, overage
    // non rejeté) : l'agent répond encore → warn, pas severe — même
    // règle que snapshot_class côté démon.
    if (
      sev === 2 &&
      rl.is_using_overage === true &&
      cls(rl.overage_status) !== 2
    ) {
      sev = 1;
    }
    el.hidden = false;
    el.innerHTML =
      `<span class="rl-pct">${esc(t("rl_badge", { pct: pct ?? "—" }))}</span>` +
      `<span class="rl-bar"><i style="width:${Math.min(100, pct ?? 0)}%"></i></span>`;
    el.classList.toggle("rl-hot", sev > 0 || (pct ?? 0) >= 80);
    el.classList.toggle("severe", sev === 2);
    // Infobulle : statut + une ligne par fenêtre (utilisation, statut,
    // heure de reset) + prochaine fenêtre de reset.
    const now = Date.now() / 1000;
    const lines = wins.map((w) => {
      const u = Math.round((w.utilization ?? 0) * 100);
      const rs =
        w.resets_at != null && w.resets_at > now
          ? new Date(w.resets_at * 1000).toLocaleTimeString([], {
              hour: "2-digit",
              minute: "2-digit",
            })
          : "—";
      const st = w.status && w.status !== "allowed" ? ` · ${w.status}` : "";
      return `${w.name}: ${u}%${st} · ${rs}`;
    });
    const reset =
      rl.resets_at != null && rl.resets_at > now
        ? ` · ${t("rl_reset_in", { d: fmtDur(rl.resets_at - now) })}`
        : "";
    el.title =
      [
        rl.status ? `status: ${rl.status}` : "",
        rl.rate_limit_type ? `window: ${rl.rate_limit_type}` : "",
        rl.is_using_overage ? t("rl_overage") : "",
        rl.overage_balance_micros != null
          ? t("rl_overage_balance", {
              amt: `${rl.overage_balance_micros < 0 ? "-" : ""}$${(
                Math.abs(rl.overage_balance_micros) / 1e6
              ).toFixed(2)}`,
            })
          : "",
        ...lines,
      ]
        .filter(Boolean)
        .join("\n") + reset;
  }

  /** "titre — agent" dans le header. La garde `tl` compte : un renommage
   *  inline en cours remplace #chat-title par un input → l'écriture est
   *  un no-op (done() réécrira via cette même méthode) plutôt qu'un
   *  crash qui avorterait open() en plein milieu. */
  setChatTitle() {
    const tl = document.getElementById("chat-title");
    // #chat-title est un <button> (titre ▾) : le texte vit dans .ct-txt
    // pour préserver le chevron ; repli textContent pour un markup
    // ancien sans .ct-txt.
    if (tl && app.current) {
      const txt = tl.querySelector(".ct-txt");
      if (txt) txt.textContent = `${sessionDisplayTitle(app.current)} — ${app.current.agent}`;
      else tl.textContent = `${sessionDisplayTitle(app.current)} — ${app.current.agent}`;
    }
    this.deps.afterHeader();
  }

  /** Âge du compact en cours pour le badge (« compacting · 34 s ») —
   *  dérivé de state_since comme l'âge « asleep » de la sidebar. */
  private compactAge(): string {
    const since = app.current?.state_since;
    if (since == null) return "…";
    return fmtDur(Math.max(0, Date.now() / 1000 - since));
  }

  /** (D)arme le tick 1 s de la durée compacting — le compact peut
   *  durer des minutes sans aucun event, le badge doit quand même
   *  avancer (#412 : une session « morte » qui compacte doit se
   *  voir comme telle). */
  private syncCompactTick() {
    const on = app.current?.state === "compacting";
    if (on && this.compactTick == null) {
      this.compactTick = window.setInterval(() => this.tickCompactBadge(), 1000);
    } else if (!on && this.compactTick != null) {
      window.clearInterval(this.compactTick);
      this.compactTick = undefined;
    }
  }

  private tickCompactBadge() {
    if (app.current?.state !== "compacting") {
      this.syncCompactTick();
      return;
    }
    $("chat-state").textContent = `compacting · ${this.compactAge()}`;
  }

  /** (Arme) le tick 1 s du compte à rebours « ↻ 4 min » (#510) :
   *  pendant une reprise auto la session n'émet aucun event avant le
   *  retry — sans tick, le bandeau lifecycle et les sous-titres des
   *  barres mobiles afficheraient un délai figé (revue #577). Le tick
   *  rejoue updateLife + afterHeader (barre mobile + feuille Session
   *  via renderSessionBar→refreshSessionSheet) et se désarme dès que
   *  l'erreur sort de la fenêtre de reprise. */
  private syncRetryTick() {
    const on = errorAutoRetry(app.current?.state ?? "", app.current?.last_error);
    if (on && this.retryTick == null) {
      this.retryTick = window.setInterval(() => this.tickRetry(), 1000);
    } else if (!on && this.retryTick != null) {
      window.clearInterval(this.retryTick);
      this.retryTick = undefined;
    }
  }

  private tickRetry() {
    if (!errorAutoRetry(app.current?.state ?? "", app.current?.last_error)) {
      this.syncRetryTick();
      return;
    }
    this.updateLife();
    this.deps.afterHeader();
  }

  updateHeader() {
    this.syncCompactTick();
    this.syncRetryTick();
    $("btn-files").hidden = !app.current;
    $("btn-search").hidden = !app.current;
    $("btn-first").hidden =
      !app.current || !this.deps.firstPostCapable(app.current?.conn ?? "default");
    $("btn-pins").hidden =
      !app.current || !this.deps.pinCapable(app.current?.conn ?? "default");
    $("btn-steps").hidden =
      !app.current || !this.deps.stepsCapable(app.current?.conn ?? "default");
    $("btn-term").hidden =
      !app.current || !this.deps.termCapable(app.current?.conn ?? "default");
    $("btn-caps-refresh").hidden =
      !app.current || !this.deps.capsCapable(app.current?.conn ?? "default");
    // « Ré-authentifier » (item #402) : session morte sur un échec
    // d'auth — le dialogue guidé rejoue le login de l'agent sur SON
    // hôte de démon puis propose de reprendre la session.
    $("btn-auth").hidden =
      !app.current ||
      app.current.last_error?.kind !== "auth" ||
      !this.deps.authCapable(app.current?.conn ?? "default");
    if (!app.current) {
      $("chat-ctx").hidden = true;
      $("chat-rl").hidden = true;
      $("chat-cost").hidden = true;
      $("chat-bypass").hidden = true;
      $("btn-fresh").hidden = true;
      // Accueil sans session : l'en-tête ne doit pas rester un squelette
      // « — » + pastille vide — il se masque entièrement (revue m-7).
      // SAUF la vue figée « session supprimée » (markGone) : son
      // marqueur et le badge « supprimée » restent affichés — c'est un
      // fil encore lisible, pas un accueil vide (revue PR #561).
      if (!this.goneFrozen) {
        const hdr = $("chat-header") as HTMLElement;
        hdr.hidden = true;
        const st0 = $("chat-state") as HTMLElement;
        st0.textContent = "";
        st0.hidden = true;
      }
      this.updateLife();
      this.deps.syncAltBtn(); // sans session → bouton alternatif caché
      this.deps.afterHeader();
      return;
    }
    (($("chat-header") as HTMLElement).hidden = false);
    const st = $("chat-state");
    st.hidden = false;
    this.deps.refreshQueue();
    this.updateCtx();
    this.updateRateLimit();
    this.updateConsumption();
    // « compacting » porte sa durée en direct — la retenue peut
    // durer jusqu'au timeout démon (3 min) sans event, sans ça la
    // session paraît morte (#412).
    st.textContent =
      app.current.state === "compacting"
        ? `${sessionStateLabel("compacting")} · ${this.compactAge()}`
        : app.current.state === "idle" && this.deps.stepsActive()
          ? t("sess_st_steps_active")
          : sessionStateLabel(app.current.state, app.current.last_error);
    // dotCls (pas l'état brut) : error+kind=rate_limit (teinte retry
    // orange), les états endormis (wait sarcelle) et waiting_input
    // (attention bleu) partagent la clé effective avec la sidebar, la
    // gemme et le diagramme — le badge suit la même clé.
    st.className = `badge st-${dotCls(app.current.state, app.current.last_error)}`;
    // Le gem tourne aussi pendant "compacting" (le démon retient les
    // envois en file jusqu'au signal de fin du compact) — en améthyste
    // pour distinguer la compaction d'un vrai tour.
    const gem = $("chat-gem");
    gem.hidden = app.current.state !== "working" && app.current.state !== "compacting";
    const gemRole = app.current.state === "compacting" ? "agent" : "human";
    if (gem.dataset.role !== gemRole) {
      gem.dataset.role = gemRole;
      gem.innerHTML = gemSVG(gemRole);
    }
    // Reprendre = process mort, quel que soit l'état persisté dans
    // meta.json — sauf "starting" : le spawn tourne déjà (afficher
    // Reprendre suggérerait un échec alors que le boot est en cours).
    $("btn-resume").hidden = app.alive || app.current.state === "starting";
    // « starting » + sid natif = spawn en vol sur un contexte à
    // reprendre (session/load, initialize) : proposer l'abandon du
    // contexte natif — le replay d'une très longue session peut durer
    // des dizaines de minutes (#271). Sans sid natif (session/new en
    // cours) il n'y a rien à abandonner.
    $("btn-fresh").hidden =
      !(app.current.state === "starting" && !!app.current.native_session_id);
    const busySt =
      app.current.state === "working" ||
      app.current.state === "waiting_input" ||
      app.current.state === "compacting";
    $("btn-cancel").hidden = !busySt;
    // Bouton alternatif (steer ↔ file selon la préférence d'envoi) :
    // rôle + visibilité calculés côté composer.
    this.deps.syncAltBtn();

    // Options de config dynamiques (ex. Devin : config_option_update → mode + model)
    const copts = app.current.config_options ?? [];
    const modeOpt = copts.find((o) => o.id === "mode" || o.category === "mode");
    const modelOpt = copts.find((o) => o.id === "model" || o.category === "model");
    // Effort de raisonnement annoncé à part (Devin : thought_level) —
    // effort-select se rebinde dessus ; absent → heuristique suffixe.
    const thoughtOpt = thoughtLevelOpt(copts);

    const ms = $("mode-select") as HTMLSelectElement;
    if (modeOpt || app.current.available_modes.length) {
      ms.hidden = false;
      ms.innerHTML = "";
      const items = modeOpt
        ? modeOpt.options.map((o) => ({ v: o.value, label: cfgModeLabel(o.value, o.name || o.value) }))
        : app.current.available_modes.map((m) => ({ v: m, label: cfgModeLabel(m) }));
      for (const it of items) {
        const o = document.createElement("option");
        o.value = it.v;
        o.textContent = it.label;
        ms.appendChild(o);
      }
      ms.dataset.cfgid = modeOpt ? modeOpt.id : "";
      ms.value = modeOpt?.currentValue || app.current.mode || "";
    } else {
      ms.hidden = true;
    }

    // « Bypass Permissions » : pastille d'alerte permanente dans le
    // header — l'agent n'a plus de garde-fou, ça doit se voir de loin.
    const bypass = sessionBypass(app.current);
    const bp = $("chat-bypass") as HTMLElement;
    bp.hidden = !bypass;
    if (bypass) {
      // Le texte vit dans .bp-txt : en largeur contrainte la pastille
      // bascule icône-seule (⚠ + title) sans perdre l'alerte.
      bp.innerHTML = `${icon("warn")}<span class="bp-txt">${esc(t("bypass_badge"))}</span>`;
      bp.title = t("bypass_tip");
    }
    ms.classList.toggle("bp", bypass);

    const md = $("model-select") as HTMLSelectElement;
    const es = $("effort-select") as HTMLSelectElement;
    const mf = $("model-free") as HTMLInputElement;
    const cs = $("compact-select") as HTMLSelectElement;
    // config_option réellement bindée sur effort-select ce rendu (pensée
    // pour le saut dyn-opts — pas de doublon select générique dessous).
    let boundThought: (typeof copts)[number] | undefined;
    const rawOpts: { v: string; name?: string; label: string }[] = modelOpt
      ? modelOpt.options.map((o) => ({
          v: o.value,
          name: o.name,
          label: modelLabel(o.value, o.name),
        }))
      : app.current.available_models.map((m) => ({ v: m, label: modelLabel(m) }));
    // Catalogue complet du profil (model_catalog) : les variantes hors
    // annonce ACP rejoignent les options, badgées « catalogue » — leur
    // application passe par le side-channel démon (close→override→load),
    // pas par session/set_config_option. Fusionné AVANT le test
    // rawOpts.length : un profil sans option annoncée doit quand même
    // proposer ses variantes catalogue.
    ensureCatalog(app.current.conn ?? "", app.current.agent, this.costsReady);
    const cat = catalogFor(app.current.conn ?? "", app.current.agent);
    if (cat) {
      const known = new Set(rawOpts.map((o) => o.v));
      for (const e of Object.values(cat)) {
        if (!known.has(e.value)) {
          rawOpts.push({ v: e.value, label: `${e.label} · ${t("catalog_badge")}` });
        } else {
          // Valeur déjà dans les annonces (extra_models du profil
          // fusionnés à available_models) : le libellé catalogue
          // (« Fable 5.1 ») fait foi sur la valeur brute.
          const o = rawOpts.find((x) => x.v === e.value);
          if (o && e.label) {
            o.name = e.label;
            o.label = e.label;
          }
        }
      }
    }
    if (rawOpts.length) {
      // Coûts catalogue du profil agent (model_costs) — re-render des
      // selects à l'arrivée de la map (premier affichage sans coût).
      ensureCosts(app.current.conn ?? "", app.current.agent, this.costsReady);
      md.hidden = false;
      mf.hidden = true;
      // Modèles de base dédupliqués (effort géré à part) + entrée Fusion
      md.innerHTML = "";
      for (const g of groupModelOpts(rawOpts)) {
        if (g.base.startsWith("fusion-")) continue;
        const o = document.createElement("option");
        o.value = g.base;
        // Libellé pur pour les résumés « agent · modèle · effort »
        // (sessionConfigParts) — sans suffixe coût ni badge catalogue.
        o.dataset.lbl = stripCatalogBadge(g.label);
        const cost = costFor(g.effort ? joinModel(g.base, g.effort) : g.base);
        o.textContent = g.label + (cost ? ` · ${cost.label}` : "");
        if (cost?.detail) o.title = cost.detail;
        md.appendChild(o);
      }
      // Entrée Fusion : uniquement si l'agent annonce des modèles fusion-*
      // (Devin — cursor/codex n'en ont pas, inutile d'afficher une option KO).
      const hasFusion = rawOpts.some((o) => o.v.startsWith("fusion-"));
      const fo = document.createElement("option");
      fo.value = "__fusion";
      fo.textContent = t("fusion_entry");
      if (hasFusion) md.appendChild(fo);
      md.dataset.cfgid = modelOpt ? modelOpt.id : "";
      md.dataset.opts = JSON.stringify(rawOpts);
      const curVal = modelOpt?.currentValue || app.current.model || "";
      const curIsFusion = curVal.startsWith("fusion-");
      if (curIsFusion) {
        const fp = rawOpts.find((o) => o.v === curVal);
        if (fp) fo.textContent = t("fusion_cur", { label: fp.label });
      }
      const [curBase, curEff] = splitModel(curVal);
      md.value = curIsFusion ? "__fusion" : curBase;
      // Bouton ⚙ : reconfigurer la fusion quand elle est déjà active
      // (re-sélectionner la même option dans un <select> ne tire pas change)
      $("btn-fusion-edit").hidden = !curIsFusion;
      // Select d'effort : thought_level annoncé → ses options pour le
      // modèle courant (masqué en fusion — les efforts se choisissent dans
      // le dialogue) ; sinon suffixes réellement présents pour la base.
      if (thoughtOpt && !curIsFusion) {
        fillThoughtLevels(es, thoughtOpt);
        es.title = thoughtOpt.name || t("effort_title");
        es.hidden = es.options.length <= 1;
        boundThought = thoughtOpt;
      } else {
        es.title = t("effort_title");
        fillEfforts(md.value, curEff);
        es.hidden = curIsFusion || es.options.length <= 1;
      }
    } else {
      md.hidden = true;
      es.hidden = true;
      es.title = t("effort_title");
      $("btn-fusion-edit").hidden = true;
      mf.hidden = false;
      mf.value = app.current.model ?? "";
    }

    // Advisor (claude-code-acp) : profils déclarant advisor_models —
    // le choix est persisté par le démon et injecté au spawn
    // (_meta → advisorModel) ; changer recycle le process. "off" =
    // désactivation explicite, les valeurs listées = modèles advisor.
    const adv = $("advisor-select") as HTMLSelectElement;
    const advModels = app.current.advisor_models ?? [];
    if (advModels.length) {
      adv.hidden = false;
      adv.innerHTML = "";
      // "" = défaut du profil/agent (aucune injection) — distinct de
      // "off" qui désactive explicitement.
      const dft = document.createElement("option");
      dft.value = "";
      dft.textContent = t("advisor_default");
      adv.appendChild(dft);
      const off = document.createElement("option");
      off.value = "off";
      off.textContent = t("advisor_off");
      adv.appendChild(off);
      for (const v of advModels) {
        const o = document.createElement("option");
        o.value = v;
        o.textContent = v;
        adv.appendChild(o);
      }
      adv.value = app.current.advisor ?? "";
      adv.title = t("advisor_title");
    } else {
      adv.hidden = true;
    }

    // thought_level est PAR MODÈLE : au changement de modèle l'agent
    // ré-annonce ses options et repart sur le défaut de CE modèle — si
    // l'utilisateur y avait choisi un effort, on le rejoue une fois, ici
    // (forcément après le set model : la transition n'est détectée que sur
    // la config_options rafraîchie). Jamais ré-appliqué quand la valeur
    // annoncée diffère des options du nouveau modèle.
    if (thoughtOpt && boundThought && app.current.model) {
      const curModel = modelOpt?.currentValue || app.current.model;
      if (modelTransition(app.current.id, curModel)) {
        const want = rememberedEffort(app.current.id, curModel);
        if (
          want &&
          thoughtOpt.currentValue !== want &&
          thoughtOpt.options.some((o) => o.value === want)
        ) {
          call("set_config_option", {
            session: app.current.id,
            config_id: thoughtOpt.id,
            value: want,
          }).catch((er) => showErr(String(er)));
        }
      }
    }

    // Auto-compact (#423) : réglage daemon `ac.compact_enabled` —
    // override session persisté (compact.json) ; « défaut » rend le
    // choix à la politique agent/global. Tri-état : la valeur affichée
    // reflète l'override session, le titre porte l'état effectif et
    // le seuil. Labels explicites + libellé « compact auto » devant le
    // select (#428) — « inherit/on/off » nus ne disaient rien.
    // Caché sur les démons qui n'exposent pas meta.compact.
    const cp = app.current.compact;
    const cl = $("compact-lab");
    if (cp) {
      cs.hidden = false;
      cl.hidden = false;
      cs.innerHTML = "";
      // « défaut » embarque l'état effectif résolu (ce que fait la
      // politique globale MAINTENANT) — sinon l'option est inutilisable.
      const eff = cp.enabled ? t("compact_opt_on") : t("compact_opt_off");
      for (const [v, label] of [
        ["inherit", t("compact_opt_inherit", { state: eff })],
        ["on", t("compact_opt_on")],
        ["off", t("compact_opt_off")],
      ] as const) {
        const o = document.createElement("option");
        o.value = v;
        o.textContent = label;
        cs.appendChild(o);
      }
      cs.value =
        cp.override?.enabled === undefined
          ? "inherit"
          : cp.override.enabled
            ? "on"
            : "off";
      cs.title = this.compactTitle(cp);
      cs.setAttribute("aria-label", t("compact_lbl"));
      cs.onchange = () => {
        const v = cs.value;
        const sid = app.current!.id;
        const sconn = app.current!.conn;
        call("set_config_option", {
          session: sid,
          config_id: "ac.compact_enabled",
          value: v,
        })
          .then(() => {
            // L'état effectif peut basculer (inherit → politique
            // agent/global) : session_info relit la vérité complète.
            void callBg<{ meta: SessionMeta }>("session_info", {
              session: sid,
              conn: sconn,
            })
              .then((i) => {
                if (app.current?.id === sid && i.meta.compact) {
                  app.current.compact = i.meta.compact;
                  this.updateHeader();
                  this.updateCtx();
                }
              })
              .catch(() => {});
          })
          .catch((e) => {
            showErr(String(e));
            this.updateHeader();
          });
      };
    } else {
      cs.hidden = true;
      cl.hidden = true;
    }

    // Autres options de config exposées par l'agent (ex. Devin : thought_level,
    // speed) — rendues dynamiquement, aucun hardcode.
    const dyn = $("dyn-opts");
    dyn.innerHTML = "";
    for (const o of copts) {
      if (o === modeOpt || o === modelOpt || o === boundThought || !(o.options?.length)) continue;
      const sel = document.createElement("select");
      sel.title = cfgOptTitle(o);
      sel.dataset.cfgid = o.id;
      for (const opt of o.options) {
        const el = document.createElement("option");
        el.value = opt.value;
        el.textContent = cfgValueLabel(o, opt.value, opt.name || opt.value);
        sel.appendChild(el);
      }
      sel.value = o.currentValue ?? "";
      sel.onchange = () =>
        call("set_config_option", {
          session: app.current!.id,
          config_id: o.id,
          value: sel.value,
        }).catch((e) => showErr(String(e)));
      dyn.appendChild(sel);
    }

    // #chat-opts vit dans #chat-opts-host (masqué) : plus de calcul de
    // visibilité du groupe — la feuille mobile et le panneau desktop
    // filtrent déjà les contrôles un à un via leur attribut `hidden`.
    this.updateLife();
    this.deps.afterHeader();
  }

  /** Bandeau d'état de cycle de vie au-dessus du composer (#493) :
   *  démarrage / morte / veille / compactage ont chacun leur indication
   *  visuelle ET l'action adaptée — « Relancer » après un agent mort
   *  (OOM, kill…), « Réveiller » pour une session endormie, spinner +
   *  libellé pendant le spawn. Masqué sur Android (barre + feuille
   *  Session ont leur propre rendu) et sans session. */
  private updateLife() {
    const bar = $("sess-life") as HTMLElement;
    const s = app.current;
    if (isAndroid() || !s) {
      bar.hidden = true;
      return;
    }
    const st = s.state ?? "";
    // « dead » = process réellement arrêté (dead/interrupted/failed).
    // « error » est à part : le process peut être encore vivant et le
    // démon gère certains kinds tout seul (rate_limit = attente avec
    // retry auto) — ne jamais affirmer « arrêté » ni pousser un restart
    // manuel dans ce cas (revue PR #561).
    const dead = st === "dead" || st === "interrupted" || st === "failed";
    const errored = st === "error";
    const errKind = s.last_error?.kind ?? "";
    // Reprise automatique : rate_limit (backoff provider) ET tout
    // kind porteur d'un retry_at futur (other transitoire borné,
    // #502 — même sémantique que dotKey) — le démon solde l'erreur
    // seul, pas de « Relancer » qui tuerait le retry en vol.
    // quota est bloqué jusqu'à action humaine (changement de
    // plan/profil ou envoi forcé) — pas d'attente passive (revue #561).
    const retryAt = s.last_error?.retry_at;
    const retryPending =
      typeof retryAt === "number" && retryAt * 1000 > Date.now();
    const rlWait = errored && (errKind === "rate_limit" || retryPending);
    const quota = errored && errKind === "quota";
    const asleep = st === "asleep" || st === "wait-asleep";
    const active = dead || errored || asleep || st === "starting" || st === "compacting";
    if (!active) {
      bar.hidden = true;
      return;
    }
    bar.hidden = false;
    const kind = dead ? "dead" : asleep ? "asleep" : rlWait ? "retry" : st;
    // Reprise auto : le bandeau affiche le compte à rebours quand
    // retry_at est connu — même vocabulaire « ↻ 4 min » que la ligne
    // sidebar (#510), cohérent avec l'icône clock déjà présente.
    const retryIn =
      rlWait && typeof retryAt === "number" && retryAt * 1000 > Date.now()
        ? ` · ${t("sess_retry_in", { d: fmtDur(retryAt - Date.now() / 1000) })}`
        : "";
    const txt =
      st === "starting" ? t("life_starting")
      : st === "compacting" ? t("life_compacting")
      : asleep ? t("life_asleep")
      : rlWait
        ? (errKind === "rate_limit" ? t("life_rl") : t("life_retry")) + retryIn
      : quota ? t("life_quota")
      : dead ? `${sessionStateLabel(st)} — ${t("life_dead")}`
      : errKind ? t("life_error_kind", { kind: errKind })
      : sessionStateLabel("error");
    const ic =
      st === "starting" || st === "compacting" ? "loader"
      : rlWait ? "clock"
      : dead || errored ? "warn"
      : "sleep";
    let html =
      `<div class="sl-row sl-${kind}">` +
      // data-lint-ok : ic-loader tourne — le bounding box transformé
      // (rotate) dépasse le cadre 14px selon l'angle, spill lint artefact.
      `<span class="sl-ic" data-lint-ok>${icon(ic)}</span>` +
      `<span class="sl-txt">${esc(txt)}</span>`;
    // Actions : relancer un process mort ou débloquer une erreur
    // (resume_session rejoue le spawn même si le process vivait —
    // valable aussi pour quota : « forced send, set_model or resume
    // to unblock »), réveiller une session endormie — jamais sur une
    // attente rate_limit que le démon solde seul.
    if (dead || asleep || (errored && !rlWait)) {
      html += `<button type="button" class="sl-act" data-life="resume">${esc(asleep ? t("life_wake") : t("resume"))}</button>`;
      // Échec d'auth : le dialogue guidé (login + reprise) est plus
      // efficace qu'un simple relancer — proposé quand le démon le connaît.
      if (errKind === "auth" && this.deps.authCapable(s.conn ?? "default")) {
        html += `<button type="button" class="sl-act" data-life="auth">${esc(t("auth_btn"))}</button>`;
      }
    }
    html += `</div>`;
    bar.innerHTML = html;
    bar.querySelectorAll<HTMLButtonElement>(".sl-act").forEach((b) => {
      b.onclick = () => {
        if (b.dataset.life === "auth") {
          $("btn-auth").click();
          return;
        }
        void this.lifeResume();
      };
    });
  }

  /** « Relancer » / « Réveiller » du bandeau lifecycle : même chemin que
   *  #btn-resume — resume_session (répond au spawn armé, #575) puis
   *  réouverture du journal : la bannière et les syslines « N events
   *  rejoués » suivent le chargement, qui peut durer des minutes. */
  private async lifeResume() {
    const s = app.current;
    if (!s) return;
    const bar = $("sess-life") as HTMLElement;
    const btns = [...bar.querySelectorAll<HTMLButtonElement>(".sl-act")];
    for (const b of btns) b.disabled = true;
    try {
      await call("resume_session", { session: s.id });
      await this.open(s.id, false, "", true);
    } catch (e) {
      showErr(String(e));
    } finally {
      for (const b of btns) b.disabled = false;
    }
  }

  private nearBottom() {
    return this.eventsEl.scrollHeight - this.eventsEl.scrollTop - this.eventsEl.clientHeight < 120;
  }

  scrollBottom() {
    this.eventsEl.scrollTop = this.eventsEl.scrollHeight;
    this.updateBottomBtn();
  }

  private updateBottomBtn() {
    const dist = this.eventsEl.scrollHeight - this.eventsEl.scrollTop - this.eventsEl.clientHeight;
    const b = $("btn-bottom");
    if (dist < 120 && !this.hasMoreNewer) {
      b.hidden = true;
      this.unseenBelow = 0;
      return;
    }
    b.hidden = false;
    // Vue ancrée : skip-down = retour au présent (recharge la queue du
    // journal) ; sinon down = simple scroll au dernier message rendu.
    b.title = t(this.hasMoreNewer ? "bottom_jump_title" : "bottom_title");
    b.innerHTML =
      icon(this.hasMoreNewer ? "skip-down" : "down") +
      (this.unseenBelow ? `<span class="cnt">${this.unseenBelow}</span>` : "");
  }

  /** Curseur de reprise : plus haut seq reçu en continu pour la
   *  conversation affichée. Les events ≤ curseur ont été reçus avec
   *  leur contenu (ou sont couverts par pendingLive/l'état restauré) ;
   *  au-delà, jamais observés — after_seq peut donc sauter tout le
   *  déjà-reçu sans perdre ni dupliquer. Un trou (refetch) borne le
   *  curseur sous lui tant que son contenu n'est pas revenu par une
   *  page events — sinon le subscribe sauterait l'event géant. */
  private rxCursor(): number {
    let m = this.rxTop;
    if (this.rxSkipBound > 0 && this.rxSkipBound < m) m = this.rxSkipBound;
    if (!this.rxHoles.size) return m;
    for (const h of this.rxHoles) if (h - 1 < m) m = h - 1;
    return m;
  }

  /** Solde le curseur après reconstruction réussie de la fenêtre de
   *  queue (recoverReplay, loadInitialWindow, loadLatest…) : la borne
   *  `skipped` tombe — le trou est livré s'il était dans la fenêtre,
   *  relégué à la pagination sinon — et les trous rxHoles ≤ topSeq
   *  deviennent pareil : leur contenu a été livré par les pages (sinon
   *  le trou serait déjà levé), est compacté ou est simplement plus
   *  ancien que la fenêtre → plus rien à borner, sinon chaque flap
   *  re-téléchargerait la même plage. Les trous > topSeq (marqueurs
   *  reçus pendant la reconstruction, au-delà de la fenêtre lue)
   *  restent bornants. */
  private settleRxThrough(topSeq: number) {
    this.rxSkipBound = 0;
    if (topSeq <= 0) return;
    for (const h of [...this.rxHoles]) if (h <= topSeq) this.rxHoles.delete(h);
  }

  /** Reset du curseur de reprise — changement de conversation ou de
   *  cycle de journal (les seqs repartent à 1 : l'ancien curseur
   *  sauterait le nouveau journal). */
  private resetRx() {
    this.rxTop = 0;
    this.rxHoles.clear();
    this.rxSkipBound = 0;
  }

  /** Enregistre un event observé pour le curseur de reprise — appelé à
   *  la RéCEPTION (appendEvent), pas au rendu : les events tamponnés
   *  (pendingLive/liveQueue), coalescés ou dédupliqués ont été reçus
   *  tout autant et n'ont pas à être rejoués. */
  private noteRx(ev: AcEvent) {
    const s = typeof ev.seq === "number" ? ev.seq : 0;
    if (!s) return;
    // Marqueur synthétique `refetch` (connect.rs, push >256 Kio) : le
    // contenu de l'event n'est PAS arrivé — son seq devient un trou
    // jusqu'à ce qu'une page events le livre (open forcé). Un
    // history_replayed journalisé, lui, est un vrai event.
    if (ev.type === "history_replayed" && ev.refetch === true) {
      this.rxHoles.add(s);
    } else {
      this.rxHoles.delete(s);
    }
    if (s > this.rxTop) this.rxTop = s;
  }

  appendEvent(ev: AcEvent, live: boolean) {
    this.noteRx(ev);
    // Highwater du subscribe courant (#565) — indépendant de la
    // télémétrie et des trous : tout PUSH reçu pendant l'open compte,
    // même bufferisé ou dédupliqué ensuite. Limité à live=true : les
    // pages `events` (recoverReplay, loadInitialWindow, scroll) passent
    // par ici avec live=false et ne doivent ni lever le plafond ni
    // solder le drain — leur contenu n'est pas le flux subscribe.
    if (
      live &&
      this.opening &&
      typeof ev.seq === "number" &&
      ev.seq > this.subRxTop
    ) {
      this.subRxTop = ev.seq;
    }
    // Solde du drain de replay (#565) — volontairement HORS du garde
    // telemetryActive() : la suspension du prefetch ne dépend pas de la
    // télémétrie. Le plafond atteint CÔTÉ PUSH = tout le rattrapage
    // subscribe est passé ; une page events (live=false) peut porter un
    // seq ≥ plafond sans que le flux replay soit vide.
    if (
      live &&
      this.replayDraining &&
      typeof ev.seq === "number" &&
      ev.seq >= this.replayCeil
    ) {
      this.replayDraining = false;
    }
    // Marque « first visible » de la timeline d'ouverture (#555) : le
    // premier event du rattrapage subscribe reçu — indication de
    // time-to-first-event, indépendante du rendu (frame suivante).
    if (live && !this.replayFirstNoted && this.replayCeil > 0 &&
        typeof ev.seq === "number" && ev.seq > this.replayFloor &&
        ev.seq <= this.replayCeil) {
      this.replayFirstNoted = true;
      probeOpen("first", telemetryActive() ? { n: 1, rx: wireBytes(ev) } : {});
    }
    // Télémétrie #554 : events du rattrapage `subscribe` — seq dans
    // (afterSeq, last_seq annoncé] et poussés en live. Comptés ICI à la
    // réception (une fois par push, avant tampons liveQueue/pendingLive
    // et dedup) : le volume reçu est la métrique, pas le rendu.
    if (live && telemetryActive() && typeof ev.seq === "number") {
      if (this.replayAnn > 0) {
        if (ev.seq > this.replayFloor && ev.seq <= this.replayCeil) {
          this.replayRxN++;
          this.replayRxBytes += wireBytes(ev);
        }
        // Drain = le flux ordonné par seq atteint last_seq annoncé :
        // les events live générés pendant replay_tail (hors compte
        // replay_events) et les seqs > ceil ne doivent pas déclencher
        // ni bloquer — seul le plafond franchi solde la fenêtre.
        if (!this.replayDoneSent && ev.seq >= this.replayCeil) {
          this.replayDoneSent = true;
          probeOpen("replay_done", { n: this.replayRxN, rx: this.replayRxBytes });
        }
      } else if (this.opening && !this.replayArmed) {
        // Réponse subscribe encore en vol : l'event ne peut pas être
        // classé — conservé pour réconciliation à l'arm (refs seulement,
        // wireBytes payé à l'arm pour les events du seul intervalle).
        this.openPendingRx.push(ev);
      }
    }
    // Live en vue directe : mise en file pour un rendu groupé à la
    // prochaine frame — la frappe clavier passe avant le paint, un
    // stream ne doit pas la retarder. Les autres chemins (replay,
    // tampon ancré/open) restent synchrones : déjà des batchs.
    if (live && !this.hasMoreNewer && !this.opening) {
      this.liveQueue.push(ev);
      if (this.liveQueue.length > 400) {
        // File anormalement pleine (rAF suspendu, onglet masqué) :
        // vider tout de suite plutôt que gonfler sans borne.
        this.flushLive();
      } else if (!this.liveRaf) {
        this.liveRaf = requestAnimationFrame(() => this.flushLive());
      }
      return;
    }
    this.appendEventNow(ev, live);
  }

  /** Rend les events live accumulés depuis le dernier frame, dans l'ordre
   *  d'arrivée (seq croissante garantie par le flux). */
  private flushLive() {
    if (this.liveRaf) {
      cancelAnimationFrame(this.liveRaf);
      this.liveRaf = 0;
    }
    const q = this.liveQueue;
    this.liveQueue = [];
    if (!q.length) return;
    // Sonde télémétrie (#297) : ce batch est LE point de mutation du fil
    // — sa durée + le nombre de nœuds rendus sont la métrique « DOM
    // flush » (le coût perçu pendant le stream).
    const t0 = telemetryActive() ? performance.now() : -1;
    // Coalescing par frame : les tool_call_update d'un même call_id sont
    // des snapshots cumulés de la sortie — les intermédiaires sans
    // contenu nouveau ne sont jamais visibles, les rendre coûterait un
    // layout chacun pour rien. Leurs seq avancent quand même
    // maxRendered (replay/trou comblé en dépendent). Mêmes règles que
    // journal/coalesce.rs côté démon : par call_id on garde le DERNIER
    // update, le DERNIER porteur de sortie (excerpt/blob/size) et le
    // DERNIER porteur de diff (canal indépendant — un update diff-only
    // ne supplante jamais le porteur d'excerpt). Sans ça, une
    // transition terminale sans contenu ferait perdre la sortie
    // accumulée de façon durable : rxTop a déjà compté le seq droppé
    // comme reçu, aucune reconnexion ne le rejouerait.
    const updKeep = new Set<number>();
    {
      const marks = new Map<string, { last: number; out?: number; diff?: number }>();
      for (let i = 0; i < q.length; i++) {
        const ev = q[i];
        if (ev.type !== "tool_call_update") continue;
        const cid = String(ev.call_id ?? "");
        let m = marks.get(cid);
        if (!m) marks.set(cid, (m = { last: i }));
        m.last = i;
        if (ev.excerpt != null || ev.blob != null || ev.size != null) m.out = i;
        if (ev.diff != null || ev.diff_blob != null || ev.diff_size != null) m.diff = i;
      }
      for (const m of marks.values()) {
        updKeep.add(m.last);
        if (m.out != null) updKeep.add(m.out);
        if (m.diff != null) updKeep.add(m.diff);
      }
    }
    // …sauf dans la fenêtre du replay `subscribe` : le backlog arrive en
    // pushes live et le démon y conserve volontairement PLUSIEURS updates
    // par call_id — dernier porteur de sortie, de diff, et transition
    // terminale souvent sans contenu (journal/coalesce.rs). Ne garder
    // que le dernier ferait perdre la sortie des outils terminés (le
    // rendu n'écrit l'excerpt que s'il est porté par l'update appliqué)
    // et sous-consommerait replayBudget — un event droppé n'atteint
    // jamais appendEventNow. Bornes instantanées : la fenêtre peut se
    // fermer en cours de batch (closeReplayWindow) sans requalifier ces
    // events, déjà identifiés comme du backlog.
    const rxFloor = this.replayFloor;
    const rxCeil = this.replayCeil;
    // « Stuck » lu UNE fois avant la frame : le flag ne bouge que sur
    // scroll (jamais pendant la boucle, single thread) — nearBottom()
    // réévalué ici perdrait l'état dès qu'une croissance async a ouvert
    // un écart > 120 px sans scroll de l'utilisateur.
    const batch = { near: this.stickBottom, appended: 0 };
    this.liveBatch = batch;
    try {
      for (let i = 0; i < q.length; i++) {
        const ev = q[i];
        const inRxWin = rxCeil > 0 && typeof ev.seq === "number" &&
          ev.seq > rxFloor && ev.seq <= rxCeil;
        if (
          ev.type === "tool_call_update" && !inRxWin &&
          !updKeep.has(i)
        ) {
          if (ev.seq > this.maxRendered) this.maxRendered = ev.seq;
          continue;
        }
        // Un event qui jette (render ou updateToolBlock) ne doit pas
        // manger le reste du batch : sans catch le finally s'exécute mais
        // tous les events suivants du frame sont perdus → vue figée,
        // perçue comme un crash. On loggue l'event fautif et on continue.
        try {
          this.appendEventNow(ev, true);
        } catch (err) {
          console.error(`[chat] appendEvent seq=${ev.seq} type=${ev.type}:`, err);
        }
      }
    } finally {
      this.liveBatch = null;
    }
    // Scroll/comptage « nouveaux » une fois par frame (était par event).
    if (batch.appended) {
      if (batch.near) this.scrollBottom();
      else {
        this.unseenBelow += batch.appended;
        this.updateBottomBtn();
      }
    }
    this.trimRendered();
    this.maybeFinishReplayHead();
    if (this.replayCeil > 0 && this.maxRendered >= this.replayCeil) {
      this.closeReplayWindow();
    }
    if (t0 >= 0) probeDomFlush(performance.now() - t0, batch.appended);
  }

  private appendEventNow(ev: AcEvent, live: boolean) {
    const buffered = live && (this.hasMoreNewer || this.opening);
    // La queue enregistre aussi les updates (dedup par seq) — sinon une
    // réouverture via tail rend les tool_call sans leur output streamé.
    // Exception : tant que la fenêtre n'est pas rendue (récupération de
    // rejeu en vol, ou échec l'ayant laissée vide — hasMoreNewer vrai,
    // maxRendered 0), les pushes live tamponnés ne remplissent PAS
    // tails — ils avanceraient le cache au-delà du trou et le prochain
    // open sauterait le manque. Ils sont repoussés à leur rendu
    // (flushPendingLive).
    if (
      app.current &&
      !(buffered && (this.replayRecovering || (this.hasMoreNewer && this.maxRendered === 0)))
    ) {
      this.tails.push(
        app.current.id,
        app.current.conn ?? "default",
        ev,
        app.current.native_session_id,
      );
    }
    // Vue ancrée (saut de recherche) ou rechargement en vol (open) :
    // l'event live n'est pas contigu avec le rendu — il est tamponné
    // jusqu'au retour au présent ; le compteur du bouton ⇥ reflète ce
    // qui attend (vue ancrée seulement — pendant open la gemme signale
    // déjà le chargement).
    if (buffered) {
      const lastP = this.pendingLive[this.pendingLive.length - 1];
      if (!lastP || ev.seq > lastP.seq) this.pendingLive.push(ev);
      if (!this.opening) {
        this.unseenBelow++;
        this.updateBottomBtn();
      }
      return;
    }
    // Consommation du budget de rattrapage : les `replay_events`
    // premiers pushes live sont le backlog subscribe — les suivants
    // sont du live postérieur. Compté ICI (et non à appendEvent) : les
    // tampons préservent l'ordre d'arrivée et le budget n'est armé
    // qu'à la réponse subscribe, avant le flush.
    const inBacklog = live && this.replayBudget > 0 &&
      (this.replayBudget--, true);
    // Dédup par seq : un event déjà rendu ne se re-rend JAMAIS — quel
    // que soit le chemin (push reçu pendant un open() en vol,
    // resubscribe/replay qui chevauche, double subscriber). Les
    // retraits (trim, remplacement pensée→message) sortent le seq du
    // set : un event évincé puis re-prépaginé re-rend normalement.
    // tool_call_update n'a pas de nœud propre → jamais dans le set,
    // son propre garde (updSeq) dédup les rejouées. Testé AVANT le cas
    // history_replayed : un marqueur déjà rendu ne doit pas re-déclencher
    // un open forcé.
    if (this.renderedSeqs.has(ev.seq)) return;
    // history_replayed live : fin d'un refill (fork/rebind) → la queue
    // est rechargée (open forcé, cache jeté). Sauf si le marqueur tombe
    // dans la fenêtre du replay `subscribe` : c'est un événement
    // journalisé rejoué par l'ouverture à froid — le recharger
    // rebouclerait (le reopen redemande la même fenêtre tant que le
    // marqueur y reste). Fenêtre close ou jamais armée → live = refill.
    // Le test est fait ICI, à la sortie des tampons : un marqueur
    // arrivé pendant l'open est classé une fois la fenêtre connue.
    // Exception : le marqueur synthétique `refetch` de la pompe Tauri
    // (push >256 Kio remplacé — connect.rs) n'est PAS journalisé : le
    // rechargement forcé reste obligatoire, fenêtre ou pas, sinon le
    // contenu de l'event géant n'est jamais récupéré.
    if (live && ev.type === "history_replayed") {
      const s = typeof ev.seq === "number" ? ev.seq : 0;
      const refetch = ev.refetch === true;
      // « Rejoué » = dans la fenêtre seq ET preuve : replay_to exact,
      // ou comptage backlog (replay_events) pour les démons sans
      // replay_to — un refill journalisé pendant read_tail a un seq
      // ≤ last_seq mais arrive APRÈS les replay_events premiers pushes.
      const replayed = !refetch && this.replayCeil > 0 &&
        s > this.replayFloor && s <= this.replayCeil &&
        (this.replayExact || inBacklog);
      if (!replayed) {
        const cur = app.current;
        if (cur) {
          // La tail empoisonnée par le refill : les events journal-only
          // (fork/rebind : journalisés SANS broadcast) n'y figurent
          // pas — elle ne garde que les syslines de progression et le
          // marqueur, avec des trous. L'open forcé l'accepterait (son
          // dernier seq = le marqueur = last_seq → écart 0) et le
          // subscribe ne rejouerait rien : l'historique refillé serait
          // définitivement perdu. Pour un refill ordinaire comme pour
          // un refetch géant (marqueur à la place du seq réel), elle
          // fait partie du cache à jeter — l'open relit le journal.
          this.tails.delete(cur.id);
          // L'open forcé ne doit pas relire la tail : non seulement
          // elle est trouée, mais le flush peut la repeupler
          // partiellement avant la lecture (events post-marqueur).
          this.skipTailFor = cur.id;
          if (refetch) {
            // Le push géant n'est récupérable que par `events` : le
            // replay subscribe le renverrait en push et la pompe le
            // remplacerait à nouveau par un marqueur — l'open saute
            // tail+replay (eventsWindowFor).
            this.eventsWindowFor = cur.id;
          }
          void this.open(cur.id, true, cur.conn ?? "");
        }
        return;
      }
    }
    // tool_call_update modifie le bloc existant (dedup par updSeq au
    // niveau du nœud — un update rejoué est sans effet).
    if (ev.type === "tool_call_update") {
      if (ev.seq > this.maxRendered) this.maxRendered = ev.seq;
      this.renderer.updateToolBlock(ev);
      this.maybeFinishReplayHead();
      if (this.replayCeil > 0 && this.maxRendered >= this.replayCeil) {
        this.closeReplayWindow();
      }
      return;
    }
    // Replay de resubscribe : un seq ≤ dernier rendu (et absent de
    // renderedSeqs — le cas couvert juste au-dessus) est un trou d'une
    // resync : inséré à sa position plutôt qu'en queue. Le test doit
    // lire maxRendered AVANT sa mise à jour par cet event.
    let insertAt: HTMLElement | null = null;
    if (live && ev.seq <= this.maxRendered) {
      for (const n of this.eventsEl.querySelectorAll<HTMLElement>(".ev")) {
        if (Number(n.dataset.seq ?? 0) > ev.seq) {
          insertAt = n;
          break;
        }
      }
    }
    if (ev.seq > this.maxRendered) this.maxRendered = ev.seq;
    // Event du rattrapage subscribe (fenêtre afterSeq→last_seq annoncé) :
    // jamais de lecture auto TTS dessus — ce n'est pas du flux live.
    // La fenêtre seq seule ne suffit pas sans replay_to : un event
    // journalisé pendant read_tail a un seq ≤ last_seq sans être dans
    // le backlog — il doit rester live (status/méta/TTS). Même preuve
    // que history_replayed : fenêtre exacte (replay_to) ou comptage
    // replay_events ; démon pré-#346 sans aucune mesure → fenêtré
    // legacy (comportement d'avant, rien à prouver).
    const replayEv = live && this.replayCeil > 0 &&
      ev.seq > this.replayFloor && ev.seq <= this.replayCeil &&
      (!this.replayCounted || this.replayExact || inBacklog);
    // La fenêtre de replay est soldée ICI, avant les early returns de
    // rendu (dedup texte « skip » plus bas) : un event au seq plafond
    // qui n'est pas rendu ne doit pas laisser le drain raté — sinon
    // plus de pagination auto après replay tronqué, plus de marqueur
    // de tête, et la classification replay/TTS reste prise dans
    // l'ancienne fenêtre (#619 revue). Après replayEv : l'event au
    // plafond reste classé rejeu le temps de son propre rendu.
    if (this.replayCeil > 0 && this.maxRendered >= this.replayCeil) {
      this.maybeFinishReplayHead();
      this.closeReplayWindow();
    }
    // Anti-doublon pensée/message : le même texte que le bloc texte
    // agent précédent (les events intermédiaires n'y coupent pas) n'est
    // pas rendu une seconde fois ; une pensée déjà affichée cède sa
    // place au message identique qui la suit (contenu canonique).
    // Réservé au flux de queue : pour un trou comblé en milieu de vue,
    // comparer à lastText (ancré en bas) est hors sujet — la dédup par
    // seq ci-dessus suffit.
    if (!insertAt && (ev.type === "agent_text" || ev.type === "agent_thought")) {
      const dup = this.renderer.textDup(ev);
      if (dup === "skip") return;
      if (dup && dup.isConnected) this.dropRendered(dup);
    }
    // Transport push ≠ fraîcheur : un event du rattrapage subscribe est
    // du journal — il se rend avec le chemin non-live (pas de bouton
    // watchdog actif, pas de last_error/alive périmés réécrits), comme
    // les pages events de l'ancien chargement initial.
    const node = this.renderer.render(ev, live && !replayEv);
    // Insertion en plein rendu (trou comblé) : compenser le scroll si le
    // point d'insertion est entièrement au-dessus du viewport — le
    // contenu visible ne doit pas bouger.
    const sh = this.eventsEl.scrollHeight;
    this.eventsEl.insertBefore(node, insertAt);
    this.renderedSeqs.add(ev.seq);
    // Repli « first visible » pour les events reçus avant l'armement de
    // la fenêtre (course Tauri : la pompe émet avant la réponse invoke)
    // — appendEvent ne pouvait pas encore les classer.
    if (replayEv && !this.replayFirstNoted) {
      this.replayFirstNoted = true;
      probeOpen("first", telemetryActive() ? { n: 1, rx: wireBytes(ev) } : {});
    }
    if (
      insertAt &&
      insertAt.getBoundingClientRect().bottom <
        this.eventsEl.getBoundingClientRect().top
    ) {
      this.eventsEl.scrollTop += this.eventsEl.scrollHeight - sh;
      // La compensation a bougé scrollTop : le flag « stuck » reste la
      // référence (sa sémantique ne dépend pas de la géométrie
      // instantanée — voir son commentaire de déclaration).
      if (this.liveBatch) this.liveBatch.near = this.stickBottom;
    }
    this.deps.pinsMark(node);
    // lastText reste ancré sur le dernier texte de la vue — un nœud
    // inséré en milieu de vue ne doit pas le ré-ancrer (la dédup texte
    // des events live suivants comparerait à un contenu hors flux).
    if (!insertAt) this.renderer.noteText(ev, node);
    // Message agent live en queue de fil (ni replay ni trou comblé ni
    // flush de tampon) → lecture auto TTS si le setting est actif
    // (no-op sinon/hors Android).
    if (live && !insertAt && ev.type === "agent_text" &&
        !this.suppressAutoRead && !replayEv) {
      this.deps.onAgentText(ev);
    }
    this.renderedCount++;
    if (ev.seq < this.minRendered) this.minRendered = ev.seq;
    if (ev.type === "tool_call") {
      this.renderer.toolBlocks.set(ev.call_id as string, node);
      this.renderer.flushToolUpdates(ev.call_id as string);
    }
    // Un trou comblé n'est pas du contenu neuf : ni scroll forcé ni
    // compteur d'invisibles. En batch (flushLive) la position est lue
    // une fois par frame et le scroll/le comptage sont différés à la
    // fin de la frame — nearBottom() par event forçait un layout
    // synchrone chacun (lag de frappe pendant le stream).
    if (live && !insertAt) {
      if (this.liveBatch) {
        this.liveBatch.appended++;
      } else if (this.stickBottom) {
        this.scrollBottom();
      } else {
        this.unseenBelow++;
        this.updateBottomBtn();
      }
    }
    if (!this.liveBatch) this.trimRendered();
    this.maybeFinishReplayHead();
    if (this.replayCeil > 0 && this.maxRendered >= this.replayCeil) {
      this.closeReplayWindow();
    }
  }

  /** La fenêtre de replay est franchie (maxRendered ≥ plafond annoncé) :
   *  plus rien à classer « rejeu » — TTS, first-visible, history_replayed.
   *  Si le journal dépasse la fenêtre (skipped > 0) et que le fil ne
   *  déborde pas — replay tronqué en octets côté démon → peu de nœuds
   *  rendus, sentinelle visible sans transition d'intersection — la
   *  pagination events reprend explicitement : sans ça l'observer ne se
   *  redéclenche jamais et le scroll-up n'a plus de prise (#555 revue). */
  private closeReplayWindow() {
    this.replayCeil = 0;
    this.replayFloor = 0;
    if (!this.hasMoreHistory) return;
    // La visibilité de la sentinelle n'est fiable qu'après le
    // scrollBottom de fin de batch : la mesurer ici (milieu de flush)
    // la verrait « visible » à tort sur un fil qui déborde et
    // déclencherait une page events inutile à chaque ouverture.
    requestAnimationFrame(() => {
      if (this.hasMoreHistory) void this.loadOlderPages();
    });
  }

  /** Drain du replay d'ouverture à froid : quand maxRendered a atteint
   *  le plafond annoncé et que le journal était intégralement dans la
   *  fenêtre (after=0, skipped=0), la tête est atteinte — pose le
   *  marqueur de début une fois le dernier event du batch rendu. */
  private maybeFinishReplayHead() {
    if (this.replayHeadPending && this.replayCeil > 0 &&
        this.maxRendered >= this.replayCeil) {
      this.replayHeadPending = false;
      this.showHistEnd();
    }
  }

  /** Retire un nœud déjà rendu — pensée doublon remplacée par le message
   *  identique (dedup). Même bookkeeping que trimRendered : compteur,
   *  borne min, compensation de scroll si le nœud est entièrement
   *  au-dessus du viewport. */
  private dropRendered(d: HTMLElement) {
    const above =
      d.getBoundingClientRect().bottom < this.eventsEl.getBoundingClientRect().top;
    const sh = this.eventsEl.scrollHeight;
    d.remove();
    this.renderedSeqs.delete(Number(d.dataset.seq ?? 0));
    if (above) this.eventsEl.scrollTop -= sh - this.eventsEl.scrollHeight;
    this.renderedCount--;
    if (Number(d.dataset.seq ?? 0) <= this.minRendered) {
      this.minRendered = Number(
        this.eventsEl.querySelector<HTMLElement>(".ev")?.dataset.seq ??
          Number.MAX_SAFE_INTEGER,
      );
    }
  }

  /** Supprime les plus anciens events rendus au-delà du cap (buffer).
   *  Un nœud n'est retiré qu'entièrement hors de vue avec un écran de
   *  marge : sans ça, garé dans l'historique, le prochain event live
   *  aspirait par le haut les pages tout juste chargées (tapis roulant
   *  — « le scroll-up ne charge rien »). Les nœuds hidden (rect nul)
   *  restent retirables : invisibles, jamais sous les yeux.
   *  Conséquence assumée : garé en tête, le cap devient mou — le DOM
   *  peut dépasser MAX_RENDERED tant que l'utilisateur y lit. */
  private trimRendered() {
    const topLimit =
      this.eventsEl.getBoundingClientRect().top - this.eventsEl.clientHeight;
    while (this.renderedCount > MAX_RENDERED) {
      const first = this.eventsEl.querySelector<HTMLElement>(".ev");
      if (!first) break;
      if (!first.hidden && first.getBoundingClientRect().bottom > topLimit) break;
      // retirer aussi son bloc de la map si tool_call
      for (const [k, v] of this.renderer.toolBlocks) if (v === first) this.renderer.toolBlocks.delete(k);
      // Suppression en haut → tout remonterait : compenser pour figer la vue.
      const sh = this.eventsEl.scrollHeight;
      first.remove();
      this.renderedSeqs.delete(Number(first.dataset.seq ?? 0));
      this.eventsEl.scrollTop -= sh - this.eventsEl.scrollHeight;
      this.renderedCount--;
      this.minRendered = Number(
        this.eventsEl.querySelector<HTMLElement>(".ev")?.dataset.seq ?? Number.MAX_SAFE_INTEGER,
      );
    }
  }

  private prependEvents(events: AcEvent[]) {
    if (!events.length) {
      this.hasMoreHistory = false;
      return;
    }
    const oldHeight = this.eventsEl.scrollHeight;
    // Ancre fixe = premier enfant « contenu » après la sentinelle (aujourd'hui
    // #empty-state, décor toujours en position 1 entre la sentinelle et le
    // 1er .ev) : insérer avant elle à chaque tour préserve l'ordre croissant
    // de la page. Les indicateurs de tête (#503 — chargement, début
    // d'historique) sont exclus : ce ne sont pas du contenu, et l'un
    // deviendrait sinon l'ancre et ne cesserait de couler.
    const anchor =
      Array.from(this.eventsEl.children).find(
        (n) => n !== this.sentinel && n !== this.histLoadingEl && n !== this.histEndEl,
      ) ?? null;
    const pageCalls: string[] = [];
    // Le run de syslines replié de la vue live ne doit pas absorber les
    // events de la page (seqs plus anciennes, insérés en tête) — on le
    // restaure tel quel en sortie de prepend.
    const savedRun = this.renderer.sysRun;
    this.renderer.inPrepend = true;
    try {
      for (const ev of events) {
        // Contenu reçu même si le nœud est dédupliqué ou sans rendu
        // propre — noteRx lève les trous rxHoles correspondants.
        this.noteRx(ev);
        if (this.renderedSeqs.has(ev.seq)) continue;
        if (ev.seq < this.minRendered) this.minRendered = ev.seq;
        if (ev.type === "tool_call_update") {
          this.renderer.updateToolBlock(ev); // pas de nœud : met à jour le bloc (ou stash)
          continue;
        }
        const node = this.renderer.render(ev, false);
        this.eventsEl.insertBefore(node, anchor);
        this.renderedSeqs.add(ev.seq);
        this.deps.pinsMark(node);
        this.renderedCount++;
        if (ev.type === "tool_call") {
          this.renderer.toolBlocks.set(ev.call_id as string, node);
          pageCalls.push(ev.call_id as string);
        }
      }
      // Les updates stashées sont plus récentes que la page → après la boucle.
      for (const id of pageCalls) this.renderer.flushToolUpdates(id);
      // garder la position visuelle
      this.eventsEl.scrollTop += this.eventsEl.scrollHeight - oldHeight;
      this.updateBottomBtn();
    } finally {
      this.renderer.inPrepend = false;
      this.renderer.sysRun = savedRun;
    }
  }

  // -------------------------------------------------------------------------
  // Saut de recherche : vue ancrée en plein journal + pagination avant
  // -------------------------------------------------------------------------

  /** Centre la vue sur un seq (résultat de recherche). Nœud déjà rendu →
   *  scroll simple ; sinon fenêtre chargée autour du seq — la vue devient
   *  « ancrée » : pagination avant au scroll bas, events live tamponnés. */
  async jumpToSeq(seq: number): Promise<boolean> {
    // Pas de saut pendant une récupération de rejeu : son clearConv
    // rendrait la récupération périmée et, si ses RPC échouent avant
    // clearConv, l'état resterait bloqué (replayRecovering coincé).
    if (this.replayRecovering) return false;
    if (!app.current) return false;
    const sid = app.current.id;
    const js = ++this.jumpSeq;
    const node = () => this.eventsEl.querySelector<HTMLElement>(`.ev[data-seq="${seq}"]`);
    const hit = node();
    if (hit) {
      this.scrollToNode(hit);
      return true;
    }
    // Tamponner les events live pendant le chargement de la fenêtre :
    // hasMoreNewer déroute appendEvent vers pendingLive — rien ne se
    // perd ni ne s'insère dans l'ancienne vue avant le clearConv.
    const wasAnchored = this.hasMoreNewer;
    this.hasMoreNewer = true;
    // File rAF d'abord : hasMoreNewer la déroute vers pendingLive, captée
    // par le snapshot ci-dessous — sinon clearConv la viderait et les
    // events live en vol seraient perdus (jamais rejoués).
    this.flushLive();
    const pending = this.pendingLive;
    try {
      const [before, after] = await Promise.all([
        callBg<{ events: AcEvent[] }>("events", {
          session: sid,
          before_seq: seq + 1, // exclusif → la page se termine sur le match
          limit: JUMP_BEFORE,
        }),
        callBg<{ events: AcEvent[]; last_seq: number }>("events", {
          session: sid,
          after_seq: seq,
          limit: JUMP_AFTER,
        }),
      ]);
      if (js !== this.jumpSeq || app.current?.id !== sid) {
        // Un saut plus récent ou un open a repris la main — hasMoreNewer/
        // pendingLive appartiennent à ce flux, ne pas les écraser.
        return false;
      }
      this.clearConv();
      for (const ev of [...before.events, ...after.events]) this.appendEvent(ev, false);
      // Tampon live accumulé pendant l'await : les events déjà couverts
      // par la fenêtre sautée sont droppés ; un seq > last_seq lu (event
      // arrivé après la requête) reste en attente et compte comme
      // contenu plus récent → la vue reste ancrée jusqu'à ⇥.
      this.pendingLive = pending.filter((e) => e.seq > this.maxRendered);
      this.unseenBelow = this.pendingLive.length;
      this.hasMoreNewer =
        this.maxRendered < after.last_seq || this.pendingLive.length > 0;
      // Fenêtre de recherche : si elle ne rejoint pas la fin du journal,
      // la frontière de cycle peut manquer → tool-active suspendu tant
      // que la vue est ancrée (re-synchronisé à la sortie d'ancre).
      this.renderer.setToolSuspended(this.hasMoreNewer);
      if (!this.hasMoreNewer) this.flushPendingLive();
      const target = node() ?? this.closestEv(seq);
      if (target) this.scrollToNode(target);
      else this.scrollBottom();
      return target != null;
    } catch (e) {
      // Échec avant tout clearConv : l'ancienne vue est intacte —
      // restaurer son état ; si elle était live, les events tamponnés
      // pendant l'await sont déversés plutôt que perdus.
      this.hasMoreNewer = wasAnchored;
      if (!this.hasMoreNewer) this.flushPendingLive();
      this.updateBottomBtn();
      bgErr("events", e, app.current?.conn ?? "");
      return false;
    }
  }

  /** Le bloc rendu le plus proche d'un seq — repli quand le match n'a pas
   *  de nœud propre (tool_call_update fusionné dans son bloc parent). */
  private closestEv(seq: number): HTMLElement | null {
    let best: HTMLElement | null = null;
    let bd = Number.MAX_SAFE_INTEGER;
    for (const n of this.eventsEl.querySelectorAll<HTMLElement>(".ev")) {
      const d = Math.abs(Number(n.dataset.seq ?? 0) - seq);
      if (d < bd) {
        bd = d;
        best = n;
      }
    }
    return best;
  }

  private scrollToNode(node: HTMLElement) {
    node.scrollIntoView({ block: "center" });
    node.classList.remove("hit-flash");
    void node.offsetWidth; // reflow : rejouer l'anim à chaque saut
    node.classList.add("hit-flash");
    this.updateBottomBtn();
  }

  /** Page suivante vers le présent (scroll bas en vue ancrée). */
  private async loadNewerPage() {
    // Pas de pagination « plus récent » pendant une récupération de
    // rejeu : hasMoreNewer y est vrai pour tamponner les pushes, et un
    // after_seq=maxRendered(=0) rendrait une queue trouée par-dessus la
    // fenêtre en cours de rechargement.
    if (!app.current || this.loadingPage || !this.hasMoreNewer ||
        this.replayRecovering) return;
    const sid = app.current.id;
    const js = this.jumpSeq;
    const ls = ++this.loadSeq;
    this.loadingPage = true;
    try {
      const page = await callBg<{ events: AcEvent[]; last_seq: number }>("events", {
        session: sid,
        after_seq: this.maxRendered,
        limit: PAGE,
      });
      if (app.current?.id !== sid || js !== this.jumpSeq) return;
      for (const ev of page.events) this.appendEvent(ev, false);
      if (this.maxRendered >= page.last_seq) {
        this.hasMoreNewer = false;
        // Retour au présent : la fenêtre couvre la fin du journal —
        // les frontières connues sont exactes, réarmer tool-active.
        this.renderer.setToolSuspended(false);
        this.flushPendingLive();
      }
    } catch (e) {
      bgErr("events", e, app.current?.conn ?? "");
    } finally {
      if (ls === this.loadSeq) this.loadingPage = false;
    }
  }

  /** Bouton ⇥ : recharge la queue du journal — sortie du mode ancré. */
  private async loadLatest() {
    if (!app.current) return;
    const sid = app.current.id;
    // File rAF d'abord : hasMoreNewer la déroute vers pendingLive, captée
    // par le snapshot — clearConv la viderait sinon avant le pendingLive
    // recréé (même garde que jumpToSeq).
    this.hasMoreNewer = true;
    this.flushLive();
    const pending = this.pendingLive;
    this.clearConv(); // remet hasMoreNewer à false
    this.hasMoreNewer = true; // les events live restent tamponnés pendant l'await
    const js = this.jumpSeq; // post-clearConv : un saut ultérieur invalide ce load
    this.showConvLoading(true);
    try {
      const page = await callBg<{ events: AcEvent[]; last_seq: number }>("events", {
        session: sid,
        limit: INITIAL_PAGE,
      });
      if (app.current?.id !== sid || js !== this.jumpSeq) return;
      for (const ev of page.events) this.appendEvent(ev, false);
      // Les events live arrivés pendant l'await sont restés tamponnés
      // dans pendingLive (clearConv l'a recréée) → concat, pas écrasement.
      this.pendingLive = [...pending, ...this.pendingLive];
      this.hasMoreNewer = false;
      this.renderer.setToolSuspended(false);
      this.scrollBottom();
      this.flushPendingLive();
      // Retour au présent = fenêtre de queue reconstruite : même
      // soldure du curseur que renderHistory (page events couvre la
      // fin du journal ; les trous ≤ son dernier seq sont soldés).
      const top = page.events.reduce((m, e) => Math.max(m, e.seq), 0);
      if (top) this.settleRxThrough(top);
    } catch (e) {
      // Échec : la vue est vide — les events tamponnés avant l'appel
      // retournent dans le buffer, ⇥ reste actif pour réessayer.
      this.pendingLive = [...pending, ...this.pendingLive];
      this.unseenBelow = this.pendingLive.length;
      this.updateBottomBtn();
      bgErr("events", e, app.current?.conn ?? "");
    } finally {
      this.showConvLoading(false);
    }
  }

  /** Déverse les events tamponnés en vue ancrée — ceux déjà recouverts
   *  par la fenêtre sont filtrés par seq (live append les rend en bas).
   *  Ce sont du replay/rattrapage (trou de subscribe, sortie d'ancre,
   *  fin d'open) : JAMAIS de lecture auto TTS dessus — seule la poussée
   *  live immédiate est candidate (suppressAutoRead). */
  private suppressAutoRead = false;
  private flushPendingLive() {
    const rest = this.pendingLive.filter((e) => e.seq > this.maxRendered);
    this.pendingLive = [];
    const t0 = telemetryActive() ? performance.now() : -1;
    this.suppressAutoRead = true;
    try {
      for (const ev of rest) this.appendEventNow(ev, true);
    } finally {
      this.suppressAutoRead = false;
    }
    if (t0 >= 0) probeDomFlush(performance.now() - t0, rest.length);
  }

  /** Menu contextuel « Copier » sur la sélection du fil (même composant
   *  #evctx que les menus session/fichier — action-sheet sur Android). */
  private openSelCtx(x: number, y: number, txt: string, msgEl?: HTMLElement) {
    const ctx = this.selCtx;
    ctx.innerHTML = "";
    menuBtn(ctx, t("copy"), "", () => {
      hideMenu(ctx, "evctx");
      void copyText(txt);
    });
    // Appui long Android avec sélection : les actions du message ciblé
    // complètent « Copier » (mêmes entrées que le menu sans sélection).
    if (msgEl && isAndroid()) msgMenuItems(ctx, msgEl);
    placeMenu(ctx, "evctx", x, y);
  }

  /** Clic droit / appui long sur un chemin de fichier du fil (.flink —
   *  lien [texte](path), chemin auto-linké, chemin en inline-code,
   *  refs dans les messages) : ouvrir dans le viewer AC, télécharger
   *  (même chaîne que l'explorateur), copier le chemin sans avoir à
   *  l'ouvrir ni le sélectionner. Deux variantes de copie quand le cwd
   *  de la session permet de résoudre : absolu (ctx_copy_path, comme le
   *  menu de l'explorateur) puis relatif au cwd. `~…` ou cwd inconnu →
   *  copie du chemin tel quel (ouverture/téléchargement délèguent la
   *  résolution au démon — download_path reste borné au workspace). */
  private openFileLinkCtx(x: number, y: number, raw: string) {
    const ctx = this.selCtx;
    ctx.innerHTML = "";
    menuBtn(ctx, t("ctx_open_file"), "", () => {
      hideMenu(ctx, "evctx");
      this.deps.openFile(raw);
    });
    menuBtn(ctx, t("ctx_download"), "", () => {
      hideMenu(ctx, "evctx");
      void this.deps.downloadFile(raw);
    });
    const cwd = app.current?.cwd ?? "";
    const abs = flinkAbsPath(raw, cwd);
    if (abs) {
      menuBtn(ctx, t("ctx_copy_path"), "", () => {
        hideMenu(ctx, "evctx");
        void copyText(abs);
      });
      const rel = flinkRelPath(abs, cwd);
      if (rel) {
        menuBtn(ctx, t("ctx_copy_path_rel"), "", () => {
          hideMenu(ctx, "evctx");
          void copyText(rel);
        });
      }
    } else {
      menuBtn(ctx, t("ctx_copy_path"), "", () => {
        hideMenu(ctx, "evctx");
        void copyText(raw);
      });
    }
    placeMenu(ctx, "evctx", x, y);
  }

  /** Clic droit / appui long sur un lien externe du fil (<a href>
   *  http(s)/mailto — liens md, URLs auto-liées, images cliquables) :
   *  copie de l'URL complète (jamais du texte affiché), ouverture dans
   *  le navigateur — redondante avec le clic gauche mais utile à
   *  l'appui long Android — et copie du libellé quand il diffère de
   *  l'URL (ex. [doc](https://…)). */
  private openLinkCtx(x: number, y: number, href: string, text: string) {
    const ctx = this.selCtx;
    ctx.innerHTML = "";
    menuBtn(ctx, t("ctx_copy_link"), "", () => {
      hideMenu(ctx, "evctx");
      void copyText(href);
    });
    const label = text.trim();
    if (label && label !== href) {
      menuBtn(ctx, t("ctx_copy_link_text"), "", () => {
        hideMenu(ctx, "evctx");
        void copyText(label);
      });
    }
    menuBtn(ctx, t("ctx_open_link"), "", () => {
      hideMenu(ctx, "evctx");
      void shellOpen(href);
    });
    placeMenu(ctx, "evctx", x, y);
  }

  /** Ctrl+A scopé au fil (#370) — appelé par le handler global de
   *  main.ts : WebKitGTK n'exécute pas le select-all natif hors contenu
   *  éditable. Renvoie true si la sélection/le focus touche #events
   *  (tout le fil est alors sélectionné) ; false sinon → le raccourci
   *  garde son comportement par défaut ailleurs. */
  selectAll(): boolean {
    const sel = getSelection();
    const node = sel?.anchorNode ?? document.activeElement;
    if (!node || !this.eventsEl.contains(node)) return false;
    sel?.selectAllChildren(this.eventsEl);
    return true;
  }

  /** Ligne système dans le fil (retourne l'élément pour mises à jour). */
  sysline(text: string, ic: IconName = "sys"): HTMLElement {
    const d = document.createElement("div");
    d.className = "ev sysline";
    d.innerHTML = `${icon(ic)} ${esc(text)}`;
    this.eventsEl.appendChild(d);
    this.scrollBottom();
    return d;
  }

  /** La sentinelle (tête de #events) est-elle dans le scrollport ? */
  private sentinelVisible() {
    const s = this.sentinel.getBoundingClientRect();
    const r = this.eventsEl.getBoundingClientRect();
    return s.bottom > r.top && s.top < r.bottom;
  }

  /** Rend une fenêtre d'historique : chunks[0] = page la plus récente
   *  (rendu en queue), les suivantes plus anciennes prependées au-dessus
   *  dans l'ordre — prependEvents ré-ancre sur children[1] à chaque
   *  appel. Retourne le dernier seq de la page récente — undefined si
   *  vide (l'appelant retombe sur la fin de fenêtre pour after_seq). */
  private renderHistory(
    chunks: AcEvent[][],
    histHead: boolean,
  ): number | undefined {
    const head = chunks.shift() ?? [];
    for (const ev of head) this.appendEvent(ev, false);
    for (const chunk of chunks) this.prependEvents(chunk);
    // Tête du journal déjà dans la fenêtre : la pagination scroll-up
    // n'a plus rien à chercher — marqueur de début (#503).
    if (histHead) {
      this.hasMoreHistory = false;
      this.showHistEnd();
    }
    this.scrollBottom();
    const top = head.length ? head[head.length - 1].seq : undefined;
    // Fenêtre de queue reconstruite par pages : soldure centralisée du
    // curseur (borne skipped + trous rxHoles couverts ou paginables).
    if (top != null) this.settleRxThrough(top);
    return top;
  }

  /** Fenêtre d'historique bornée : la borne OCTETS du démon (#415)
   *  tronque chaque page (`more`) — une queue de gros events (catalogues
   *  de modèles, diffs, sorties) peut renvoyer une poignée d'events pour
   *  une demande de INITIAL_PAGE. Sans repli, la fenêtre initiale tient
   *  en quelques nœuds, ne déborde pas et le scroll-up n'a plus de prise
   *  (sentinelle jamais visible). On pagine donc vers l'arrière jusqu'à
   *  fenêtre remplie ou tête du journal — borné à WINDOW_FILLS appels.
   *  `chunks` = pages du plus récent au plus ancien ; `head` = tête du
   *  journal atteinte (page courte sans troncuration, ou page vide). */
  private async historyChunks(sid: string, conn: string, beforeSeq?: number) {
    const chunks: AcEvent[][] = [];
    let cursor = beforeSeq;
    let fetched = 0;
    let head = false;
    for (let guard = 0; guard < WINDOW_FILLS && fetched < INITIAL_PAGE; guard++) {
      const page = await callBg<{ events: AcEvent[]; more?: boolean }>("events", {
        session: sid,
        // conn absente/vide → callBg injecte la conn affichée (comportement
        // historique de l'appel initial, qui ne la précisait pas).
        ...(conn ? { conn } : {}),
        ...(cursor != null ? { before_seq: cursor } : {}),
        limit: INITIAL_PAGE,
      });
      if (!page.events.length) {
        head = true;
        break;
      }
      chunks.push(page.events);
      fetched += page.events.length;
      if (page.events.length < INITIAL_PAGE && !page.more) {
        head = true;
        break;
      }
      cursor = page.events[0].seq; // avant_seq exclusif → pas de doublon
    }
    return { chunks, head };
  }

  /** Charge la fenêtre initiale par pages `events` : chemin des vieux
   *  démons (pas de capability subscribe_replay → appelé AVANT le
   *  subscribe) et des refetch géants (appelée APRÈS — les events live
   *  reçus pendant l'open restent tamponnés et l'ordre/dedup tiennent).
   *  Retourne le seq de tête rendu et `histHead` — l'appelant
   *  pages-avant-subscribe s'en sert pour placer afterSeq ; null si
   *  l'open a été supplanté. */
  private async loadInitialWindow(
    id: string, conn: string, seq: number,
  ): Promise<{ headSeq: number; histHead: boolean } | null> {
    this.hasMoreHistory = true;
    let chunks: AcEvent[][] = [];
    let histHead = false;
    try {
      ({ chunks, head: histHead } = await this.historyChunks(id, conn));
    } catch (e) {
      // Transitoire → silence : la vue reste vide mais le scroll-up peut
      // encore rattraper par events/before_seq.
      bgErr("events", e, conn);
    }
    if (seq !== this.openSeq || app.current?.id !== id) return null;
    // Télémétrie #554 : volume de la fenêtre d'historique — events et
    // octets estimés sur TOUTES les pages du remplissage.
    probeCache("tail", false);
    if (telemetryActive()) {
      let n = 0;
      let rx = 0;
      for (const c of chunks) {
        n += c.length;
        rx += wireBytes(c);
      }
      probeOpen("pages", { n, rx, note: "fallback" });
    }
    this.showConvLoading(false);
    return { headSeq: this.renderHistory(chunks, histHead) ?? 0, histHead };
  }

  /** Complète la fenêtre d'historique derrière une queue préfetchée :
   *  `before_seq` = premier seq rendu, limite INITIAL_PAGE — mêmes
   *  bornes que le chargement sans cache, mais sans bloquer le subscribe
   *  ni masquer la queue déjà affichée. */
  private async fillInitialBefore(id: string, beforeSeq: number, conn: string, openSeq: number) {
    const sid = id;
    const os = openSeq;
    const js = this.jumpSeq;
    const ls = ++this.loadSeq;
    this.loadingPage = true;
    try {
      const { chunks, head } = await this.historyChunks(sid, conn, beforeSeq);
      if (app.current?.id !== sid || os !== this.openSeq || js !== this.jumpSeq) return;
      // Du plus récent au plus ancien : chaque prepend se hisse au-dessus
      // du précédent (ancre children[1]) — l'ordre chronologique tient.
      for (const chunk of chunks) this.prependEvents(chunk);
      if (head) this.hasMoreHistory = false;
    } catch (e) {
      bgErr("events", e, conn);
    } finally {
      if (ls !== this.loadSeq) return;
      this.loadingPage = false;
      this.showHistLoading(false);
      // Tête du journal atteinte pendant le remplissage → marqueur de
      // début, plus rien à paginer. Sinon la sentinelle restée visible
      // (scroll-up anticipé) — ou le fill périmé au profit d'une autre
      // session : reprendre la pagination là où elle s'était arrêtée
      // sur le flag loadingPage.
      if (!this.hasMoreHistory) this.showHistEnd();
      else if (this.sentinelVisible()) void this.loadOlderPages();
    }
  }

  /** Charge les pages anciennes tant que la sentinelle reste visible.
   *  Une page peut ne produire AUCUN nœud — les rafales de
   *  tool_call_update (streaming d'outputs, ~50+ events d'affilée)
   *  n'ont pas de rendu : sans boucle, la sentinelle resterait dans le
   *  viewport et l'observer ne se redéclencherait jamais (il ne tire
   *  que sur changement d'intersection) → scroll-up mort. */
  private async loadOlderPages() {
    if (this.loadingPage || !app.current || !this.hasMoreHistory ||
        this.convLoadingEl?.isConnected || !this.sentinelVisible()) return;
    const sid = app.current.id;
    const js = this.jumpSeq;
    const ls = ++this.loadSeq;
    this.loadingPage = true;
    // Indicateur en tête du fil pendant toute la rafale de pages —
    // chaque aller-retour events peut prendre un moment (surtout via
    // tunnel) et le scroll-up était totalement muet (#503).
    this.showTopHistLoading(true);
    try {
      while (this.hasMoreHistory && this.sentinelVisible()) {
        const prevMin = this.minRendered;
        const page = await callBg<{ events: AcEvent[]; more?: boolean }>("events", {
          session: sid,
          before_seq: this.minRendered,
          limit: PAGE,
        });
        // Session changée ou saut de recherche pendant l'await → la page
        // est périmée pour la fenêtre reconstruite, ne pas l'insérer.
        if (app.current?.id !== sid || js !== this.jumpSeq) return;
        this.prependEvents(page.events);
        // Page courte = tête du journal atteinte (trous de compaction
        // inclus : le démon rend ce qui reste, jamais plus) — rien de
        // plus ancien à chercher. `more` = troncature par borne
        // d'octets côté démon (#302) : la suite existe, on continue.
        if (page.events.length < PAGE && !page.more) this.hasMoreHistory = false;
        // Garde-fou : la progression repose sur le contrat « page
        // strictement < before_seq » → minRendered décroît à chaque
        // tour ; sans ça la boucle enverrait des RPC à l'infini.
        if (this.minRendered >= prevMin) break;
      }
    } catch (e) {
      bgErr("events", e, app.current?.conn ?? "");
    } finally {
      if (ls === this.loadSeq) {
        this.loadingPage = false;
        this.showTopHistLoading(false);
        // Tête du journal atteinte → le marqueur de début remplace
        // l'indicateur : l'utilisateur sait qu'il n'y a plus rien à
        // charger plutôt que de douter d'un scroll muet.
        if (!this.hasMoreHistory) this.showHistEnd();
      }
    }
  }

  /** Aligne les cibles du ResizeObserver sticky sur les enfants
   *  actuels de #events (ajouts ET retraits — unobserve des nœuds
   *  détachés, sinon le RO les garderait vivants indéfiniment). */
  private syncStickTargets() {
    if (!this.stickRO) return;
    const cur = new Set<Element>(Array.from(this.eventsEl.children));
    for (const n of this.stickObserved) {
      if (!cur.has(n)) {
        this.stickRO.unobserve(n);
        this.stickObserved.delete(n);
      }
    }
    for (const n of cur) {
      if (!this.stickObserved.has(n)) {
        this.stickRO.observe(n);
        this.stickObserved.add(n);
      }
    }
  }

  init() {
    // Sticky-bottom : croissance async du contenu (images lazy, <details>,
    // rendu différé) APRÈS le scrollBottom du batch — le scrollport ne
    // change pas de taille, seuls ses enfants grandissent : on les
    // observe un par un. Le MutationObserver maintient la liste des
    // cibles sans instrumentation des points d'insertion/suppression.
    this.stickRO = new ResizeObserver(() => {
      // Vue ancrée : pas de suivi automatique (cf. hasMoreNewer).
      if (this.stickBottom && !this.hasMoreNewer) this.scrollBottom();
    });
    new MutationObserver(() => this.syncStickTargets()).observe(this.eventsEl, {
      childList: true,
    });
    this.syncStickTargets();

    // Scroll : chargement des pages anciennes via sentinel
    const observer = new IntersectionObserver((entries) => {
      if (entries[0].isIntersecting) void this.loadOlderPages();
    });
    observer.observe(this.sentinel);

    this.eventsEl.addEventListener("scroll", () => {
      this.updateBottomBtn();
      // Le flag « stuck » suit la position AFFICHÉE : tout scroll qui
      // finit en bas (manuel, scrollBottom, compensation de trim/prepend
      // qui préserve le bas) re-sticke ; tout scroll qui n'y finit pas
      // (remontée volontaire, saut de recherche) décolle. Les événements
      // scroll sont dispatchés après layout → la géométrie lue ici est
      // déjà la position finale du geste.
      this.stickBottom = this.nearBottom();
      // Pagination avant (vue ancrée) : le fond de la fenêtre est atteint
      // et du contenu plus récent existe → charger la page suivante.
      if (this.hasMoreNewer && this.nearBottom()) void this.loadNewerPage();
    });
    $("btn-bottom").onclick = () => {
      if (this.hasMoreNewer) void this.loadLatest();
      else this.eventsEl.scrollTo({ top: this.eventsEl.scrollHeight, behavior: "smooth" });
    };
    // Clic droit sur une sélection du fil → menu « Copier » (le handler
    // global de main.ts avale le contextmenu hors sélection — sans ça le
    // texte de la discussion n'était pas copiable). Android : appui long
    // sur un message = contextmenu — avec sélection les actions de
    // message s'ajoutent à « Copier », sans sélection elles les remplacent
    // (S4 — les boutons survol .pin-tag/.msg-tts sont masqués).
    this.eventsEl.addEventListener("contextmenu", (e) => {
      const msgEl = (e.target as HTMLElement).closest<HTMLElement>(".ev.msg");
      const sel = getSelection();
      const txt =
        sel && !sel.isCollapsed && this.eventsEl.contains(sel.anchorNode)
          ? sel.toString()
          : "";
      if (txt.trim()) {
        e.preventDefault();
        e.stopPropagation();
        this.openSelCtx(e.clientX, e.clientY, txt, msgEl ?? undefined);
        return;
      }
      // Lien fichier du fil → menu « copier le chemin » (avant la branche
      // Android : l'appui long dessus ouvre le même menu).
      const flink = (e.target as HTMLElement).closest<HTMLElement>(".flink");
      if (flink?.dataset.path) {
        e.preventDefault();
        e.stopPropagation();
        this.openFileLinkCtx(e.clientX, e.clientY, flink.dataset.path);
        return;
      }
      // Lien externe du fil → menu « copier le lien » (avant la branche
      // Android : l'appui long dessus ouvre le même menu). Seuls les
      // schémas réellement ouverts au clic (initExternalLinks) ont un
      // menu — ancres #…, file:, agentcontrol:… gardent le
      // comportement existant (clic = copie + toast).
      const link = (e.target as HTMLElement).closest<HTMLAnchorElement>("a[href]");
      const href = link?.getAttribute("href")?.trim() ?? "";
      if (link && /^(?:https?|mailto):/i.test(href)) {
        e.preventDefault();
        e.stopPropagation();
        this.openLinkCtx(e.clientX, e.clientY, href, link.textContent ?? "");
        return;
      }
      if (isAndroid() && msgEl) {
        e.preventDefault();
        e.stopPropagation();
        openMsgCtx(e.clientX, e.clientY, msgEl);
      }
    });
    // Fermeture du menu « Copier » : clic ailleurs / Échap / scroll du
    // fil — même contrat que #fctx/#sctx (un clic DANS le menu ne doit
    // pas le fermer avant l'action du bouton).
    this.selCtx.addEventListener("click", (e) => e.stopPropagation());
    window.addEventListener("click", () => hideMenu(this.selCtx, "evctx"));
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape") hideMenu(this.selCtx, "evctx");
    });
    this.eventsEl.addEventListener("scroll", () => hideMenu(this.selCtx, "evctx"));
    // Image cassée (404, hôte inaccessible…) → on la remplace par son texte/URL,
    // l'<a> englobant reste cliquable. capture=true : error ne bubble pas.
    this.eventsEl.addEventListener(
      "error",
      (e) => {
        const img = e.target;
        if (img instanceof HTMLImageElement && img.classList.contains("md-img"))
          img.replaceWith(img.alt || img.src);
      },
      true,
    );
    // Placeholder image distante (réglage « au clic », N6) : l'<img> n'est
    // insérée qu'au geste — jamais de requête au simple affichage.
    this.eventsEl.addEventListener("click", (e) => {
      if (expandImgPh(e.target as HTMLElement)) e.preventDefault();
    });
    // Boot : écran d'accueil avant la première réponse de list_sessions.
    this.updateEmptyState();
    // Prefetch des queues des sessions actives (#419) — intervalle
    // réglable (ac-prefetch-ms, 0 = off), relu à chaque tick.
    this.prefetch.start();
  }

  /** Vrai tant que la session visible charge ou rejoue — le prefetch
   *  (#565) suspend ses requêtes de fond pendant ce temps. Le drain du
   *  replay subscribe est borné par REPLAY_DRAIN_MAX_MS pour ne pas
   *  couper le préchargement si le plafond n'est jamais atteint
   *  (events perdus, drain mort-né). */
  private prefetchBusy(): boolean {
    if (this.opening || this.replayRecovering) return true;
    return (
      this.replayDraining &&
      Date.now() - this.replayDrainAt < REPLAY_DRAIN_MAX_MS
    );
  }
}
