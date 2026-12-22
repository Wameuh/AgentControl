// ---------------------------------------------------------------------------
// Vue de connexion : remplace la zone de discussion pour choisir/éditer
// une connexion — PAS un dialogue modal (bloquant, masque tout) : c'est un
// panneau plein dans #chat comme settings-view (inert + nav + Échap).
// Modèle mono-connexion (#31) : c'est aussi l'écran d'accueil quand aucune
// connexion n'est up, et la progression d'install/update du démon y est
// inline (plus de dlg-daemon qui gelait la saisie derrière un backdrop).
// ---------------------------------------------------------------------------

import { invoke, getVersion, listen, isWeb } from "../core/bridge";
import { $, dlgErr, esc, notify, q } from "../core/dom";
import { bindLogView } from "../core/logview";
import { call } from "../core/rpc";
import { cmpVer, connKeyOf, daemonParams, minorOf } from "../core/conn";
import { accentOf, isAndroid } from "../core/chrome";
import type { SavedConn, SessionMeta } from "../core/types";
import { t, type Key } from "../i18n";
import { icon } from "../ui/icons";
import { nav } from "../ui/nav";
import { performDaemonRestart, showOutdated, updateFrozen } from "./update";
import { confirmPair, initPairing, renderAccesses, scanPair, shareQr } from "./pairing";
import type { ConnectionManager } from "./connections";

// Étapes du script ensure_daemon — chaque `echo step:<id>` distant est
// streamé (stderr/stdout selon le transport) en event `daemon-step`.
const SCRIPT_STEPS = ["check", "download", "integrity", "push", "install", "service", "verify"];
// Variante pour l'auto-update via ReqKind::UpdateDaemon (pas de script).
const SELF_STEPS = ["send", "restart"];

/** Préfixe d'erreur typée émis par la commande Tauri `connect` :
 *  `connect-failed:<kind>:<detail>` — kinds `transport` |
 *  `daemon-absent` | `daemon-unresponsive` | `auth`
 *  (commands/connect.rs — `auth` = rejet du jeton démon, B1).
 *  Seul `daemon-absent` justifie la proposition d'install : tout autre
 *  échec (auth, DNS, timeout, démon gelé) doit montrer sa cause réelle. */
const CONNECT_FAIL_RE =
  /^connect-failed:(transport|daemon-absent|daemon-unresponsive|auth):([\s\S]*)$/;

/// « addr » d'une conn TCP directe en loopback ? Mêmes critères que
/// check_loopback côté démon : 127.0.0.0/8, ::1 ou localhost (brackets
/// IPv6 et « host:port » acceptés ; pas de résolution DNS ici).
function isLoopbackAddr(addr: string): boolean {
  let h = addr.trim();
  if (h.startsWith("[")) {
    const end = h.indexOf("]");
    if (end > 0) h = h.slice(1, end);
  } else if ((h.match(/:/g) ?? []).length === 1) {
    h = h.slice(0, h.indexOf(":"));
  }
  const v4 = h.split(".");
  return (
    h === "localhost" ||
    h === "::1" ||
    (v4.length === 4 && v4.every((p) => /^\d{1,3}$/.test(p)) && v4[0] === "127")
  );
}

/** Signature reconnaissable dans le détail d'un échec → clé i18n du
 *  message (cause + hint d'action) ; repli = libellé générique, le détail
 *  brut suit toujours le message. */
function transportHint(detail: string): Key {
  const d = detail.toLowerCase();
  if (/permission denied|password refused|auth failed|key refused|disposable key refused/.test(d))
    return "connfail_auth";
  if (/could not resolve|name or service|nodename nor servname|temporary failure in name|no such host/.test(d))
    return "connfail_dns";
  if (/timed? ?out|no route to host|network is unreachable/.test(d))
    return "connfail_unreachable";
  if (/connection refused|refused|refus/.test(d)) return "connfail_refused";
  if (/openssh|spawn ssh/.test(d)) return "connfail_ssh_missing";
  return "connfail_transport";
}

export class ConnView {
  private conns!: ConnectionManager;
  /** Rafraîchit la sidebar après connexion (injecté). */
  refresh: () => Promise<void> = async () => {};
  /** Auto-connexion en cours : hôtes affichés sur l'écran vide (injecté). */
  connecting: (_hosts: string[]) => void = () => {};
  /** La vue s'apprête à s'ouvrir : l'autre overlay de #chat (paramètres)
   *  doit se fermer — deux panneaux pleins empilés seraient inertes l'un
   *  sous l'autre (injecté par le bootstrap). */
  onOpening: () => void = () => {};
  private saved: SavedConn[] = [];
  /** Connexion en cours d'édition — les champs NON exposés par le
   *  formulaire (key, host_keys) sont fusionnés à la save : une simple
   *  édition (couleur, user) ne doit jamais faire sauter silencieusement
   *  le pinning host key ni la clé importée par appairage. */
  private editing: SavedConn | null = null;
  private stepEls = new Map<string, HTMLElement>();
  /** Clés de conn dont le bouton supprimer est armé (2e tap = suppression) —
   *  survit aux re-renders de la liste. */
  private armedDel = new Set<string>();
  /** L'utilisateur a fermé la vue pendant une progression démon : les
   *  étapes suivantes du MÊME flux ne doivent pas la re-pop (install →
   *  self-update → script enchaînés). Réarmé à chaque connect. */
  private daemonDetached = false;
  /** La vue s'est auto-ouverte comme accueil (rien d'up) et l'utilisateur
   *  l'a fermée sans connecter — pas de réouverture forcée tant qu'aucune
   *  conn ne repasse « ok » (réarmement dans onLiveChanged). */
  private homeDismissed = false;
  /** Une autre instance du client tourne et aucune directive --conn
   *  explicite ne l'a lancée : l'auto-connexion est suspendue (bannière
   *  #cv-other-inst), la connexion manuelle reste possible. */
  private otherAlive = false;

  bind(conns: ConnectionManager) {
    this.conns = conns;
  }

  private isOpen() {
    return !$("conn-view").hidden;
  }

  /** Rend les éléments recouverts de #chat inertes (clics + tabulation) —
   *  même mécanisme que settings-view (un <div> ne capte pas le focus
   *  comme un <dialog> modal). */
  private setChatInert(v: boolean) {
    for (const el of [...$("chat").children]) {
      if (el.id !== "conn-view") (el as HTMLElement).inert = v;
    }
  }

  /** Erreur du flux de connexion : dans la vue si elle est ouverte, toast
   *  sinon (auto-connect en arrière-plan). */
  private report(msg: string, level: "info" | "success" | "warn" | "error" = "error") {
    if (this.isOpen()) dlgErr("c-err", msg);
    else notify(level, msg);
  }

  /** Message affichable d'un échec `connect` : l'erreur typée
   *  `connect-failed:<kind>:<detail>` est traduite en libellé i18n +
   *  cause brute (bornée côté Rust) ; sans préfixe (vieux client-core,
   *  transport web) l'erreur brute EST la cause réelle. La classe
   *  n'est jamais mémorisée — chaque tentative est reclassée. */
  private connectErrorMsg(e: unknown, cfg: Record<string, unknown>): string {
    const s = String(e);
    const m = CONNECT_FAIL_RE.exec(s);
    const kind = m?.[1];
    const detail = (m?.[2] ?? s).replace(/\s+/g, " ").trim();
    const host = String(cfg.host ?? cfg.addr ?? cfg.path ?? "local");
    const msg =
      kind === "daemon-unresponsive"
        ? t("connfail_unresponsive", {
            host,
            port: Number(cfg.remote_port) || 7331,
          })
        : kind === "daemon-absent"
          ? t("connfail_absent", { host })
          : kind === "auth"
            ? t("connfail_daemon_auth")
            : t(transportHint(detail));
    return detail ? `${msg} — ${detail}` : msg;
  }

  /** Ligne de statut du flux de connexion (étape en cours). */
  private cStatus(msg: string | null) {
    const el = $("c-status");
    if (msg == null) {
      el.hidden = true;
      el.textContent = "";
      return;
    }
    el.textContent = msg;
    el.hidden = false;
  }

  /** Progression install/update du démon — inline dans la vue (steps
   *  streamés par les events `daemon-step`). Ouvre la vue si besoin,
   *  sauf si l'utilisateur l'a détachée pour ce flux. */
  private daemonShow(msg: string, steps: string[] = []) {
    if (!this.isOpen() && !this.daemonDetached) void this.open();
    $("cv-progress").hidden = false;
    $("cv-progress-msg").textContent = msg;
    const ul = $("cv-progress-steps");
    ul.innerHTML = "";
    this.stepEls.clear();
    for (const id of steps) {
      const li = document.createElement("li");
      li.innerHTML =
        `<span class="st-ico">${icon("dot")}</span><span>${esc(t(`dstep_${id}` as Key))}</span>`;
      ul.appendChild(li);
      this.stepEls.set(id, li);
    }
  }

  /** Marqueur `step:<id>` reçu : les étapes passées → done, celle-ci → cur. */
  private daemonStep(step: string) {
    if (!this.stepEls.has(step)) return; // script sans marqueurs connus
    let seen = false;
    for (const [id, li] of this.stepEls) {
      const ico = li.querySelector<HTMLElement>(".st-ico")!;
      if (id === step) {
        seen = true;
        li.className = "cur";
        ico.innerHTML = icon("loader");
      } else if (!seen) {
        li.className = "done";
        ico.innerHTML = icon("check");
      }
    }
  }

  private daemonFinish() {
    for (const li of this.stepEls.values()) {
      li.className = "done";
      li.querySelector<HTMLElement>(".st-ico")!.innerHTML = icon("check");
    }
  }

  private daemonClose() {
    $("cv-progress").hidden = true;
  }

  /** Démon plus vieux que le client (minor ≠) : l'update redémarre le démon
   *  et tue les agents en cours → popup de confirmation. Le message compte
   *  les sessions vivantes de cette connexion (0 si la requête échoue). */
  private async confirmDaemonUpdate(
    dv: string, lv: string, host: string, conn: string,
  ): Promise<boolean> {
    const dlg = $("dlg-dupdate") as HTMLDialogElement;
    if (dlg.open) return false;
    // list_sessions agrège toutes les conns (params.conn ignoré côté Rust)
    // → filtre client sur s.conn. "Vivant" = ni dead ni interrupted ni
    // asleep (idle inclus : le restart tue son process aussi ; une session
    // endormie n'a déjà plus de process). Échec → compteur inconnu.
    // Gate `frame_cap` (#421) : sur un démon pré-cap la réponse dépasse
    // MAX_FRAME_BYTES → « response too large » garanti — on saute
    // l'appel de 1,5 Mo voué à l'échec, compteur inconnu direct.
    const sessions = this.conns.cap(conn)?.frame_cap === true
      ? await call<SessionMeta[]>("list_sessions", { conn }).catch(() => null)
      : null;
    const n = sessions?.filter((s) =>
      s.conn === conn && s.state !== "dead" && s.state !== "interrupted" &&
      s.state !== "asleep" && s.state !== "wait-asleep").length;
    return this.daemonAction(
      t("dupdate_h"),
      n == null
        ? t("dupdate_msg_unk", { dv, lv, host })
        : t("dupdate_msg", { dv, lv, host, n }),
      t("update_now"),
    );
  }

  /** Tente `update_daemon` (auto-update par le démon lui-même).
   *  `true` = traité (succès ou échec définitif affiché — pas de
   *  fallback) ; `false` = démon trop vieux pour connaître la requête
   *  → l'appelant bascule sur le script `ensure_daemon`. Sur succès le
   *  démon sort sous son superviseur : la connexion morte qui suit est
   *  attendue, le backoff de conns la rétablit tout seul.
   *
   *  Gate capacité : l'appelant ne tente ceci que si `self_update` est
   *  vrai dans le daemon_status. Un démon plus vieux ne connaît pas
   *  ReqKind::UpdateDaemon — sa réponse d'erreur de parse porte id=0,
   *  que client-core droppe (routage par id) → l'appel attendrait le
   *  timeout de 60 s pour rien. Le flag est immune à la numérotation
   *  de release (contrairement à un seuil de version codé en dur). */
  private async tryDaemonSelfUpdate(
    conn: string, dv: string, lv: string,
  ): Promise<boolean> {
    try {
      const r = await call<{ restarting?: boolean; path?: string }>(
        "update_daemon", { conn, version: lv });
      if (r?.restarting) notify("success", t("dupdate_self_ok", { lv }));
      else notify("warn", t("dupdate_self_manual", {
        lv, dv, path: r?.path || "?",
      }));
      return true;
    } catch (e) {
      const msg = String(e);
      // Requête inconnue du démon (build hybride/dev) → script ssh.
      if (/unknown|inconnue|unrecognized|unsupported|not.?supported/i.test(msg)) return false;
      // « already replaced » (#432) : binaire remplacé sans restart —
      // proposer le restart (RPC ou marche manuelle) au lieu d'un
      // cul-de-sac ; le script ssh buterait pareil.
      if (/already replaced/i.test(msg)) {
        const pend = this.conns.cap(conn)?.pending_restart as
          { installed?: unknown } | null | undefined;
        void performDaemonRestart(
          conn,
          typeof pend?.installed === "string" ? pend.installed : undefined,
        );
        return true;
      }
      // Échec définitif (binaire non inscriptible, download) : le
      // script aurait les mêmes droits → afficher plutôt que retenter.
      this.report(msg);
      return true;
    }
  }

  /** `ensure_daemon` via le script distant, derrière la progression inline.
   *  Retourne la réponse ("ok:*"|"newer:*"|"busy:*"|"managed:*"|"installed:*").
   *  `allowManaged` ne se passe qu'après confirmation explicite de
   *  l'utilisateur — la sonde saute alors sa garde « managé ailleurs ». */
  private async runDaemonScript(
    cfg: Record<string, unknown>, tag: string, msg: string,
    allowManaged = false,
  ): Promise<string> {
    this.daemonShow(msg, SCRIPT_STEPS);
    try {
      const res = await invoke<string>(
        "ensure_daemon", daemonParams(cfg, tag, allowManaged));
      this.daemonFinish();
      // Laisser voir l'état « toutes étapes ✓ » un instant avant de cacher.
      await new Promise((r) => setTimeout(r, 450));
      return res;
    } finally {
      this.daemonClose();
    }
  }

  /** Bootstrap install sur un hôte où connect a échoué : l'action copie
   *  des binaires et active une unit systemd distante — validation
   *  explicite, car l'hôte peut être un passage (port forwardé vers un
   *  démon managé par conteneur/superviseur) où installer serait une
   *  erreur. */
  private async confirmDaemonInstall(host: string): Promise<boolean> {
    return this.daemonAction(t("dinstall_h"), t("dinstall_msg", { host }), t("install_now"));
  }

  /** Sonde `managed:*` : des traces d'une gestion ailleurs (clé
   *  appairée, ~/.agentcontrol, conteneur/compose docker) ou un démon
   *  down indiquent que l'install locale serait une erreur — proposer
   *  « installer quand même » comme choix explicite, jamais par défaut. */
  private confirmDaemonManaged(host: string, detail: string): Promise<boolean> {
    return this.daemonAction(
      t("dmanaged_h"), t("dmanaged_msg", { host, detail }), t("install_anyway"));
  }

  /** Dialogue de confirmation générique pour une action mutante sur le
   *  démon distant (dlg-dupdate réutilisé avec les strings de l'action).
   *  Reste modal : c'est une question exigeant une réponse, pas une
   *  progression — le gel visé par la spec était la modale longue. */
  private daemonAction(h3: string, msg: string, go: string): Promise<boolean> {
    const dlg = $("dlg-dupdate") as HTMLDialogElement;
    if (dlg.open) return Promise.resolve(false);
    dlg.querySelector("h3")!.textContent = h3;
    $("dupdate-msg").textContent = msg;
    ($("dupdate-go") as HTMLButtonElement).textContent = go;
    return new Promise((resolve) => {
      ($("dupdate-go") as HTMLButtonElement).onclick = () => {
        resolve(true);
        dlg.close();
      };
      dlg.addEventListener("close", () => resolve(false), { once: true });
      dlg.showModal();
    });
  }

  /// Compteur de génération des connect() — le flux contient de longues
  /// attentes utilisateur (install/update du démon) : un connect initié
  /// plus tard doit gagner le binding, pas le dernier résolu en vol.
  private connectSeq = 0;
  /// Clé de conn visée par le DERNIER connect initié (cf. garde gen).
  private wantedKey = "";

  async connect(cfg: Record<string, unknown>) {
    const host = String(cfg.host ?? cfg.addr ?? cfg.path ?? "local");
    const gen = ++this.connectSeq;
    const wantKey = this.conns.keyOf(cfg);
    this.wantedKey = wantKey;
    // Nouvelle tentative : la progression redevient visible (le flag
    // détaché du flux précédent ne doit pas masquer celle-ci).
    this.daemonDetached = false;
    dlgErr("c-err", null);
    this.cStatus(t("connecting_to", { host }));
    let status: unknown;
    let newerDaemon = "";
    try {
      // Toujours établir la connexion — daemon_status fusionné renvoie Ok
      // même sans connexions, il ne peut pas servir de pré-vérification.
      status = await invoke("connect", { cfg });
    } catch (e0) {
      let e = e0;
      // Host key divergée d'un profil épinglé, ou inconnue à la première
      // connexion native : rotation possible, mais JAMAIS acceptée
      // silencieusement — confirmation explicite, puis le fp devient le
      // pinning persisté (TOFU). L'erreur du retry repasse par la
      // classification normale (daemon-absent → bootstrap…).
      const mm = /hostkey-mismatch:(\S+)/.exec(String(e));
      const mu = /hostkey-unknown:(\S+)/.exec(String(e));
      if ((mm || mu) && cfg.kind === "ssh") {
        const fp = (mm ?? mu)![1];
        const where = `${cfg.user ? cfg.user + "@" : ""}${cfg.host}:${cfg.port ?? 22}`;
        const ok = await confirmPair(
          mm ? t("hk_h") : t("hk_new_h"),
          mm ? t("hk_msg", { where, fp }) : t("hk_new_msg", { where, fp }),
          mm ? t("hk_go") : t("hk_new_go"),
        );
        if (!ok) throw e;
        cfg.host_keys = [fp];
        // Épinglage persisté tout de suite : tous les chemins —
        // liste des connexions, auto-connect, formulaire — voient la
        // confirmation survivre (go() le ré-écrira après succès).
        await invoke("save_connection", { cfg }).catch(() => {});
        this.cStatus(t("connecting_to", { host }));
        try {
          status = await invoke("connect", { cfg });
        } catch (e2) {
          e = e2;
        }
      }
      if (status === undefined) {
      // Erreur typée `connect-failed:<kind>:<detail>` : SEUL
      // `daemon-absent` (transport OK, port démon refusé) justifie le
      // bootstrap — auth refusée, DNS, timeout, démon gelé ou kind
      // inconnu (vieux client-core) affichent la cause réelle, jamais
      // d'install proposée.
      const cf = CONNECT_FAIL_RE.exec(String(e));
      if (cf?.[1] === "daemon-absent" && cfg.kind === "ssh" && cfg.host) {
      const ver = await getVersion().catch(() => "0.0.0");
      // L'install copie des binaires + une unit systemd sur l'hôte : si la
      // connexion pointe un démon managé autrement (conteneur, superviseur,
      // port forwardé) mais momentanément down, installer ici écraserait
      // l'hôte — confirmation explicite avant toute mutation.
      if (!(await this.confirmDaemonInstall(String(cfg.host))))
        throw this.connectErrorMsg(e, cfg);
      let res = await this.runDaemonScript(
        cfg, ver, t("installing_daemon") + " — " + host,
      );
      // `managed:*` : la sonde a trouvé des traces d'une install
      // managée (incident v0.11.0-rc.2 BUG C) — pas d'install
      // silencieuse : l'utilisateur choisit explicitement, ou on
      // abandonne la connexion.
      if (res.startsWith("managed:")) {
        if (!(await this.confirmDaemonManaged(String(cfg.host), res.slice(8))))
          throw this.connectErrorMsg(e, cfg);
        res = await this.runDaemonScript(
          cfg, ver, t("installing_daemon") + " — " + host, true,
        );
      }
      // Démon plus récent : le script distant refuse le downgrade.
      if (res.startsWith("newer:")) newerDaemon = res.slice(6);
      else if (res.startsWith("busy:")) {
        this.report(t("dupdate_busy", { host, addr: res.slice(5) }), "warn");
      } else if (res.startsWith("installed:") && res.slice(10) !== ver) {
        this.report(t("dupdate_stale", { host, want: ver, got: res.slice(10) || "?" }));
      }
      this.cStatus(t("connecting_to", { host }));
      status = await invoke("connect", { cfg }).catch((e2) => {
        if (newerDaemon) showOutdated(ver, newerDaemon);
        throw this.connectErrorMsg(e2, cfg);
      });
      } else {
        throw this.connectErrorMsg(e, cfg);
      }
      }
    }
    // Incompatibilité de version mineure (x.y) — jamais à chaque patch.
    const dv = (status as { version?: string }).version || newerDaemon;
    const lv = await getVersion().catch(() => "0.0.0");
    this.cStatus(dv ? t("daemon_detected", { v: dv }) : null);
    // Capacité annoncée par daemon_status — absente des démons plus
    // vieux que la feature (undefined → falsy → gate vers le script).
    const canSelfUpdate =
      (status as { self_update?: boolean }).self_update === true;
    if (dv && lv && minorOf(dv) !== minorOf(lv)) {
      if (cmpVer(minorOf(dv), minorOf(lv)) > 0) {
        // Démon plus récent → client outdated : popup, démon non modifié.
        showOutdated(lv, dv);
      } else if (!updateFrozen()) {
        // Auto-update par le démon (quel que soit le transport : la
        // requête passe par le socket déjà connecté) — le binaire se
        // remplace puis son superviseur le relance. Le restart tue les
        // agents en cours → validation utilisateur.
        const conn = this.conns.keyOf(cfg);
        if (await this.confirmDaemonUpdate(dv, lv, host, conn)) {
          let selfDone = false;
          if (canSelfUpdate) {
            this.daemonShow(
              t("updating_daemon", { dv, lv }) + " — " + host, SELF_STEPS,
            );
            this.daemonStep("send");
            selfDone = await this.tryDaemonSelfUpdate(conn, dv, lv);
            if (selfDone) {
              // Le démon sort (superviseur ou restarter détaché) : la
              // reconnexion est gérée par le backoff — la note
              // l'explique, court délai pour lire "restart" puis fermer.
              this.daemonStep("restart");
              await new Promise((r) => setTimeout(r, 1200));
            }
            this.daemonClose();
          }
          // `false` = démon trop vieux pour la requête → fallback
          // script distant (ssh seulement — il faut un exec).
          if (!selfDone && cfg.kind === "ssh" && cfg.host) {
            const res = await this.runDaemonScript(
              cfg, lv, t("updating_daemon", { dv, lv }) + " — " + host,
            ).catch((e) => {
              this.report(String(e));
              return "";
            });
            // Un autre client a pu upgrader le démon entre-temps → même garde-fou.
            if (res.startsWith("newer:")) showOutdated(lv, res.slice(6));
            else if (res.startsWith("busy:")) {
              this.report(t("dupdate_busy", { host, addr: res.slice(5) }), "warn");
            } else if (res.startsWith("managed:")) {
              this.report(
                t("dmanaged_msg", { host, detail: res.slice(8) }), "warn");
            } else if (res) {
              if (res.startsWith("installed:")) {
                const got = res.slice(10);
                if (got === lv) {
                  // Le démon a redémarré sous notre nez : la conn courante
                  // est morte (conn-dead) — le toast prévient que la
                  // reconnexion est automatique, pas une panne.
                  notify("success", t("dupdate_done", { lv, host }));
                } else {
                  this.report(t("dupdate_stale", { host, want: lv, got: got || "?" }));
                }
              }
              this.cStatus(t("connecting_to", { host }));
              status = await invoke("connect", { cfg }).catch(() => status);
            }
          } else if (!selfDone) {
            // Hors-ssh (local/tcp) avec un démon trop vieux pour
            // l'auto-update : pas d'exec possible → message honnête.
            this.report(t("dupdate_too_old", { dv, lv }));
          }
        }
      }
    }
    this.cStatus(null);
    // Un connect plus récent a été initié pendant les attentes de ce flux
    // (install/update confirmées par l'utilisateur) : il gagne le binding.
    // Le transport résolu ici est relâché — sauf s'il sert le flux plus
    // récent (même clé = même endpoint, ctx Rust déjà remplacé).
    if (gen !== this.connectSeq) {
      if (wantKey !== this.wantedKey) {
        await invoke("disconnect", { conn: wantKey }).catch(() => {});
      }
      return;
    }
    this.conns.markConnected(cfg, status as Record<string, unknown>);
    // Modèle multi-instances : cette instance se lie à UNE connexion —
    // les autres transports encore ouverts (conn précédente) sont
    // relâchés ; leurs sessions démon restent vivantes, pilotables par
    // une autre instance. Pose aussi le chrome (accent/titre de la conn).
    await this.conns.evictExcept(wantKey);
    await this.refresh();
    // Bind réussi → retour à la discussion (la vue était l'accueil).
    this.close();
  }

  /** Purge les entrées sauvegardées matchant `conn` (re-fetch pour couvrir
   *  les conns enregistrées pendant la session courante) — delete_conn. */
  async purgeSaved(conn: string) {
    this.saved = await invoke<SavedConn[]>("saved_connections").catch(() => this.saved);
    for (const c of this.saved) {
      if (connKeyOf(c, isAndroid()) === conn) {
        await invoke("remove_connection", { cfg: c }).catch(() => {});
      }
    }
    this.saved = this.saved.filter((c) => connKeyOf(c, isAndroid()) !== conn);
    // renderState (et donc onLiveChanged) a déjà tourné dans delete() —
    // sans re-render la ligne resterait affichée alors qu'elle est purgée.
    if (this.isOpen()) this.renderSavedList();
  }

  private fillForm(c: SavedConn) {
    ($("c-kind") as HTMLSelectElement).value = c.kind;
    ($("c-host") as HTMLInputElement).value = c.host ?? c.addr ?? c.path ?? "";
    ($("c-port") as HTMLInputElement).value = String(c.remote_port ?? 7331);
    ($("c-args") as HTMLInputElement).value = (c.args ?? []).join(" ");
    ($("c-token") as HTMLInputElement).value = c.token ?? "";
    ($("c-sport") as HTMLInputElement).value = String(c.port ?? 22);
    ($("c-user") as HTMLInputElement).value = c.user ?? "";
    ($("c-pass") as HTMLInputElement).value = c.password ?? "";
    ($("c-native") as HTMLInputElement).checked = c.native === true || isAndroid();
    ($("c-compress") as HTMLInputElement).checked = c.compress === true;
    ($("c-accent") as HTMLSelectElement).value = c.color ?? "";
    this.syncSshFields();
  }

  /** Remet le formulaire en mode « nouvelle connexion » (sortie de
   *  l'édition d'une saved conn). */
  private resetForm() {
    this.editing = null;
    ($("cv-form-title") as HTMLElement).textContent = t("new_conn");
    ($("cv-form-reset") as HTMLButtonElement).hidden = true;
    ($("cv-save") as HTMLButtonElement).hidden = true;
    // Défaut ssh : le cas nominal (démon sur serveur distant).
    ($("c-kind") as HTMLSelectElement).value = "ssh";
    for (const id of ["c-host", "c-args", "c-user", "c-pass", "c-token"]) {
      ($(id) as HTMLInputElement).value = "";
    }
    ($("c-port") as HTMLInputElement).value = "7331";
    ($("c-sport") as HTMLInputElement).value = "22";
    ($("c-native") as HTMLInputElement).checked = isAndroid();
    ($("c-compress") as HTMLInputElement).checked = false;
    ($("c-accent") as HTMLSelectElement).value = "";
    $("cv-pacc").hidden = true;
    this.syncSshFields();
  }

  /** Passage en édition d'une connexion sauvegardée : form prérempli +
   *  bouton reset pour revenir au mode nouvelle connexion. SSH : la liste
   *  « Accès appairés » du serveur s'affiche sous le formulaire. */
  private editSaved(c: SavedConn) {
    this.editing = c;
    this.fillForm(c);
    ($("cv-form-title") as HTMLElement).textContent = t("edit_conn");
    ($("cv-form-reset") as HTMLButtonElement).hidden = false;
    ($("cv-save") as HTMLButtonElement).hidden = false;
    const pacc = $("cv-pacc");
    pacc.hidden = c.kind !== "ssh" || isWeb;
    if (!pacc.hidden) {
      void renderAccesses(c, {
        ul: $("cv-pacc-list"),
        status: $("cv-pacc-state"),
      });
    }
    $("cv-form-sec").scrollIntoView({ block: "nearest" });
  }

  /// Champs SSH natifs visibles si kind=ssh && (native || android) ;
  /// args CLI sinon (desktop). Local → presque rien.
  private syncSshFields() {
    const kind = ($("c-kind") as HTMLSelectElement).value;
    const ssh = kind === "ssh";
    const nat = ($("c-native") as HTMLInputElement).checked || isAndroid();
    document.querySelectorAll<HTMLElement>(".nat-row").forEach((r) => {
      r.style.display = ssh && nat ? "" : "none";
    });
    ($("c-args-wrap") as HTMLElement).style.display = ssh && !nat ? "" : "none";
    // Compression : opt-in pour les deux transports SSH (parité
    // openssh `-o Compression=yes` / russh flag).
    ($("c-compress-wrap") as HTMLElement).style.display = ssh ? "" : "none";
    ($("c-native-wrap") as HTMLElement).style.display = ssh && !isAndroid() ? "" : "none";
    ($("c-host") as HTMLInputElement).style.display = kind === "local" ? "none" : "";
    ($("c-port") as HTMLInputElement).style.display = ssh ? "" : "none";
    // Jeton daemon.token : TCP direct seulement (SSH le relit sur le
    // canal authentifié — rien à saisir ni à persister pour lui).
    ($("c-token-wrap") as HTMLElement).style.display = kind === "tcp" ? "" : "none";
    this.syncTcpWarn();
    if (ssh && nat) void this.showPubkey();
  }

  /** TCP direct vers une adresse non-loopback : avertir — transport non
   *  chiffré, et le démon distant refuse le bind sans
   *  `allow_non_loopback_tcp = true`. Consultatif (le démon tranche via
   *  check_loopback), n'empêche pas la connexion. */
  private syncTcpWarn() {
    const kind = ($("c-kind") as HTMLSelectElement).value;
    const addr = ($("c-host") as HTMLInputElement).value.trim();
    $("c-tcp-warn").hidden = kind !== "tcp" || addr === "" || isLoopbackAddr(addr);
  }

  private async showPubkey() {
    const box = $("c-pubkey-box");
    if (!box.hidden) return;
    box.hidden = false;
    const pre = $("c-pubkey");
    pre.textContent = await invoke<string>("ssh_pubkey").catch((e) => `⚠ ${e}`);
  }

  /** Appelé par chat.updateEmptyState quand aucune conv n'est affichée :
   *  aucune conn bound OU toutes down/gone → la vue s'ouvre en accueil
   *  (spec : « pas de conn configurée → vue accueil = cet écran » ; une
   *  perte de conn avec une session ouverte n'ouvre PAS la vue — on
   *  n'arrache pas l'utilisateur à sa lecture). Fermée manuellement →
   *  pas de réouverture forcée jusqu'au prochain bind réussi. */
  maybeAutoShow() {
    if (this.conns.anyUp()) {
      this.homeDismissed = false;
      return;
    }
    if (this.homeDismissed || this.isOpen()) return;
    void this.open();
  }

  /** États live changés (renderState de ConnectionManager) : réarme
   *  l'accueil auto dès qu'une conn remonte « ok », et rafraîchit les
   *  badges de statut de la liste si la vue est ouverte. */
  onLiveChanged() {
    if (this.conns.anyUp()) this.homeDismissed = false;
    if (this.isOpen()) this.renderSavedList();
    this.syncOtherInst();
  }

  /** Bannière « une autre instance tourne » : visible tant que
   *  l'auto-connexion est suspendue et qu'aucune conn n'est up — dès
   *  qu'une connexion (manuelle ou spawn) tient, elle n'a plus lieu. */
  private syncOtherInst() {
    $("cv-other-inst").hidden = !(this.otherAlive && !this.conns.anyUp());
  }

  /** Section « aucun accès configuré » (réinstall / premier lancement) :
   *  le pairing QR est LE chemin de récupération — les clés Keystore ne
   *  survivent pas à une désinstallation (#160), tout repart du QR
   *  émis par le desktop. Visible tant que saved_connections est vide. */
  private syncWelcome() {
    // Web : la conn servante est unique et implicite — la section
    // « restaurer par QR » n'y a pas de sens (scanPair indisponible).
    $("cv-welcome").hidden = isWeb || this.saved.length !== 0;
  }

  /** Scan QR (B′ v2 / endpoint H / repli A v1) → cfg → connect+save
   *  par le chemin nominal. Partagé par le bouton du formulaire et la
   *  section « restaurer mes accès » de l'accueil sans connexion. */
  private async scanAndGo() {
    try {
      const cfg = await scanPair();
      if (!cfg) return;
      await this.go(cfg);
      // La cfg vient d'être sauvegardée par go() → re-lire la liste :
      // la nouvelle conn apparaît et la section « premier accès »
      // disparaît sans attendre une réouverture (renderSavedList
      // rappelle syncWelcome).
      this.saved = await invoke<SavedConn[]>("saved_connections")
        .catch(() => this.saved);
      this.renderSavedList();
    } catch (e) {
      dlgErr("c-err", String(e));
    }
  }

  /** Liste des connexions sauvegardées : pastille couleur, hôte, statut
   *  live quand la clé est bound, actions (connecter ici / nouvelle
   *  instance desktop / éditer / supprimer en 2 taps). */
  renderSavedList() {
    const ul = $("cv-saved");
    ul.innerHTML = "";
    $("cv-saved-sec").hidden = this.saved.length === 0;
    this.syncWelcome();
    this.saved.forEach((c) => {
      const key = connKeyOf(c, isAndroid());
      const st = this.conns.state(key);
      const bound = this.conns.hasCfg(key);
      const li = document.createElement("li");
      li.className = "cv-conn";
      const acc = accentOf(c.color);
      // Pastille = couleur d'accent de la connexion (identité visuelle),
      // pas un indicateur d'état — le statut est porté par .cv-st et la
      // forme « swatch » + info-bulle le distingue d'une pastille
      // d'état (revue galerie m-24).
      const dot = `<span class="cv-dot${acc ? ` c-${acc}` : ""}" title="${q(esc(t("cv_accent_tip")))}"></span>`;
      const status = bound
        ? `<span class="cv-st cv-st-${st ?? "down"}">${esc(
            this.conns.tip(st ?? "down", key).split(" — ")[0])}</span>`
        : "";
      // Icônes + libellé court (revue galerie m-23) : cinq glyphes nus
      // étaient indiscernables — le texte lève l'ambiguïté, l'icône
      // reste le repère visuel. Icônes inline : hydrateIcons() ne
      // tourne qu'au boot — un <li> créé après resterait vide.
      const act = (cls: string, ic: Parameters<typeof icon>[0],
        label: string, title: string) =>
        `<button type="button" class="${cls}" title="${q(esc(title))}"` +
        // aria-label : le libellé .cv-bl passe en icône seule sous
        // 620 px — le nom accessible doit survivre (revue #563).
        ` aria-label="${q(esc(label))}">` +
        `${icon(ic)}<span class="cv-bl">${esc(label)}</span></button>`;
      li.innerHTML =
        `${dot}<span class="cv-name">${esc(c.kind)} ${esc(c.host ?? c.addr ?? c.path ?? "local")}</span>` +
        status +
        `<span class="cv-btns">` +
        // Déjà connectée → « Reconnecter » plutôt que « Connecter » :
        // le ▷ nu sur une conn active se lisait comme un doublon
        // (revue galerie m-23).
        act("cv-go", "play",
          bound && st === "ok" ? t("ctx_reconnect") : t("connect"),
          t("cv_connect_here")) +
        (isAndroid() || isWeb
          ? ""
          : act("cv-new", "external", t("conn_spawn_short"), t("conn_spawn"))) +
        (c.kind === "ssh" && !isWeb
          ? act("cv-qr", "qr", t("qr_share_short"), t("qr_share"))
          : "") +
        act("cv-edit", "edit", t("edit_conn_short"), t("edit_conn")) +
        act("cv-del danger", "trash", t("delete"), t("ctx_delete_conn")) +
        `</span>`;
      (li.querySelector(".cv-go") as HTMLButtonElement).onclick = () =>
        void this.go({ ...c });
      const nw = li.querySelector(".cv-new") as HTMLButtonElement | null;
      if (nw) {
        nw.onclick = async () => {
          try {
            await invoke("spawn_instance", { conn: key });
            notify("success", t("conn_spawned"));
          } catch (e) {
            this.report(String(e));
          }
        };
      }
      const qrBtn = li.querySelector(".cv-qr") as HTMLButtonElement | null;
      if (qrBtn) {
        qrBtn.onclick = () => {
          void shareQr(c).catch((e) => this.report(String(e)));
        };
      }
      (li.querySelector(".cv-edit") as HTMLButtonElement).onclick = () =>
        this.editSaved(c);
      const del = li.querySelector(".cv-del") as HTMLButtonElement;
      if (this.armedDel.has(key)) del.classList.add("armed");
      del.onclick = () => {
        // Deux taps : le premier arme (icône rouge), le second supprime.
        // L'armement vit dans armedDel — pas dans le DOM : un re-render
        // (liveChanged) entre les deux taps effacerait sinon l'état.
        if (!this.armedDel.has(key)) {
          this.armedDel.add(key);
          del.classList.add("armed");
          setTimeout(() => {
            this.armedDel.delete(key);
            // Le bouton capturé a pu être détaché par un re-render
            // (liveChanged) : le nouveau porte déjà .armed → re-render.
            if (del.isConnected) del.classList.remove("armed");
            else if (this.isOpen()) this.renderSavedList();
          }, 2500);
          return;
        }
        this.armedDel.delete(key);
        if (bound) {
          // Conn bound → delete complet (sessions démon tuées si joignable,
          // cfg + saved + groupes purgés, chrome retombé au neutre).
          void this.conns.delete(key);
        } else {
          void invoke("remove_connection", { cfg: c })
            .then(() => {
              this.saved = this.saved.filter((x) => x !== c);
              this.renderSavedList();
            })
            .catch((e) => this.report(String(e)));
        }
      };
      // Clic sur la ligne (hors boutons) = éditer aussi — geste rapide.
      li.onclick = (e) => {
        if ((e.target as HTMLElement).closest("button")) return;
        this.editSaved(c);
      };
      ul.appendChild(li);
    });
  }

  /** Ouvre la vue (idempotent — déjà ouverte = no-op, la liste et les
   *  badges sont tenus à jour par onLiveChanged) : affichée AVANT les
   *  awaits (retour visuel immédiat, et isOpen() devient vrai d'emblée —
   *  un second appel pendant les fetches resterait un no-op). */
  async open() {
    if (this.isOpen()) return;
    this.onOpening();
    const view = $("conn-view");
    view.hidden = false;
    this.setChatInert(true);
    // Focus au panneau : le focus résiduel dans #input enverrait des
    // frappes invisibles à l'agent (même motif que settings-view).
    view.focus({ preventScroll: true });
    nav.push("connview");
    // Android : pas de socket local → l'option n'existe pas (SSH natif
    // par défaut, c'est resetForm/fillForm qui posent les valeurs).
    if (isAndroid()) {
      ($("c-kind") as HTMLSelectElement).querySelector('option[value="local"]')?.remove();
    }
    this.resetForm();
    // Alias Host de ~/.ssh/config en suggestions
    const dl = $("ssh-hosts");
    dl.innerHTML = "";
    for (const h of await invoke<string[]>("ssh_hosts").catch(() => [] as string[])) {
      const o = document.createElement("option");
      o.value = h;
      dl.appendChild(o);
    }
    // Connexions sauvegardées → liste à pastilles (pas un <select>).
    this.saved = await invoke<SavedConn[]>("saved_connections").catch(() => []);
    this.renderSavedList();
    this.syncOtherInst();
  }

  close() {
    const was = this.isOpen();
    $("conn-view").hidden = true;
    // Ne lever l'inert que si les autres overlays #chat sont aussi
    // fermés — sinon on ré-expose #input derrière settings-view/map-view/
    // components-view (frappes invisibles, le bug exact que l'inert prévient).
    if ($("settings-view").hidden && $("map-view").hidden && $("components-view").hidden && $("logs-view").hidden && $("plugin-view").hidden) {
      this.setChatInert(false);
    }
    nav.close("connview");
    if (!was) return;
    // Fermée pendant une progression démon → détachée pour ce flux (la
    // suite tourne en tâche de fond, résultats via report/cStatus).
    this.daemonDetached = true;
    // Fermée alors que rien n'est up → épisode d'accueil soldé : pas de
    // réouverture forcée (CTA de l'empty-state rouvre à la demande).
    this.homeDismissed = !this.conns.anyUp();
    // Focus rendu au champ (pas sous Android : ouvrirait le clavier virtuel).
    if (!isAndroid()) ($("input") as HTMLTextAreaElement).focus();
  }

  toggle() {
    if (this.isOpen()) this.close();
    else void this.open();
  }

  /** Clique sur « Connecter » du formulaire (ou ligne « connecter ici ») :
   *  construit la cfg depuis le form ou directement depuis la saved conn. */
  private async go(cfg: Record<string, unknown>) {
    const btn = $("c-go") as HTMLButtonElement;
    btn.disabled = true;
    btn.classList.add("spin");
    try {
      await this.connect(cfg);
      invoke("save_connection", { cfg }).catch(console.error);
    } catch (err) {
      // La vue reste ouverte : l'erreur va dans sa zone interne.
      dlgErr("c-err", String(err));
    } finally {
      this.cStatus(null);
      btn.disabled = false;
      btn.classList.remove("spin");
    }
  }

  /** « Enregistrer » en mode édition : persiste la cfg SANS toucher au
   *  transport — change couleur/label d'une conn active sans reconnecter.
   *  Si l'édition visait la conn liée ici, son accent/titre se ré-appliquent
   *  en live (updateBound → chromeForCurrent) ; sinon la prochaine
   *  activation la prend via le bind. Host/port modifiés = autre clé conn
   *  → save_connection ajoute une entrée : l'ancienne est purgée pour ne
   *  pas laisser un doublon orphelin. */
  private async saveOnly() {
    const cfg = this.cfgFromForm();
    const btn = $("cv-save") as HTMLButtonElement;
    btn.disabled = true;
    try {
      await invoke("save_connection", { cfg });
      const old = this.editing;
      if (old && this.conns.keyOf(old) !== this.conns.keyOf(cfg)) {
        await invoke("remove_connection", { cfg: old }).catch(() => {});
      }
      this.conns.updateBound(cfg);
      this.saved = await invoke<SavedConn[]>("saved_connections").catch(() => this.saved);
      if (this.isOpen()) this.renderSavedList();
      this.resetForm();
    } catch (e) {
      dlgErr("c-err", String(e));
    } finally {
      btn.disabled = false;
    }
  }

  private cfgFromForm(): Record<string, unknown> {
    const kind = ($("c-kind") as HTMLSelectElement).value;
    const cfg: Record<string, unknown> =
      kind === "ssh"
        ? {
            kind: "ssh",
            host: ($("c-host") as HTMLInputElement).value,
            remote_port: Number(($("c-port") as HTMLInputElement).value) || 7331,
            args: ($("c-args") as HTMLInputElement).value.split(" ").filter(Boolean),
            port: Number(($("c-sport") as HTMLInputElement).value) || 22,
            user: ($("c-user") as HTMLInputElement).value || undefined,
            password: ($("c-pass") as HTMLInputElement).value || undefined,
            native: ($("c-native") as HTMLInputElement).checked || isAndroid() || undefined,
            compress: ($("c-compress") as HTMLInputElement).checked || undefined,
          }
        : kind === "tcp"
          ? {
              kind: "tcp",
              addr: ($("c-host") as HTMLInputElement).value,
              token: ($("c-token") as HTMLInputElement).value || undefined,
            }
          : { kind: "local" };
    // Couleur propre à la connexion ("" = accent global des réglages).
    cfg.color = ($("c-accent") as HTMLSelectElement).value || undefined;
    // Champs hors formulaire : hérités de la saved conn en édition —
    // clé importée par appairage (repli A) et pinning B′. Sans ça, un
    // « save » d'édition supprimerait silencieusement la protection.
    if (kind === "ssh" && this.editing) {
      if (this.editing.key) cfg.key = this.editing.key;
      if (this.editing.host_keys?.length) cfg.host_keys = this.editing.host_keys;
    }
    return cfg;
  }

  init() {
    // Progression du script distant (marqueurs step:* streamés par
    // ensure_daemon) — met à jour la liste inline.
    void listen<string>("daemon-step", (e) => this.daemonStep(e.payload));
    // « Arrière-plan » = fermer la vue : l'opération distante continue,
    // ses résultats reviennent via report()/cStatus (vue détachée).
    $("cv-progress-bg").onclick = () => {
      this.daemonDetached = true;
      this.close();
    };
    $("connview-close").onclick = () => this.close();
    // Échap ferme la vue — sauf si un dialogue est ouvert par-dessus
    // (confirmation update/install du démon : Échap = lui).
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && this.isOpen() && !document.querySelector("dialog[open]"))
        this.close();
    });
    $("c-pubkey-copy").onclick = async () => {
      const txt = $("c-pubkey").textContent ?? "";
      try {
        await navigator.clipboard.writeText(txt);
        $("c-pubkey-copy").innerHTML = icon("check");
      } catch {
        // Clipboard refusé → sélectionner le texte pour copie manuelle.
        const r = document.createRange();
        r.selectNodeContents($("c-pubkey"));
        getSelection()?.removeAllRanges();
        getSelection()?.addRange(r);
      }
      setTimeout(() => { $("c-pubkey-copy").textContent = t("copy"); }, 1500);
    };
    ($("c-kind") as HTMLSelectElement).onchange = () => this.syncSshFields();
    ($("c-native") as HTMLInputElement).onchange = () => this.syncSshFields();
    ($("c-host") as HTMLInputElement).oninput = () => this.syncTcpWarn();
    $("cv-form-reset").onclick = () => this.resetForm();
    bindLogView($("cv-logs") as HTMLDetailsElement);
    initPairing();
    // Scan QR (B′ v2 / endpoint H / repli A v1) → cfg → connect+save
    // par le chemin nominal. Hors Tauri (web) pas d'appairage.
    const scan = $("c-scan") as HTMLButtonElement;
    if (isWeb) {
      scan.hidden = true;
    } else {
      scan.onclick = () => void this.scanAndGo();
      ($("cv-restore") as HTMLButtonElement).onclick = () =>
        void this.scanAndGo();
    }

    // Le bouton vit dans la sidebar — drawer sur Android : le refermer
    // d'abord sinon la vue s'ouvre derrière le tiroir. Toggle : recliquer
    // quand elle est déjà ouverte = « j'ai fini » → retour discussion.
    $("btn-connect").onclick = () => {
      nav.closeDrawer();
      this.toggle();
    };
    $("c-go").addEventListener("click", async (e) => {
      e.preventDefault();
      await this.go(this.cfgFromForm());
    });
    $("cv-save").addEventListener("click", (e) => {
      e.preventDefault();
      void this.saveOnly();
    });
  }

  /** Auto-reconnexion au démarrage — UNE connexion par instance (modèle
   *  multi-instances) : celle demandée par `--conn` (`want`, clé connKey),
   *  sinon la dernière utilisée (première entrée de connections.json).
   *  Les autres connexions enregistrées restent disponibles dans la vue
   *  et aux autres instances. `saved` est préchargé par le boot. */
  autoConnect(saved: SavedConn[], want?: string, otherAlive = false) {
    this.saved = saved;
    // `want` (--conn / spawn_instance) = intention explicite → jamais
    // suspendu ; sans lui, une instance déjà vivante bloque l'auto.
    this.otherAlive = otherAlive && want == null;
    this.syncOtherInst();
    // Web : la conn unique (le démon qui sert la page) est vitale —
    // la préférence "autoconnect off" n'a pas de sens ici. Et `want`
    // (--conn) est une intention explicite (instance spawnée depuis une
    // autre) — pas une reconnexion passive : elle court-circuite la pref.
    if (!want && !isWeb && localStorage.getItem("ac-autoconnect") === "0") return;
    if (this.otherAlive) {
      // Seconde instance sans directive : pas d'auto-connexion — deux
      // clients passifs sur la même conn se concurrencent (flap de
      // transport, notifications doublées). La connexion MANUELLE reste
      // possible ; la bannière de la vue garde l'avertissement visible.
      notify("warn", t("inst_running_warn"));
      return;
    }
    const target =
      (want ? saved.find((c) => connKeyOf(c, isAndroid()) === want) : undefined) ??
      saved[0];
    if (!target) return;
    const host = String(target.host ?? target.addr ?? target.path ?? "local");
    this.connecting([host]);
    void this.connect({ ...target })
      .catch((e) => this.report(String(e)))
      .finally(() => this.connecting([]));
  }
}
