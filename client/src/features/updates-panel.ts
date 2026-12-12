// ---------------------------------------------------------------------------
// Fenêtre « Mises à jour » : point unique pour l'app ET le démon de la
// connexion liée — versions avant → après, bouton par cible, canal
// stable / pré-versions, notes de version. Ouverte depuis la pastille de
// version de la titlebar, le menu Options, Paramètres → Général et À
// propos (qui n'affiche plus que les versions). Les chemins d'install
// restent ceux de ./update.ts (performClientUpdate / performDaemonUpdate).
// ---------------------------------------------------------------------------

import { getVersion, isWeb } from "../core/bridge";
import { $ } from "../core/dom";
import { isAndroid, shellOpen } from "../core/chrome";
import { cmpVer, connLabel, sameVerCore } from "../core/conn";
import { call } from "../core/rpc";
import { t } from "../i18n";
import { nav } from "../ui/nav";
import {
  daemonCfgFor,
  performClientUpdate,
  performDaemonRestart,
  performDaemonUpdate,
  rcChannel,
  recentVersions,
  remoteVersion,
  setUpdateFrozen,
  updateFrozen,
} from "./update";

const RELEASES = "https://github.com/Wameuh/AgentControl/releases";

export class UpdatesPanel {
  /** Dernière release connue (lien « Notes de version »). */
  private remote = "";
  /** Jeton de rafraîchissement : un check plus récent invalide l'ancien. */
  private gen = 0;

  constructor(private connKey: () => string | null) {}

  private pop() {
    return $("upd-pop");
  }

  isOpen() {
    return !this.pop().hidden;
  }

  init() {
    $("upd-close").onclick = () => this.close();
    $("upd-check").onclick = () => void this.refresh();
    // Freeze d'update (#422) : coupe les propositions d'install —
    // check boot muet, boutons d'update masqués dans ce panneau.
    $("upd-freeze").onclick = () => {
      setUpdateFrozen(!updateFrozen());
      void this.refresh();
    };
    $("upd-notes").onclick = () =>
      shellOpen(this.remote ? `${RELEASES}/tag/v${this.remote}` : RELEASES);
    $("upd-chan").addEventListener("click", (e) => {
      const b = (e.target as HTMLElement).closest<HTMLButtonElement>("button[data-v]");
      if (!b) return;
      // Action directe (pas de staging ici) : le canal change la version
      // proposée — re-vérification immédiate.
      localStorage.setItem("ac-rcchannel", b.dataset.v === "rc" ? "1" : "0");
      this.syncChannel();
      void this.refresh();
    });
    // Clic hors de la fenêtre / Échap : fermeture (pas de modal — la
    // fenêtre reste un panneau ancré, comme un menu).
    document.addEventListener("mousedown", (e) => {
      if (!this.isOpen()) return;
      const tgt = e.target as Node;
      if (this.pop().contains(tgt)) return;
      if ((tgt as HTMLElement).closest?.(".tb-update, #tb-options, #tb-menu-pop")) return;
      this.close();
    });
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && this.isOpen() && !document.querySelector("dialog[open]")) {
        e.stopPropagation();
        this.close();
      }
    }, true);
  }

  /** Ouvre la fenêtre, ancrée sous `anchor` (aligné à droite) ou en
   *  haut à droite de la fenêtre. Un second appel la referme. */
  open(anchor?: HTMLElement | null) {
    const pop = this.pop();
    if (this.isOpen()) {
      this.close();
      return;
    }
    pop.hidden = false;
    nav.push("updates");
    if (!isAndroid()) {
      const r = anchor?.getBoundingClientRect();
      const w = pop.getBoundingClientRect().width;
      const right = r ? r.right : window.innerWidth - 12;
      pop.style.left = `${Math.max(8, Math.min(right - w, window.innerWidth - w - 8))}px`;
      pop.style.top = `${(r ? r.bottom : 34) + 6}px`;
    }
    this.syncChannel();
    void this.refresh();
    ($("upd-check") as HTMLButtonElement).focus({ preventScroll: true });
  }

  close() {
    if (!this.isOpen()) return;
    this.pop().hidden = true;
    nav.close("updates");
  }

  private syncChannel() {
    const rc = rcChannel();
    for (const b of $("upd-chan").querySelectorAll<HTMLButtonElement>("button[data-v]")) {
      const on = (b.dataset.v === "rc") === rc;
      b.setAttribute("aria-checked", on ? "true" : "false");
    }
  }

  /** Versions locale, distante et du démon lié → lignes + boutons.
   *  Une ligne en échec affiche « — » : jamais d'état bloquant. */
  async refresh() {
    const my = ++this.gen;
    const status = $("upd-status");
    const appGo = $("upd-app-go") as HTMLButtonElement;
    const dGo = $("upd-daemon-go") as HTMLButtonElement;
    $("upd-app-row").hidden = isWeb;
    appGo.hidden = true;
    dGo.hidden = true;
    this.syncFreeze();
    status.textContent = t("update_checking");
    status.classList.remove("ok", "err");
    const ck = this.connKey();
    const [lv, remote, dst, recent] = await Promise.all([
      isWeb ? Promise.resolve("") : getVersion().catch(() => ""),
      remoteVersion().catch(() => ""),
      ck
        ? call<Record<string, unknown>>("daemon_status", { conn: ck }).catch(() => null)
        : Promise.resolve(null),
      recentVersions(8),
    ]);
    if (my !== this.gen || !this.isOpen()) return;
    this.remote = remote;
    const v = (x: string) => (x ? `v${x}` : "—");
    const arrow = (a: string, b: string) => `${v(a)} → ${v(b)}`;
    // Versions affichées même gelées — le freeze masque les actions,
    // pas l'information.
    const dvFrozen = typeof dst?.version === "string" ? dst.version : "";
    $("upd-app-v").textContent = v(lv);
    $("upd-daemon-v").textContent = ck ? v(dvFrozen) : "—";
    // État « binaire remplacé, restart en attente » (#432) : visible
    // même gelé — le freeze bloque les installs, pas le restart qui
    // termine une update déjà faite. Synchronisé avant le return
    // anticipé du freeze.
    const pend = dst?.pending_restart &&
      typeof dst.pending_restart === "object"
      ? dst.pending_restart as { installed?: unknown; running?: unknown }
      : null;
    this.syncPendingRestart({ ck, pend, dst: dst ?? null });
    // Freeze (#422) : versions affichées mais aucun bouton d'install —
    // l'utilisateur a gelé les updates après une release cassée.
    if (updateFrozen()) {
      $("upd-rb-row").hidden = true;
      status.textContent = t("upd_frozen");
      status.classList.remove("err");
      status.classList.add("ok");
      return;
    }

    // Application (desktop / Android — la SPA web suit le démon).
    const appNewer = !isWeb && !!(lv && remote && cmpVer(remote, lv) > 0);
    $("upd-app-v").textContent = appNewer ? arrow(lv, remote) : v(lv);
    if (appNewer) {
      appGo.hidden = false;
      appGo.onclick = async () => {
        appGo.disabled = true;
        const prev = appGo.textContent;
        appGo.textContent = t("update_installing", { v: remote });
        try {
          await performClientUpdate(remote);
        } finally {
          appGo.disabled = false;
          appGo.textContent = prev;
        }
      };
    }

    // Démon de la connexion liée : cible = la version vers laquelle tout
    // converge (client à jour → sa version ; en retard → la release).
    const dv = typeof dst?.version === "string" ? dst.version : "";
    $("upd-daemon-row").hidden = !ck;
    let daemonNewer = false;
    if (ck) {
      $("upd-daemon-host").textContent =
        ck !== "web" ? ` · ${connLabel(ck)}` : "";
      const target = isWeb || !lv ? remote : appNewer ? remote : lv;
      daemonNewer = !!(dv && target && cmpVer(target, dv) > 0);
      $("upd-daemon-v").textContent = daemonNewer ? arrow(dv, target) : v(dv);
      // Restart en attente (#432) : l'update échouerait sur
      // « already replaced » — le bouton update est masqué, la ligne
      // de restart prend le relais.
      if (daemonNewer && !pend) {
        dGo.hidden = false;
        dGo.onclick = async () => {
          dGo.disabled = true;
          try {
            await performDaemonUpdate({
              conn: ck,
              target,
              current: dv,
              cfg: await daemonCfgFor(ck),
              clientVer: lv || undefined,
            });
          } finally {
            dGo.disabled = false;
          }
          await this.waitDaemon(ck);
        };
      }
    }

    this.syncRollback({ lv, dv, ck, recent, cached: dst?.rollback_versions });

    if (!remote) {
      status.textContent = t("update_failed");
      status.classList.add("err");
    } else if (appNewer || daemonNewer) {
      status.textContent = t("upd_available", { v: remote });
    } else {
      status.textContent = t("update_uptodate", { v: lv || dv || remote });
      status.classList.add("ok");
    }
  }

  /** Ligne « restart en attente » (#432) : `daemon_status.
   *  pending_restart` non nul = le binaire sur disque a été remplacé
   *  mais le process tourne encore l'ancien code — chaque update
   *  échouerait sur « already replaced ». Bouton restart quand le
   *  démon connaît `restart_daemon` ; sinon instructions manuelles
   *  (supervisé ou non — vieux démons sans le champ : la ligne ne
   *  s'affiche pas, le piège est rattrapé par le catch d'update). */
  private syncPendingRestart(o: {
    ck: string | null;
    pend: { installed?: unknown; running?: unknown } | null;
    dst: Record<string, unknown> | null;
  }) {
    const row = $("upd-rs-row");
    const go = $("upd-rs-go") as HTMLButtonElement;
    if (!o.pend || !o.ck) {
      row.hidden = true;
      $("upd-rs-hint").hidden = true;
      return;
    }
    row.hidden = false;
    const inst = typeof o.pend.installed === "string" && o.pend.installed
      ? o.pend.installed
      : "";
    const run = typeof o.pend.running === "string" && o.pend.running
      ? o.pend.running
      : typeof o.dst?.version === "string" ? o.dst.version : "";
    $("upd-rs-l").textContent = inst
      ? t("upd_restart_pending_v", { v: `v${inst}` })
      : t("upd_restart_pending");
    $("upd-rs-v").textContent = run ? t("upd_restart_running", { v: `v${run}` }) : "—";
    const canRestart = o.dst?.restart_daemon === true;
    go.hidden = !canRestart;
    // Sans le RPC (démon trop vieux pour pending_restart, cas
    // théorique) : la marche manuelle remplace le bouton — supervisé
    // ou non, le texte couvre les deux.
    const hint = $("upd-rs-hint");
    hint.hidden = canRestart;
    if (!canRestart) {
      hint.textContent = t(
        o.dst?.supervised === true ? "drs_manual_sup" : "drs_manual",
        { host: connLabel(o.ck), v: inst ? `v${inst}` : "?" },
      );
    }
    go.onclick = async () => {
      go.disabled = true;
      try {
        if (await performDaemonRestart(o.ck!, inst || undefined)) {
          await this.waitDaemon(o.ck!);
        }
      } finally {
        go.disabled = false;
      }
    };
  }

  /** État du bouton freeze dans le pied du panneau. */
  private syncFreeze() {
    const b = $("upd-freeze") as HTMLButtonElement;
    b.textContent = t(updateFrozen() ? "upd_unfreeze" : "upd_freeze");
    b.classList.toggle("on", updateFrozen());
  }

  /** Section rollback (#422) : versions plus anciennes que les cibles
   *  courantes — releases récentes GitHub ∪ cache local du démon
   *  (rollback_versions). Chaque bouton n'apparaît que si la version
   *  choisie est strictement plus vieille que SA cible. */
  private syncRollback(o: {
    lv: string;
    dv: string;
    ck: string | null;
    recent: string[];
    cached?: unknown;
  }) {
    const row = $("upd-rb-row");
    const sel = $("upd-rb-sel") as HTMLSelectElement;
    const appBtn = $("upd-rb-app") as HTMLButtonElement;
    const dBtn = $("upd-rb-daemon") as HTMLButtonElement;
    const cached = Array.isArray(o.cached)
      ? (o.cached as unknown[]).filter((x): x is string => typeof x === "string")
      : [];
    // Plafond = la plus récente des versions courantes connues : une
    // cible au-dessus de TOUTES les versions installées n'a pas de
    // sens en rollback (c'est une update, couverte plus haut).
    const top = [o.lv, o.dv].filter(Boolean).sort(cmpVer).pop() ?? "";
    const cands = [...new Set([...o.recent, ...cached])]
      .filter((x) => !top || cmpVer(x, top) < 0)
      .sort((a, b) => cmpVer(b, a))
      .slice(0, 6);
    if (!cands.length) {
      row.hidden = true;
      return;
    }
    row.hidden = false;
    sel.innerHTML = "";
    for (const c of cands) {
      const opt = document.createElement("option");
      opt.value = c;
      opt.textContent = `v${c}${cached.includes(c) ? " ·" : ""}`;
      sel.appendChild(opt);
    }
    const sync = () => {
      const target = sel.value;
      // Android : PackageInstaller refuse un versionCode plus bas —
      // le code dérive du X.Y.Z → rollback app possible seulement à
      // cœur semver égal (rc.N → rc.N-1, cas #421). Entre cycles
      // (0.11.x → 0.10.x) il faudrait désinstaller d'abord : pas
      // proposé ici, le bouton démon reste disponible.
      const appOk = !isWeb && !!o.lv && !!target && cmpVer(target, o.lv) < 0 &&
        (!isAndroid() || sameVerCore(target, o.lv));
      const dOk = !!o.ck && !!o.dv && !!target && cmpVer(target, o.dv) < 0;
      appBtn.hidden = !appOk;
      dBtn.hidden = !dOk;
      row.hidden = !appOk && !dOk;
    };
    sel.onchange = sync;
    appBtn.onclick = async () => {
      appBtn.disabled = true;
      try {
        // Rollback = release exacte exigée : jamais de repli
        // releases/latest côté backend (exactTag).
        await performClientUpdate(sel.value, { exactTag: true });
      } finally {
        appBtn.disabled = false;
      }
    };
    dBtn.onclick = async () => {
      dBtn.disabled = true;
      try {
        await performDaemonUpdate({
          conn: o.ck!,
          target: sel.value,
          current: o.dv,
          cfg: await daemonCfgFor(o.ck!),
          downgrade: true,
          clientVer: o.lv || undefined,
        });
      } finally {
        dBtn.disabled = false;
      }
      await this.waitDaemon(o.ck!);
    };
    sync();
  }

  /** Après un update démon : le restart coupe la socket — « redémarrage… »
   *  tant que daemon_status ne répond pas, puis re-vérification. Boucle
   *  bornée ; la fenêtre refermée arrête les polls. */
  private async waitDaemon(ck: string) {
    for (let i = 0; i < 15 && this.isOpen(); i++) {
      const st = await call<Record<string, unknown>>("daemon_status", { conn: ck })
        .catch(() => null);
      if (typeof st?.version === "string" && st.version) break;
      $("upd-daemon-v").textContent = t("about_daemon_restarting");
      await new Promise((r) => setTimeout(r, 3000));
    }
    if (this.isOpen()) await this.refresh();
  }
}
