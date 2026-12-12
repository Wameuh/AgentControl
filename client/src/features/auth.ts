// ---------------------------------------------------------------------------
// Dialogue « auth guidée » (item #402) : re-login d'un agent CLI depuis
// AgentControl — le démon pilote `claude auth login` / `codex login
// --with-api-key` (drivers auth.rs), le client affiche l'URL OAuth
// cliquable, le champ de saisie (code/clé) et l'état du flux.
//
// Sécurité : la saisie (code OAuth, clé API) part en auth_agent_input
// et n'est JAMAIS journalisée — ni ici (pas de client.log, input
// password), ni côté démon. Les credentials restent sur l'hôte du
// démon, comme un login manuel.
//
// Transport : les events `auth_event` sont poussés sur la connexion
// qui a lancé le flux — écoutés via listen("auth-event") filtrés par
// l'id du flux. Filet de sécurité : polling auth_agent_get toutes les
// 2 s tant que le flux n'est pas terminal (couvre les pushes manqués
// quand aucune session n'est souscrite).
// ---------------------------------------------------------------------------

import { $, dlgErr, esc } from "../core/dom";
import { connLabel } from "../core/conn";
import { call, callBg } from "../core/rpc";
import { listen } from "../core/bridge";
import { SessionMeta } from "../core/types";
import { t } from "../i18n";

interface AuthOpenOpts {
  conn?: string;
  agent: string;
  agentName?: string;
  /** Session débitrice en error:auth — proposée à la reprise après
   *  un login validé (resume_session + rouvrir la conversation). */
  sessionId?: string;
}

interface AuthSnapshot {
  auth?: string;
  agent?: string;
  state?: string;
  url?: string;
  prompt?: string;
  detail?: string;
  last_line?: string;
  supported?: boolean;
  mode?: string;
  manual?: string;
  reason?: string;
  already_running?: boolean;
}

const POLL_MS = 2000;
const TERMINAL = new Set(["done", "failed", "cancelled"]);

export class AuthDialog {
  /** Connexions connues pour le select serveur (injecté). */
  knownConns: () => string[] = () => [];
  /** Reprendre la session après un login validé (injecté — resume +
   *  rouvrir la conversation, même chemin que le bouton Reprendre). */
  resumeSession: (id: string, conn: string) => Promise<void> = async () => {};
  /** Reprendre TOUTES les sessions de l'agent mortes en error:auth
   *  (#480 — un wipe OAuth en tue souvent plusieurs d'un coup) :
   *  injecté, resume séquentiel puis réouverture de la première. */
  resumeAuthErrorSessions: (agent: string, conn: string) => Promise<number> =
    async () => 0;

  private authId = "";
  private agent = "";
  private conn = "";
  private sessionId = "";
  private manual = "";
  /** Méthode du prochain flux : "oauth" (login fichier credentials)
   *  ou "setup_token" (`claude setup-token` → CLAUDE_CODE_OAUTH_TOKEN
   *  du profil — voie durable headless, #480). */
  private method = "oauth";
  /** Vrai quand le driver a annoncé la capacité setup-token. */
  private setupTokenCapable = false;
  /** Génération d'ouverture/tentative : incrémentée à chaque open,
   *  fermeture et nouvelle tentative — les réponses async (login,
   *  sonde, polling) d'une tentative périmée sont ignorées, et un
   *  flux créé par une réponse tardive est annulé sur SA connexion. */
  private gen = 0;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private unlisten: (() => void) | null = null;
  private submitting = false;

  init() {
    // Events `auth_event` → filtrés par l'id du flux courant (un seul
    // dialogue à la fois ; les ids sont uniques par connexion).
    void listen<Record<string, unknown>>("auth-event", (m) => {
      const v = m.payload as Record<string, unknown>;
      if (v.auth !== this.authId || !this.authId) return;
      this.onEvent(v);
    });
    $("auth-close").onclick = () => this.close();
    $("auth-cancel-flow").onclick = () => void this.cancelFlow();
    $("auth-retry").onclick = () => {
      this.gen++;
      void this.startFlow();
    };
    $("auth-submit").onclick = () => void this.submit();
    $("auth-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void this.submit();
      }
    });
    $("auth-copy").onclick = () => {
      const u = $("auth-url") as HTMLAnchorElement;
      void navigator.clipboard?.writeText(u.href).then(() => {
        ($("auth-copy") as HTMLButtonElement).textContent = t("auth_copied");
      });
    };
    $("auth-resume").onclick = () => {
      const id = this.sessionId;
      this.close();
      if (id) void this.resumeSession(id, this.conn).catch((e) => console.error(e));
    };
    $("auth-setup-token").onclick = () => {
      // Le dialogue auto-démarre un flux « oauth » à l'ouverture :
      // sans annulation explicite, la demande setup_token se
      // rattacherait au flux vivant (mauvais mode, aucun token
      // persisté — review #550). On tue le flux courant puis on
      // relance en mode setup_token ; le démon refuse de toute façon
      // un rattachement cross-mode (reason:"flow_running").
      // Bouton désactivé dès le clic : l'annulation est async et un
      // double-clic lancerait deux transitions concurrentes dont la
      // réponse stale pourrait annuler le flux already_running
      // valide — probeStatus le réactive à la prochaine sonde.
      const btn = $("auth-setup-token") as HTMLButtonElement;
      btn.disabled = true;
      const id = this.authId;
      this.method = "setup_token";
      this.gen++;
      this.authId = "";
      this.stopPoll();
      void (async () => {
        if (id) {
          await call("auth_agent_cancel", {
            auth: id,
            conn: this.conn,
          }).catch(() => {});
        }
        void this.startFlow();
      })();
    };
    $("auth-resume-all").onclick = () => {
      const agent = this.agent;
      const conn = this.conn;
      this.close();
      void this.resumeAuthErrorSessions(agent, conn).catch((e) =>
        console.error(e),
      );
    };
    // Le <dialog> se ferme aussi par Échap / clic sur ::backdrop.
    $("dlg-auth").addEventListener("close", () => this.teardown());
    $("dlg-auth").addEventListener("cancel", () => {
      // Annulation du flux en cours : un login abandonné à moitié ne
      // doit pas laisser le CLI tourner 15 min côté démon.
      if (this.authId && !TERMINAL.has($("auth-state").dataset.state ?? "")) {
        void this.cancelFlow(true);
      }
    });
  }

  open(opts: AuthOpenOpts) {
    const dlg = $("dlg-auth") as HTMLDialogElement;
    if (dlg.open) return;
    this.gen++; // invalide les réponses du dialogue précédent
    this.agent = opts.agent;
    this.sessionId = opts.sessionId ?? "";
    this.authId = "";
    this.manual = "";
    this.method = "oauth";
    this.setupTokenCapable = false;
    this.submitting = false;
    // Select serveur : toutes les connexions connues, présélection =
    // conn passée (session affichée / carte agent) sinon la 1re.
    const cs = $("auth-conn") as HTMLSelectElement;
    cs.innerHTML = "";
    const conns = this.knownConns();
    for (const k of conns) {
      const o = document.createElement("option");
      o.value = k;
      o.textContent = connLabel(k) || k;
      cs.appendChild(o);
    }
    cs.value = opts.conn && conns.includes(opts.conn) ? opts.conn : (conns[0] ?? "");
    this.conn = cs.value;
    cs.disabled = false; // ré-armé à chaque ouverture (verrou flux)
    cs.onchange = () => {
      this.conn = cs.value;
      void this.probeStatus();
    };
    ($("auth-conn-wrap") as HTMLElement).hidden = conns.length < 2;
    $("auth-agent").textContent = `${opts.agentName || opts.agent} (${opts.agent})`;
    this.resetView();
    dlg.showModal();
    void this.probeStatus();
    void this.startFlow();
  }

  private close() {
    ($("dlg-auth") as HTMLDialogElement).close();
  }

  /** Arrêt propre : polling + flux distant annulé si vivant. */
  private teardown() {
    this.gen++; // toute réponse async encore en vol devient obsolète
    this.stopPoll();
    this.setConnLocked(false);
    if (this.authId) {
      const id = this.authId;
      // Flux déjà terminal → l'annulation est un no-op côté démon
      // (state gardé en data-state pour trancher sans RPC).
      const st = ($("auth-state") as HTMLElement).dataset.state ?? "";
      if (!TERMINAL.has(st)) {
        void call("auth_agent_cancel", { auth: id, conn: this.conn }).catch(() => {});
      }
      this.authId = "";
    }
  }

  private stopPoll() {
    if (this.pollTimer !== null) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  private resetView() {
    $("auth-out").textContent = "";
    $("auth-out").hidden = true;
    $("auth-url-wrap").hidden = true;
    $("auth-input-wrap").hidden = true;
    $("auth-manual").hidden = true;
    $("auth-done").hidden = true;
    $("auth-failed").hidden = true;
    $("auth-retry").hidden = true;
    $("auth-cancel-flow").hidden = true;
    $("auth-resume").hidden = true; // révélé par onDone seulement
    $("auth-resume-all").hidden = true; // révélé par onDone seulement
    $("auth-setup-token").hidden = true; // révélé par probeStatus
    $("auth-risk").hidden = true;
    ($("auth-submit") as HTMLButtonElement).disabled = false;
    const st = $("auth-state") as HTMLElement;
    st.textContent = t("auth_waiting");
    delete st.dataset.state;
    dlgErr("auth-err", null);
  }

  /** Sonde de statut préalable — badge informatif avant de lancer le
   *  flux (l'état courant de l'agent est utile même si le login
   *  repart de zéro). */
  private async probeStatus() {
    const g = this.gen;
    try {
      const r = (await callBg("auth_agent_status", {
        agent: this.agent,
        conn: this.conn,
      })) as {
        supported?: boolean;
        logged_in?: boolean | null;
        state?: string;
        manual?: string;
        setup_token?: boolean;
        risk?: string;
      };
      if (g !== this.gen) return; // sonde d'une tentative périmée
      if (!r.supported) {
        // Aucun driver : le flux n'a aucune chance — instructions
        // manuelles directes.
        this.showManual(r.manual ?? "");
        return;
      }
      const st = $("auth-state") as HTMLElement;
      // Capacité setup-token : proposée comme voie durable headless
      // (#480) quand l'agent est claude (file credentials partagée).
      this.setupTokenCapable = r.setup_token === true;
      const stb = $("auth-setup-token") as HTMLButtonElement;
      stb.hidden = !this.setupTokenCapable;
      stb.disabled = false; // réactivé par la sonde (anti double-clic)
      // Avertissement préventif : login par fichier + sessions
      // concurrentes = race de refresh possible.
      $("auth-risk").hidden = r.risk !== "refresh_race";
      if (r.state === "wiped") {
        st.textContent = t("auth_state_wiped");
      } else if (r.logged_in === true) {
        st.textContent = t("auth_already_ok");
      } else if (r.logged_in === false) {
        st.textContent = t("auth_state_expired");
      }
    } catch {
      // Sonde en échec : on tente quand même le flux — le démon
      // répondra supported:false avec les instructions manuelles.
    }
  }

  /** Démarre (ou relance) le flux de login côté démon. */
  private async startFlow() {
    this.resetView();
    // La connexion et la génération sont capturées au départ : si
    // l'utilisateur les change (ou ferme/réouvre le dialogue) pendant
    // que le RPC est en vol, la réponse appartient à une tentative
    // périmée — on annule le flux orphelin sur SA connexion au lieu
    // de l'attacher au dialogue courant.
    const conn = this.conn;
    const g = this.gen;
    try {
      const r = (await call("auth_agent_login", {
        agent: this.agent,
        conn,
        ...(this.method === "setup_token" ? { method: "setup_token" } : {}),
      })) as AuthSnapshot;
      if (g !== this.gen || conn !== this.conn) {
        if (r.auth) {
          void call("auth_agent_cancel", { auth: r.auth, conn }).catch(() => {});
        }
        return;
      }
      if (r.supported === false) {
        this.showManual(r.manual ?? "");
        return;
      }
      this.authId = r.auth ?? "";
      // Le flux est vivant : proposer l'annulation explicite (en
      // plus du retry/Échap-fermeture).
      $("auth-cancel-flow").hidden = false;
      if (r.already_running) {
        // Un flux vivait déjà (autre client) : on s'y rattache par
        // auth_get — les pushes continuent d'arriver.
      }
      if (r.manual) this.manual = r.manual;
      this.applySnapshot(r);
      this.startPoll();
      // Le flux appartient à la connexion qui l'a démarré : tant
      // qu'il vit, input/get/cancel doivent viser le même démon —
      // le sélecteur est verrouillé (re-déverrouillé à l'état
      // terminal ou à la fermeture pour permettre un changement
      // d'hôte à la prochaine tentative).
      this.setConnLocked(true);
    } catch (e) {
      if (g !== this.gen) return; // erreur d'une tentative périmée
      dlgErr("auth-err", String(e));
      this.setStateText("failed");
    }
  }

  private setConnLocked(locked: boolean) {
    ($("auth-conn") as HTMLSelectElement).disabled = locked;
  }

  private async cancelFlow(silent = false) {
    if (!this.authId) return;
    const id = this.authId;
    try {
      await call("auth_agent_cancel", { auth: id, conn: this.conn });
    } catch (e) {
      if (!silent) dlgErr("auth-err", String(e));
    }
  }

  private startPoll() {
    this.stopPoll();
    this.pollTimer = setInterval(() => {
      if (!this.authId) return;
      const g = this.gen;
      void callBg("auth_agent_get", { auth: this.authId, conn: this.conn })
        .then((r) => {
          if (g === this.gen) this.applySnapshot(r as AuthSnapshot);
        })
        .catch(() => {});
    }, POLL_MS);
  }

  /** Fusionne un instantané (push state ou réponse auth_get) dans la
   *  vue — url/prompt/dernier état si présents. */
  private applySnapshot(s: AuthSnapshot) {
    if (!s || typeof s !== "object") return;
    if (s.url) this.showUrl(s.url);
    if (s.prompt) this.showInput(s.prompt);
    if (s.state === "done") this.onDone();
    else if (s.state === "failed") this.onFailed(s.detail);
    else if (s.state === "cancelled") {
      this.setStateText("cancelled");
      this.stopPoll();
      this.setConnLocked(false);
    } else if (s.state) {
      const st = $("auth-state") as HTMLElement;
      st.textContent = t("auth_waiting");
      st.dataset.state = s.state;
    }
    if (s.last_line && !$("auth-out").hidden) {
      // auth_get ne rejoue pas l'historique — last_line est un repère,
      // les lignes complètes viennent des pushes `output`.
    }
  }

  private onEvent(v: Record<string, unknown>) {
    const kind = v.kind as string | undefined;
    if (kind === "output") {
      const txt = String(v.text ?? "");
      if (!txt) return;
      const out = $("auth-out") as HTMLElement;
      out.hidden = false;
      const line = document.createElement("div");
      line.className = "auth-line";
      line.textContent = txt;
      out.appendChild(line);
      out.scrollTop = out.scrollHeight;
      return;
    }
    if (kind === "url") {
      this.showUrl(String(v.url ?? ""));
      return;
    }
    if (kind === "prompt") {
      // Le type de saisie est dans `prompt` ("code"|"api_key") —
      // `kind` vaut toujours la chaîne de frame "prompt".
      this.showInput(String(v.prompt ?? "code"));
      return;
    }
    if (kind === "state") {
      const st = String(v.state ?? "");
      if (st === "done") this.onDone();
      else if (st === "failed") this.onFailed(v.detail ? String(v.detail) : undefined);
      else if (st === "cancelled") {
        this.setStateText("cancelled");
        this.stopPoll();
        this.setConnLocked(false);
      }
    }
  }

  private showUrl(url: string) {
    if (!url) return;
    const a = $("auth-url") as HTMLAnchorElement;
    a.href = url;
    a.textContent = url;
    ($("auth-url-wrap") as HTMLElement).hidden = false;
  }

  private showInput(kind: string) {
    const wrap = $("auth-input-wrap") as HTMLElement;
    if (!wrap.hidden) return; // déjà affiché — ne pas écraser la saisie
    wrap.hidden = false;
    const inp = $("auth-input") as HTMLInputElement;
    const isKey = kind === "api_key";
    inp.type = isKey ? "password" : "text";
    inp.placeholder = t(isKey ? "auth_input_key" : "auth_input_code");
    inp.value = "";
    inp.focus();
    ($("auth-submit") as HTMLButtonElement).textContent = t("auth_submit");
  }

  private async submit() {
    const inp = $("auth-input") as HTMLInputElement;
    const v = inp.value.trim();
    if (!v || !this.authId || this.submitting) return;
    this.submitting = true;
    ($("auth-submit") as HTMLButtonElement).disabled = true;
    try {
      await call("auth_agent_input", {
        auth: this.authId,
        input: v,
        conn: this.conn,
      });
      // La saisie n'est plus utile une fois envoyée — le champ est
      // vidé immédiatement (jamais conservé, jamais journalisé).
      inp.value = "";
      this.setStateText("awaiting_input");
    } catch (e) {
      dlgErr("auth-err", String(e));
    } finally {
      this.submitting = false;
      ($("auth-submit") as HTMLButtonElement).disabled = false;
    }
  }

  private onDone() {
    this.stopPoll();
    this.setConnLocked(false);
    const st = $("auth-state") as HTMLElement;
    st.textContent = t("auth_done");
    st.dataset.state = "done";
    $("auth-done").hidden = false;
    $("auth-input-wrap").hidden = true;
    $("auth-cancel-flow").hidden = true;
    $("auth-resume").hidden = !this.sessionId;
    // Sessions error:auth de l'agent (un wipe OAuth en tue
    // souvent plusieurs) — proposition de reprise groupée.
    void this.offerResumeAll();
  }

  private async offerResumeAll() {
    const g = this.gen;
    let n = 0;
    try {
      const r = await call<SessionMeta[]>("list_sessions", {
        conn: this.conn,
      });
      // list_sessions fusionne TOUTES les connexions côté bridge
      // (params.conn ignoré) et injecte s.conn par entrée — sans ce
      // filtre le compteur mélangerait les sessions error:auth des
      // autres démons (review #550).
      n = (r ?? []).filter(
        (s) =>
          (s.conn ?? "web") === this.conn &&
          s.agent === this.agent &&
          s.last_error?.kind === "auth" &&
          s.state === "error",
      ).length;
    } catch {
      return;
    }
    if (g !== this.gen || n === 0) return;
    const b = $("auth-resume-all") as HTMLButtonElement;
    b.textContent = `${t("auth_resume_all")} (${n})`;
    b.hidden = false;
  }

  private onFailed(detail?: string) {
    this.stopPoll();
    this.setConnLocked(false);
    const st = $("auth-state") as HTMLElement;
    st.textContent = t("auth_failed");
    st.dataset.state = "failed";
    $("auth-failed").hidden = false;
    // onFailed peut être rejouée (push + polling) — une seule ligne
    // de détail.
    ($("auth-failed") as HTMLElement)
      .querySelectorAll(".auth-fail-detail")
      .forEach((n) => n.remove());
    if (detail) {
      const d = document.createElement("div");
      d.className = "auth-line auth-fail-detail";
      d.textContent = detail;
      ($("auth-failed") as HTMLElement).appendChild(d);
    }
    // Garde-fou : instructions manuelles + nouvelle tentative.
    if (this.manual) this.showManual(this.manual);
    $("auth-retry").hidden = false;
    $("auth-cancel-flow").hidden = true;
  }

  private showManual(manual: string) {
    this.manual = manual || this.manual;
    const box = $("auth-manual") as HTMLElement;
    box.hidden = false;
    box.innerHTML =
      `<strong>${esc(t("auth_manual_h"))}</strong>` +
      (this.manual
        ? `<div class="auth-manual-cmd"><code>${esc(this.manual)}</code></div>`
        : "");
  }

  private setStateText(state: string) {
    const st = $("auth-state") as HTMLElement;
    st.dataset.state = state;
    st.textContent =
      state === "failed"
        ? t("auth_failed")
        : state === "cancelled"
          ? t("auth_cancelled")
          : t("auth_waiting");
  }
}
