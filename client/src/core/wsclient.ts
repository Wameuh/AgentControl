// ---------------------------------------------------------------------------
// Transport web : une WebSocket = une connexion démon. Le navigateur parle
// le protocole NDJSON exact des sockets TCP/Unix, chaque ligne JSON dans
// une frame texte — pendant navigateur de client_core::Client.
//
//   {id, req: "<méthode>", ...params}   → requête (idem ReqKind)
//   {id, ok, result|error}              ← réponse, routée par id
//   {push: "event"|"term_data"|"term_exit", …} ← relayé aux listeners
//
// La clé de connexion unique en mode web est "web" — l'équivalent mono
// serveur des clés ssh/tcp du client desktop (list_sessions/daemon_status
// sont émulés dans leur forme fusionnée pour réutiliser le watchdog).
// ---------------------------------------------------------------------------

import { t } from "../i18n";
import { $, esc } from "./dom";
import { perfProbes } from "./probe";
import {
  SESSIONS_DELTA_MAX_KNOWN,
  SESSIONS_DELTA_MAX_ROUNDS,
  applySessionsDelta,
  deltaKnown,
  sortedSessionRows,
} from "./sessions-delta";

type Pending = {
  resolve: (v: unknown) => void;
  reject: (e: Error) => void;
  timer: ReturnType<typeof setTimeout>;
};
type Listener = (payload: unknown) => void;

const CALL_TIMEOUT = 60_000;
/** Borne de l'upgrade WS : un handshake jamais conclu (proxy/tunnel
 *  qui avale la réponse) ne doit pas épingler connectPromise —
 *  passé ce délai on avorte la socket et on laisse le retry/backoff
 *  rejouer. Surchargeable en test via window.__acWsOpenMs. */
const OPEN_TIMEOUT_MS = 15_000;
const TOKEN_KEY = "ac-web-token";
/** Clé de conn unique du mode web (connKeyOf({kind:"web"}) côté client). */
export const WEB_CONN = "web";
/** Méthodes en lecture seule dont les appels identiques en vol sont
 *  fusionnés (miroir de `req_dedupable` côté client-core Rust) : N
 *  callers simultanés partagent UNE requête et sa réponse — 4×
 *  list_sessions parallèles = 1 réponse sérialisée, pas 4. Les
 *  méthodes à effet de bord en sont exclues. */
const DEDUP_METHODS = new Set([
  "daemon_status", "list_sessions", "list_agents", "agent_caps",
  "model_costs",
  "model_catalog", "session_info", "events", "search_events",
  "first_post", "list_pinned", "queue_list", "list_dir", "find_files",
  "list_native_sessions", "get_blob", "read_file", "download_path",
  "daemon_log_tail", "list_components", "component_info",
  "component_logs", "component_catalog", "component_query",
  "component_choices",
  "forge_list", "pr_list", "pr_list_page", "pr_sync", "backlog_metrics",
  "usage_stats", "list_sessions_page", "list_sessions_delta",
  "session_catalogs", "subscribe",
]);

type Row = Record<string, unknown>;

/** Vrai si l'erreur est le refus de parse « variante inconnue » pour
 *  EXACTEMENT `method` — et SEULEMENT ça (#421) : « response too large:
 *  <method>… » contient le nom sans être un parse, et une variante
 *  inconnue tierce peut citer `method` dans ses variantes attendues —
 *  replier sur l'un ou l'autre basculait en liste non paginée, frame
 *  géante rejetée à chaque poll. */
function isUnknownVariant(msg: string, method: string): boolean {
  const m =
    /^(?:parse: )?(?:unknown variant|unrecognized(?: variant| method)?|unknown method|unsupported method)[ :]+[`'"]?([^`'", :]+)[`'"]?(?:[, :]|$)/.exec(
      msg,
    );
  return m?.[1] === method;
}

/** Tableau de lignes-objets exigé par les formes de liste — toute
 *  autre réponse est malformée (jamais de partiel implicite). */
function rows(value: unknown, method: string): Row[] {
  if (
    !Array.isArray(value) ||
    value.some((r) => !r || typeof r !== "object" || Array.isArray(r))
  ) {
    throw new Error(`${method}: malformed response`);
  }
  return value;
}

class WsClient {
  private ws: WebSocket | null = null;
  private seq = 1;
  private pending = new Map<number, Pending>();
  /** Appels dédupliqués en vol : clé méthode+sérialisation params →
   *  promesse partagée (voir DEDUP_METHODS). */
  private inflight = new Map<string, Promise<unknown>>();
  private handlers = new Map<string, Set<Listener>>();
  private connectPromise: Promise<Record<string, unknown>> | null = null;
  private rxTotal = 0;
  private txTotal = 0;
  /** Lignes-réponse reçues toutes confondues (même sans waiter —
   *  timeout abandonné) : la croissance prouve que le chemin RPC
   *  répond en retard sous congestion — même signal que
   *  `ClientStats.responses` côté Tauri (#548). */
  private respTotal = 0;
  /** Replay `subscribe` annoncé (replay_events) et events déjà vus :
   *  `replayPending()` = events de rattrapage encore attendus — borne
   *  la grâce watchdog. Comptage d'events, pas d'octets : le volume
   *  fil n'est pas prévisible (send_push cape/tronque), le nombre
   *  si — le démon émet exactement backlog.len() (#548). */
  private replayExpect = 0;
  private replayRx = 0;
  /** Cache versionné du `pr_list` fusionné, par params sérialisés
   *  (même motif que `pr_cache` du bridge Tauri, state.rs) : la
   *  première page porte `if_version` → `unchanged` rend les rows
   *  mémorisées sans transfert ; purgé à chaque mort de socket —
   *  un cache survivant au reconnect pourrait viser un autre
   *  démon/registre sous la même clé "web". */
  private prCache = new Map<
    string,
    { version: string; rows: Record<string, unknown>[] }
  >();
  /** Cache versionné des `session_catalogs`, par session (#551,
   *  miroir de `catalogs_cache` du bridge Tauri, state.rs) :
   *  `if_version` → `unchanged` réutilise les catalogues mémorisés —
   *  ~39 Ko évités à chaque réouverture sans changement ; purgé à
   *  chaque mort de socket comme `prCache`. */
  private catalogsCache = new Map<
    string,
    { version: string; cat: Record<string, unknown> }
  >();
  /** Cache delta des `list_sessions` (#564, miroir de
   *  `sessions_cache` du bridge Tauri, state.rs) : id → dernière
   *  ligne reçue (avec son `rev`). `list_sessions_delta` n'envoie
   *  que `known` = id→rev et le démon ne sert que le diff — un
   *  refresh à état inchangé ne re-télécharge plus les métas à
   *  chaque tick sidebar. Purgé à chaque mort de socket comme
   *  `prCache`/`catalogsCache`. */
  private sessionsCache = new Map<string, Row>();
  /** Capacité `list_sessions_delta` : false = vieux démon
   *  (« unknown variant » mémorisé — la pagination prend le relais
   *  sans repayer l'aller-retour à chaque refresh). */
  private sessionsDeltaOk = true;
  private lastNet = { at: 0, rx: 0, tx: 0 };
  /** Dernier octet reçu — du trafic entrant récent prouve le transport
   *  vivant même quand une requête expire (démon lent ≠ lien mort). */
  private lastRxAt = Date.now();
  /** Promesse de token partagée : une seule modale à la fois. */
  private authGate: Promise<string> | null = null;
  private authResolve: ((t: string) => void) | null = null;
  /** Reject du open() en vol — close() l'invoque pour solder la
   *  promesse : sans elle, neutraliser onclose la laisserait pendante
   *  à jamais et connectPromise ne se libérerait plus (#586). */
  private openReject: ((e: Error) => void) | null = null;

  // -- Token -----------------------------------------------------------------

  /** Token courant : `?token=` d'URL (nettoyé de la barre) puis storage. */
  token(): string | null {
    const url = new URL(location.href);
    const fromUrl = url.searchParams.get("token");
    if (fromUrl) {
      sessionStorage.setItem(TOKEN_KEY, fromUrl);
      url.searchParams.delete("token");
      // Le token quitte l'URL visible : historique, captures, partage.
      history.replaceState(null, "", url);
      return fromUrl;
    }
    return sessionStorage.getItem(TOKEN_KEY);
  }

  /** Token garanti : storage, sinon modale de saisie (validée sur /auth). */
  private ensureToken(): Promise<string> {
    const tok = this.token();
    if (tok) return Promise.resolve(tok);
    if (!this.authGate) {
      this.authGate = new Promise<string>((res) => (this.authResolve = res));
      this.showAuthOverlay();
    }
    return this.authGate;
  }

  /** Vérifie un token auprès du démon (`/auth?token=` → 204). Erreur
   *  réseau → `true` optimiste : la WS échouera d'elle-même si le démon
   *  est down, inutile de bloquer la saisie sur l'état réseau. */
  private async checkToken(tok: string): Promise<boolean> {
    try {
      const r = await fetch(`/auth?token=${encodeURIComponent(tok)}`);
      return r.status !== 401;
    } catch {
      return true;
    }
  }

  /** Après un échec de connexion : re-vérifie le token stocké — 401 →
   *  oubli + ré-affichage de la modale à la prochaine tentative. */
  private async reverifyToken() {
    const tok = sessionStorage.getItem(TOKEN_KEY);
    if (!tok) return;
    if (!(await this.checkToken(tok))) {
      sessionStorage.removeItem(TOKEN_KEY);
      this.authGate = null;
    }
  }

  private submitToken(tok: string) {
    const done = (ok: boolean) => {
      if (!ok) {
        const err = $("wa-err");
        err.textContent = t("web_token_err");
        err.hidden = false;
        return;
      }
      sessionStorage.setItem(TOKEN_KEY, tok);
      const gate = this.authResolve;
      $("web-auth")!.hidden = true;
      // La prochaine invalidation recréera une promesse + modale.
      this.authResolve = null;
      gate?.(tok);
    };
    void this.checkToken(tok).then(done);
  }

  /** Modale de saisie du token — injectée à la demande (i18n déjà prêt,
   *  le boot l'appelle après initLang). */
  private showAuthOverlay() {
    let ov = $("web-auth") as HTMLElement | null;
    if (!ov) {
      ov = document.createElement("div");
      ov.id = "web-auth";
      ov.innerHTML = `
        <div class="wa-card">
          <div class="wa-title">${esc(t("web_token_h"))}</div>
          <div class="wa-msg">${esc(t("web_token_msg"))}</div>
          <input id="wa-input" class="wa-input" type="password" autocomplete="off"
                 placeholder="${esc(t("web_token_ph"))}" />
          <div class="wa-err" id="wa-err" hidden></div>
          <button id="wa-go" class="wa-go">${esc(t("web_token_go"))}</button>
        </div>`;
      document.body.appendChild(ov);
      const go = () => {
        const inp = $("wa-input") as HTMLInputElement;
        if (inp.value.trim()) this.submitToken(inp.value.trim());
      };
      ov.querySelector("#wa-go")!.addEventListener("click", go);
      ov.querySelector("#wa-input")!.addEventListener("keydown", (e) => {
        if ((e as KeyboardEvent).key === "Enter") go();
      });
    }
    ov.hidden = false;
    (ov.querySelector("#wa-input") as HTMLInputElement).focus();
  }

  // -- Connexion --------------------------------------------------------------

  /** Établit le transport (équivalent `invoke("connect")` desktop :
   *  renvoie le daemon_status pour les capabilities). Idempotent — un
   *  appel en vol est partagé par tous les demandeurs. */
  connect(): Promise<Record<string, unknown>> {
    this.connectPromise ??= this.doConnect().finally(
      () => (this.connectPromise = null),
    );
    return this.connectPromise;
  }

  private async doConnect(): Promise<Record<string, unknown>> {
    if (this.ws?.readyState === WebSocket.OPEN) {
      return this.rawCall("daemon_status", {}) as Promise<Record<string, unknown>>;
    }
    const tok = await this.ensureToken();
    await this.open(tok);
    return this.rawCall("daemon_status", {}) as Promise<Record<string, unknown>>;
  }

  /** Ferme le transport (`disconnect`) — les requêtes en vol sont
   *  rejetées, la conn reste marquée down jusqu'au prochain connect. */
  close() {
    const ws = this.ws;
    this.ws = null;
    // connect() en vol sur cette socket (CONNECTING) : ses handlers
    // sont neutralisés juste en dessous → sa promesse open() ne se
    // solderait jamais et connectPromise resterait épinglée à jamais —
    // chaque connect() suivant dédupliquerait sur une promesse morte
    // et la conn ne pourrait plus revenir (« connexion perdue »
    // persistante, #586). La solder d'abord : doConnect rejette et
    // connectPromise se libère dans son finally.
    this.openReject?.(new Error(t("conn_offline")));
    if (ws) {
      ws.onclose = null;
      ws.onmessage = null;
      try {
        ws.close();
      } catch {
        /* déjà morte */
      }
    }
    this.prCache.clear();
    this.catalogsCache.clear();
    this.sessionsCache.clear();
    // Nouvelle socket = possiblement un autre démon : la capacité
    // delta est ré-évaluée (un « unknown variant » mémorisé ne doit
    // pas survivre à un upgrade du démon, #564 revue).
    this.sessionsDeltaOk = true;
    this.failAll(new Error(t("conn_offline")));
  }

  private open(tok: string): Promise<void> {
    return new Promise((resolve, reject) => {
      const proto = location.protocol === "https:" ? "wss" : "ws";
      const ws = new WebSocket(
        `${proto}://${location.host}/ws?token=${encodeURIComponent(tok)}`,
      );
      this.ws = ws;
      let opened = false;
      // Toute issue passe par settle : onopen, onclose pré-open, timer
      // d'upgrade ou close() externe via openReject — la promesse
      // Promise ignore les seconds settle, mais timer/openReject
      // doivent être relâchés à chaque sortie.
      const settle = (fn: () => void) => {
        clearTimeout(timer);
        if (this.openReject === rejectOpen) this.openReject = null;
        fn();
      };
      const rejectOpen = (e: Error) => settle(() => reject(e));
      const openMs =
        (typeof window !== "undefined"
          ? (window as unknown as { __acWsOpenMs?: number }).__acWsOpenMs
          : undefined) ?? OPEN_TIMEOUT_MS;
      const timer = setTimeout(() => {
        // Upgrade jamais conclue : avorter la socket (→ onclose →
        // onDead/conn-dead) et solder la promesse — sinon open(),
        // donc connectPromise, resterait pendante à jamais.
        try {
          ws.close();
        } catch {
          /* déjà morte */
        }
        rejectOpen(new Error(t("conn_offline")));
      }, openMs);
      ws.onopen = () => {
        opened = true;
        settle(resolve);
      };
      ws.onmessage = (m) => this.onMessage(m);
      ws.onclose = () => {
        this.onDead(ws);
        if (!opened) {
          // Refus d'auth probable → re-vérifier le token pour la suite.
          void this.reverifyToken();
          rejectOpen(new Error(t("conn_offline")));
        } else {
          settle(() => {});
        }
      };
      ws.onerror = () => {
        // onclose suit systématiquement — là que reject/purge arrivent.
      };
      this.openReject = rejectOpen;
    });
  }

  /** Socket morte : rejette les requêtes en vol, prévient le manager
   *  (même sémantique que `conn-dead` du bridge Tauri → backoff retry). */
  private onDead(ws: WebSocket) {
    if (ws !== this.ws) return;
    this.ws = null;
    this.prCache.clear();
    this.catalogsCache.clear();
    this.sessionsCache.clear();
    this.sessionsDeltaOk = true;
    this.failAll(new Error(t("conn_offline")));
    this.emit("conn-dead", { conn: WEB_CONN, why: "websocket closed" });
    void this.reverifyToken();
  }

  private failAll(e: Error) {
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.reject(e);
    }
    this.pending.clear();
  }

  // -- RPC --------------------------------------------------------------------

  /** Appel démon — file derrière la connexion si elle n'est pas prête. */
  async call<T = unknown>(
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<T> {
    // conn est un routage multi-serveurs desktop — un seul démon ici.
    const p = { ...params };
    const conn = p.conn;
    delete p.conn;
    // Formes fusionnées du bridge Tauri, émulées en mono-serveur :
    if (method === "daemon_status" && conn === undefined) {
      const t0 = Date.now();
      try {
        const v = await this.callInner<Record<string, unknown>>(method, p);
        return { [WEB_CONN]: v, servers: 1, sessions: 1 } as T;
      } catch (e) {
        // Même télémétrie que la fusion Tauri : silent_ms prouve le
        // transport vivant (trafic entrant récent) → le watchdog
        // distingue lenteur démon et blackhole.
        const isTimeout = e instanceof Error && e.message === "daemon timeout";
        return {
          [WEB_CONN]: {
            error: isTimeout ? "timeout" : String(e),
            kind: isTimeout ? "timeout" : "error",
            rtt_ms: Date.now() - t0,
            silent_ms: Date.now() - this.lastRxAt,
            responses: this.respTotal,
            replay_pending: this.replayPending(),
          },
          servers: 1,
          sessions: 0,
        } as T;
      }
    }
    if (method === "list_sessions" || method === "pr_list") {
      // Les deux listes passent par leurs variantes paginées : les
      // réponses non paginées dépassaient le cap de frame protocole
      // (64 Kio, #415 — avant : pr_list 1,9 Mo #367, list_sessions
      // ~350 Kio+ selon le nombre de sessions) ; repli automatique
      // sur les variantes unitaires pour les vieux démons. Une conn
      // explicite reçoit les lignes brutes et les erreurs réelles.
      if (conn !== undefined) return this.listAll(method, p) as Promise<T>;
      try {
        const arr = await this.listAll(method, p);
        return arr.map((x) => ({ ...x, conn: WEB_CONN })) as T;
      } catch (e) {
        console.error(`[ws] ${method}:`, e);
        return [{ conn: WEB_CONN, conn_error: true }] as T;
      }
    }
    if (method === "session_info") {
      // proto≥2 : meta élidé de ses catalogues (#421) —
      // session_catalogs les fusionne avant retour.
      const v = await this.callInner<Record<string, unknown>>(method, p);
      return (await this.mergeSessionCatalogs(v, p)) as T;
    }
    if (method === "subscribe") {
      const pr = this.callInner<Record<string, unknown>>(method, p);
      // Le démon annonce le nombre exact d'events de replay qu'il va
      // pousser — la grâce watchdog s'y borne (replayPending décroît
      // à chaque push `event` reçu).
      void pr
        .then((v) => {
          const n = v?.replay_events;
          this.replayExpect = typeof n === "number" ? n : 0;
          this.replayRx = 0;
        })
        .catch(() => {});
      return pr as Promise<T>;
    }
    return this.callInner<T>(method, p);
  }

  /** Events de replay `subscribe` encore attendus sur le fil — 0 hors
   *  rattrapage annoncé ou une fois le volume passé. */
  private replayPending(): number {
    return Math.max(0, this.replayExpect - this.replayRx);
  }

  /** Fusionne `session_catalogs` dans `meta` d'une réponse
   *  `session_info` marquée `catalogs_split` (#421) — transparent
   *  pour les appelants (sélecteurs, slash-commands). Sans marqueur
   *  (vieux démon) ou en échec : meta inchangée. Cache versionné
   *  `catalogsCache` (#551) : `if_version` → `unchanged` réutilise
   *  les catalogues mémorisés sans transfert ; purgé à chaque mort
   *  de socket — un cache survivant au reconnect pourrait viser un
   *  autre démon/session sous la même clé. */
  private async mergeSessionCatalogs(
    v: Record<string, unknown>,
    params: Record<string, unknown>,
  ): Promise<Record<string, unknown>> {
    if (v?.catalogs_split !== true) return v;
    const session = params.session;
    if (typeof session !== "string" || !session) return v;
    const cached = this.catalogsCache.get(session);
    try {
      const cat = await this.callInner<Record<string, unknown>>(
        "session_catalogs",
        {
          session,
          ...(cached ? { if_version: cached.version } : {}),
        });
      // `unchanged` : réutiliser le catalogue mémorisé. Corps complet :
      // mettre le cache à jour quand le démon sert une `version` (vieux
      // démons : pas de version → pas de cache, corps simplement fusionné).
      let catObj: Record<string, unknown> | undefined;
      if (cat?.unchanged === true) {
        catObj = cached?.cat;
        // #554 : hit seulement si le catalogue mémorisé est réellement
        // réutilisé — `unchanged` sans entrée cache ne transfère rien
        // non plus mais ne vient de nulle part : compté miss. Le
        // verdict n'est PAS sondé ici : chat-view le compte une fois
        // par ouverture via `catalogs_cache` (les deux transports).
        v.catalogs_cache = cached ? "hit" : "miss";
      } else if (cat && typeof cat === "object") {
        v.catalogs_cache = "miss";
        if (typeof cat.version === "string") {
          this.catalogsCache.set(session, {
            version: cat.version,
            cat,
          });
        } else {
          // Vieux démon sans `version` : oublier l'entrée — inutile
          // de renvoyer `if_version` à chaque ouverture.
          this.catalogsCache.delete(session);
        }
        catObj = cat;
      }
      const meta = v.meta as Record<string, unknown> | undefined;
      if (meta && catObj) {
        for (const k of [
          "available_commands", "config_options",
          "available_models", "advisor_models",
        ]) {
          if (k in catObj) meta[k] = catObj[k];
        }
      }
    } catch {
      // Endpoint absent/injoignable : meta garde ses [] — dégradé.
    }
    return v;
  }

  /** `list_sessions` / `pr_list` complets via leurs variantes paginées
   *  (`*_page`, pages bornées ~48 Kio côté démon) : `next_offset: null`
   *  termine, un curseur strictement croissant poursuit — tout le reste
   *  est une erreur, jamais une liste tronquée rendue pour complète.
   *  Repli sur la variante unitaire uniquement en 1re page et
   *  uniquement sur « variante inconnue » exacte (#421).
   *
   *  `pr_list` ajoute le cache versionné `prCache` (miroir du bridge
   *  Tauri) : la 1re page porte `if_version` → `unchanged` rend les
   *  rows mémorisées sans transfert. Le cache n'est remplacé qu'à la
   *  page terminale validée : une page malformée ou une pagination
   *  interrompue ne doit jamais empoisonner la dernière liste connue
   *  bonne.
   *
   *  `list_sessions` passe par `list_sessions_delta` (#564) quand le
   *  cache `sessionsCache` est peuplé : `known` = id→rev, le démon ne
   *  sert que le diff — ~50 octets à état inchangé. « unknown variant »
   *  → `sessionsDeltaOk = false` mémorisé et repli pagination ; le
   *  plafond `known` garde la requête sous le cap de frame. */
  private async listAll(
    method: "pr_list" | "list_sessions",
    params: Record<string, unknown>,
  ): Promise<Row[]> {
    if (
      method === "list_sessions" &&
      this.sessionsDeltaOk &&
      this.sessionsCache.size > 0 &&
      this.sessionsCache.size <= SESSIONS_DELTA_MAX_KNOWN
    ) {
      try {
        return await this.listSessionsDelta();
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        if (isUnknownVariant(msg, "list_sessions_delta")) {
          // Vieux démon : plus jamais d'essai delta sur cette socket —
          // la pagination (qui remplit le cache) prend le relais.
          this.sessionsDeltaOk = false;
        } else if (!msg.includes("round limit")) {
          throw e;
        }
        // « round limit » : diff pathologique qui ne converge pas —
        // la pagination remplit le cache et le prochain refresh
        // retentera un delta avec des rev fraîches (#564 revue).
      }
    }
    const pageMethod = `${method}_page`;
    const field = method === "pr_list" ? "prs" : "sessions";
    const cacheKey = method === "pr_list" ? JSON.stringify(params) : "";
    const cached = method === "pr_list" ? this.prCache.get(cacheKey) : undefined;
    const all: Row[] = [];
    let offset = 0;
    // Version de la 1re page — le registre peut muter en cours de
    // pagination : une page suivante avec une version différente
    // signalerait un tableau incohérent → on repagine une fois, une
    // seconde divergence est une erreur (jamais de résultat mêlé).
    let version: string | undefined;
    let restarted = false;
    for (let i = 0; i < 40; i++) {
      let v: Record<string, unknown>;
      try {
        v = await this.callInner(pageMethod, {
          ...params,
          limit: field === "prs" ? 50 : 25,
          offset,
          ...(method === "pr_list" && offset === 0 && cached
            ? { if_version: cached.version }
            : {}),
        });
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        if (i === 0 && isUnknownVariant(msg, pageMethod)) {
          return rows(await this.callInner(method, params), method);
        }
        throw e;
      }
      if (v?.unchanged === true) {
        // `unchanged` n'a de sens qu'en 1re page, en réponse à
        // `if_version`, et pour la version exactement mémorisée.
        if (
          method === "pr_list" &&
          offset === 0 &&
          cached &&
          v.version === cached.version
        ) {
          return cached.rows.map((r) => ({ ...r }));
        }
        throw new Error(`${pageMethod}: unexpected unchanged`);
      }
      // Page validée AVANT le test de version : une page malformée est
      // une erreur, pas un motif de re-pagination.
      const items = rows(v?.[field], pageMethod);
      const next = v.next_offset;
      if (
        next !== null &&
        (!items.length ||
          typeof next !== "number" ||
          !Number.isSafeInteger(next) ||
          next <= offset)
      ) {
        throw new Error(`${pageMethod}: invalid next_offset`);
      }
      const pv = typeof v.version === "string" ? v.version : undefined;
      if (
        method === "pr_list" &&
        version !== undefined &&
        pv !== undefined &&
        version !== pv
      ) {
        if (restarted) {
          throw new Error(`${pageMethod}: registry version changed during pagination`);
        }
        restarted = true;
        offset = 0;
        all.length = 0;
        version = undefined;
        continue;
      }
      if (method === "pr_list" && version === undefined) version = pv;
      all.push(...items);
      if (next === null) {
        if (method === "pr_list" && version !== undefined) {
          this.prCache.set(cacheKey, {
            version,
            rows: all.map((r) => ({ ...r })),
          });
        }
        if (method === "list_sessions") {
          // Liste complète validée : cache du delta (#564) — chaque
          // entrée porte son `rev` (vieux démon : absent → la map
          // `known` l'ignore et le delta, s'il existe, les resert).
          this.sessionsCache.clear();
          for (const r of all) {
            const id = r.id;
            if (typeof id === "string") this.sessionsCache.set(id, { ...r });
          }
        }
        return all;
      }
      offset = next;
    }
    throw new Error(`${pageMethod}: page limit exceeded`);
  }

  /** `list_sessions` via `list_sessions_delta` (#564) : chaque round
   *  envoie `known` = id→rev du cache de travail et applique le diff
   *  (`applySessionsDelta` — module sessions-delta). `more: true` =
   *  le démon a tronqué le diff à sa borne octets : les `rev`
   *  fraîchement reçues sortent les entrées servies du diff suivant,
   *  convergence garantie. Le cache n'est remplacé qu'au `more: false`
   *  validé : un delta interrompu n'érode jamais la dernière liste
   *  connue bonne. */
  private async listSessionsDelta(): Promise<Row[]> {
    const byId = new Map<string, Row>();
    for (const [id, row] of this.sessionsCache) byId.set(id, { ...row });
    for (let round = 0; round < SESSIONS_DELTA_MAX_ROUNDS; round++) {
      const v = await this.callInner<Record<string, unknown>>(
        "list_sessions_delta",
        { known: deltaKnown(byId) },
      );
      const more = applySessionsDelta(byId, v);
      if (!more) {
        const out = sortedSessionRows(byId, v?.total);
        this.sessionsCache.clear();
        for (const [id, row] of byId) this.sessionsCache.set(id, row);
        return out;
      }
    }
    throw new Error("list_sessions_delta: round limit exceeded");
  }

  private async callInner<T>(method: string, params: Record<string, unknown>): Promise<T> {
    if (this.ws?.readyState !== WebSocket.OPEN) await this.connect();
    if (!DEDUP_METHODS.has(method)) return this.rawCall<T>(method, params);
    const key = method + "" + JSON.stringify(params);
    let p = this.inflight.get(key);
    if (!p) {
      p = this.rawCall(method, params);
      this.inflight.set(key, p);
      const done = () => {
        if (this.inflight.get(key) === p) this.inflight.delete(key);
      };
      // then() à deux branches : la promesse dérivée résout toujours —
      // pas de rejet non géré quand l'appel partagé échoue.
      p.then(done, done);
    }
    return p as Promise<T>;
  }

  private rawCall<T>(method: string, params: Record<string, unknown>): Promise<T> {
    const ws = this.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error(t("conn_offline")));
    }
    const id = this.seq++;
    const body = JSON.stringify({ id, req: method, ...params });
    const p = new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("daemon timeout"));
      }, CALL_TIMEOUT);
      this.pending.set(id, {
        resolve: resolve as (v: unknown) => void,
        reject,
        timer,
      });
    });
    this.txTotal += body.length;
    ws.send(body);
    return p;
  }

  private onMessage(m: MessageEvent) {
    const data = typeof m.data === "string" ? m.data : "";
    this.rxTotal += data.length;
    this.lastRxAt = Date.now();
    // Sonde télémétrie (#297) : octets + coût du JSON.parse par message.
    const probe = perfProbes.wsMsg;
    const t0 = probe ? performance.now() : 0;
    let v: Record<string, unknown>;
    try {
      v = JSON.parse(data);
    } catch {
      return;
    }
    // Frame au-dessus du cap protocole (64 Kio, #415) : le démon
    // n'en émet plus — sa présence signale un vieux démon ou un push
    // non borné ; le warn nomme le genre sans re-parser.
    if (data.length > 64 * 1024) {
      console.warn(
        `[ws] giant frame ${data.length} B — push=${String(v.push ?? "?")}`,
      );
    }
    probe?.(data.length, performance.now() - t0);
    if (v.push) {
      // Event de session : puise dans le replay annoncé (#548) —
      // saturant, les events live éteignent le compteur tôt.
      if (v.push === "event") this.replayRx++;
      // #554 : octets réels de la frame (push web — les pushes Tauri
      // passent par bridge.listen avec une taille estimée).
      perfProbes.push?.(data.length);
      // Push démon → nom d'event Tauri équivalent (le payload conserve
      // la forme brute : {session, event} / {term, data} / {term, code}
      // / {session, path}).
      const ev =
        v.push === "event"
          ? "session-event"
          : v.push === "term_data"
            ? "term-data"
            : v.push === "term_exit"
              ? "term-exit"
              : v.push === "dir_changed"
                ? "dir-changed"
                : v.push === "auth_event"
                  ? "auth-event"
                  : null;
      if (ev) this.emit(ev, v);
      return;
    }
    const id = v.id as number;
    // Réponse reçue — même sans waiter (timeout abandonné) : elle prouve
    // que le démon répond, fût-ce en retard sous flood (#548).
    if (id != null && v.ok != null) this.respTotal++;
    const p = this.pending.get(id);
    if (!p) return;
    this.pending.delete(id);
    clearTimeout(p.timer);
    if (v.ok) p.resolve(v.result ?? null);
    else p.reject(new Error(String(v.error ?? "?")));
  }

  /** Listener d'event (mêmes noms/payloads que les events Tauri). */
  on(name: string, cb: Listener): () => void {
    let set = this.handlers.get(name);
    if (!set) this.handlers.set(name, (set = new Set()));
    set.add(cb);
    return () => set.delete(cb);
  }

  private emit(name: string, payload: unknown) {
    for (const cb of this.handlers.get(name) ?? []) {
      try {
        cb(payload);
      } catch (e) {
        console.error(`[ws] listener ${name}:`, e);
      }
    }
  }

  // -- Statistiques lien (barre d'état — équivalent de sys_stats) --------------

  /** Débits rx/tx depuis le dernier appel (sondé périodiquement). */
  rates(): { rx_bps: number; tx_bps: number } {
    const now = Date.now();
    const dt = Math.max(1, (now - this.lastNet.at) / 1000);
    const r = {
      rx_bps: (this.rxTotal - this.lastNet.rx) / dt,
      tx_bps: (this.txTotal - this.lastNet.tx) / dt,
    };
    this.lastNet = { at: now, rx: this.rxTotal, tx: this.txTotal };
    return r;
  }
}

/** Singleton — une seule connexion démon par onglet (le multi-serveur
 *  n'existe pas en mode web : le démon qui sert la page EST le démon). */
export const wsClient = new WsClient();
