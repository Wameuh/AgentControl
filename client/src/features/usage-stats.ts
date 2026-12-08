// ---------------------------------------------------------------------------
// Panneau « Stats » : usage agrégé PAR JOUR servi par la RPC
// `usage_stats` du démon (usage.rs) — durée active (intervalles
// working/compacting dérivés des StatusChanged),
// messages, sessions et coûts PAR DEVISE par agent puis par modèle.
// Overlay plein #chat (même mécanisme que logs-view/settings-view).
//
// Honnêteté des unités : les agents ne rapportent pas la même chose —
// les coûts restent affichés par devise (« 1.2 USD », « 3 ACU »),
// jamais additionnés entre devises ; « n/r » quand l'agent ne rapporte
// rien. Le modèle est « (inconnu) » tant que le journal n'a pas de
// config_options « model » (#447 affinera la timeline).
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { call, isUnknownMethod } from "../core/rpc";
import { app } from "../core/state";
import { t } from "../i18n";
import { icon } from "../ui/icons";
import { nav } from "../ui/nav";
import type { ConnectionManager } from "./connections";

/** "default" = sentinelle de regroupement frontend — la passerelle
 *  attend conn absent/"" pour la connexion par défaut (cf. logs). */
const apiConn = (c: string) => (c === "default" ? undefined : c);

interface ModelUse {
  model: string | null;
  active_secs: number;
  user_messages: number;
  agent_messages: number;
  costs: Record<string, number>;
}

interface AgentUse {
  agent: string;
  sessions: number;
  active_secs: number;
  user_messages: number;
  agent_messages: number;
  costs: Record<string, number>;
  models: ModelUse[];
}

interface DayRow {
  date: string;
  sessions: number;
  active_secs: number;
  user_messages: number;
  agent_messages: number;
  costs: Record<string, number>;
  by_agent: AgentUse[];
}

interface StatsResp {
  days?: DayRow[];
  next_before?: string | null;
  window_days?: number;
}

const LS_WIN = "ac-stats-win";
/** Paliers demandés (#467) : 1j / 7j / 15j / 30j / 1 an (365 jours —
 *  sous le plafond RPC `days` ≤ 366). Les pages restent bornées côté
 *  démon (~44 Kio) : refresh() les enchaîne jusqu'à épuisement. */
const WINS = [1, 7, 15, 30, 365] as const;
const PAGE_LIMIT = 92; // max accepté par la RPC (`limit` ≤ 92)

/** Premier jour UTC couvert par la fenêtre glissante. */
function windowStart(days: number): string {
  const d = new Date();
  d.setUTCDate(d.getUTCDate() - (days - 1));
  return d.toISOString().slice(0, 10);
}

export class StatsPanel {
  private conns!: ConnectionManager;
  /** Les autres overlays de #chat doivent se fermer avant ouverture. */
  onOpening: () => void = () => {};

  private days: number;
  private rows: DayRow[] = [];
  private nextBefore: string | null = null;
  private loaded = false;
  private loading = false;
  /** Requêtes en vol — `loading` reflète busy > 0. */
  private busy = 0;
  /** Génération de requête : tout changement de paramètre ou nouvelle
   *  page invalide les réponses encore en vol (sinon les stats du
   *  daemon/phéno A s'affichent sous le sélecteur B — ou pire, une
   *  page `older` de A se mélange à B). */
  private reqSeq = 0;
  private err: string | null = null;
  /** Jours dépliés (date → true) — l'état survit au re-render. */
  private expanded = new Set<string>();

  constructor() {
    const v = Number(localStorage.getItem(LS_WIN));
    // Repli : valeur d'avant #467 (90j) → fenêtre la plus proche (1 an).
    this.days = (WINS as readonly number[]).includes(v)
      ? v
      : v === 90
        ? 365
        : 30;
  }

  bind(conns: ConnectionManager) {
    this.conns = conns;
  }

  private isOpen() {
    return !($("stats-view") as HTMLElement).hidden;
  }

  /** Connexion pilotée : celle de la session affichée, sinon la conn liée. */
  private connKey(): string {
    return app.current?.conn ?? this.conns.knownConns()[0] ?? "default";
  }

  /** Capability gate : le démon connaît ReqKind::UsageStats —
   *  `daemon_status.methods` (#459) avec repli sur le flag booléen
   *  `usage_stats` des builds #448→#459. */
  capable(k: string): boolean {
    return this.conns.rpcCapable(k, "usage_stats", "usage_stats");
  }

  /** Conns que le démon a quand même refusées (« unknown variant »)
   *  malgré la capability annoncée — caps périmées (downgrade,
   *  mauvais routage). L'erreur est une INCAPACITÉ, pas une panne :
   *  la note « démon trop ancien » s'affiche à la place du toast
   *  brut. La valeur mémorisée est la signature des caps au moment
   *  du refus : un rafraîchissement (update du démon) permet une
   *  nouvelle tentative. */
  private refused = new Map<string, string>();

  /** Capacité effective pour le rendu : annoncée ET pas encore
   *  réfutée par une erreur « unknown method » SUR CETTE annonce.
   *  Caps changées → le refus est purgé (le démon a peut-être été
   *  mis à jour entre-temps). */
  private effectiveCapable(k: string): boolean {
    const sig = this.conns.capSig(k);
    if (this.refused.get(k) !== undefined && this.refused.get(k) !== sig) {
      this.refused.delete(k);
    }
    return this.capable(k) && !this.refused.has(k);
  }

  private setChatInert(v: boolean) {
    for (const el of [...$("chat").children]) {
      if (el.id !== "stats-view") (el as HTMLElement).inert = v;
    }
  }

  open() {
    if (this.isOpen()) return;
    this.onOpening();
    const view = $("stats-view") as HTMLElement;
    view.hidden = false;
    this.setChatInert(true);
    view.focus({ preventScroll: true });
    nav.push("stats");
    this.fillConnSelect();
    this.fillWinSelect();
    this.syncNote();
    void this.refresh();
  }

  close() {
    const was = this.isOpen();
    ($("stats-view") as HTMLElement).hidden = true;
    // Même garde que logs.close : l'inert ne tombe que si les autres
    // overlays #chat sont fermés.
    if (
      $("conn-view").hidden &&
      $("settings-view").hidden &&
      $("map-view").hidden &&
      $("components-view").hidden &&
      $("plugin-view").hidden &&
      $("logs-view").hidden
    )
      this.setChatInert(false);
    nav.close("stats");
    if (!was) return;
    if (!document.querySelector("dialog[open]"))
      ($("input") as HTMLTextAreaElement | null)?.focus();
  }

  toggle() {
    if (this.isOpen()) this.close();
    else this.open();
  }

  // -------------------------------------------------------------------
  // Fetch
  // -------------------------------------------------------------------

  private selectedConn(): string {
    const v = ($("stats-conn") as HTMLSelectElement).value;
    return v || this.connKey();
  }

  /** Recharge la première page (fenêtre courante). Une requête en
   *  vol n'empêche pas la relance : la nouvelle génération invalide
   *  la réponse périmée à son arrivée. */
  private async refresh() {
    const conn = this.selectedConn();
    const days = this.days;
    const id = ++this.reqSeq;
    if (!this.effectiveCapable(conn)) {
      // Vieux démon : la note « trop ancien » suffit — pas de RPC
      // vouée à l'erreur « unknown variant ».
      this.rows = [];
      this.nextBefore = null;
      this.loaded = true;
      this.render();
      return;
    }
    this.busy++;
    this.loading = true;
    this.rows = [];
    this.nextBefore = null;
    this.loaded = false;
    this.render();
    try {
      // Pages enchaînées dans la même génération : sur 1 an, ~4-12
      // requêtes bornées (~44 Kio max chacune côté démon) plutôt
      // qu'une réponse géante — un changement de fenêtre interrompt
      // la suite (id !== reqSeq ⇒ abandon silencieux).
      let before: string | undefined;
      let first = true;
      do {
        const r = await call<StatsResp>("usage_stats", {
          conn: apiConn(conn),
          days,
          before,
          limit: PAGE_LIMIT,
        });
        if (id !== this.reqSeq) return;
        this.apply(r, !first);
        first = false;
        before = this.nextBefore ?? undefined;
        // Rendu progressif : les pages déjà reçues s'affichent pendant
        // que la suite se charge (le « … » ne dure qu'un instant).
        this.loaded = true;
        this.render();
      } while (before);
    } catch (e) {
      if (id !== this.reqSeq) return;
      // « unknown method/variant » = incapacité du démon, pas une
      // erreur : bascule sur la note « trop ancien » (#459).
      if (isUnknownMethod(e)) this.refused.set(conn, this.conns.capSig(conn));
      else this.err = String(e);
    } finally {
      if (--this.busy === 0) {
        this.loading = false;
        this.loaded = true;
      }
      this.render();
    }
  }

  private apply(r: StatsResp, append = false) {
    this.err = null;
    const days = r.days ?? [];
    if (append) {
      const seen = new Set(this.rows.map((d) => d.date));
      this.rows.push(...days.filter((d) => !seen.has(d.date)));
    } else {
      this.rows = days;
    }
    this.nextBefore = r.next_before ?? null;
  }

  // -------------------------------------------------------------------
  // Contrôles
  // -------------------------------------------------------------------

  private fillConnSelect() {
    const sel = $("stats-conn") as HTMLSelectElement;
    const want = this.connKey();
    const keys = this.conns.knownConns();
    const list = keys.length ? keys : ["default"];
    sel.innerHTML = "";
    for (const k of list) {
      const o = document.createElement("option");
      o.value = k;
      const st = this.conns.state(k);
      o.textContent = st && st !== "ok" ? `${k} (${st})` : k;
      sel.appendChild(o);
    }
    sel.value = list.includes(want) ? want : list[0];
  }

  private fillWinSelect() {
    const sel = $("stats-win") as HTMLSelectElement;
    sel.innerHTML = "";
    for (const w of WINS) {
      const o = document.createElement("option");
      o.value = String(w);
      // « 1 jour » / « 1 an » ont leur propre libellé — pas de
      // pluriel géré par t(), et « 365 jours » serait illisible.
      o.textContent =
        w === 1
          ? t("stats_win_1")
          : w === 365
            ? t("stats_win_year")
            : t("stats_win", { n: w });
      sel.appendChild(o);
    }
    sel.value = String(this.days);
  }

  /** Note « démon trop vieux » — capability par conn, pas globale.
   *  Appelée à l'ouverture/changement de conn ET à chaque render :
   *  un « unknown method » peut basculer la conn en incapacité en
   *  cours de route (#459). */
  private syncNote() {
    const note = $("stats-old-note") as HTMLElement;
    const k = this.selectedConn();
    const capable = this.effectiveCapable(k);
    note.hidden = capable;
    if (!capable) {
      // Version du démon rapportée (absente = statut illisible) —
      // « vX » rend la note actionnable (« ≥ vX » implicite).
      const v = this.conns.cap(k)?.version;
      note.textContent = t("stats_old", {
        v: typeof v === "string" && v ? ` v${v}` : "",
      });
    }
  }

  // -------------------------------------------------------------------
  // Rendu
  // -------------------------------------------------------------------

  /** « 2h35 » / « 12m » / « 45s » — durée active lisible. */
  private fmtDur(secs: number): string {
    if (secs < 60) return `${Math.round(secs)}s`;
    const m = Math.floor(secs / 60);
    if (m < 60) return `${m}m`;
    const h = Math.floor(m / 60);
    if (h < 48) return m % 60 ? `${h}h${String(m % 60).padStart(2, "0")}` : `${h}h`;
    return `${Math.floor(h / 24)}d${h % 24}h`;
  }

  /** Coûts par devise : « 1.23 USD · 4 ACU » — jamais fusionnés ;
   *  « n/r » quand rien n'est rapporté. */
  private fmtCosts(costs: Record<string, number>): string {
    const parts = Object.entries(costs)
      .filter(([, v]) => v !== 0)
      .map(([c, v]) => `${v.toFixed(2)} ${c}`);
    return parts.length ? esc(parts.join(" · ")) : `<span class="stats-nr">n/r</span>`;
  }

  private render() {
    const body = $("stats-body");
    const cov = $("stats-cov") as HTMLElement;
    body.innerHTML = "";
    cov.hidden = true;
    this.syncNote();
    if (!this.effectiveCapable(this.selectedConn())) return; // note dédiée affichée
    if (this.err) {
      body.innerHTML = `<div class="stats-note err">${esc(this.err)}</div>`;
      return;
    }
    if (this.loading && !this.loaded) {
      body.innerHTML = `<div class="stats-note">…</div>`;
      return;
    }
    if (!this.rows.length) {
      body.innerHTML = `<div class="stats-note">${esc(t("stats_empty"))}</div>`;
      return;
    }
    const tbl = document.createElement("table");
    tbl.className = "stats-table";
    for (const d of this.rows) {
      tbl.appendChild(this.dayBlock(d));
    }
    body.appendChild(tbl);
    // Couverture honnête (#467) : la fenêtre peut être plus large que
    // l'historique agrégé (feature récente, sessions supprimées,
    // démon neuf). Une fois toutes les pages drainées, le jour le
    // plus ancien affiché est le premier jour AVEC usage — s'il est
    // postérieur au début de la fenêtre, on le dit au lieu de laisser
    // croire à une année complète.
    const oldest = this.rows[this.rows.length - 1].date;
    if (!this.loading && oldest > windowStart(this.days)) {
      cov.textContent = t("stats_cov", { date: oldest });
      cov.hidden = false;
    }
  }

  /** Un jour = ligne résumé cliquable + sous-lignes agents/modèles
   *  dépliées (détail honnête : chaque unité reste sous son agent). */
  private dayBlock(d: DayRow): DocumentFragment {
    const frag = document.createDocumentFragment();
    const open = this.expanded.has(d.date);
    const tr = document.createElement("tr");
    tr.className = "stats-day";
    tr.innerHTML =
      `<td class="stats-date">${icon(open ? "chev-down" : "chev-right")}${esc(d.date)}</td>` +
      `<td class="num">${this.fmtDur(d.active_secs)}</td>` +
      `<td class="num">${d.sessions}</td>` +
      `<td class="num">${d.user_messages + d.agent_messages}</td>` +
      `<td class="stats-costs">${this.fmtCosts(d.costs)}</td>`;
    tr.onclick = () => {
      if (this.expanded.has(d.date)) this.expanded.delete(d.date);
      else this.expanded.add(d.date);
      this.render();
    };
    frag.appendChild(tr);
    if (open) {
      for (const a of d.by_agent) frag.appendChild(this.agentRows(a));
    }
    return frag;
  }

  private agentRows(a: AgentUse): DocumentFragment {
    const frag = document.createDocumentFragment();
    const tr = document.createElement("tr");
    tr.className = "stats-agent";
    tr.innerHTML =
      `<td class="stats-agent-name">${esc(a.agent)}</td>` +
      `<td class="num">${this.fmtDur(a.active_secs)}</td>` +
      `<td class="num">${a.sessions}</td>` +
      `<td class="num">${a.user_messages + a.agent_messages}</td>` +
      `<td class="stats-costs">${this.fmtCosts(a.costs)}</td>`;
    frag.appendChild(tr);
    for (const m of a.models) {
      const mr = document.createElement("tr");
      mr.className = "stats-model";
      mr.innerHTML =
        `<td class="stats-model-name">${esc(m.model ?? t("stats_model_unknown"))}</td>` +
        `<td class="num">${this.fmtDur(m.active_secs)}</td>` +
        `<td class="num">${m.user_messages + m.agent_messages}</td>` +
        `<td class="stats-costs">${this.fmtCosts(m.costs)}</td>`;
      frag.appendChild(mr);
    }
    return frag;
  }

  // -------------------------------------------------------------------
  // Init
  // -------------------------------------------------------------------

  init() {
    $("stats-close").onclick = () => this.close();
    $("stats-refresh").onclick = () => void this.refresh();
    ($("stats-win") as HTMLSelectElement).onchange = (e) => {
      this.days = Number((e.target as HTMLSelectElement).value) || 30;
      localStorage.setItem(LS_WIN, String(this.days));
      this.expanded.clear();
      void this.refresh();
    };
    ($("stats-conn") as HTMLSelectElement).onchange = () => {
      this.expanded.clear();
      this.syncNote();
      void this.refresh();
    };
    // Échap ferme le panneau — sauf si un dialogue est ouvert par-dessus.
    window.addEventListener("keydown", (e) => {
      if (
        e.key === "Escape" &&
        this.isOpen() &&
        !document.querySelector("dialog[open]")
      )
        this.close();
    });
    // Bouton titlebar.
    $("tb-stats").onclick = () => this.toggle();
  }
}
