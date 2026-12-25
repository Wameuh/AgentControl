// ---------------------------------------------------------------------------
// Liste des sessions : regroupées par connexion puis groupes nommés —
// badges PR et état de connexion, menu contextuel, renommage inline,
// drag & drop inter-groupes, poignée de redimensionnement.
// ---------------------------------------------------------------------------

import { $, esc, notify, q, showErr } from "../core/dom";
import { fmtDur } from "../core/format";
import { call } from "../core/rpc";
import { app } from "../core/state";
import { isAndroid, meshSetMood } from "../core/chrome";
import { connLabel } from "../core/conn";
import type { PrEntry, SessionMeta } from "../core/types";
import { getLang, t } from "../i18n";
import { gemSVG } from "../crystal";
import { aggregateIcon, AGG_ICON_ROLE, autoRetryAt, dotCls, dotIcon, errorAutoRetry, sessionDisplayTitle, sessionNeedsAction, sessionStateLabel, setAppIcon } from "./status";
import { icon } from "../ui/icons";
import { bindCtx, hideSessCtx, menuBtn, placeMenu } from "../ui/ctxmenu";
import { nav } from "../ui/nav";
import { PrListView, prBadge, prCited, prUnresolved, repoLabel, type PrRow } from "./prs";
import { BacklogView } from "./backlog";
import type { ChatView } from "./chat-view";
import type { AcTransport, ConnectionManager } from "./connections";
import { displayAncestors, grpNorm, grpParent, inSubtree, treeParent } from "./groups";
import type { GroupStore } from "./groups";
import { stateDiff } from "./state-diff";
import { notifications } from "./notifications";
import type { NewSessionDialog } from "./new-session";
import type { SettingsPanel } from "./settings";
import type { ConnView } from "./conn-view";
import type { ComponentsPanel } from "./components";
import type { LogsPanel } from "./logs";
import type { MapView } from "./map-view";
import type { PluginView } from "./plugin-view";

const DTYPE = "application/x-ac-session";

/** Segment « · depuis 12 min · nom · max 2 h » du tooltip « wait »
 *  (#189) — vide quand le démon ne rapporte pas le détail du waiter
 *  (vieux démon : comportement antérieur inchangé). */
function waitTip(s: SessionMeta): string {
  const w = s.wait;
  if (!w) return "";
  const age = w.secs < 1 ? t("just_now") : t("wait_for", { d: fmtDur(w.secs) });
  const name = w.name ? ` · ${w.name}` : "";
  const max = w.timeout ? ` · ${t("wait_max", { d: fmtDur(w.timeout) })}` : "";
  return ` · ${age}${name}${max}`;
}

/** Âge dans l'état courant en secondes (meta.state_since, #383) —
 *  null sur un vieux démon sans le champ : rien n'est affiché. */
function stateAgeSecs(s: SessionMeta): number | null {
  if (s.state_since == null) return null;
  return Math.max(0, Date.now() / 1000 - s.state_since);
}

/** Segment « · depuis 3 h » de l'âge d'état — même formulation que
 *  waitTip (#189), calculé côté client depuis state_since. */
function stateAgeTip(s: SessionMeta): string {
  return ageTip(stateAgeSecs(s));
}

/** Segment « · depuis X » pour un âge déjà calculé (état ou série
 *  d'erreurs — voir errorAgeSecs). */
function ageTip(age: number | null): string {
  if (age == null) return "";
  return ` · ${age < 1 ? t("just_now") : t("wait_for", { d: fmtDur(age) })}`;
}

/** Âge de la série d'erreurs en secondes : `last_error.at` porte le
 *  premier échec de la série côté démon (#500) — il survit aux
 *  retries auto rate_limit qui repassent working→error et
 *  réinitialiseraient state_since à chaque tentative. Repli
 *  state_since (vieux démon sans `at` exploitable, error sans
 *  last_error). */
function errorAgeSecs(s: SessionMeta): number | null {
  const at = s.last_error?.at;
  if (at) {
    const ts = Date.parse(at) / 1000;
    if (!Number.isNaN(ts)) return Math.max(0, Date.now() / 1000 - ts);
  }
  return stateAgeSecs(s);
}

/** Seuil « erreur chaude » pour le badge d'âge (#502) : 30 min —
 *  large au-delà de la reprise transitoire bornée (3 essais en
 *  ~quelques minutes) et du premier resume orchestrateur
 *  (ERROR_STALE_S = 20 min côté démon) : une session encore en
 *  erreur à cet âge est un vrai blocage qui mérite l'œil. */
const ERR_HOT_S = 30 * 60;

/** Terme d'âge pour renderSig : le HTML des sessions endormies ou en
 *  erreur dépend de l'âge écoulé (badge + tooltip), pas de
 *  state_since figé — sans un terme variant la durée n'avancerait
 *  qu'au prochain changement d'état. Granularité calée sur fmtDur :
 *  5 s (<2 min), 30 s (<1 h), 60 s au-delà → un rebuild de liste au
 *  plus par minute tant qu'au moins une session dort ou est en
 *  erreur (#383, #500). */
function stateAgeBucket(s: SessionMeta): number {
  // « compacting » varie aussi avec l'âge écoulé (durée du compact
  // affichée dans le tooltip, #412), « error » affiche badge + durée
  // (#500) — même cadence qu'« asleep ».
  if (s.state !== "asleep" && s.state !== "compacting" && s.state !== "error") return 0;
  const age = s.state === "error" ? errorAgeSecs(s) : stateAgeSecs(s);
  if (age == null) return 0;
  return Math.floor(age / (age < 120 ? 5 : age < 3600 ? 30 : 60));
}

/** Charge d'un drag interne à l'arbre : session (id) ou sous-arbre de
 *  groupe (path). `kind` absent = session (payloads antérieurs). */
type DragPayload =
  | { kind?: "session"; id: string; conn: string }
  | { kind: "group"; path: string; conn: string };

/** Nœud de l'arbre des groupes d'une connexion : un chemin "a/b/c"
 *  s'affiche comme 3 nœuds imbriqués ; les sessions sont feuilles du
 *  nœud de leur chemin exact. */
interface GNode {
  path: string;
  name: string;
  kids: Map<string, GNode>;
  rows: SessionMeta[];
}

/** Ordonne un compartiment de sessions en arbre parent→sous-agents :
 *  une session dont le parent d'affichage effectif (treeParent —
 *  surcharge display_parent prioritaire, spawned_by en repli) est
 *  rendue dans le même compartiment s'y imbrique juste après elle
 *  (depth+1) ; les orphelines (parent supprimé, autre groupe, filtré,
 *  détachée explicite) restent racines.
 *  Garde-fou cycles (meta corrompu) : tout nœud non atteint ressort
 *  racine plutôt que disparaître. Retour aplatie dans l'ordre d'affichage. */
function nestSessions(rows: SessionMeta[]): { s: SessionMeta; depth: number }[] {
  const ids = new Set(rows.map((r) => r.id));
  const byParent = new Map<string, SessionMeta[]>();
  const roots: SessionMeta[] = [];
  for (const s of rows) {
    const p = treeParent(s);
    if (p && ids.has(p)) {
      const a = byParent.get(p);
      if (a) a.push(s); else byParent.set(p, [s]);
    } else {
      roots.push(s);
    }
  }
  const out: { s: SessionMeta; depth: number }[] = [];
  const seen = new Set<string>();
  const walk = (s: SessionMeta, depth: number) => {
    if (seen.has(s.id)) return;
    seen.add(s.id);
    out.push({ s, depth });
    for (const c of byParent.get(s.id) ?? []) walk(c, depth + 1);
  };
  for (const s of roots) walk(s, 0);
  for (const s of rows) walk(s, 0);
  return out;
}

export class Sidebar {
  /** Appelé quand un panneau plein #chat (Dépôts/Backlog) s'ouvre —
   *  hook externe pour fermer les éléments de #chat sans close()
   *  propre (barre de recherche, injectée depuis main.ts). */
  onOpenView: (() => void) | null = null;
  private conns!: ConnectionManager;
  private groups!: GroupStore;
  private newSess!: NewSessionDialog;
  private chat!: ChatView;
  private settings!: SettingsPanel;
  private connView!: ConnView;
  private comps!: ComponentsPanel;
  private logsPanel!: LogsPanel;
  private map!: MapView;
  private pluginViews!: PluginView;
  private statsPanel?: { close(): void };

  /** PRs ouvertes par session ("conn\0sid") — rempli par refresh ;
   *  vide si le démon ne connaît pas pr_list (vieux démon → pas de badge). */
  private prBySess = new Map<string, PrEntry[]>();

  // --- Vue sidebar : « agents » ↔ « repos » ↔ « backlog » (file partagée)
  private prsView = new PrListView();
  private backlogView = new BacklogView();
  private view: "agents" | "repos" | "backlog" = "agents";
  /** Le diagramme (#map-view, overlay plein #chat) n'est pas une vue de
   *  la liste mais partage le sélecteur : ouvert, son onglet prend
   *  l'état actif ; à sa fermeture this.view reprend la main. */
  private mapOpen = false;
  /** Réponse brute du dernier pr_list (entrées + marqueurs conn_error). */
  private prRows: PrRow[] = [];
  private prFailed = false;
  /** delete_session en vol OU terminée : l'id reste tombstoné après
   *  succès (un refresh dont le snapshot list_sessions date d'avant la
   *  fin de la suppression ne doit pas réinjecter la ligne — un id
   *  supprimé ne réapparaît jamais) ; retiré seulement en cas d'échec,
   *  où la session existe encore. */
  private pendingDel = new Set<string>();

  /** Renommage inline en cours (compteur : plusieurs lignes peuvent
   *  théoriquement être en édition). Tant qu'il est >0, renderList()
   *  diffère son rebuild — innerHTML="" détacherait l'input de titre
   *  (blur → annulation ou sauvegarde prématurée), ce qui tuait
   *  l'édition dès qu'une session qui travaille émettait un
   *  status_changed. Le dernier done() rejoue le rendu différé. */
  private editCount = 0;
  private rebuildPending = false;

  /** Drag HTML5 en vol (toute source : ligne de session, sélection de
   *  texte…). Tant qu'il est >0, renderList() diffère son rebuild —
   *  détacher l'élément source du drag le tue anormalement et, sous
   *  WebKitGTK/Wayland, laisse le curseur "grabbing" collé sans recours
   *  côté web (bug toolkit connu). dragend — ou le watchdog mouseup —
   *  solde le compteur et rejoue le rendu différé. */
  private dragging = 0;

  /** Suppression initiée ici — l'event session_deleted qui suit ne doit
   *  pas re-notifier (la ligne a déjà disparu, l'utilisateur sait). */
  wasPendingDel(id: string) {
    return this.pendingDel.has(id);
  }

  /** Marque des suppressions initiées en masse hors sidebar (ex. delete
   *  d'une connexion → cascade delete_session) : leurs events
   *  session_deleted ne doivent pas spammer de toasts. */
  notePendingDel(ids: string[]) {
    for (const id of ids) this.pendingDel.add(id);
  }

  /** Démarque une suppression en échec (cascade) : la session existe
   *  encore, elle ne doit pas rester filtrée de la liste. */
  clearPendingDel(id: string) {
    this.pendingDel.delete(id);
  }
  private ctx = $("sctx");

  bind(conns: ConnectionManager, groups: GroupStore, newSess: NewSessionDialog, chat: ChatView, settings: SettingsPanel, connView: ConnView, comps: ComponentsPanel, map: MapView, logsPanel: LogsPanel, pluginViews: PluginView, statsPanel?: { close(): void }) {
    this.conns = conns;
    this.groups = groups;
    this.newSess = newSess;
    this.chat = chat;
    this.settings = settings;
    this.connView = connView;
    this.comps = comps;
    this.map = map;
    this.logsPanel = logsPanel;
    this.pluginViews = pluginViews;
    this.statsPanel = statsPanel;
    this.prsView.bind({
      openSession: (id) => this.openSession(id),
      connState: (k) => this.conns.state(k),
      hl: (txt) => this.hl(txt),
    });
    this.backlogView.bind({
      // Composants = 1 démon lié — même convention que la map-view.
      conn: () => this.conns.knownConns()[0] ?? "",
      componentsCapable: (c) => this.conns.rpcCapable(c, "list_components", "components"),
      openSession: (id, conn) => {
        this.closeChatOverlays();
        void this.chat.open(id, false, conn, true);
      },
      hl: (txt) => this.hl(txt),
    });
  }

  /** Ferme tous les overlays plein #chat — la navigation vers une
   *  session prime : rien ne persiste par-dessus la discussion
   *  demandée (diagramme inclus). close() est un no-op quand
   *  l'overlay est déjà fermé. */
  private closeChatOverlays() {
    this.settings.close();
    this.connView.close();
    this.comps.close();
    this.map.close();
    this.logsPanel.close();
    this.statsPanel?.close();
    this.pluginViews.close();
  }

  /** Ouvrir une session depuis la sidebar = quitter les overlays de
   *  #chat (paramètres, vue connexion, composants, diagramme la
   *  recouvrent — la session s'afficherait dessous, invisible). */
  private openSession(id: string): Promise<void> {
    this.closeChatOverlays();
    // chat.open retire les notifs done/error de la session ouverte
    // (#184 — point d'entrée unique de tous les chemins d'ouverture).
    // nav=true : sortie immédiate d'une éventuelle vue plein #chat.
    return this.chat.open(id, false, "", true);
  }

  /** Ligne de session marquée active immédiatement au clic — avant tout
   *  chargement, sinon l'ancienne session semble encore sélectionnée. */
  setActiveRow(id: string) {
    for (const r of document.querySelectorAll<HTMLElement>("#session-list .sess")) {
      r.classList.toggle("active", r.dataset.sid === id);
    }
  }

  async refresh() {
    // pr_list en parallèle : un démon mort/vieux ne doit pas retarder la
    // sidebar (erreur → pas de badge, c'est tout).
    const [raw, prRes] = await Promise.all([
      call<SessionMeta[]>("list_sessions").catch((e) => {
        setAppIcon("grey"); // démon injoignable → aucun agent joignable
        this.chat.updateEmptyState(); // l'accueil ne doit pas attendre la liste
        throw e;
      }),
      call<PrRow[]>("pr_list").then(
        (rows) => ({ rows, failed: false }),
        () => ({ rows: [] as PrRow[], failed: true }),
      ),
    ]);
    this.applyPrRows(prRes.rows, prRes.failed);
    // Marqueur Rust `conn_error` : la sonde list_sessions d'une conn a
    // échoué → probeListError applique la même politique que les sondes
    // (strikes + excuse « transport vivant ») : UN timeout de la sonde
    // lourde paginée sur un démon lent ne doit plus tuer la conn —
    // c'était le cycle down/reconnect → badge « déconnecté » persistant
    // après un « reconnect ok » alors que le transport était vivant.
    // Gen périmée = résultat d'un client remplacé au reconnect → ni
    // strike ni repli (isFresh dans probeFailed).
    // Les conns en conn_error rejoignent le repli cache ci-dessous :
    // la conn peut rester « ok » (transport vivant) sans que ses
    // sessions arrivent — sans ça elles disparaîtraient de la liste.
    const errConns = new Set<string>();
    const list = raw.filter((s) => {
      if (this.pendingDel.has(s.id)) return false;
      if (!(s as { conn_error?: boolean }).conn_error) return true;
      const k = s.conn ?? "";
      const gen = (s as { gen?: number }).gen;
      // Gen périmée = client remplacé au reconnect : ni strike ni repli
      // (la gen fraîche a sa propre sonde).
      if (!this.conns.isFresh(k, gen)) return false;
      errConns.add(k);
      if ((this.conns.state(k) ?? "ok") === "ok") {
        this.conns.probeListError(k, gen,
          (s as { _ac_transport?: AcTransport })._ac_transport);
      }
      return false;
    });
    // Conn down ou list_sessions en échec (conn_error) : ses sessions
    // n'arrivent plus — réafficher le dernier cache connu (grisé) au
    // lieu de faire disparaître le serveur. `offline` garde l'état
    // connu pour stateDiff/spawnWatch — une transition pendant la
    // fenêtre n'est pas perdue au retour de la sonde.
    for (const [k, st] of this.conns.liveEntries()) {
      if ((st !== "ok" || errConns.has(k)) &&
          !list.some((s) => (s.conn ?? "default") === k)) {
        for (const s of app.lastSessions.filter(
          (x) => (x.conn ?? "default") === k && !this.pendingDel.has(x.id),
        )) {
          list.push({ ...s, offline: true });
        }
      }
    }
    app.lastSessions = list;
    this.onSessionsListed?.(list);
    // La vue backlog résout agent_id → titre de session : snapshot frais.
    this.backlogView.noteSessions();
    // Canaux d'alerte (sons, notifs OS) : diff d'états partagé — la liste
    // fusionnée couvre toutes les conns, pas seulement la session ouverte.
    stateDiff.noteStates(list);
    // Balayage périodique des notifs OS : conditions résolues sans
    // transition vue (restart app, shade stale) — throttlé ~30 s.
    void notifications.reconcile(list);
    this.checkSpawns(list);
    // Un spawn tourne sans canal event (session non ouverte → pas de
    // status_changed) → repoller tant qu'un "starting" reste dans son
    // budget (3 min chacune — un spawn bloqué ne poll pas indéfiniment,
    // mais un second spawn du même épisode ré-arme sa propre deadline).
    const now = Date.now();
    const seen = new Set<string>();
    let spawning = false;
    for (const s of list) {
      if (s.offline || s.state !== "starting") continue;
      const key = `${s.conn ?? "default"}:${s.id}`;
      seen.add(key);
      const t0 = this.startingSeen.get(key) ?? now;
      this.startingSeen.set(key, t0);
      if (now - t0 < 180_000) spawning = true;
    }
    for (const k of [...this.startingSeen.keys()]) {
      if (!seen.has(k)) this.startingSeen.delete(k);
    }
    if (spawning && this.spawnPoll === undefined) {
      this.spawnPoll = window.setTimeout(() => {
        this.spawnPoll = undefined;
        void this.refresh();
      }, 2500);
    }
    // Vue « Repos » : croise les entrées du registre avec les sessions
    // fusionnées (cache offline inclus) + compteur sur l'onglet.
    this.prsView.setData(this.prRows, list, this.prFailed);
    this.renderPrBadge();
    const agg = aggregateIcon(list);
    setAppIcon(agg);
    // Onglet « Agents » de la barre basse : sa pastille porte la gemme
    // agrégée de la flotte (rouge question, dorée en cours…).
    if (isAndroid()) {
      const ic = $("sv-agents").querySelector(".sv-ic");
      if (ic) ic.innerHTML = gemSVG(AGG_ICON_ROLE[agg] ?? "neutral");
    }
    // Session courante disparue alors que sa connexion répond encore
    // (sessions du même serveur présentes) → supprimée côté serveur.
    this.chat.markGoneIfMissing(list);
    // …et resynchronise son état affiché : la liste est la vérité
    // périodique — un event live manqué (reconnexion, vue ancrée)
    // ne doit pas laisser « Error — dead » figé (#545).
    this.chat.reconcileOpen(list);
    // Lumières "agents" du fond : une par session active (les sessions
    // cachées d'une conn down ne comptent pas).
    const n = list.filter(
      (s) =>
        !s.offline &&
        (s.state === "working" || s.state === "waiting_input" || s.state === "compacting"),
    ).length;
    meshSetMood({ agents: Math.min(n, 4), intensity: 0.55 });
    this.renderView();
    // La liste arrive → l'accueil recalcule son état (0 session → CTA).
    this.chat.updateEmptyState();
  }

  /** Applique une réponse `pr_list` : registre + marqueurs conn_error →
   *  lignes de la vue Repos et index session → PRs (badges des lignes). */
  private applyPrRows(rows: PrRow[], failed: boolean) {
    this.prRows = rows;
    this.prFailed = failed;
    this.prBySess.clear();
    for (const p of rows) {
      if (!p.session || p.status === "merged" || p.status === "closed") continue;
      // « Non résoluble » = probable fantôme — visible dans l'onglet
      // mais pas en badge de session (rien d'actionnable dessus).
      if (prUnresolved(p)) continue;
      // « Citées » (via weak) : pas des PR d'agent avérées — pas de
      // badge session non plus, la section dédiée de l'onglet les
      // garde accessibles.
      if (prCited(p)) continue;
      const k = `${p.conn ?? "default"}${p.session}`;
      if (!this.prBySess.has(k)) this.prBySess.set(k, []);
      this.prBySess.get(k)!.push(p);
    }
  }

  /** Compteur de l'onglet Repos — PRs encore ouvertes du registre. */
  private renderPrBadge() {
    const n = this.prsView.openCount();
    const b = $("sv-count");
    b.hidden = n === 0;
    b.textContent = String(n);
  }

  /** Badge Repos vivant hors de l'onglet : `pr_list` lit le registre
   *  local du démon (aucun appel forge — `pr_sync` reste l'affaire du
   *  cycle propre à l'onglet). Couvre les changements sans event client
   *  visible : PR mergée par un autre agent, attribution détectée par
   *  le watcher du démon… Tick sauté sur l'onglet Repos lui-même :
   *  `prSyncCycle` y fait déjà un refresh() complet toutes les 60 s. */
  private prCountTimer: number | undefined;
  /** Intervalle == timeout RPC (60 s) : un pr_list pendu laisserait le
   *  tick suivant se chevaucher — garde anti-réentrance. */
  private prTickBusy = false;

  private async prCountTick() {
    if (this.view === "repos" || this.prTickBusy) return;
    this.prTickBusy = true;
    try {
      // Le badge suit la forge, pas le registre figé : tant que des PRs
      // encore « open/draft » sont affichées sur des lignes session, on
      // sync avant de relire — sinon un merge hors session (web GitHub,
      // gh externe, automation) laissait le badge collé indéfiniment
      // (pr_sync ne tournait que sur l'onglet Repos). Pas d'appel quand
      // rien n'est tracké : zéro trafic forge sans badge. Le démon
      // throttle (45 s) + déduplique — N clients = 1 round/min. Délai
      // de disparition après merge : ≤ ~1 tick (pas d'état « merged »
      // transitoire — le retrait est le comportement choisi/documenté).
      if (this.prBySess.size > 0) await this.prSyncRequest();
      const r = await call<PrRow[]>("pr_list").then(
        (rows) => ({ rows, failed: false }),
        () => ({ rows: [] as PrRow[], failed: true }),
      );
      this.applyPrRows(r.rows, r.failed);
      this.prsView.setData(this.prRows, app.lastSessions, this.prFailed);
      this.renderPrBadge();
    } finally {
      this.prTickBusy = false;
    }
  }

  /** Repoll interne tant qu'une session est "starting" (budget par
   *  session) — spawn sans canal event : la session n'est pas forcément
   *  ouverte. startingSeen = première apparition par conn:id. */
  private spawnPoll: number | undefined;
  private startingSeen = new Map<string, number>();

  /** Issue des spawns lancés par ce client (app.spawnWatch) : échec
   *  (dead/interrupted) → toast ; état résolu ou TTL dépassé → fin de
   *  suivi. Couvre le cas où l'utilisateur navigue ailleurs pendant le
   *  boot : hors session ouverte aucun event ne signale l'échec. */
  private checkSpawns(list: SessionMeta[]) {
    const now = Date.now();
    for (const [id, ts] of app.spawnWatch) {
      const s = list.find((x) => x.id === id);
      if (!s || now - ts > 10 * 60 * 1000) {
        // Sortie de la liste (supprimée) ou jamais résolue — oubli.
        app.spawnWatch.delete(id);
        continue;
      }
      if (s.offline || s.state === "starting") continue;
      // Session ouverte : l'event Error est déjà visible dans le chat —
      // le toast ne sert que quand l'échec arrive hors de la vue.
      if ((s.state === "dead" || s.state === "interrupted") && app.current?.id !== id) {
        notify("warn", t("spawn_failed", { title: sessionDisplayTitle(s) }));
      }
      app.spawnWatch.delete(id);
    }
  }

  /** Rend la liste de la vue active : arbre sessions ou PRs par dépôt.
   *  Réaligne aussi le placeholder du filtre partagé (applyStatic a pu
   *  le réécrire au changement de langue pendant la vue repos). */
  private renderView() {
    const fIn = $("sess-filter-input") as HTMLInputElement;
    const v = this.view;
    fIn.placeholder = t(
      v === "repos" ? "pr_filter_ph" : v === "backlog" ? "bl_filter_ph" : "sess_filter_ph",
    );
    fIn.title = t(
      v === "repos" ? "pr_filter_title" : v === "backlog" ? "bl_filter_title" : "sess_filter_title",
    );
    if (v === "repos") {
      this.prsView.setFilter(this.filter);
      this.prsView.render();
    } else if (v === "backlog") {
      this.backlogView.setFilter(this.filter);
    } else {
      this.renderList();
    }
    // Desktop : la sidebar reste le navigateur de sessions même quand
    // le panneau plein #chat montre Dépôts/Backlog — la liste doit
    // suivre les données (sinon figée, voire vide au boot avec une vue
    // persistée : le premier refresh ne rendait que la vue active).
    // Le filtre partagé s'applique aux deux : taper filtre les PR du
    // panneau ET les sessions du navigateur.
    if (!isAndroid() && v !== "agents") this.renderList();
  }

  /** Bascule agents ↔ repos ↔ backlog (persistée). Passer en repos
   *  resynchronise le registre ; passer en backlog démarre son fetch
   *  rapide (le quitter retombe sur la cadence badge ~60 s). Desktop :
   *  repos/backlog sont des panneaux plein #chat — tout overlay de
   *  discussion ouvert doit d'abord sortir (deux panneaux pleins ne
   *  peuvent coexister). */
  private setView(v: "agents" | "repos" | "backlog") {
    if (this.view === v) return;
    this.view = v;
    localStorage.setItem("ac-sideview", v);
    if (!isAndroid() && v !== "agents") {
      this.closeChatOverlays();
      // search-wrap n'est pas un overlay géré par close() — sans ça une
      // recherche ouverte (Ctrl+F) resterait sous le panneau et
      // réapparaîtrait à la sortie de la vue.
      this.onOpenView?.();
    }
    this.applyView();
    if (v === "repos") void this.refresh();
  }

  /** Navigation UTILISATEUR vers une session (chat.open(nav=true) →
   *  deps.onSessionNav — liste, notif, carte du diagramme, puce PR,
   *  « À traiter »…) : une vue plein #chat masquerait la discussion →
   *  retour à agents. Appelé au DÉBUT de open() : la vue sort même si
   *  le chargement échoue ensuite. Les réouvertes techniques
   *  (reopenIfConn, history_replayed) ne passent pas par ici. */
  noteSessionOpened() {
    if (!isAndroid() && this.view !== "agents") this.setView("agents");
  }

  /** Panneaux plein #chat gérés par leur propre setChatInert (settings,
   *  logs, stats, composants, connexion, plugin, diagramme). La vue
   *  Dépôts/Backlog ne doit PAS les pré-inerter : inerte posé sur un
   *  overlay caché survivrait à son ouverture — son setChatInert(true)
   *  saute toujours son propre panneau, qui resterait inerte à
   * l'écran. */
  private static readonly CHAT_OVERLAY_IDS = [
    "conn-view", "settings-view", "map-view", "components-view",
    "logs-view", "stats-view", "plugin-view",
  ];

  /** Éléments de #chat exemptés de l'inert du panneau de vue : les
   *  overlays gèrent leur propre cycle inert (voir CHAT_OVERLAY_IDS)
   *  et search-wrap doit pouvoir recevoir le focus dès open() — la
   *  vue se referme une microtâche plus tard via le MutationObserver,
   *  AVANT le paint : exempté, son input.focus() réussit tout de
   *  suite et la recherche est utilisable dès son apparition. */
  private static readonly SIDE_INERT_EXEMPT = new Set([
    ...Sidebar.CHAT_OVERLAY_IDS, "search-wrap",
  ]);

  /** Un overlay plein #chat (Réglages, Journaux, Composants…) est
   *  visible → les panneaux de vue doivent céder la place : deux
   *  panneaux absolus inset:0 ne peuvent coexister (le dernier dans
   *  le DOM gagnerait, l'autre resterait « ouvert » en dessous). */
  private chatOverlayUp(): boolean {
    return Sidebar.CHAT_OVERLAY_IDS.some((id) => {
      const el = document.getElementById(id) as HTMLElement | null;
      return !!el && !el.hidden;
    });
  }

  /** Inert des éléments de #chat recouverts par un panneau de vue —
   *  même mécanisme que setChatInert des overlays (clics + tabulation
   *  hors du panneau). Le relèvement n'a lieu que si aucun autre
   *  overlay n'est ouvert (sinon on ré-exposerait #input derrière lui). */
  private setSideInert(on: boolean) {
    const keep = on
      ? this.view === "repos" ? "repos-view" : "backlog-view"
      : "";
    for (const el of [...($("chat").children)] as HTMLElement[]) {
      if (el.id === keep) {
        el.inert = false;
      } else if (on) {
        el.inert = !Sidebar.SIDE_INERT_EXEMPT.has(el.id);
      } else if (!this.chatOverlayUp()) {
        el.inert = false;
      }
    }
  }

  /** Ouverture/fermeture du diagramme — notifiée par MapView via deps.
   *  applyView est idempotent : simple re-calcul des états visuels. */
  setMapOpen(open: boolean) {
    if (this.mapOpen === open) return;
    this.mapOpen = open;
    this.applyView();
  }

  /** Poll du sync des statuts PR, actif seulement sur l'onglet Repos :
   *  cycle à l'ouverture puis toutes les 60 s (le démon throttle à ~45 s
   *  et déduplique les runs — plusieurs clients/fenêtres peuvent
   *  demander en rafale). */
  private prSyncTimer: number | undefined;
  /** Vieux démon sans `pr_sync` → on arrête de demander (une erreur
   *  réseau n'arme pas le flag : la retente passe au prochain tick). */
  private prSyncDead = false;

  private prsSetActive(on: boolean) {
    if (on) {
      // Réarme à l'activation : un démon mis à jour depuis la dernière
      // visite de l'onglet doit pouvoir sync à nouveau.
      this.prSyncDead = false;
      void this.prSyncCycle();
      if (this.prSyncTimer === undefined) {
        this.prSyncTimer = window.setInterval(
          () => void this.prSyncCycle(),
          60_000,
        );
      }
    } else if (this.prSyncTimer !== undefined) {
      window.clearInterval(this.prSyncTimer);
      this.prSyncTimer = undefined;
    }
  }

  /** Un `pr_sync` borné — partagé par le cycle de l'onglet Repos et le
   *  tick badge : vieux démon sans la méthode → `prSyncDead` coupe la
   *  demande (réarmé à l'activation de l'onglet). */
  private async prSyncRequest() {
    if (this.prSyncDead) return;
    try {
      const r = await call<Record<string, { error?: string }>>("pr_sync");
      // Fusion multi-conns : les échecs remontent en {conn:{error}} —
      // 100% « méthode inconnue » = tous les démons sont trop vieux
      // pour pr_sync → on arrête de demander (une erreur réseau
      // n'arme pas le flag : la retente passe au prochain tick).
      const errs = Object.values(r ?? {}).map((x) => String(x?.error ?? ""));
      if (
        errs.length > 0 &&
        errs.every((e) => /inconnue|unknown|variant/i.test(e))
      ) {
        this.prSyncDead = true;
      }
    } catch (e) {
      if (/inconnue|unknown|variant/i.test(String(e))) this.prSyncDead = true;
    }
  }

  /** pr_sync puis refresh : le premier rendu (refresh() immédiat, à
   *  l'ouverture de l'onglet) montre le registre courant ; celui-ci
   *  reflète les états live dès que la forge a répondu. */
  private async prSyncCycle() {
    await this.prSyncRequest();
    if (this.view === "repos") await this.refresh();
  }

  /** Visibilité des panneaux + état visuel de l'onglet actif. */
  private applyView() {
    const v = this.view;
    const m = this.mapOpen;
    $("sv-agents").classList.toggle("on", !m && v === "agents");
    $("sv-repos").classList.toggle("on", !m && v === "repos");
    $("sv-backlog").classList.toggle("on", !m && v === "backlog");
    $("sv-map").classList.toggle("on", m);
    $("sv-agents").setAttribute("aria-selected", String(!m && v === "agents"));
    $("sv-repos").setAttribute("aria-selected", String(!m && v === "repos"));
    $("sv-backlog").setAttribute("aria-selected", String(!m && v === "backlog"));
    $("sv-map").setAttribute("aria-selected", String(m));
    $("session-list").hidden = isAndroid() ? v !== "agents" : false;
    $("pr-list").hidden = v !== "repos";
    $("backlog-list").hidden = v !== "backlog";
    $("btn-new-session").hidden = isAndroid() ? v !== "agents" : false;
    // Desktop : les vues repos/backlog vivent dans des panneaux plein
    // #chat — la sidebar garde onglets + filtre + sessions (navigateur
    // permanent). Le diagramme (mapOpen) garde la priorité : les
    // panneaux se masquent sans perdre la vue sous-jacente.
    const desk = !isAndroid();
    const reposOpen = desk && v === "repos" && !m;
    const backlogOpen = desk && v === "backlog" && !m;
    // Un overlay déjà ouvert prime sur le panneau — même arbitrage que
    // le MutationObserver, mais aussi au boot : conn-view peut être
    // ouverte par chat.init() AVANT ce premier applyView (observer pas
    // encore installé, aucune mutation à observer). La vue cède vers
    // agents ; on ne ferme PAS l'overlay (connView.close() marquerait
    // l'accueil comme repoussé alors que rien n'est up).
    if ((reposOpen || backlogOpen) && this.chatOverlayUp()) {
      this.setView("agents");
      return;
    }
    $("repos-view").hidden = !reposOpen;
    $("backlog-view").hidden = !backlogOpen;
    // Un panneau latéral (ré)affiché alors qu'un overlay/search-wrap est
    // resté ouvert pendant mapOpen (l'observer ignore alors les
    // ouvertures) → onOpenView les ferme : deux surfaces visibles sous
    // #chat ne peuvent coexister. Idempotent — setView appelle déjà le
    // même hook avant applyView.
    if (reposOpen || backlogOpen) this.onOpenView?.();
    $("chat").classList.toggle("sideview-open", reposOpen || backlogOpen);
    this.setSideInert(reposOpen || backlogOpen);
    // Le focus va au panneau (tabindex=-1, sans scroll) — comme les
    // autres vues plein #chat : Échap et la tabulation restent dans
    // la vue au lieu de tomber sur le composer masqué.
    if (reposOpen) $("repos-view").focus({ preventScroll: true });
    else if (backlogOpen) $("backlog-view").focus({ preventScroll: true });
    // Titre de la barre d'accueil mobile : libellé de la vue courante.
    if (isAndroid()) {
      $("m-home-title").textContent = t(
        m ? "map_title" : v === "repos" ? "view_repos" : v === "backlog" ? "view_backlog" : "view_agents",
      );
      this.onViewChanged?.(v === "agents" && !m);
    }
    // L'onglet backlog pilote sa cadence de fetch (rapide actif, lente
    // pour le badge inactif) — la bascule se fait ici. Pareil pour
    // le poll pr_sync de l'onglet repos (arrêté hors de la vue).
    this.backlogView.setActive(v === "backlog");
    this.prsSetActive(v === "repos");
    this.renderView();
  }

  /** Event session poussé par le démon (pushes = session ouverte
   *  seulement) → invalidation debouncée de la file et du badge. */
  noteSessionEvent(type: string) {
    this.backlogView.noteSessionEvent(type);
  }

  /** Capabilities (re)connues : la vue backlog peut devenir capable
   *  sans action — poke pour peindre son badge dès que possible (au
   *  lieu du premier tick ~60 s après le boot). */
  noteCapsChanged() {
    this.backlogView.noteCaps();
  }

  /** Filtre de l'arbre (normalisé : trim + bas de casse) — vide = tout. */
  private filter = "";
  /** Accueil mobile (N3) : notifié à chaque re-rendu effectif de
   *  #session-list — la vue « par état » s'y synchronise. */
  onListRendered?: (list: SessionMeta[]) => void;
  /** Liste fusionnée fraîchement chargée (toutes conns, offline
   *  réinjectées) — hook de réconciliation pour les structures
   *  clientes indexées par session (outbox du composer). */
  onSessionsListed?: (list: SessionMeta[]) => void;
  /** delete_session local abouti — le ménage composer (brouillon,
   *  outbox, pièces garées) ne peut pas compter sur l'event
   *  session_deleted : la subscription live ne couvre que la session
   *  affichée, une session de fond n'en émet jamais ici. */
  onSessionDeleted?: (id: string) => void;
  /** Accueil mobile (N3) : notifié des bascules vue/onglet/map —
   *  `true` = onglet Agents visible (hors diagramme). */
  onViewChanged?: (agentsHome: boolean) => void;

  /** Surligne la 1re occurrence du filtre dans un libellé (HTML sûr :
   *  chaque segment passe par esc(), seul le <mark> est injecté). */
  private hl(txt: string): string {
    const f = this.filter;
    txt = txt ?? ""; // champ absent du fil (vieux démon) → "" plutôt que TypeError/"undefined"
    if (!f) return esc(txt);
    const i = txt.toLowerCase().indexOf(f);
    if (i < 0) return esc(txt);
    return esc(txt.slice(0, i)) + "<mark>" + esc(txt.slice(i, i + f.length)) + "</mark>" +
      esc(txt.slice(i + f.length));
  }

  /** Signature du dernier rendu de renderList() — voir renderSig(). */
  private listSig: string | null = null;

  /** Clés `ac-grp-*` lues lors du dernier rendu — renderSig() n'a pas
   *  besoin de scanner tout localStorage à chaque appel (#369) : seules
   *  ces clés gouvernent le HTML produit (les autres sont des restes
   *  de groupes dissous, sans effet sur le DOM). */
  private foldKeys = new Set<string>();

  /** Par clé de pliage : éléments dont la visibilité dépend d'elle.
   *  `chain` = TOUTES les clés ac-grp-* gouvernant l'élément (conn +
   *  groupes ancêtres + groupe porteur pour les sessions) — l'état
   *  courant n'y figure pas : un toggle recalcule le display depuis
   *  localStorage, donc un groupe replié le reste même si un ancêtre
   *  se déplie. Rempli pendant renderList(), vidé à chaque rebuild. */
  private foldSubs = new Map<string, { el: HTMLElement; chain: string[] }[]>();

  /** display:none si une clé de pliage gouvernante est « 1 » — jamais
   *  sous filtre (l'arbre y est forcé déplié). */
  private foldHidden(chain: string[]): boolean {
    return !this.filter && chain.some((k) => localStorage.getItem(k) === "1");
  }

  /** Enregistre un élément sous chaque clé de sa chaîne de pliage —
   *  appelé pour tout nœud rendu (headers de groupe ET sessions). */
  private foldReg(chain: string[], el: HTMLElement) {
    for (const k of chain) this.foldSubs.get(k)?.push({ el, chain });
  }

  /** Toggle de pliage ciblé (#369) : le pliage est un état purement
   *  local — ni RPC ni rebuild. On inverse la clé, on bascule la
   *  classe/chevron du header et on recalcule le display des éléments
   *  indexés (chaque élément revalide sa chaîne entière : un groupe
   *  replié reste caché quand un ancêtre se déplie). Repli sur
   *  renderList() si la liste a changé depuis le dernier rendu (sig≠)
   *  ou qu'un rebuild est déjà différé (édition de titre / drag). */
  private toggleFold(key: string, head: HTMLElement) {
    const flipped = localStorage.getItem(key) !== "1";
    if (this.editCount > 0 || this.dragging > 0 || this.renderSig() !== this.listSig) {
      localStorage.setItem(key, flipped ? "1" : "0");
      this.renderList();
      return;
    }
    localStorage.setItem(key, flipped ? "1" : "0");
    head.classList.toggle("closed", flipped);
    const arrow = head.querySelector(".grp-arrow");
    if (arrow) arrow.innerHTML = icon(flipped ? "chev-right" : "chev-down");
    const cache = new Map<string, boolean>();
    const isFolded = (k: string) => {
      let v = cache.get(k);
      if (v === undefined) {
        v = localStorage.getItem(k) === "1";
        cache.set(k, v);
      }
      return v;
    };
    for (const it of this.foldSubs.get(key) ?? []) {
      it.el.style.display = it.chain.some(isFolded) ? "none" : "";
    }
    // Les clés ac-grp-* font partie de renderSig() : resynchroniser la
    // signature pour qu'un refresh() sans autre changement ne déclenche
    // pas un rebuild complet pour ce seul toggle.
    this.listSig = this.renderSig();
  }

  /** Tous les intrants dont dépend le HTML produit par renderList(),
   *  sérialisés : sessions (champs réellement affichés — ni cwd ni
   *  timestamps), état/nom des conns, groupes stockés, badges PR,
   *  tombstones de suppression, clés de pliage `ac-grp-*`, langue et
   *  filtre. refresh() est rappelé à chaque status_changed et par le
   *  watchdog des conns : sans ce garde-fou chaque tick reconstruisait
   *  tout le DOM de la liste (innerHTML + N nœuds + listeners) — le
   *  plus gros chunk de main-thread récurrent hors frappe (#294). */
  private renderSig(): string {
    const sess = app.lastSessions.map((s) => [
      s.conn ?? "", s.id, s.title, s.agent, s.group ?? "", s.state,
      s.offline ? 1 : 0, s.origin ?? "", s.spawned_by ?? "",
      // Parent d'affichage effectif : sans lui, un reparent/détache
      // sans autre changement de meta ne rebuildait pas l'arbre
      // (renderSig inchangée → renderList sortait tôt).
      treeParent(s) ?? "",
      s.last_error ?? null, s.wait ?? null, stateAgeBucket(s),
      s.queue_len ?? 0,
    ]);
    const connKeys = [
      ...new Set([
        ...this.conns.knownConns(),
        ...app.lastSessions.map((s) => s.conn ?? "default"),
      ]),
    ].sort();
    const conns = connKeys.map((k) => {
      const st = this.conns.state(k) ?? "ok";
      return [k, st, this.conns.hasCfg(k), this.conns.tip(st, k)];
    });
    const groups = connKeys.map((k) => [k, this.groups.stored(k)]);
    const prs = [...this.prBySess.entries()].map(([k, v]) => [
      k,
      v.map((p) => [
        p.repo, p.host ?? "", p.forge ?? "", p.pr, p.change_id ?? "",
        p.title ?? "", p.status ?? "", p.url ?? "",
      ]),
    ]);
    // Seules les clés vues au dernier rendu comptent (foldKeys) — voir
    // le champ : un scan de tout localStorage à chaque appel était le
    // 3e coût du toggle de groupe (#369).
    const fold: Record<string, string> = {};
    for (const k of this.foldKeys) {
      const v = localStorage.getItem(k);
      if (v !== null) fold[k] = v;
    }
    return JSON.stringify([
      this.filter, getLang(), app.current?.id ?? "", sess, conns,
      groups, prs, [...this.pendingDel].sort(), fold,
      isAndroid() ? 1 : 0,
    ]);
  }

  /** Rendu de #session-list depuis app.lastSessions — appelé par refresh()
   *  et à chaque frappe du filtre (pas de RPC : la donnée est déjà là).
   *  Filtre actif : seules les branches avec ≥1 session visible survivent,
   *  tout est déplié, et la 1re occurrence du filtre est surlignée. */
  private renderList() {
    // Une édition de titre est en cours : reconstruire la liste
    // détacherait l'input (blur → fin d'édition) — rebuild différé, le
    // dernier done() rejoue renderList(). Couvre les deux appelants :
    // refresh() (status_changed d'une session qui travaille) et les
    // frappes du filtre. Le flag se consomme au prochain rendu réel.
    // Même garde pendant un drag : détacher l'élément source tuerait le
    // drag anormalement (curseur "grabbing" résiduel — voir init()).
    if (this.editCount > 0 || this.dragging > 0) {
      this.rebuildPending = true;
      return;
    }
    const sig = this.renderSig();
    this.rebuildPending = false;
    if (sig === this.listSig) return; // DOM déjà à jour — rien à refaire
    this.listSig = sig;
    // Index de pliage ciblé (#369) : reconstruit avec le DOM — les
    // handlers de toggle et renderSig() suivante lisent cet état.
    this.foldKeys = new Set();
    this.foldSubs = new Map();
    const el = $("session-list");
    el.innerHTML = "";
    const f = this.filter;
    const hit = (txt: string) => (txt ?? "").toLowerCase().includes(f);
    // Rendu : connexion → groupes nommés (le store client garde les groupes
    // VIDES visibles hors filtre) → sessions non groupées.
    const byConn = new Map<string, SessionMeta[]>();
    for (const s of app.lastSessions) {
      if (this.pendingDel.has(s.id)) continue;
      const c = s.conn ?? "default";
      if (!byConn.has(c)) byConn.set(c, []);
      byConn.get(c)!.push(s);
    }
    // Hors filtre : conns suivies même sans session (ex. serveur down) →
    // header + badge. Filtré : une conn sans session visible disparaît.
    const connKeys = [
      ...new Set([...(f ? [] : this.conns.knownConns()), ...byConn.keys()]),
    ].sort();
    let shown = 0;
    // Section « À traiter » en tête (desktop — le mobile a son accueil
    // par état dans inbox.ts, ce bloc en est la contrepartie sidebar) :
    // les sessions qui attendent une action (waiting_input, failed,
    // error — sessionNeedsAction, indépendante du rôle chromatique :
    // waiting_input a désormais la teinte « attention » bleue, pas
    // « inference ») remontent ici EN PLUS de leur place dans l'arbre.
    // Hors filtre uniquement pour les sessions offline exclues : une
    // connexion morte n'a rien d'actionnable à traiter.
    if (!isAndroid()) {
      const todo = app.lastSessions
        .filter(
          (s) =>
            !this.pendingDel.has(s.id) &&
            !s.offline &&
            sessionNeedsAction(s.state, s.last_error) &&
            (!f ||
              hit(sessionDisplayTitle(s)) || hit(s.title) || hit(s.agent) ||
              hit(s.origin ?? "") || hit(s.group ? grpNorm(s.group) : "")),
        )
        .sort((a, b) => sessionDisplayTitle(a).localeCompare(sessionDisplayTitle(b)));
      if (todo.length) {
        const head = document.createElement("div");
        head.className = "grp-head sess-todo-head";
        head.innerHTML =
          `<span class="grp-name">${esc(t("home_todo"))} · ${todo.length}</span>`;
        el.appendChild(head);
        for (const s of todo) {
          el.appendChild(this.sessRow(s, s.conn ?? "default", 0, []));
        }
        // Elles comptent pour le « aucun résultat » du filtre.
        shown += todo.length;
      }
    }
    for (const conn of connKeys) {
      const sessions = (byConn.get(conn) ?? []).sort((a, b) =>
        sessionDisplayTitle(a).localeCompare(sessionDisplayTitle(b)));
      // Une connexion ou un groupe dont le NOM matche affiche toutes ses
      // sessions (sinon l'utilisateur ne verrait que les titres chanceux).
      // Le hit porte sur le chemin complet : « a » matche « a/b » — le
      // sous-arbre du groupe nommé reste visible (sémantique « groupe »
      // étendue aux descendants).
      const connHit = !!f && hit(conn);
      const pass = (s: SessionMeta) =>
        !f || connHit || hit(s.group ? grpNorm(s.group) : "") ||
        hit(sessionDisplayTitle(s)) || hit(s.title) ||
        hit(s.agent) || hit(s.origin ?? "");

      // Arbre des groupes : chemins stockés (groupes VIDES visibles hors
      // filtre, ancêtres explicites) + chemins portés par les sessions ;
      // un nœud préfixe sans session propre est affiché quand même.
      const gRoot = new Map<string, GNode>();
      const ensure = (path: string): GNode => {
        let kids = gRoot, acc = "";
        let node: GNode = { path: "", name: "", kids: gRoot, rows: [] };
        for (const seg of path.split("/")) {
          acc = acc ? `${acc}/${seg}` : seg;
          let n = kids.get(seg);
          if (!n) {
            n = { path: acc, name: seg, kids: new Map(), rows: [] };
            kids.set(seg, n);
          }
          node = n;
          kids = n.kids;
        }
        return node;
      };
      if (!f) {
        for (const p of this.groups.stored(conn)) {
          const n = grpNorm(p);
          if (n) ensure(n);
        }
      }
      for (const s of sessions) {
        const g = s.group ? grpNorm(s.group) : "";
        if (g && pass(s)) ensure(g).rows.push(s);
      }
      // Groupe qui se normalise en "" (méta mal formée ex. "a//b" → ok,
      // "  " → vide) : la session retombe non groupée plutôt que perdue.
      const plain = sessions.filter((x) => !grpNorm(x.group ?? "") && pass(x));
      // Filtré : un nœud sans aucune session visible dans son sous-arbre
      // disparaît (règle inchangée, portée à la profondeur).
      const prune = (n: GNode): boolean => {
        for (const [k, kid] of [...n.kids]) if (!prune(kid)) n.kids.delete(k);
        return n.rows.length + n.kids.size > 0;
      };
      if (f) for (const [k, n] of [...gRoot]) if (!prune(n)) gRoot.delete(k);
      const countRows = (n: GNode): number =>
        n.rows.length + [...n.kids.values()].reduce((a, k) => a + countRows(k), 0);
      const treeRows = [...gRoot.values()].reduce((a, n) => a + countRows(n), 0);
      // Filtré : conn sans aucune session visible → pas de header. Hors
      // filtre : le header s'affiche même sans session (conns suivies).
      if (f && !gRoot.size && !plain.length) continue;
      shown += plain.length + treeRows;

      const key = `ac-grp-${conn}`;
      this.foldKeys.add(key);
      if (!this.foldSubs.has(key)) this.foldSubs.set(key, []);
      const connClosed = !f && localStorage.getItem(key) === "1";
      // Toutes les clés gouvernant les descendants de la connexion :
      // le pli de la conn masque l'arbre entier, celui d'un groupe
      // masque son sous-arbre (renderNode ajoute sa propre clé).
      const connChain = [key];
      const st = this.conns.state(conn) ?? "ok";
      const ch = document.createElement("div");
      ch.className = "grp-head grp-conn" + (connClosed ? " closed" : "");
      const badge = this.conns.hasCfg(conn)
        ? `<span class="conn-st ${st === "ok" ? "ok" : st === "reconnecting" ? "warn" : "bad"}"` +
          ` title="${q(esc(this.conns.tip(st, conn)))}">${st === "reconnecting" ? icon("refresh") : icon("dot")}</span> `
        : "";
      // Libellé lisible partout (revue galerie m-12) : la clé brute
      // « ssh:user@hôte:22 » s'affichait en majuscules via le CSS du
      // header — connLabel retire le préfixe transport et le port ssh
      // par défaut. Le header garde sa casse (text-transform:none).
      const connName = connLabel(conn);
      ch.innerHTML = `<span class="grp-arrow">${icon(connClosed ? "chev-right" : "chev-down")}</span> ${badge}<span class="grp-name">${this.hl(connName)}</span>` +
        `<button class="grp-add" title="${esc(t("new_group"))}">${icon("folder-plus")}` +
        `<span class="grp-add-lbl">${esc(t("new_group_lbl"))}</span></button>`;
      ch.onclick = () => {
        // Sous filtre l'arbre est forcé déplié : toggler persisterait un
        // état invisible à l'écran.
        if (this.filter) return;
        this.toggleFold(key, ch);
      };
      ch.querySelector(".grp-add")!.addEventListener("click", (e) => {
        e.stopPropagation();
        this.groups.openDlg("new", null, conn);
      });
      // Badge ≠ ok → clic = reconnecter maintenant (retry simple).
      ch.querySelector(".conn-st")?.addEventListener("click", (e) => {
        e.stopPropagation();
        if ((this.conns.state(conn) ?? "ok") !== "ok") this.conns.retry(conn);
      });
      // Déposer sur le header connexion = racine : dégroupe une session,
      // remonte un sous-arbre (move(..., "") — comme un drop sans parent).
      this.bindDropTarget(ch, conn, undefined);
      bindCtx(ch, (x, y) => this.conns.openCtx(x, y, conn));
      el.appendChild(ch);

      // Rendu récursif d'un nœud : header pliable (état persisté par
      // CHEMIN COMPLET) → sous-groupes triés → sessions membres (sous-
      // agents imbriqués juste après leur parent via nestSessions).
      // Sémantique arbre : un ancêtre plié cache le nœud ENTIER (header
      // inclus), pas seulement ses sessions — contrairement à l'ancien
      // rendu plat où les headers de groupe survivaient au pliage conn.
      const firstMember = (n: GNode): SessionMeta | undefined => {
        if (n.rows[0]) return n.rows[0];
        for (const k of n.kids.values()) {
          const m = firstMember(k);
          if (m) return m;
        }
        return undefined;
      };
      // `chain` = toutes les clés de pliage gouvernant ce nœud et sa
      // descendance (conn + groupes ancêtres — sa propre clé est ajoutée
      // pour les enfants). Un nœud est masqué dès qu'une clé de sa
      // chaîne vaut "1" ; son propre pli ne masque que ses enfants.
      const renderNode = (n: GNode, gDepth: number, chain: string[]) => {
        const gkey = `ac-grp-${conn}::${n.path}`;
        this.foldKeys.add(gkey);
        const folded = !f && localStorage.getItem(gkey) === "1";
        if (!this.foldSubs.has(gkey)) this.foldSubs.set(gkey, []);
        const g = document.createElement("div");
        g.className = "grp-sub" + (folded ? " closed" : "");
        if (this.foldHidden(chain)) g.style.display = "none";
        if (gDepth > 0) g.style.paddingLeft = `${18 + 14 * gDepth}px`;
        g.title = t("drop_to_group"); // tooltip hors nom (le nom porte le chemin)
        g.innerHTML = `<span class="grp-arrow">${icon(folded ? "chev-right" : "chev-down")}</span> ` +
          `<span class="grp-name" title="${q(esc(n.path))}">${this.hl(n.name)}</span>` +
          `<button class="grp-add" title="${esc(t("new_sess_grp"))}">${icon("user-plus")}` +
          `<span class="grp-add-lbl">${esc(t("new_sess_grp_lbl"))}</span></button>`;
        g.onclick = () => {
          if (this.filter) return; // idem : pas de toggle invisible sous filtre
          this.toggleFold(gkey, g);
        };
        // Le header n'est masqué que par ses ancêtres (sa propre clé ne
        // le gouverne pas) ; les enfants porteront [...chain, gkey].
        this.foldReg(chain, g);
        // + : nouvel agent dans le groupe — agent + workspace du 1er
        // membre du sous-arbre préremplis (tri titre → "premier affiché").
        const ref = firstMember(n);
        g.querySelector(".grp-add")!.addEventListener("click", (e) => {
          e.stopPropagation();
          const apiConn = conn === "default" ? undefined : conn;
          this.newSess.setPendingGroup({ conn: apiConn, name: n.path });
          void this.newSess.open(apiConn, ref);
        });
        bindCtx(g, (x, y) => this.openGroupCtx(x, y, conn, n.path, ref));
        this.bindDropTarget(g, conn, n.path);
        this.bindGroupDrag(g, conn, n.path);
        el.appendChild(g);
        // Enfants : la clé du nœud s'ajoute à la chaîne de pliage —
        // qu'il soit plié ou non (le toggle la relira dans localStorage).
        const childChain = [...chain, gkey];
        for (const k of [...n.kids.values()].sort((a, b) => a.name.localeCompare(b.name))) {
          renderNode(k, gDepth + 1, childChain);
        }
        for (const { s, depth } of nestSessions(n.rows)) {
          el.appendChild(this.sessRow(s, conn, gDepth + 1, childChain, depth));
        }
      };
      for (const n of [...gRoot.values()].sort((a, b) => a.name.localeCompare(b.name))) {
        renderNode(n, 0, connChain);
      }
      for (const { s, depth } of nestSessions(plain)) {
        el.appendChild(this.sessRow(s, conn, 0, connChain, depth));
      }
    }
    if (f && !shown) {
      const none = document.createElement("div");
      none.className = "sess-none";
      none.textContent = t("sess_filter_none");
      el.appendChild(none);
    }
    this.onListRendered?.(
      app.lastSessions.filter((s) => !this.pendingDel.has(s.id)),
    );
    // listSig a été calculé avec les foldKeys du rendu PRÉCÉDENT :
    // le recalculer maintenant que l'index reflète ce DOM, sinon le
    // 1er toggle après un rendu pourrait croire la liste périmée.
    this.listSig = this.renderSig();
  }

  /** Payload du drag en cours — renseigné au dragstart (ligne session ou
   *  header de groupe). dataTransfer.getData n'est lisible qu'au drop :
   *  sans ce champ, impossible de refuser les cibles invalides pendant
   *  le survol (drop dans son propre sous-arbre, no-op…). */
  private dragPayload: DragPayload | null = null;

  /** Cible de drop : conn = câble (inter-serveur toujours refusé),
   *  group = chemin cible (undefined = racine → dégroupe une session,
   *  remonte un sous-arbre). Les cibles qui ne changeraient rien ou
   *  casseraient l'arbre n'allument pas le hint et refusent le drop. */
  private bindDropTarget(el: HTMLElement, conn: string, group: string | undefined) {
    const target = group ?? "";
    const ok = (p: DragPayload | null): boolean => {
      if (!p || p.conn !== conn) return false;
      if (p.kind === "group") {
        // Pas sur soi-même, pas dans son propre sous-arbre, pas sur son
        // parent actuel (déjà à cet endroit).
        return target !== p.path && !(target && inSubtree(target, p.path)) &&
          grpParent(p.path) !== target;
      }
      const s = app.lastSessions.find((x) => x.id === p.id);
      if (!s) return false;
      // No-op seulement si le groupe est déjà le bon ET qu'il n'y a
      // pas de surcharge à poser : une session nichée sous une autre
      // du même groupe DOIT pouvoir être déposée sur le header pour
      // se détacher (sinon le geste serait impossible à cet endroit).
      return grpNorm(s.group ?? "") !== target || treeParent(s) !== null;
    };
    el.addEventListener("dragover", (e) => {
      if (e.dataTransfer?.types.includes(DTYPE) && ok(this.dragPayload)) {
        e.preventDefault();
        el.classList.add("drop-hint");
      }
    });
    el.addEventListener("dragleave", () => el.classList.remove("drop-hint"));
    el.addEventListener("drop", async (e) => {
      e.preventDefault();
      el.classList.remove("drop-hint");
      try {
        const d = JSON.parse(e.dataTransfer!.getData(DTYPE)) as DragPayload;
        if (!ok(d)) return;
        if (d.kind === "group") {
          // Sous-arbre entier déplacé : meta.group de toutes les sessions
          // sous `d.path` + chemins stockés + clés de collapse migrés.
          if (!(await this.groups.move(conn, d.path, target))) {
            showErr(t("group_path_invalid"));
          }
        } else {
          const s = app.lastSessions.find((x) => x.id === d.id);
          if (!s) return;
          // Header de groupe/connexion = rang du compartiment : sur un
          // démon capable, la surcharge display_parent est posée à ""
          // (détachée) — sinon un spawned_by dans le même groupe la
          // re-nicherait sous sa créatrice. Vieux démon sans la
          // méthode : repli sur le simple changement de groupe.
          if (this.conns.rpcCapable(conn, "set_session_parent")) {
            await this.groups.applyAssignDetached(s, target || undefined);
          } else {
            await this.groups.applyAssign(s, target || undefined);
          }
        }
        void this.refresh();
      } catch {
        /* donnée étrangère : ignorer */
      }
    });
  }

  /** Ligne session = cible de drop : rattache la session glissée
   *  comme enfant d'affichage de celle-ci (display_parent + adoption
   *  du groupe de la cible — l'imbrication n'existe qu'à l'intérieur
   *  d'un même compartiment). La surcharge reste cosmétique :
   *  spawned_by (provenance) n'est pas réécrit. */
  private bindSessionDrop(el: HTMLElement, target: SessionMeta, conn: string) {
    const ok = (p: DragPayload | null): boolean => {
      // Seules les sessions sont des cibles « session » — un
      // sous-arbre de groupe ne peut pas s'y raccrocher.
      if (!p || p.kind === "group" || p.conn !== conn || p.id === target.id) return false;
      const src = app.lastSessions.find((x) => x.id === p.id);
      if (!src) return false;
      // Déjà enfant d'affichage de cette session dans son groupe →
      // no-op (un écart de groupe résiduel reste corrigeable).
      if (treeParent(src) === target.id &&
          grpNorm(src.group ?? "") === grpNorm(target.group ?? "")) return false;
      // Garde cycle : la source ne peut pas être un ancêtre de la
      // cible dans l'arbre d'affichage (sinon la hiérarchie boucle).
      return !displayAncestors(conn, target.id).has(src.id);
    };
    el.addEventListener("dragover", (e) => {
      if (e.dataTransfer?.types.includes(DTYPE) && ok(this.dragPayload)) {
        e.preventDefault();
        el.classList.add("drop-hint");
      }
    });
    el.addEventListener("dragleave", () => el.classList.remove("drop-hint"));
    el.addEventListener("drop", async (e) => {
      e.preventDefault();
      el.classList.remove("drop-hint");
      try {
        const d = JSON.parse(e.dataTransfer!.getData(DTYPE)) as DragPayload;
        if (d.kind === "group" || !ok(d)) return;
        const src = app.lastSessions.find((x) => x.id === d.id);
        if (!src) return;
        await this.groups.applyReparent(src, target);
        void this.refresh();
      } catch {
        /* donnée étrangère : ignorer */
      }
    });
  }

  /** Header de groupe = source de drag du sous-arbre entier. Desktop
   *  seulement — pas de DnD tactile : sur Android, déplacer un groupe
   *  = éditer son chemin dans le dialogue renommer. */
  private bindGroupDrag(el: HTMLElement, conn: string, path: string) {
    if (isAndroid()) return;
    el.draggable = true;
    el.addEventListener("dragstart", (e) => {
      const p: DragPayload = { kind: "group", path, conn };
      e.dataTransfer!.setData(DTYPE, JSON.stringify(p));
      e.dataTransfer!.effectAllowed = "move";
      this.dragPayload = p;
      // dragend → endDrag() (listener document, init) solde dragPayload.
    });
  }

  /** Actions session partagées entre le menu contextuel et le glisser des
   *  lignes de l'accueil mobile (N3/N4) : mêmes effets que les entrées
   *  « Mettre en veille » et « Supprimer la session… » (flux optimiste
   *  compris — la suppression passe par dlg-sessdel en amont). */
  sessionAction(s: SessionMeta, action: "sleep" | "delete", row?: HTMLElement) {
    if (action === "sleep") {
      void call("sleep_session", { session: s.id, conn: s.conn })
        .then(() => this.refresh())
        .catch((e) => showErr(String(e)));
      return;
    }
    row?.remove();
    void this.refresh();
    void this.deleteSessionNow(s)
      .catch((er) => showErr(String(er)))
      .finally(() => void this.refresh());
  }

  /** Ligne session standalone pour l'accueil « par état » (N3) : même
   *  clic, même appui long, même gemme que l'arbre, sans indentation. */
  buildRow(s: SessionMeta): HTMLElement {
    return this.sessRow(s, s.conn ?? "default", 0, []);
  }

  /** Menu contextuel session (clic droit / appui long) : rename / fork /
   *  groupe / exit — fixe au point cliqué sur desktop, action-sheet ancrée
   *  en bas sur Android. */
  private openSessionCtx(x: number, y: number, s: SessionMeta, row: HTMLElement) {
    this.ctx.innerHTML = `<div class="fctx-path">${esc(sessionDisplayTitle(s))}</div>`;
    menuBtn(this.ctx, t("ctx_rename"), "", () => {
      hideSessCtx();
      this.renameSessRow(s, row);
    });
    // Fork = respawn depuis la session native — impossible sans id natif.
    const forkBtn = menuBtn(this.ctx, t("ctx_fork"), "", () => {
      hideSessCtx();
      if (app.current?.id === s.id) this.chat.sysline(t("fork_started"));
      void call<{ session: string }>("fork_session", { session: s.id, conn: s.conn })
        .then(async (r) => {
          await this.refresh();
          if (r.session) await this.openSession(r.session);
        })
        .catch((e) => showErr(String(e)));
    });
    // Fork grisé sans id natif : un <button disabled> ne reçoit pas les
    // événements pointeur → l'infobulle vit sur une enveloppe.<span>.
    if (!s.native_session_id) {
      forkBtn.disabled = true;
      const tip = document.createElement("span");
      tip.className = "menu-tip";
      tip.title = t("ctx_fork_na");
      forkBtn.replaceWith(tip);
      tip.appendChild(forkBtn);
    }
    menuBtn(this.ctx, t("ctx_group"), "", () => {
      hideSessCtx();
      this.groups.openDlg("session", s);
    });
    // « Déplacer… » = surcharge display_parent (rattacher sous une
    // session / détacher / repli spawned_by) — le seul chemin de
    // réorganisation sur Android où le drag n'existe pas. Démon sans
    // la méthode (vieux) → l'entrée n'a pas d'effet, on la cache.
    if (this.conns.rpcCapable(s.conn ?? "default", "set_session_parent")) {
      menuBtn(this.ctx, t("ctx_move"), "", () => {
        hideSessCtx();
        this.groups.openMoveDlg(s);
      });
    }
    // Endormir = libère le process agent (la session native reste
    // reprenable — réveil auto au prochain envoi). Sans objet si la
    // session n'a déjà plus de process (dead/interrupted/asleep).
    const sleepBtn = menuBtn(this.ctx, t("ctx_sleep"), "", () => {
      hideSessCtx();
      this.sessionAction(s, "sleep");
    });
    sleepBtn.disabled = !!s.offline ||
      s.state === "asleep" || s.state === "wait-asleep" ||
      s.state === "dead" || s.state === "interrupted";
    // Forcer l'arrêt = tue le process agent (kill_session) — la session
    // reste, reprenable. Action destructive → double-clic armé comme
    // delete_path / grpdel.
    menuBtn(this.ctx, t("ctx_exit"), "danger", (b) => {
      if (!b.dataset.armed) {
        b.dataset.armed = "1";
        b.textContent = t("ctx_confirm");
        return;
      }
      hideSessCtx();
      this.killSession(s);
    });
    // Suppression = destructive ET irréversible (journal + fichiers) :
    // un dialogue nomme ce qui sera perdu — plus de ✕ sur les lignes.
    menuBtn(this.ctx, t("ctx_delete_sess"), "danger", () => {
      hideSessCtx();
      this.openSessionDelDlg(s);
    });
    placeMenu(this.ctx, "sctx", x, y);
  }

  /** kill_session (« Forcer l'arrêt ») — partagé par le menu contextuel,
   *  le menu ⋯ du header et la feuille Session mobile : tue le process
   *  agent, la session reste reprenable. */
  killSession(s: SessionMeta) {
    // Kill volontaire d'une session en starting : pas un échec de
    // spawn — retirer le watch pour ne pas toaster « n'a pas démarré ».
    app.spawnWatch.delete(s.id);
    void call("kill_session", { session: s.id, conn: s.conn })
      .then(() => this.refresh())
      .catch((e) => showErr(String(e)));
  }

  /** Session dont la suppression est affichée dans dlg-sessdel. */
  private sessDel: SessionMeta | null = null;

  /** « Supprimer la session… » : confirmation explicite nommant ce qui
   *  sera perdu (session, journal, fichiers) — dialogue partagé par le
   *  menu ⋯ du header, le clic droit et le glisser des lignes mobile. */
  openSessionDelDlg(s: SessionMeta) {
    this.sessDel = s;
    $("sd-summary").textContent = t("sessdel_summary", {
      title: sessionDisplayTitle(s),
      agent: s.agent,
      state: sessionStateLabel(s.state, s.last_error),
    });
    const warns = $("sd-warns");
    warns.innerHTML = "";
    warns.appendChild(sessdelWarn(t("sessdel_files")));
    if (["working", "compacting", "waiting_input", "starting"].includes(s.state))
      warns.appendChild(sessdelWarn(t("sessdel_busy")));
    ($("dlg-sessdel") as HTMLDialogElement).showModal();
  }

  /** Menu contextuel d'un groupe nommé (clic droit / appui long) : nouvelle
   *  session dans le groupe / renommer / dissoudre — même composant #sctx
   *  que les menus session/fichier/connexion (action-sheet sur Android).
   *  `ref` = 1er membre affiché, préremplit agent + workspace (comme "+"). */
  private openGroupCtx(
    x: number, y: number, conn: string, grp: string, ref?: SessionMeta,
  ) {
    this.ctx.innerHTML = `<div class="fctx-path">${esc(grp)}</div>`;
    menuBtn(this.ctx, t("new_sess_grp"), "", () => {
      hideSessCtx();
      const apiConn = conn === "default" ? undefined : conn;
      this.newSess.setPendingGroup({ conn: apiConn, name: grp });
      void this.newSess.open(apiConn, ref);
    });
    menuBtn(this.ctx, t("new_subgroup"), "", () => {
      hideSessCtx();
      this.groups.openDlg("new", null, conn, "", grp);
    });
    menuBtn(this.ctx, t("rename_group"), "", () => {
      hideSessCtx();
      this.groups.openDlg("rename", null, conn, grp);
    });
    // Dissoudre dégroupe tout le SOUS-ARBRE (sessions du nœud et de ses
    // descendants) — destructif → double-clic armé comme ctx_exit
    // (label dédié : on dégroupe, on ne supprime pas).
    const nMembers = this.groups.subtreeSize(conn, grp);
    menuBtn(this.ctx, t("dissolve_group"), "danger", (b) => {
      if (!b.dataset.armed) {
        b.dataset.armed = "1";
        b.textContent = t("ctx_dissolve_armed", { n: nMembers });
        return;
      }
      hideSessCtx();
      void this.groups.dissolve(conn, grp)
        .then(() => this.refresh())
        .catch((e) => showErr(String(e)));
    });
    // « Dissoudre et supprimer » : détruit les sessions du sous-arbre —
    // la confirmation (nombre, états, orch, ac-wait) vit dans
    // dlg-grpdel, pas de double-clic armé ici.
    menuBtn(this.ctx, t("grpdel_menu"), "danger", () => {
      hideSessCtx();
      this.groups.openDelDlg(conn, grp);
    });
    placeMenu(this.ctx, "sctx", x, y);
  }

  /** delete_session d'une session hors du flux « × » de ligne (ex.
   *  dissolve+delete d'un groupe) : mêmes tombstones que la
   *  suppression unitaire — pendingDel (events session_deleted sans
   *  toast, liste filtrée même si le snapshot date d'avant), markGone
   *  si la session est affichée, spawnWatch oublié. Rejette après
   *  restauration en cas d'échec RPC — l'appelant décide du sort
   *  (toast du flux ligne, comptage du flux groupe). */
  async deleteSessionNow(s: SessionMeta): Promise<void> {
    this.pendingDel.add(s.id);
    if (app.current?.id === s.id) {
      // Session affichée : markGone fait le ménage complet (conv
      // cachée, current, gem, boutons, badge "gone", updateHeader).
      // L'event session_deleted trouvera app.current déjà null → il
      // ne repassera pas par là.
      this.chat.markGone();
    } else {
      this.chat.dropConv(s.id);
    }
    // Suppression volontaire : même garde que kill — pas un échec de
    // spawn à notifier (checkSpawns l'oublierait de toute façon à la
    // sortie de liste, mais autant ne pas toaster entre-temps).
    app.spawnWatch.delete(s.id);
    try {
      await call("delete_session", { session: s.id, conn: s.conn });
      // Ménage composer local : l'event session_deleted ne sera pas
      // reçu pour une session de fond (subscription live = affichée
      // seule) — sans ce hook, brouillon/outbox/pièces garées fuiraient.
      this.onSessionDeleted?.(s.id);
    } catch (er) {
      this.pendingDel.delete(s.id);
      // Échec → la session existe encore : la réinjecter dans le
      // cache liste pour qu'elle réapparaisse au refresh (même
      // offline si la connexion est tombée entre-temps) — sauf si
      // sa connexion a été supprimée entre-temps.
      if (this.conns.hasCfg(s.conn ?? "local") &&
          !app.lastSessions.some((x) => x.id === s.id)) {
        app.lastSessions.push(s);
      }
      throw er;
    }
  }

  /** Renommage inline du titre dans la ligne session (même pattern que le
   *  double-clic sur chat-title). */
  private renameSessRow(s: SessionMeta, row: HTMLElement) {
    const span = row.querySelector<HTMLElement>(".t");
    if (!span) return;
    const inp = document.createElement("input");
    inp.className = "title-edit";
    inp.value = s.title;
    span.replaceWith(inp);
    row.draggable = false; // sinon un drag depuis l'input part en drag de ligne
    inp.focus();
    inp.select();
    // Tant que l'édition est ouverte, refresh() diffère son rebuild de
    // liste (un status_changed d'une session qui travaille ne doit pas
    // tuer la saisie) ; done() le déclenche à la fin.
    this.editCount++;
    let finished = false;
    const done = async (save: boolean) => {
      if (finished) return;
      finished = true;
      if (!isAndroid()) row.draggable = true;
      const v = inp.value.trim();
      if (inp.isConnected) inp.replaceWith(span);
      const changed = !!(save && v && v !== s.title);
      if (changed) {
        s.title = v;
        span.textContent = v;
        if (app.current?.id === s.id) {
          app.current.title = v;
          this.chat.setChatTitle();
        }
        await call("rename_session", { session: s.id, title: v, conn: s.conn })
          .catch((e) => showErr(String(e)));
      }
      this.editCount--;
      // Refresh seulement si utile : sauvegarde (retri par titre +
      // resync complet) ou rebuilds différés à rejouer — renderList()
      // suffit, les données sont déjà à jour (lastSessions et filtre ont
      // continué de bouger pendant l'édition). Un Escape/blur sans
      // changement ne vaut pas un round-trip.
      if (changed) void this.refresh();
      else if (this.editCount === 0 && this.rebuildPending) this.renderView();
    };
    inp.addEventListener("click", (e) => e.stopPropagation());
    inp.addEventListener("keydown", (e) => {
      if (e.key === "Enter") done(true);
      if (e.key === "Escape") done(false);
    });
    inp.addEventListener("blur", () => done(true));
  }

  private sessRow(s: SessionMeta, conn: string, gDepth: number, chain: string[], depth = 0): HTMLElement {
    const div = document.createElement("div");
    div.dataset.sid = s.id;
    div.className = "sess" + (gDepth ? " in-grp" : "") + (depth > 0 ? " sub" : "") +
      (s.offline ? " offline" : "") + (app.current?.id === s.id ? " active" : "") +
      (sessionNeedsAction(s.state, s.last_error) ? " needs" : "");
    // `chain` = clés de pliage gouvernant la ligne (conn + groupe
    // porteur + ancêtres) — indexées pour le toggle ciblé (#369).
    if (this.foldHidden(chain)) div.style.display = "none";
    this.foldReg(chain, div);
    // Indentation = profondeur de groupe (14px/niveau) + profondeur de
    // sous-agent (14px/niveau, cap visuel — les arbres de délégation
    // restent peu profonds), tooltip = provenance.
    const indent = gDepth * 14 + Math.min(depth, 4) * 14;
    if (indent > 0) div.style.marginLeft = `${indent}px`;
    if (s.spawned_by) {
      const parent = app.lastSessions.find((x) => x.id === s.spawned_by);
      div.title = t("spawned_by", { parent: parent?.title ?? s.spawned_by });
    } else if (s.origin) {
      div.title = t("origin_tip", { origin: s.origin });
    }
    const prs = this.prBySess.get(`${conn}${s.id}`) ?? [];
    const prHtml = prs.length
      ? `<span class="sess-pr" title="${q(esc(prs.map((p) => `${repoLabel(p)} ${prBadge(p)}${p.title ? ` — ${p.title}` : ""}${p.status ? ` (${p.status})` : ""}`).join("\n")))}">${prs.map((p) => prBadge(p)).join(" ")}</span>`
      : "";
    // Provenance affichée : préfixe « scheme: » retiré (component:,
    // feature:…) et détail entre parenthèses coupé — la pilule est
    // tronquée à 9em, une parenthèse ouverte y restait jamais fermée
    // (revue galerie m-31). Groupes « (…) » retirés où qu'ils soient ;
    // parenthèse jamais fermée coupée aussi — sinon une origine comme
    // « (suite) » ou « nom (détail » laissait la puce réduite à « ( »
    // (revue m-6). Le nom complet reste dans le title.
    const originBase = (s.origin ?? "").replace(/^[a-z-]+:/, "").trim();
    const originShown =
      originBase
        .replace(/\s*\([^)]*\)/g, "")
        .replace(/\s*\(.*$/, "")
        .replace(/^\(+/, "")
        .trim() ||
      originBase.replace(/^\(+|\)+$/g, "").trim() ||
      originBase;
    const originHtml = s.origin
      ? `<span class="sess-origin" title="${q(esc(t("origin_tip", { origin: s.origin })))}">${t("via")} ${this.hl(originShown || s.origin)}</span>`
      : "";
    // Erreur à reprise auto (#510) : le tooltip dit explicitement que le
    // démon relance seul + l'heure du retry — la teinte orange seule ne
    // porte pas toute l'information (et le sarcelle wait la partageait
    // avec les attentes non-erreur avant #510).
    const autoRetry = errorAutoRetry(s.state, s.last_error);
    const retryAtSecs = autoRetryAt(s.state, s.last_error);
    const retryAtTxt =
      typeof s.last_error?.retry_at === "number" && s.last_error.retry_at > 0
        ? ` · ${t("sess_retry_at", { t: new Date(s.last_error.retry_at * 1000).toLocaleTimeString() })}`
        : "";
    const dotTip =
      s.state === "error" && s.last_error
        ? autoRetry
          ? `${sessionStateLabel(s.state, s.last_error)}${ageTip(errorAgeSecs(s))} · ${t("dot_retry_tip")}` +
            `: ${s.last_error.kind} · ${s.last_error.message} · x${s.last_error.count}${retryAtTxt}`
          : `${sessionStateLabel("error")}${ageTip(errorAgeSecs(s))}: ${s.last_error.kind} · ${s.last_error.message} · x${s.last_error.count}${retryAtTxt}`
        : s.state === "asleep"
          ? `${sessionStateLabel("asleep")}${stateAgeTip(s)} · ${t("dot_asleep_tip")}`
          : s.state === "compacting"
            ? `${sessionStateLabel("compacting")}${stateAgeTip(s)}`
            : s.state === "wait-asleep"
            ? `${sessionStateLabel("asleep")} · ${sessionStateLabel("wait")}${waitTip(s)} · ${t("dot_wait_tip")}`
            : s.state === "wait"
              ? `${sessionStateLabel("wait")}${waitTip(s)} · ${t("dot_wait_tip")}`
              : sessionStateLabel(s.state);
    // Badge visible « 3 h » pour une session endormie (#383) ou en
    // erreur (#500 — « ça fait combien de temps qu'elle est plantée ? ») —
    // wait-asleep garde le rendu existant (l'âge du waiter fait déjà
    // foi dans le tooltip, pas de double comptage). Erreur prolongée
    // au-delà d'ERR_HOT_S : badge « hot » (rouge plein, pulsé) — le
    // seuil où la reprise auto bornée est épuisée ou l'escalade
    // orchestrateur doit déjà avoir parlé (#502).
    const rowAge = s.state === "asleep" ? stateAgeSecs(s)
      : s.state === "error" ? errorAgeSecs(s)
      : null;
    const ageHot = s.state === "error" && rowAge != null && rowAge >= ERR_HOT_S;
    const ageHtml = rowAge != null
      ? `<span class="sess-age${ageHot ? " hot" : ""}" title="${q(esc(dotTip))}">${this.hl(fmtDur(rowAge))}</span>`
      : "";
    // Compte à rebours de la reprise auto (#510) : horloge + « ↻ 4 min »
    // dans la ligne secondaire, à côté du badge d'âge — « en erreur
    // depuis 8 min · reprise dans 4 min » raconte toute l'histoire au
    // scan, sans survol (invisible sur Android sinon). Icône seule
    // quand le retry_at n'est pas connu (rate_limit sans échéance
    // future) ; le libellé d'état « reprise auto » fait déjà foi.
    // Même cadence de rebuild que le badge d'âge (stateAgeBucket
    // couvre « error ») : aucun tick supplémentaire.
    const retryHtml = autoRetry
      ? `<span class="sess-retry" title="${q(esc(dotTip))}">${icon("clock")}` +
        (retryAtSecs != null
          ? `<span>${esc(t("sess_retry_in", { d: fmtDur(retryAtSecs - Date.now() / 1000) }))}</span>`
          : "") +
        `</span>`
      : "";
    // File d'attente dans la liste (#524) : la gemme ne porte qu'UN
    // état — un compact avec messages retenus (ou une file derrière un
    // tour, une erreur rate_limit…) restait muet tant que la session
    // n'était pas ouverte (le bandeau de file vit dans le chat). Le
    // compteur est composé dans la ligne secondaire, quel que soit
    // l'état — absent sur vieux démon (queue_len non émis).
    const queueLen = s.queue_len ?? 0;
    const queueHtml = queueLen > 0
      ? `<span class="sess-queue" title="${q(esc(t("queue_chip", { n: queueLen })))}">${icon("clock")}<b>${queueLen}</b></span>`
      : "";
    // Ligne session sur DEUX niveaux (#437) : titre pleine largeur
    // (jamais tronqué au profit des métadonnées), puis une ligne
    // « état · agent · #PR · via origine · file · âge · reprise » —
    // l'état est écrit en toutes lettres, plus seulement la gemme.
    const meta = [
      `<span class="sess-st st-${dotCls(s.state, s.last_error)}">${esc(sessionStateLabel(s.state, s.last_error))}</span>`,
      `<span class="a">${this.hl(s.agent)}</span>`,
      prHtml,
      originHtml,
      queueHtml,
      ageHtml,
      retryHtml,
    ]
      .filter(Boolean)
      .join(`<span class="sess-sep" aria-hidden="true">·</span>`);
    div.innerHTML =
      `<span class="dot st-${dotCls(s.state, s.last_error)}" title="${q(esc(dotTip))}">${dotIcon(s.state, s.last_error)}</span>` +
      `<span class="sess-col">` +
      `<span class="sess-l1"><span class="t">${this.hl(sessionDisplayTitle(s))}</span></span>` +
      `<span class="sess-l2">${meta}</span>` +
      `</span>`;
    div.onclick = () => {
      void this.openSession(s.id);
      // Mobile : l'écran Session glisse depuis la droite (retour ← /
      // système ramène à l'accueil).
      nav.enterSession();
    };
    bindCtx(div, (x, y) => this.openSessionCtx(x, y, s, div));
    if (!isAndroid()) {
      div.draggable = true;
      div.addEventListener("dragstart", (e) => {
        const p: DragPayload = { kind: "session", id: s.id, conn };
        e.dataTransfer!.setData(DTYPE, JSON.stringify(p));
        e.dataTransfer!.effectAllowed = "move";
        this.dragPayload = p; // soldé par endDrag() au dragend
      });
      // La ligne est aussi cible de drop : y déposer une session la
      // rattache comme enfant d'affichage (display_parent) — exige le
      // RPC dédié, absent des vieux démons (la ligne reste une simple
      // source de drag, comme avant).
      if (this.conns.rpcCapable(conn, "set_session_parent")) {
        this.bindSessionDrop(div, s, conn);
      }
    }
    return div;
  }

  init() {
    // Confirmation « Supprimer la session… » : ok → flux optimiste
    // partagé (sessionAction "delete") ; la ligne est retrouvée par
    // data-sid pour disparaître sans attendre le démon.
    const sd = $("dlg-sessdel") as HTMLDialogElement;
    sd.addEventListener("close", (e) => {
      if ((e.target as HTMLDialogElement).returnValue !== "ok") return;
      const s = this.sessDel;
      this.sessDel = null;
      if (!s) return;
      const row = document.querySelector<HTMLElement>(
        `.sess[data-sid="${CSS.escape(s.id)}"]`);
      this.sessionAction(s, "delete", row ?? undefined);
    });
    $("sd-cancel").onclick = () => sd.close("cancel");
    // Desktop : les listes des vues Repos/Backlog vivent dans les
    // panneaux plein #chat (#repos-view / #backlog-view) — la sidebar
    // reste le navigateur de sessions. Android : elles restent en
    // place, la sidebar EST l'écran d'accueil.
    if (!isAndroid()) {
      $("repos-view").appendChild($("pr-list"));
      $("backlog-view").appendChild($("backlog-list"));
    }
    // Sélecteur de vue agents ↔ repos ↔ backlog : état persisté,
    // restauration avant le premier refresh (repos se synchronise
    // dessus, backlog démarre son fetch borné via applyView).
    const sv = localStorage.getItem("ac-sideview");
    this.view = sv === "repos" || sv === "backlog" ? sv : "agents";
    this.applyView();
    // ✕ des panneaux plein #chat → retour à la vue agents (le choix
    // reste persisté : recliquer l'onglet rouvre la vue).
    for (const [viewId, closeId] of [
      ["repos-view", "rv-close"],
      ["backlog-view", "blv-close"],
    ] as const) {
      $(closeId).onclick = () => this.setView("agents");
      $(viewId).addEventListener("keydown", (e) => {
        if (e.key === "Escape") this.setView("agents");
      });
    }
    // Un overlay de discussion ouvert pendant une vue plein #chat
    // (Réglages, Journaux, Composants…) → retour à agents : deux
    // panneaux absolus inset:0 ne peuvent coexister. Le callback est
    // idempotent — il ne fait que refléter la priorité des overlays.
    if (!isAndroid()) {
      const watched = [...Sidebar.CHAT_OVERLAY_IDS, "search-wrap"];
      const mo = new MutationObserver(() => {
        if (this.view === "agents" || this.mapOpen) return;
        for (const id of watched) {
          const el = document.getElementById(id) as HTMLElement | null;
          if (el && !el.hidden) {
            this.setView("agents");
            return;
          }
        }
      });
      for (const id of watched) {
        const el = document.getElementById(id);
        if (el) mo.observe(el, { attributes: true, attributeFilter: ["hidden"] });
      }
    }
    // Sélection d'un autre onglet que « Diagramme » = navigation : la
    // vue diagramme se ferme, comme le font les clics session (elle ne
    // persiste pas par-dessus le contenu demandé — no-op si déjà fermée).
    $("sv-agents").onclick = () => { this.map.close(); this.setView("agents"); };
    $("sv-repos").onclick = () => { this.map.close(); this.setView("repos"); };
    $("sv-backlog").onclick = () => { this.map.close(); this.setView("backlog"); };

    // Badge « Repos » tenu à jour hors de l'onglet : pr_list = lecture
    // locale du registre (léger — pas de sync forge), cadence 60 s.
    this.prCountTimer = window.setInterval(() => void this.prCountTick(), 60_000);

    // Filtre de l'arbre : recherche par nom de session / agent / groupe /
    // connexion. Rendu local instantané — pas de debounce, pas de RPC.
    const fIn = $("sess-filter-input") as HTMLInputElement;
    const fClr = $("sess-filter-clear");
    const applyFilter = () => {
      this.filter = fIn.value.trim().toLowerCase();
      fClr.hidden = !this.filter;
      this.renderView();
    };
    fIn.addEventListener("input", applyFilter);
    fIn.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && fIn.value) {
        fIn.value = "";
        applyFilter();
        e.stopPropagation(); // ne pas fermer un menu ctx en même temps
      }
    });
    fClr.addEventListener("click", () => {
      fIn.value = "";
      applyFilter();
      fIn.focus();
    });
    // Ctrl/Cmd+F sans session ouverte → filtre d'arbre (avec session, le
    // handler de search.ts prend la main pour la recherche d'historique).
    // Pas sous un <dialog> ouvert : l'input invisible volerait les frappes.
    window.addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && (e.key === "f" || e.key === "F") &&
          !app.current && !document.querySelector("dialog[open]")) {
        e.preventDefault();
        fIn.focus();
        fIn.select();
      }
    });

    // Fermeture du menu ctx : clic ailleurs / Échap / scroll de la liste.
    // Un clic DANS le menu ne doit pas le fermer avant l'action du bouton.
    this.ctx.addEventListener("click", (e) => e.stopPropagation());
    window.addEventListener("click", hideSessCtx);
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape") hideSessCtx();
    });
    $("session-list").addEventListener("scroll", hideSessCtx);

    // ── Cycle de vie du drag & drop ──────────────────────────────
    // Un rebuild de la liste pendant un drag détache l'élément source
    // → le drag meurt de façon anormale et, sous WebKitGTK/Wayland,
    // le curseur "grabbing" (main fermée) reste collé sans recours
    // possible côté web (bug toolkit connu). Trois gardes :
    //  · compteur de drags en vol → renderList() diffère ses rebuilds ;
    //  · drop d'une session hors cible avalé au niveau document =
    //    annulation propre partout (le chemin "drop refusé" déclenche
    //    le même curseur collé) ;
    //  · dragend solde le compteur, purge les .drop-hint qu'un drag
    //    annulé (Échap) laisserait allumés et oublie dragPayload
    //    (sinon les hints resteraient pilotés par un payload périmé) ;
    //    mouseup sert de watchdog si le toolkit tue le drag sans
    //    émettre dragend — endDrag est l'unique point « drag mort ».
    const endDrag = () => {
      this.dragging = 0;
      this.dragPayload = null;
      document
        .querySelectorAll(".drop-hint")
        .forEach((el) => el.classList.remove("drop-hint"));
      if (this.rebuildPending) this.renderList();
    };
    document.addEventListener("dragstart", () => {
      this.dragging++;
    });
    document.addEventListener("dragend", endDrag);
    document.addEventListener("dragover", (e) => {
      if (e.dataTransfer?.types.includes(DTYPE)) e.preventDefault();
    });
    document.addEventListener("drop", (e) => {
      if (e.dataTransfer?.types.includes(DTYPE)) e.preventDefault();
    });
    document.addEventListener("mouseup", () => {
      // Aucun mouseup n'atteint le document pendant un drag vivant :
      // en recevoir un alors que dragging>0 = drag mort sans dragend.
      if (this.dragging) endDrag();
    });

    // Redimensionnement de la sidebar : drag sur la poignée bord droit.
    // Largeur persistée dans localStorage.
    const bar = $("sidebar");
    const grip = $("sidebar-resize");
    // Pas de plafond arbitraire : la sidebar peut prendre toute la
    // fenêtre moins un plancher pour le contenu principal (320 = le
    // min-width des blocs de chat). Sur fenêtre très étroite le cap
    // reste ≥ le min de la sidebar (elle ne compresse pas sous 180).
    const clamp = (x: number) =>
      Math.min(Math.max(180, window.innerWidth - 320), Math.max(180, x));
    const applyW = (w: number) => {
      bar.style.width = w + "px";
      bar.style.minWidth = w + "px";
    };
    const saved = Number(localStorage.getItem("sidebar-w"));
    if (saved && !isAndroid()) applyW(clamp(saved));
    // Fenêtre rétrécie : re-plafonner l'affichage — sinon la poignée
    // sort de l'écran et la sidebar devient irréductible. localStorage
    // n'est pas touché : la largeur voulue survit au ré-agrandissement.
    // Android : la sidebar est un drawer 100vw (grip caché) — un
    // re-plafonnement au resize le casserait (rotation, clavier).
    if (!isAndroid()) {
      window.addEventListener("resize", () => {
        if (bar.offsetWidth) applyW(clamp(bar.offsetWidth));
      });
    }
    grip.addEventListener("mousedown", (e) => {
      e.preventDefault();
      grip.classList.add("drag");
      document.body.style.userSelect = "none";
      const move = (ev: MouseEvent) => {
        // Bouton relâché hors fenêtre → mouseup perdu : auto-relâcher
        // (sinon userSelect reste "none" et le grip suit la souris).
        if (ev.buttons === 0) {
          up(ev);
          return;
        }
        applyW(clamp(ev.clientX));
      };
      const up = (ev: MouseEvent) => {
        document.removeEventListener("mousemove", move);
        document.removeEventListener("mouseup", up);
        grip.classList.remove("drag");
        document.body.style.userSelect = "";
        localStorage.setItem("sidebar-w", String(clamp(ev.clientX)));
      };
      document.addEventListener("mousemove", move);
      document.addEventListener("mouseup", up);
    });
  }
}

/** Ligne d'avertissement du dialogue de suppression de session — même
 *  style que les warnings du dialogue dissolve+delete (grpdel). */
function sessdelWarn(msg: string): HTMLElement {
  const p = document.createElement("p");
  p.className = "gd-warn";
  p.textContent = msg;
  return p;
}
