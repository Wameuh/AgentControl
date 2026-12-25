// ---------------------------------------------------------------------------
// Étapes de la tâche publiées par l'agent (skill ac-steps) : liste
// persistée côté démon (steps.json), remplacée ENTIÈRE à chaque
// session_set_steps — l'agent garde sa liste et repousse tout (pas de
// drift d'index). Panneau ouvrable depuis le header (btn-steps) et le
// sheet ⋮ mobile : nom + badge coloré par statut, hint quand vide.
// Live update via l'event `steps` (état complet, pas de delta) ;
// reconstruction à l'ouverture via session_info.steps.
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { bgErr, callBg } from "../core/rpc";
import { app } from "../core/state";
import { t } from "../i18n";

export type StepStatus = "todo" | "in_progress" | "done" | "abandoned";

export interface SessionStep {
  name: string;
  status: StepStatus;
}

export class Steps {
  private panel = $("steps-panel");
  private list = $("sp-list");
  private count = $("sp-count");
  private items: SessionStep[] = [];
  /** Session dont `items` est la liste chargée. */
  private sid = "";
  /** Sid avec un session_info en vol — dedup des déclencheurs. */
  private loading = "";
  /** Zones dont la hauteur pousse le panneau overlay (bas du #chat). */
  private bottomObs: ResizeObserver | null = null;
  /** Liste rechargée/modifiée → le badge « étape en cours » du header
   *  doit se resynchroniser (injecté par main.ts, évite l'import
   *  circulaire features → features). */
  onItemsChanged: () => void = () => {};

  init() {
    $("btn-steps").onclick = () => this.togglePanel();
    $("sp-close").onclick = () => this.close();
  }

  get isOpen() {
    return !this.panel.hidden;
  }

  /** Une étape « in_progress » existe — pilote le badge « étape en
   *  cours » du header (revue m-3 : idle + étapes actives ≠
   *  « au repos »). */
  active(): boolean {
    return this.items.some((s) => s.status === "in_progress");
  }

  togglePanel() {
    if (this.isOpen) {
      this.close();
      return;
    }
    if (!app.current) return;
    this.panel.hidden = false;
    // Overlay : ne pousse plus le fil (revue m-3). --sp-bottom = hauteur
    // des zones sous le panneau (composer, bandeau lifecycle, dock
    // permissions) — recalculée à l'ouverture et à chaque resize.
    this.panel.classList.add("sp-ovl");
    this.syncBottom();
    this.watchBottom();
    this.renderPanel();
    // Liste potentiellement modifiée par l'agent/depuis un autre client
    // → refresh à chaque ouverture (session_info porte `steps`).
    void this.load();
  }

  close() {
    this.panel.hidden = true;
    this.panel.classList.remove("sp-ovl");
    this.bottomObs?.disconnect();
    this.bottomObs = null;
  }

  /** Hauteur cumulée des zones ancrées en bas de #chat : le panneau
   *  overlay se cale juste au-dessus (composer inclus — il grandit
   *  avec la saisie multi-lignes ; file/épinglés/terminal ouverts
   *  comptent aussi pour ne pas être recouverts — revue PR #561). */
  private syncBottom() {
    let b = 0;
    for (const id of [
      "queue-bar", "queue-panel", "pins-panel", "term-panel",
      "perm-dock", "sess-life", "composer",
    ]) {
      const el = $(id);
      if (el && !el.hidden) b += el.offsetHeight;
    }
    // Garde-fou : un terminal très haut ne doit pas pousser le panneau
    // hors du viewport (120 px = hauteur mini du panneau).
    const host = this.panel.offsetParent as HTMLElement | null;
    const max = host ? Math.max(0, host.clientHeight - 120) : Infinity;
    this.panel.style.setProperty("--sp-bottom", `${Math.min(b, max)}px`);
  }

  private watchBottom() {
    this.bottomObs?.disconnect();
    const els = [
      "queue-bar", "queue-panel", "pins-panel", "term-panel",
      "perm-dock", "sess-life", "composer",
    ]
      .map((id) => $(id))
      .filter((el): el is HTMLElement => !!el);
    if (!els.length || typeof ResizeObserver === "undefined") return;
    this.bottomObs = new ResizeObserver(() => this.syncBottom());
    for (const el of els) this.bottomObs.observe(el);
  }

  /** Chargement de la liste de la session affichée — idempotent, dedup
   *  d'un appel en vol sur le même sid. */
  private async load() {
    const s = app.current;
    if (!s) {
      this.items = [];
      this.sid = "";
      this.renderPanel();
      return;
    }
    if (this.loading === s.id) return;
    this.loading = s.id;
    try {
      const r = await callBg<{ steps?: SessionStep[] }>("session_info", {
        session: s.id,
      });
      if (app.current?.id !== s.id) return; // session changée entre-temps
      this.items = r.steps ?? [];
      this.sid = s.id;
      this.renderPanel();
      this.onItemsChanged();
    } catch (e) {
      // Load de fond : coupure transitoire → silence ; échec
      // applicatif (vieux démon sans `steps` dans la réponse) → toast.
      if (app.current?.id === s.id) bgErr("session_info", e, s.conn ?? "");
    } finally {
      if (this.loading === s.id) this.loading = "";
    }
  }

  /** La session ouverte a fini son chargement — (re)lit ses étapes. */
  sessionOpened() {
    void this.load();
  }

  /** Session affichée changée ou disparue : la liste de l'ancienne ne
   *  doit pas fuiter dans le panneau de la nouvelle ; /clear-rebind
   *  sur la même est suivi par l'event `steps` (vide → clear_steps
   *  côté démon) + ce reload par sécurité. */
  sessionChanged() {
    const same = app.current && app.current.id === this.sid;
    this.items = [];
    this.onItemsChanged(); // le badge « étape en cours » retombe à « au repos » tout de suite
    if (!app.current) {
      this.sid = "";
      this.close();
      this.renderPanel();
      return;
    }
    if (same) void this.load();
    else this.renderPanel();
  }

  /** Event `steps` live (liste complète — pas de delta) : appliqué
   *  directement, même panneau fermé (le count reste à jour). */
  onStepsEvent(steps: SessionStep[] | undefined) {
    const s = app.current;
    if (!s || !Array.isArray(steps)) return;
    this.items = steps;
    this.sid = s.id;
    this.renderPanel();
    this.onItemsChanged();
  }

  private renderPanel() {
    this.count.textContent = this.items.length ? String(this.items.length) : "";
    this.list.innerHTML = "";
    if (!this.items.length) {
      const d = document.createElement("div");
      d.className = "sp-empty";
      d.textContent = t("steps_none");
      this.list.appendChild(d);
      return;
    }
    for (const st of this.items) {
      const row = document.createElement("div");
      row.className = `sp-row sp-${st.status}`;
      const status =
        st.status === "todo"
          ? t("step_todo")
          : st.status === "in_progress"
            ? t("step_in_progress")
            : st.status === "done"
              ? t("step_done")
              : t("step_abandoned");
      row.innerHTML =
        `<span class="sp-badge">${esc(status)}</span>` +
        `<span class="sp-name">${esc(st.name)}</span>`;
      this.list.appendChild(row);
    }
  }
}
