// ---------------------------------------------------------------------------
// Bootstrap : câble les modules entre eux. Le comportement vit dans
//   core/      — helpers DOM, RPC, état transversal, chrome, formatage, conns
//   ui/        — pile d'overlays Android + menus contextuels partagés
//   features/  — connexions, sidebar, vue conversation, composer, fichiers,
//                dialogues, barre de statut, mise à jour
// ---------------------------------------------------------------------------

import "./styles.css";
import "./mesh-bg.ts";
import { invoke, listen, isWeb } from "./core/bridge";
import { $, logUi, notify, copyText } from "./core/dom";
import { app } from "./core/state";
import { call, callBg, initRpc } from "./core/rpc";
import { initModalGuard } from "./core/modal";
import { connKeyOf, connLabel } from "./core/conn";
import {
  applyTheme,
  applyAccent,
  accentPref,
  accentOf,
  applyAccentStrong,
  themePref,
  accentStrongPref,
  applyConnChrome,
  initGems,
  initPlatform,
  isAndroid,
  initWindowChrome,
  initExternalLinks,
  shellOpen,
  appInForeground,
} from "./core/chrome";
import { nav } from "./ui/nav";
import { hydrateIcons } from "./ui/icons";
import { initStatus, type HostStats } from "./features/status";
import { initMemDialog } from "./features/meminfo";
import { checkBootUpdate, openAbout } from "./features/update";
import { syncStaleDaemon } from "./features/daemon-stale";
import { UpdatesPanel } from "./features/updates-panel";
import { OptionsMenu } from "./features/options-menu";
import { initUnsavedDialog } from "./core/unsaved";
import { fitViewTabs, initViewTabsFit } from "./ui/fit-tabs";
import { initModelBar } from "./features/modelbar";
import { initChatHead, syncChatHead } from "./features/chat-head";
import { updateQuotaBadge } from "./features/quota-protect";
import { initBypassDialog } from "./features/bypass";
import { initModelCosts } from "./features/modelcosts";
import { initModelCatalog } from "./features/modelcatalog";
import { initFusionDialog, openFusion } from "./features/fusion-dialog";
import { GroupStore } from "./features/groups";
import { NewSessionDialog } from "./features/new-session";
import { AgentCapsDialog } from "./features/agentcaps";
import { AuthDialog } from "./features/auth";
import { ConnectionManager } from "./features/connections";
import { ConnView } from "./features/conn-view";
import { EventRenderer } from "./features/event-renderers";
import { ChatView } from "./features/chat-view";
import { SessionSearch } from "./features/search";
import { Sidebar } from "./features/sidebar";
import { Composer } from "./features/composer";
import { FileExplorer } from "./features/files";
import { QuickOpen } from "./features/quickopen";
import { MapView } from "./features/map-view";
import { TermPanel } from "./features/terminal";
import { SettingsPanel } from "./features/settings";
import { Tts } from "./features/tts";
import { annotateStatsCost } from "./features/sessionstats";
import { ComponentsPanel, ORCH_COMPONENT } from "./features/components";
import { LogsPanel } from "./features/logs";
import { StatsPanel } from "./features/usage-stats";
import { PluginView } from "./features/plugin-view";
import { stateDiff } from "./features/state-diff";
import { sounds } from "./features/sounds";
import { notifications } from "./features/notifications";
import { initFirstPost } from "./features/first-post";
import { initSessionBar, renderSessionBar } from "./mobile/session-bar";
import { initSessionSheet, openSessionSheet } from "./mobile/session-sheet";
import { initConnSheet } from "./mobile/conn-sheet";
import { initHomeShell, syncHomeConn } from "./mobile/shell";
import { initInbox } from "./mobile/inbox";
import { initGestures } from "./mobile/gestures";
import { initMapGestures } from "./mobile/map-gestures";
import { initPermDock } from "./mobile/perm-dock";
import { initComposerMobile } from "./mobile/composer-mobile";
import { initSettingsMobile } from "./mobile/settings-mobile";
import { tick } from "./mobile/haptics";
import { initToolRuns } from "./mobile/tool-runs";
import { initTermKeys } from "./mobile/term-keys";
import { appMenuItems } from "./mobile/app-menu";
import { Pins } from "./features/pins";
import { Steps, type SessionStep } from "./features/steps";
import { initTelemetry } from "./features/telemetry";
import { applyReadWidth, initReadColGrip } from "./core/readwidth";
import { initLang, t, applyStatic } from "./i18n";
import { engineReport, debugNoCv } from "./core/engine";
import type { AcEvent, SavedConn, SessionMeta } from "./core/types";

// Thème + langue persistés (localStorage), appliqués au boot
initLang();
applyTheme(themePref());
// Accent appliqué au boot, avant le premier rendu utile (pas de flash).
applyAccent(accentPref());
// Intensité d'accent — dimension orthogonale, classe accent-strong.
applyAccentStrong(accentStrongPref(), false);
// Largeur de colonne de lecture (préférence locale « ac-read-w », #457) —
// variables posées avant le premier rendu, comme le thème.
applyReadWidth();
applyStatic();
// Capacités du moteur de rendu (field-sizing / content-visibility /
// contain) — détectées au boot, loguées et affichées dans « À propos »
// : indispensable pour trancher « le fix est-il actif sur CE webview ? »
// (#294). `ac-nocv` (localStorage) neutralise content-visibility pour
// reproduire un vieux WebKitGTK sur un navigateur moderne.
if (debugNoCv()) document.documentElement.classList.add("nocv");
logUi("info", `engine: ${engineReport()}`);
initGems();
initPlatform();
initWindowChrome();
initExternalLinks();
// Spike ac-stt : prouve la jonction webview → plugin (Kotlin `SttPlugin`
// sur Android, stub Rust sur desktop, stub bridge en web).
invoke("plugin:ac-stt|stt_ping")
  .then((r) => console.debug("[stt] ping:", r))
  .catch((e) => console.warn("[stt] ping failed:", e));
// Core : état moteur/modèle/permission au boot — diagnostic logcat du
// chantier core (le bouton mic arrive avec l'item UX).
invoke("plugin:ac-stt|stt_state")
  .then((r) => console.debug("[stt] state:", r))
  .catch((e) => console.warn("[stt] state failed:", e));
// Log open/close des modals + watchdog anti-gel (dialog invisible, inert
// résiduel) — avant tout showModal pour tracer aussi les dialogs du boot.
initModalGuard();

// Le menu natif du clic droit n'a pas de sens dans l'app — chaque menu
// contextuel custom gère son propre preventDefault/stopPropagation.
// Exception : une sélection de texte active → on laisse passer l'event
// (WebView2/Android exposent un menu natif avec « Copier » ; le chat a
// en plus son propre menu « Copier » sur #events).
window.addEventListener("contextmenu", (e) => {
  if (window.getSelection()?.toString()) return;
  e.preventDefault();
});

// Modèle multi-instances : cette instance se lie à UNE connexion — celle
// demandée par --conn <clé> (spawn_instance d'une autre instance), sinon
// la dernière utilisée (1re entrée de connections.json). Son accent
// éventuel est posé avant le premier rendu utile (pas de flash de la
// couleur par défaut) ; le connect auto lui-même part en fin de boot.
const [cliConn, savedConns, otherInstances] = await Promise.all([
  invoke<string | null>("cli_conn").catch(() => null),
  invoke<SavedConn[]>("saved_connections").catch(() => [] as SavedConn[]),
  // Garde « seconde instance » : une autre instance vivante → l'auto-
  // connexion est suspendue (deux clients passifs sur la même conn se
  // concurrencent — flap de transport, notifications doublées). Un
  // --conn/AGENTCONTROL_CONN explicite reste honoré : c'est le spawn
  // délibéré de la multi-instance. Web/Android : mono-processus.
  isWeb || isAndroid()
    ? Promise.resolve([] as unknown[])
    : invoke<unknown[]>("other_instances").catch(() => [] as unknown[]),
]);
const bootConn =
  (cliConn ? savedConns.find((c) => connKeyOf(c, isAndroid()) === cliConn) : undefined) ??
  savedConns[0];
// Auto-connexion suspendue : instance déjà vivante et aucune directive
// explicite — la connexion manuelle reste possible.
const autoSuppressed = cliConn == null && otherInstances.length > 0;
// Ne teinter que si un bind va réellement suivre — avec autoconnect off,
// auto supprimé ou sans --conn, aucune conn ne sera liée : pas de couleur
// mensongère.
const willConnect =
  cliConn != null || isWeb || (!autoSuppressed && localStorage.getItem("ac-autoconnect") !== "0");
const bootAccent = accentOf(bootConn?.color);
if (willConnect && bootAccent) applyAccent(bootAccent, false);

// --- Features stateful -------------------------------------------------------

const conns = new ConnectionManager();
const groups = new GroupStore();
const renderer = new EventRenderer();
const chat = new ChatView();
const sidebar = new Sidebar();
const composer = new Composer();
const files = new FileExplorer();
const quick = new QuickOpen();
const map = new MapView();
const term = new TermPanel();
const connView = new ConnView();
const newSess = new NewSessionDialog();
const agentCaps = new AgentCapsDialog();
const authDialog = new AuthDialog();
const settings = new SettingsPanel();
const tts = new Tts();
const comps = new ComponentsPanel();
const logsPanel = new LogsPanel();
const statsPanel = new StatsPanel();
const pluginViews = new PluginView();
const search = new SessionSearch();
const pins = new Pins();
const steps = new Steps();

// call() a besoin de la conn courante + des états live — injectés pour éviter
// l'import inverse core → features.
initRpc({
  currentConn: () => app.current?.conn,
  connState: (k) => conns.state(k),
  connGone: (k) => conns.isGone(k),
});

chat.bind(renderer, {
  setActiveRow: (id) => sidebar.setActiveRow(id),
  refresh: () => sidebar.refresh(),
  refreshQueue: () => composer.refreshQueue(),
  syncAltBtn: () => composer.syncAltBtn(),
  onSessionOpened: () => {
    // Pile de navigation mobile : l'écran Session glisse sur l'accueil —
    // point unique qui couvre tous les chemins d'ouverture (liste,
    // notif, carte du diagramme, puce de session des PRs, « À traiter »).
    nav.enterSession();
    files.onSessionOpened();
    term.onSessionSwitched();
    pins.sessionOpened();
    steps.sessionOpened();
  },
  // Navigation utilisateur (open(nav=true), tiré au début de open) :
  // une vue plein #chat (Dépôts/Backlog) masquerait la session →
  // retour immédiat à agents, même si le chargement échoue ensuite.
  onSessionNav: () => sidebar.noteSessionOpened(),
  onSessionChanged: () => {
    search.onSessionChanged();
    composer.sessionChanged();
    pins.sessionChanged();
    steps.sessionChanged();
    // Une voix qui commente un journal qu'on a quitté = bug UX → stop.
    tts.sessionChanged();
  },
  onAgentText: (ev) => tts.onAgentText(ev),
  onSessionGone: (id) => composer.dropSession(id),
  connCount: () => conns.knownConns().length,
  connsDownOrNone: () => !conns.anyUp(),
  connHome: () => connView.maybeAutoShow(),
  firstPostCapable: (c) => conns.rpcCapable(c, "first_post", "first_post"),
  termCapable: (c) => conns.rpcCapable(c, "term_open", "terminal"),
  pinCapable: (c) => conns.rpcCapable(c, "list_pinned", "pinned"),
  stepsCapable: (c) => conns.rpcCapable(c, "session_set_steps", "steps"),
  stepsActive: () => steps.active(),
  capsCapable: (c) => conns.rpcCapable(c, "refresh_agent_caps", "agent_caps"),
  authCapable: (c) => conns.rpcCapable(c, "auth_agent_status", "auth_agents"),
  replayCapable: (c) => conns.cap(c)?.subscribe_replay === true,
  // Menu « Ouvrir / Télécharger » des .flink du fil — mêmes actions
  // que le clic gauche et le menu de l'explorateur.
  openFile: (p) => void files.openFilePanel(p),
  downloadFile: (p) => void files.downloadLinkPath(p),
  pinsMark: (el) => pins.markNode(el),
  afterHeader: () => { renderSessionBar(); syncChatHead(); updateQuotaBadge(); },
});
// La pastille protection quota se résout en async APRÈS afterHeader —
// la barre session mobile (rendue avant) est re-rendue à l'arrivée.
window.addEventListener("ac-qp-badge", () => renderSessionBar());
search.bind({ jumpToSeq: (seq) => chat.jumpToSeq(seq) });
pins.bind({
  capable: (c) => conns.rpcCapable(c, "list_pinned", "pinned"),
  jumpToSeq: (seq) => chat.jumpToSeq(seq),
});
// Steps n'a pas besoin de deps injectées — la capability gate vit dans
// chat.updateHeader (btn-steps) et le sheet ⋮.
// Debounce des re-sondes catalogue (#523) : commands_snapshot et
// config_snapshot arrivent en rafale au spawn — une seule requête
// session_info suffit pour les deux.
let catalogsDebounce: ReturnType<typeof setTimeout> | undefined;
renderer.bind({
  metaChanged: () => chat.updateHeader(),
  ctxChanged: () => {
    chat.updateCtx();
    chat.updateRateLimit();
    chat.updateConsumption();
    // Jauge/conso mobile (#543) : les events usage_update /
    // consumption_update / rate_limit ne passent pas par updateHeader
    // — sans ce render la barre et la feuille Session resteraient
    // figées pendant un long tour là où le desktop bouge.
    renderSessionBar();
  },
  statusChanged: () => void sidebar.refresh(),
  openSession: (id) => void chat.open(id, false, "", true),
  agentText: (el, ev) => tts.attachMsg(el, ev),
  statsCost: (el, ev) => annotateStatsCost(el, ev),
  // #523 — sysline catalogue live (commands_snapshot/config_snapshot) :
  // le payload n'est plus poussé dans l'event, session_info (catalogs
  // fusionnés via session_catalogs) fournit les listes fraîches.
  catalogsChanged: () => {
    clearTimeout(catalogsDebounce);
    catalogsDebounce = setTimeout(() => {
      const s = app.current;
      if (!s) return;
      const sid = s.id;
      void callBg<{ meta: SessionMeta }>("session_info", {
        session: sid,
        conn: s.conn,
      })
        .then((info) => {
          const cur = app.current;
          if (!cur || cur.id !== sid) return;
          // Un tableau vide peut être un catalogue élidé dont la
          // fusion session_catalogs a échoué — ne pas écraser des
          // listes précédemment valides par du vide (revue #588).
          const keepOr = <T,>(v: T[] | undefined, cur_: T[]) =>
            v && v.length ? v : cur_;
          cur.available_commands = keepOr(info.meta.available_commands, cur.available_commands ?? []);
          cur.config_options = keepOr(info.meta.config_options, cur.config_options ?? []);
          cur.available_models = keepOr(info.meta.available_models, cur.available_models ?? []);
          cur.available_modes = keepOr(info.meta.available_modes, cur.available_modes ?? []);
          cur.advisor_models = keepOr(info.meta.advisor_models, cur.advisor_models ?? []);
          cur.mode = info.meta.mode;
          cur.model = info.meta.model;
          chat.updateHeader();
        })
        .catch(() => {});
    }, 400);
  },
});
// Canaux d'alerte branchés sur le diff partagé (state-diff) — sons et
// notifications OS restent indépendants mais voient les mêmes transitions.
// Question entrante au premier plan → vibration courte (Y4, Android
// seul — en arrière-plan c'est la notif OS qui porte le signal).
stateDiff.onTransition((kind) => sounds.alert(kind));
stateDiff.onTransition((kind) => {
  if (kind === "question" && appInForeground()) tick("alert");
});
stateDiff.onTransition((kind, s) => notifications.alert(kind, s));
// Annulation des notifs OS quand leur condition se résout (#184) :
// sortie de waiting_input → la « question » n'a plus lieu d'être ;
// session disparue de la liste → plus aucune notif ne la concerne.
stateDiff.onRawTransition((prev, s) => {
  if (prev === "waiting_input" && s.state !== "waiting_input") {
    notifications.questionResolved(s);
  }
});
stateDiff.onGone((key) => notifications.sessionGone(key));
notifications.bind({
  connCount: () => conns.knownConns().length,
  connState: (k) => conns.state(k),
  // Clic sur la notif → même trajet qu'une ouverture depuis la sidebar :
  // les overlays de #chat doivent d'abord sortir (motif newSess.openSession).
  openSession: (id, conn) => {
    settings.close();
    connView.close();
    map.close();
    comps.close();
    logsPanel.close();
    statsPanel.close();
    pluginViews.close();
    void chat.open(id, false, conn, true);
  },
});
sidebar.bind(conns, groups, newSess, chat, settings, connView, comps, map, logsPanel, pluginViews, statsPanel);
// Ouverture d'un panneau plein #chat (Dépôts/Backlog) : la barre de
// recherche n'a pas de close() dans closeChatOverlays — on la ferme
// explicitement pour qu'elle ne réapparaisse pas sous le panneau ;
// le panneau fichiers en mode overlay (.fp-overlay, z 30 > 25) est
// fermé aussi — sinon il recouvrirait la vue au premier plan.
sidebar.onOpenView = () => {
  search.close();
  files.closeOverlay();
};
// Ménage composer hors subscription live : suppression locale d'une
// session de fond (l'event ne revient pas) et réconciliation de
// l'outbox à chaque liste de sessions rafraîchie.
sidebar.onSessionDeleted = (id) => composer.dropSession(id);
sidebar.onSessionsListed = (list) => composer.reconcileSessions(list);
composer.bind(chat);
composer.refresh = () => sidebar.refresh();
// Hint « modèle absent » du bouton mic → ouvre les settings directement
// sur la section de téléchargement STT (details dépliée + scroll).
composer.mic.openSttSettings = () => {
  settings.open();
  const sec = $("s-sec-stt") as HTMLDetailsElement;
  sec.open = true;
  sec.scrollIntoView({ block: "start" });
};
// « modèle absent » d'un clic haut-parleur → settings sur la section
// TTS (même motif que le hint mic → section STT).
tts.openSettings = () => {
  settings.open();
  const sec = $("s-sec-tts") as HTMLDetailsElement;
  sec.open = true;
  sec.scrollIntoView({ block: "start" });
};
settings.tts = tts;
composer.bindAttachCapable((c) => conns.rpcCapable(c ?? "default", "write_file", "files"));
composer.bindQueueSteerCapable((c) => conns.rpcCapable(c ?? "default", "queue_steer", "queue_steer"));
composer.bindQueueClearCapable((c) => conns.rpcCapable(c ?? "default", "queue_clear", "queue_clear"));
composer.bindQueueGetCapable((c) => conns.rpcCapable(c ?? "default", "queue_get", "queue_get"));
// Bouton « Ré-authentifier » du header (error:auth — item #402).
composer.bindOpenAuth((o) => authDialog.open(o));
authDialog.init();
conns.bind({
  refresh: () => sidebar.refresh(),
  reopenIfConn: (c) => chat.reopenIfConn(c),
  closeIfConn: (c) => chat.closeIfConn(c),
  dropConvsForConn: (c) => chat.dropConvsForConn(c),
  purgeSaved: (c) => connView.purgeSaved(c),
  clearGroups: (c) => groups.clearConn(c),
  notePendingDel: (ids) => sidebar.notePendingDel(ids),
  clearPendingDel: (id) => sidebar.clearPendingDel(id),
  capsChanged: () => {
    chat.updateHeader();
    comps.syncBtn();
    sidebar.noteCapsChanged();
    // Bannière « démon obsolète » (#421) : frame_cap absent = pré-cap.
    syncStaleDaemon(conns);
  },
  connChrome: (c, color) => {
    applyConnChrome(c, color);
    // L'accent de l'instance vient de changer (couleur de conn ou retour
    // au neutre) : --panel-solid en dépend → refresh des terminaux ouverts.
    term.refreshTheme();
  },
  termDead: (k) => term.markConnDead(k),
  liveChanged: () => {
    connView.onLiveChanged();
    // Puce connexion de l'accueil mobile : point coloré = état live.
    syncHomeConn();
    // La bannière dépend aussi de l'état live (down → masquée).
    syncStaleDaemon(conns);
  },
});
connView.bind(conns);
connView.refresh = () => sidebar.refresh();
connView.connecting = (hosts) => chat.setConnecting(hosts);
// Exclusion mutuelle des overlays plein #chat — chaque open() ferme
// les autres (sinon : empilement opaque + inert, écran "figé").
connView.onOpening = () => { settings.close(); map.close(); comps.close(); logsPanel.close(); statsPanel.close(); pluginViews.close(); };
settings.onOpening = () => { connView.close(); map.close(); comps.close(); logsPanel.close(); statsPanel.close(); pluginViews.close(); };
// Select « Appairer » des settings : pré-sélection sur la conn liée.
settings.activeConnKey = () => conns.knownConns()[0] ?? null;
// Fenêtre Mises à jour (app + démon lié) — pastille, menu Options,
// Paramètres → Général et À propos y mènent.
const updates = new UpdatesPanel(() => conns.knownConns()[0] ?? null);
settings.openUpdates = (anchor) => updates.open(anchor);
// Rail des Paramètres : groupe « Serveur » = conn liée + ses vues.
settings.server = () => {
  const ck = conns.knownConns()[0];
  if (!ck) return null;
  const st = conns.isGone(ck) ? "down" : conns.state(ck);
  return { label: ck === "web" ? location.host : connLabel(ck), up: st === "ok" };
};
settings.serverLinks = () =>
  comps.capable()
    ? [
        { id: "s-lnk-comp", label: t("comp_h"), icon: "tool", fn: () => comps.open() },
        { id: "s-lnk-orch", label: t("orch_h"), icon: "users", fn: () => comps.openParamsOf(ORCH_COMPONENT) },
      ]
    : [];
const optionsMenu = new OptionsMenu({
  compsCapable: () => comps.capable(),
  statsCapable: () => statsPanel.capable(app.current?.conn ?? conns.knownConns()[0] ?? "default"),
  connKey: () => conns.knownConns()[0] ?? null,
  openSettings: () => settings.open(),
  openComponents: () => comps.open(),
  openOrchestrator: () => comps.openParamsOf(ORCH_COMPONENT),
  openUpdates: (anchor) => updates.open(anchor),
  leaveSettings: () => settings.requestClose(),
});
comps.bind(conns);
comps.onOpening = () => { settings.close(); connView.close(); map.close(); logsPanel.close(); statsPanel.close(); pluginViews.close(); };
logsPanel.bind(conns);
logsPanel.onOpening = () => { settings.close(); connView.close(); map.close(); comps.close(); statsPanel.close(); pluginViews.close(); };
statsPanel.bind(conns);
statsPanel.onOpening = () => { settings.close(); connView.close(); map.close(); comps.close(); logsPanel.close(); pluginViews.close(); };
// Vue plugin (option B) : bouton « vue » du panneau composants →
// overlay iframe sandboxée + bridge postMessage borné. Même exclusion
// mutuelle que les autres overlays #chat.
pluginViews.bind(conns);
pluginViews.onOpening = () => { settings.close(); connView.close(); map.close(); comps.close(); logsPanel.close(); statsPanel.close(); };
pluginViews.openSession = (id, conn) => {
  settings.close();
  connView.close();
  map.close();
  comps.close();
  logsPanel.close();
  statsPanel.close();
  void chat.open(id, false, conn, true);
};
pluginViews.openComponents = () => comps.open();
comps.openView = (name, conn) => void pluginViews.open(name, conn);
newSess.bind(groups);
newSess.refresh = () => void sidebar.refresh();
// Le bouton « New agent » vit dans la sidebar (hors #chat — accessible
// sous les overlays) : fermer les overlays de #chat avant d'ouvrir la
// session créée, sinon elle charge derrière (même motif que
// sidebar.openSession ; close() est un no-op quand l'overlay est fermé).
newSess.openSession = (id, conn) => {
  settings.close();
  connView.close();
  map.close();
  comps.close();
  logsPanel.close();
  statsPanel.close();
  pluginViews.close();
  void chat.open(id, false, conn, true);
};
newSess.knownConns = () => conns.knownConns();
agentCaps.knownConns = () => conns.knownConns();
// Point d'entrée secondaire (item #402) : bouton « auth » de chaque
// carte agent du dialogue capacités — le dialogue guidé sonde le
// statut puis lance le flux de login sur la conn de la carte.
agentCaps.openAuth = (agent, conn) =>
  authDialog.open({ conn, agent });
// Bouton « auth » des cartes : même gate que le header, par connexion
// (le dialogue a son propre select — #459).
agentCaps.authCapable = (c) =>
  conns.rpcCapable(c, "auth_agent_status", "auth_agents");
authDialog.knownConns = () => conns.knownConns();
// Après un login validé, « Reprendre la session » refait le chemin
// du bouton Reprendre : resume_session puis réouverture du journal.
authDialog.resumeSession = async (id, conn) => {
  // conn explicite : en multi-démon, resume_session sans conn
  // viserait la connexion par défaut, pas forcément celle du
  // dialogue (review #550).
  await call("resume_session", { session: id, conn });
  await chat.open(id, false, conn, true);
};
// Reprise groupée post-réparation (#480) : un wipe OAuth tue souvent
// plusieurs sessions error:auth d'un coup — resume séquentiel de
// toutes celles de l'agent sur cette connexion, puis réouverture de
// la première. Renvoie le nombre de sessions reprises.
authDialog.resumeAuthErrorSessions = async (agent, conn) => {
  const all = await call<SessionMeta[]>("list_sessions", { conn });
  // list_sessions agrège toutes les connexions (params.conn ignoré
  // côté bridge) → filtre sur s.conn : sans lui on reprendrait des
  // sessions d'un AUTRE démon avec la mauvaise connexion, en échec
  // silencieux (review #550).
  const ids = (all ?? [])
    .filter(
      (s) =>
        (s.conn ?? "web") === conn &&
        s.agent === agent &&
        s.last_error?.kind === "auth" &&
        s.state === "error",
    )
    .map((s) => s.id);
  // resume_session répond dès que le spawn est armé (#575) — la
  // boucle reste séquentielle pour borner le débit RPC, mais les
  // handshakes partent en parallèle (une session = un spawn, les
  // caps daemon gouvernent la concurrence réelle). Le .catch
  // conserve le caractère best-effort : une session refusée
  // n'empêche pas les suivantes.
  for (const id of ids) {
    await call("resume_session", { session: id, conn }).catch(() => {});
  }
  // Rouvrir la première session DE CETTE connexion — sinon chat.open
  // pourrait tomber sur une session homonyme d'un autre démon.
  if (ids[0]) await chat.open(ids[0], false, conn, true).catch(() => {});
  return ids.length;
};
groups.refresh = () => void sidebar.refresh();
groups.deleteSession = (s) => sidebar.deleteSessionNow(s);
files.bind({
  sysline: (txt, ic) => chat.sysline(txt, ic),
  // Ouvrir un fichier = navigation : une vue plein #chat (Dépôts/
  // Backlog desktop) ne doit pas rester par-dessus le panneau fichiers.
  onFileNav: () => sidebar.noteSessionOpened(),
});
quick.bind({
  openFile: (p) => files.openFilePanel(p),
  openDir: (rel) => files.revealInTree(rel),
});
settings.langChanged = () => {
  // applyStatic a réécrit le placeholder avec input_ph — hints à jour.
  composer.refreshHints();
  void sidebar.refresh();
  fitViewTabs();
  chat.updateHeader();
};
settings.sendModeChanged = () => composer.refreshHints();
settings.mdRenderChanged = (on) => files.setMdRender(on);
settings.themeChanged = () => {
  term.refreshTheme();
  // Changement d'accent global : la couleur propre à la conn liée garde
  // la priorité (ré-appliquée ici), l'accent global s'applique sinon.
  conns.reapplyChrome();
  // Thème dark/light → resynchronise la vue plugin ouverte (bridge
  // `theme` — le plugin ne peut pas lire le DOM parent).
  pluginViews.onThemeChanged();
};
term.bind({
  termCapable: (c) => conns.rpcCapable(c, "term_open", "terminal"),
  // "default" n'est résoluble en clé réelle qu'en mono-connexion.
  defaultConn: () => {
    const k = conns.knownConns();
    return k.length === 1 ? k[0] : undefined;
  },
});
map.bind({
  // 1 instance = 1 connexion liée — le diagramme montre son écosystème.
  conn: () => conns.knownConns()[0] ?? "",
  componentsCapable: (c) => conns.rpcCapable(c, "list_components", "components"),
  openSession: (id, conn) => void chat.open(id, false, conn, true),
  onOpening: () => { settings.close(); connView.close(); comps.close(); logsPanel.close(); statsPanel.close(); pluginViews.close(); },
  onToggle: (open) => sidebar.setMapOpen(open),
});

// Conn perdue (transport mort) : les PTY du démon meurent avec → bannière
// dans les terminaux concernés (reopen possible via ↻ au retour).
// Payload {conn, why, gen} ; la forme string reste tolérée (web legacy).
// Gen périmée = mort du client remplacé — ne pas tuer les PTY de la
// conn fraîche (même filtre que ConnectionManager).
void listen<{ conn: string; why?: string; gen?: number } | string>("conn-dead", (e) => {
  const p = e.payload;
  if (typeof p === "string") return term.markConnDead(p);
  if (!conns.isFresh(p.conn, p.gen)) return;
  term.markConnDead(p.conn);
});

// --- Events sessions (push du démon via le bridge Tauri) ---------------------

// Trou de rejeu côté client : le subscribe a annoncé des events sautés
// (borne octets) ou un resync Lagged en a perdu — la fenêtre affichée a
// un gap → rechargement ciblé, sans resouscrire.
await listen<{ session: string; conn?: string }>(
  "session-replay-gap",
  ({ payload }) => {
    void chat.recoverReplay(payload.session, payload.conn ?? "");
  },
);

// Rejeu du backlog `subscribe` (#555) : le démon marque `replay:true`
// les pushes du rattrapage journal. Les traiter comme du live
// déclencherait un RPC de contrôle PAR EVENT (queue_list,
// list_sessions+pr_list, updateHeader→queue_list) — sur ~200 events
// c'est la rafale WAN que la PR supprime. On note le besoin et on ne
// resynchronise qu'une fois, en fin de rafale (debounce traînant :
// le backlog arrive en poussée continue, les events live qui suivent
// ne sont pas marqués). updateHeader couvre refreshQueue (même
// fonction via deps) — pas de queue_list en double.
let replayResync: { sidebar: boolean; chat: boolean } | null = null;
let replayResyncTimer: ReturnType<typeof setTimeout> | undefined;
const noteReplayResync = (kind: "sidebar" | "chat") => {
  replayResync ??= { sidebar: false, chat: false };
  replayResync[kind] = true;
  clearTimeout(replayResyncTimer);
  replayResyncTimer = setTimeout(() => {
    const d = replayResync;
    replayResync = null;
    if (!d) return;
    if (d.sidebar) void sidebar.refresh();
    if (d.chat) chat.updateHeader();
  }, 300);
};

await listen<{ session: string; event: AcEvent; replay?: boolean }>("session-event", (msg) => {
  const { session, event, replay } = msg.payload;
  const replayed = replay === true;
  // File AgentBacklog : la session ouverte qui change d'état/pop/
  // disparaît peut avoir muté la file — invalidation debouncée (badge
  // + panneau ; les autres mutations remontent par le poll lent).
  sidebar.noteSessionEvent(event.type);
  // Suppression côté serveur : l'event terminal arrive avant la coupure.
  if (event.type === "session_deleted") {
    chat.dropConv(session);
    term.dropSession(session);
    if (app.current && session === app.current.id) chat.markGone();
    // Brouillon du composer + pièces garées : la session les emporte.
    composer.dropSession(session);
    // Toast seulement pour une suppression externe — la nôtre a déjà
    // retiré la ligne optimistement, re-notifier serait du bruit.
    if (!sidebar.wasPendingDel(session)) notify("info", t("session_deleted_toast"));
    void sidebar.refresh();
    return;
  }
  // Journal vidé côté serveur (/clear, /new, rebind) : caches + vue
  // d'un autre cycle — tout jeter, le nouveau cycle suit derrière.
  if (event.type === "session_cleared") {
    chat.dropConv(session);
    // Les prompts acceptés en outbox visaient l'ancien contexte — le
    // démon vide sa file pour la même raison, l'outbox client suit.
    composer.purgeOutbox(session);
    if (app.current && session === app.current.id) void chat.convCleared();
    return;
  }
  // Fin d'un replay session/load « refill » (fork/rebind) : le démon
  // a journalisé l'historique SANS le broadcaster — le DOM
  // n'a vu que les syslines de progression. La décision (rechargement
  // forcé vs marqueur journalisé rejoué par le subscribe d'ouverture)
  // est prise dans chat-view à la sortie des tampons live — un
  // history_replayed rejoué par la fenêtre initiale ne doit PAS
  // re-déclencher un open, sinon boucle (#555, revue PR #619).
  // L'event est journalisé : il sera rendu depuis la page rechargée.
  // Étapes de tâche publiées par l'agent : l'event porte la liste
  // ENTIÈRE (remplacement complet, pas de delta) → application directe
  // si c'est la session affichée.
  if (event.type === "steps" && app.current && session === app.current.id) {
    // Rejeu : le besoin est noté AVANT onStepsEvent — celui-ci rappelle
    // onItemsChanged→updateHeader, qui doit voir le burst déjà armé
    // pour coalescer son resync au lieu de tirer un RPC par event.
    if (replayed) noteReplayResync("chat");
    steps.onStepsEvent(event.steps as SessionStep[]);
    // Le badge « étape en cours » du header dépend de la liste —
    // resync sans attendre le prochain status_changed (revue m-3).
    if (!replayed) chat.updateHeader();
  }
  if (app.current && session === app.current.id) {
    chat.appendEvent(event, true);
  }
  // File de prompts : le démon émet `queue_changed` à chaque mutation
  // (enqueue, pop de livraison, ré-enfilement sur échec, edit/drop/
  // promote/clear, steer) — le bandeau/panneau se rafraîchit sans
  // attendre une transition d'état qui peut ne jamais venir (#403 :
  // « envoyé mais reste affiché dans la file »). Repli pour les vieux
  // démons sans l'event : les syslines « queue/steer/compact/file »
  // couvrent les chemins d'enfilement (jamais la livraison — d'où le
  // signal dédié), restreint aux textes liés à la file (un queue_list
  // par event sinon, gratuit mais inutile).
  if (app.current?.id === session &&
      (event.type === "queue_changed" ||
       (event.type === "system" &&
        /queue|steer|compact|file/i.test((event.text as string) ?? "")))) {
    if (replayed) noteReplayResync("chat");
    else void composer.refreshQueue();
  }
  // Badge « n en file » de la sidebar (#524) : refresh immédiat pour la
  // session souscrite — les files des autres sessions restent couvertes
  // par le watchdog (list_sessions toutes les ~10 s). Rejeu : idem,
  // coalescé avec le resync de fin de rafale.
  if (event.type === "queue_changed") {
    if (replayed) noteReplayResync("sidebar");
    else void sidebar.refresh();
  }
  if (event.type === "status_changed") {
    if (replayed) noteReplayResync("sidebar");
    else void sidebar.refresh();
  }
});

// --- Settings / About / menus ⋮ ----------------------------------------------

// About : point central des versions (client/démon/release) + updates —
// openAbout ouvre la modale d'abord puis remplit en async ; le moteur
// reste synchrone (report local, pas de réseau).
$("tb-about").onclick = () => {
  $("about-engine").textContent = engineReport();
  openAbout(() => conns.knownConns()[0] ?? null);
};
// À propos n'installe plus rien : « Mises à jour… » ouvre la fenêtre dédiée.
$("about-updates").onclick = () => {
  ($("dlg-about") as HTMLDialogElement).close();
  updates.open(document.querySelector<HTMLElement>(".tb-update") ?? $("tb-options"));
};
// Menus ⋮ (Android) : l'app-level ouvre Settings/About ; en session le
// ⋮ du header ouvre la feuille Session (S2 — réglages + actions).
$("tb-more").onclick = () =>
  nav.sheet(appMenuItems(() => comps.capable(), () => statsPanel.capable(app.current?.conn ?? conns.knownConns()[0] ?? "default"), () => updates.open()), t("ss_app"));
$("chat-more").onclick = () => openSessionSheet();
$("about-gh").addEventListener("click", (e) => {
  e.preventDefault();
  shellOpen("https://github.com/Wameuh/AgentControl");
});

// --- Init --------------------------------------------------------------------

hydrateIcons();
groups.init();
newSess.init();
agentCaps.init();
$("btn-agent-caps").onclick = () =>
  agentCaps.open(app.current?.conn ?? conns.knownConns()[0]);
conns.init();
connView.init();
chat.init();
// Copier/sélection clavier sur contenu NON éditable (#370) : WebKitGTK
// (webview Tauri Linux) n'exécute ni le copier natif ni le select-all
// sur une sélection de texte ordinaire — même trou que le menu
// « Copier » du clic droit, comblé ici. Ctrl+C / Cmd+C / Ctrl+Insert →
// copyText (clipboard API + fallback execCommand) ; Ctrl+A dans le fil →
// tout #events. Cible éditable (input/textarea/select/contenteditable)
// → on laisse le comportement natif, rien n'est intercepté.
window.addEventListener("keydown", (e) => {
  if (e.defaultPrevented || e.isComposing || !(e.ctrlKey || e.metaKey) || e.altKey) return;
  const t = e.target as HTMLElement | null;
  if (
    t instanceof HTMLInputElement ||
    t instanceof HTMLTextAreaElement ||
    t instanceof HTMLSelectElement ||
    !!t?.isContentEditable
  )
    return;
  const k = e.key.toLowerCase();
  if (k === "c" || k === "insert") {
    const txt = window.getSelection()?.toString() ?? "";
    if (!txt) return;
    e.preventDefault();
    void copyText(txt);
    return;
  }
  if (k === "a" && chat.selectAll()) e.preventDefault();
});
search.init();
sidebar.init();
composer.init();
files.init();
quick.init();
term.init();
map.init();
settings.init();
initUnsavedDialog();
initBypassDialog();
initViewTabsFit();
updates.init();
optionsMenu.init();
tts.init();
comps.init();
logsPanel.init();
statsPanel.init();
pluginViews.init();
notifications.init();
initFirstPost((c) => conns.rpcCapable(c, "first_post", "first_post"));
initModelCosts({ capable: (c) => conns.rpcCapable(c, "model_costs", "model_costs") });
initModelCatalog({ capable: (c) => conns.rpcCapable(c, "model_catalog", "model_catalog") });
pins.init();
steps.init();
// Pendant un burst de rejeu subscribe, les changements d'étapes
// hérités (onStepsEvent→ici) se contentent de re-noter le besoin —
// le resync coalescé de fin de rafale couvre le header (#619 revue).
steps.onItemsChanged = () =>
  replayResync ? noteReplayResync("chat") : chat.updateHeader();
initReadColGrip();
// Barre + feuille Session mobiles (S1/S2) : câblage des conditions —
// mêmes gates capability que l'ancien menu ⋮ du header.
initSessionSheet({
  openSearch: () => search.open(),
  openPath: () => quick.open("path"),
  termSupported: () => term.supported(),
  firstPostCapable: (c) => conns.rpcCapable(c, "first_post", "first_post"),
  pinCapable: (c) => conns.rpcCapable(c, "list_pinned", "pinned"),
  stepsCapable: (c) => conns.rpcCapable(c, "session_set_steps", "steps"),
  authCapable: (c) => conns.rpcCapable(c, "auth_agent_status", "auth_agents"),
  openAuth: (s) =>
    authDialog.open({ conn: s.conn, agent: s.agent, sessionId: s.id }),
  onRenamed: () => { chat.setChatTitle(); void sidebar.refresh(); },
  refreshSidebar: () => void sidebar.refresh(),
});
initSessionBar(openSessionSheet);
// Feuille connexion de la puce d'accueil + coquille mobile (N1/N2) :
// titre de vue, loupe → filtre, re-rendu de la barre session à chaque
// bascule de pile. No-ops hors Android.
initConnSheet({
  conns,
  openPairSettings: () => settings.openSection("s-sec-conn"),
  openConnView: () => void connView.open(),
});
initHomeShell(conns);
// Accueil « par état » + glisser des lignes (N3/N4) — no-ops hors Android.
initInbox(sidebar);
initGestures(sidebar);
initMapGestures();
// Dock de permission (S3) — toutes plateformes (#483) ; composer pilule
// (C1) — no-op hors Android.
initPermDock((seq) => chat.jumpToSeq(seq));
initComposerMobile(composer);
// Paramètres en liste → sous-écrans (Y4) — no-op hors Android.
initSettingsMobile();
// Suites d'outils compactées (S4) + rangée de touches du terminal (S5).
initToolRuns();
initTermKeys(term);
initModelBar(openFusion, () => chat.updateHeader());
initFusionDialog();
// En-tête de session desktop (3 grappes + panneau réglages + menu ⋯) —
// no-op sous Android (barre session + feuille Session gardent la main).
initChatHead({
  renameTitle: () => composer.renameTitle(),
  confirmDeleteSession: (s) => sidebar.openSessionDelDlg(s),
  killSession: (s) => sidebar.killSession(s),
});
initStatus(() => {
  // Bouton « capacités agents » : visible dès qu'une conn connaît la
  // capability agent_caps (vieux démon → masqué, comme les autres
  // boutons à gate).
  $("btn-agent-caps").hidden = !conns
    .knownConns()
    .some((c) => conns.rpcCapable(c, "refresh_agent_caps", "agent_caps"));
  // Bloc host du démon de la conn affichée (session ouverte), sinon de
  // la conn liée — absent sur vieux démon → segment masqué.
  const k = app.current?.conn ?? conns.knownConns()[0] ?? "default";
  // Conn down/en essai : les caps gardent la dernière valeur connue —
  // masquer plutôt qu'afficher des chiffres périmés sous icône grise.
  if ((conns.state(k) ?? "ok") !== "ok") return undefined;
  return conns.cap(k)?.host as HostStats | undefined;
});
initMemDialog();
// Télémétrie perf locale (#297) : collecteur singleton — ligne agrégée
// dans client.log toutes les 5 min + window.__telemetry() pour le debug.
// Démarré tôt pour couvrir tout le boot ; la préférence OFF le désarme.
initTelemetry();
checkBootUpdate((chip) => updates.open(chip));
connView.autoConnect(savedConns, cliConn ?? undefined, autoSuppressed);
