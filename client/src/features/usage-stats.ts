// ---------------------------------------------------------------------------
// Panneau « Stats » : usage agrégé PAR JOUR servi par la RPC
// `usage_stats` du démon (usage.rs) — durée active (intervalles
// working/compacting dérivés des StatusChanged),
// messages, sessions et coûts PAR DEVISE par agent puis par modèle.
// Overlay plein #chat (même mécanisme que logs-view/settings-view).
//
// Refonte #499 : le panneau est un vrai tableau de bord —
//   1. synthèse de la fenêtre chargée (totaux, moyenne/jour, tops) ;
//   2. graphe temporel canvas maison (barres durée active + courbe
//      messages, comme le graphe backlog — pas de lib de chart) ;
//   3. répartition visuelle par agent puis par modèle (barres de
//      proportion) ;
//   4. tableau à en-têtes explicites, colonnes alignées et cohérentes
//      entre lignes jour/agent/modèle (sessions « — » sur les modèles),
//      messages user et agent dans des colonnes distinctes, barre de
//      composition (part des enfants dans la durée active du parent).
//
// Honnêteté des unités : les agents ne rapportent pas la même chose —
// les coûts restent affichés par devise (« 1.2 USD », « 3 ACU »),
// jamais additionnés entre devises ; « n/r » quand l'agent ne rapporte
// rien. Le modèle est « (inconnu) » tant que le journal n'a pas de
// config_options « model » ou sysline `config_snapshot` (#523/#447
// affinera la timeline). Les deux séries
// du graphe sont normalisées chacune à son max — échelles propres,
// noté sous la légende.
// ---------------------------------------------------------------------------

import { $, esc, q } from "../core/dom";
import { themeRgb } from "../core/chrome";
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
  /** Nb de modèles tronqués par la RPC (MAX_DAY_MODELS) — la part
   *  reste dans les totaux de l'agent, pas dans `models`. */
  models_omitted?: number;
}

interface DayRow {
  date: string;
  sessions: number;
  active_secs: number;
  user_messages: number;
  agent_messages: number;
  costs: Record<string, number>;
  by_agent: AgentUse[];
  /** Nb d'agents tronqués par la RPC (MAX_DAY_AGENTS) — leur usage
   *  reste dans les totaux du jour, pas dans `by_agent`. */
  agents_omitted?: number;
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

/** Palette des barres de répartition — vars thème (lisibles clair et
 *  sombre), index stable = rang dans la liste triée. */
const PALETTE = [
  "--accent",
  "--ok",
  "--warn",
  "--violet",
  "--opal",
  "--red",
  "--sage",
  "--gold",
] as const;
const colorOf = (i: number) => `var(${PALETTE[i % PALETTE.length]})`;

/** Clé du bucket « autres / non attribué » dans les agrégats — les
 *  troncatures RPC (*_omitted) et le temps sans modèle/agent
 *  renseigné ne sont pas des noms d'entités. */
const KEY_OTHER = "\u0002other";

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
  /** ResizeObserver du canvas du graphe (rebind à chaque render —
   *  le DOM est reconstruit en innerHTML). */
  private chartRo: ResizeObserver | null = null;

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

  // -------------------------------------------------------------------
  // Agrégats (toutes les pages chargées — synthèse honnête : elle
  // couvre ce qui est affiché, « jours plus anciens » inclus)
  // -------------------------------------------------------------------

  private addCosts(dst: Record<string, number>, src: Record<string, number>) {
    for (const [c, v] of Object.entries(src)) {
      dst[c] = (dst[c] ?? 0) + v;
    }
  }

  private totals() {
    const tot = {
      active_secs: 0,
      sessions: 0,
      user_messages: 0,
      agent_messages: 0,
      costs: {} as Record<string, number>,
    };
    for (const d of this.rows) {
      tot.active_secs += d.active_secs;
      tot.sessions += d.sessions;
      tot.user_messages += d.user_messages;
      tot.agent_messages += d.agent_messages;
      this.addCosts(tot.costs, d.costs);
    }
    return tot;
  }

  /** Série calendaire continue de la fenêtre (ascendant) : la RPC
   *  n'émet que les jours AEC usage — les trous sont synthétisés à
   *  zéro pour que la moyenne/jour et le graphe temporel restent
   *  honnêtes (sinon 1 h d'usage sur 30 j s'afficherait « 1 h/jour »
   *  et deux journées d'usage séparées de semaines deviendraient
   *  adjacentes). */
  private series(): DayRow[] {
    const byDate = new Map(this.rows.map((d) => [d.date, d]));
    const today = new Date().toISOString().slice(0, 10);
    const out: DayRow[] = [];
    for (
      let d = new Date(`${windowStart(this.days)}T00:00:00Z`), i = 0;
      d.toISOString().slice(0, 10) <= today && i < 400;
      d.setUTCDate(d.getUTCDate() + 1), i++
    ) {
      const date = d.toISOString().slice(0, 10);
      out.push(
        byDate.get(date) ?? {
          date,
          sessions: 0,
          active_secs: 0,
          user_messages: 0,
          agent_messages: 0,
          costs: {},
          by_agent: [],
        },
      );
    }
    return out;
  }

  private agentTotals() {
    const m = new Map<
      string,
      {
        active_secs: number;
        user_messages: number;
        agent_messages: number;
        sessions: number;
        costs: Record<string, number>;
      }
    >();
    const bump = (
      map: Map<
        string,
        {
          active_secs: number;
          user_messages: number;
          agent_messages: number;
          sessions: number;
          costs: Record<string, number>;
        }
      >,
      key: string,
    ) => {
      let v = map.get(key);
      if (!v) {
        v = {
          active_secs: 0,
          user_messages: 0,
          agent_messages: 0,
          sessions: 0,
          costs: {},
        };
        map.set(key, v);
      }
      return v;
    };
    for (const d of this.rows) {
      // Reliquat du jour = agents tronqués par la RPC (*_omitted) —
      // leurs métriques restent dans les totaux du jour.
      const rem = {
        active_secs: d.active_secs,
        user_messages: d.user_messages,
        agent_messages: d.agent_messages,
        sessions: d.sessions,
        costs: { ...d.costs },
      };
      for (const a of d.by_agent) {
        const v = bump(m, a.agent);
        v.active_secs += a.active_secs;
        v.user_messages += a.user_messages;
        v.agent_messages += a.agent_messages;
        v.sessions += a.sessions;
        this.addCosts(v.costs, a.costs);
        rem.active_secs -= a.active_secs;
        rem.user_messages -= a.user_messages;
        rem.agent_messages -= a.agent_messages;
        rem.sessions -= a.sessions;
        for (const [c, x] of Object.entries(a.costs)) {
          rem.costs[c] = (rem.costs[c] ?? 0) - x;
        }
      }
      // Bucket « autres » seulement si la RPC a réellement tronqué
      // (agents_omitted) ET que le reliquat dépasse le bruit
      // d'arrondi round3 — sinon les répartitions totaliseraient
      // 100 % sans ligne parasite.
      if (
        (d.agents_omitted ?? 0) > 0 &&
        (rem.active_secs > 1 ||
          rem.user_messages > 0 ||
          rem.agent_messages > 0 ||
          rem.sessions > 0 ||
          Object.values(rem.costs).some((x) => Math.abs(x) > 0.001))
      ) {
        const v = bump(m, KEY_OTHER);
        v.active_secs += Math.max(0, rem.active_secs);
        v.user_messages += Math.max(0, rem.user_messages);
        v.agent_messages += Math.max(0, rem.agent_messages);
        v.sessions += Math.max(0, rem.sessions);
        for (const [c, x] of Object.entries(rem.costs)) {
          if (Math.abs(x) > 0.0001) v.costs[c] = (v.costs[c] ?? 0) + x;
        }
      }
    }
    return m;
  }

  private modelTotals() {
    const m = new Map<
      string,
      {
        active_secs: number;
        user_messages: number;
        agent_messages: number;
        costs: Record<string, number>;
      }
    >();
    const bump = (
      map: typeof m,
      key: string,
    ): {
      active_secs: number;
      user_messages: number;
      agent_messages: number;
      costs: Record<string, number>;
    } => {
      let v = map.get(key);
      if (!v) {
        v = { active_secs: 0, user_messages: 0, agent_messages: 0, costs: {} };
        map.set(key, v);
      }
      return v;
    };
    for (const d of this.rows) {
      // Reliquat du JOUR = agents tronqués (agents_omitted) : leurs
      // métriques restent dans les totaux du jour — même bucket
      // « autres » que côté agentTotals, ici pour la vue modèles.
      const remDay = {
        active_secs: d.active_secs,
        user_messages: d.user_messages,
        agent_messages: d.agent_messages,
        costs: { ...d.costs },
      };
      for (const a of d.by_agent) {
        // Reliquat de l'agent = modèles tronqués (models_omitted) —
        // même honnêteté que le bucket agents ci-dessus.
        const rem = {
          active_secs: a.active_secs,
          user_messages: a.user_messages,
          agent_messages: a.agent_messages,
          costs: { ...a.costs },
        };
        for (const mu of a.models) {
          const v = bump(m, mu.model ?? "");
          v.active_secs += mu.active_secs;
          v.user_messages += mu.user_messages;
          v.agent_messages += mu.agent_messages;
          this.addCosts(v.costs, mu.costs);
          rem.active_secs -= mu.active_secs;
          rem.user_messages -= mu.user_messages;
          rem.agent_messages -= mu.agent_messages;
          for (const [c, x] of Object.entries(mu.costs)) {
            rem.costs[c] = (rem.costs[c] ?? 0) - x;
          }
        }
        if (
          (a.models_omitted ?? 0) > 0 &&
          (rem.active_secs > 1 ||
            rem.user_messages > 0 ||
            rem.agent_messages > 0 ||
            Object.values(rem.costs).some((x) => Math.abs(x) > 0.001))
        ) {
          const v = bump(m, KEY_OTHER);
          v.active_secs += Math.max(0, rem.active_secs);
          v.user_messages += Math.max(0, rem.user_messages);
          v.agent_messages += Math.max(0, rem.agent_messages);
          for (const [c, x] of Object.entries(rem.costs)) {
            if (Math.abs(x) > 0.001) v.costs[c] = (v.costs[c] ?? 0) + x;
          }
        }
        remDay.active_secs -= a.active_secs;
        remDay.user_messages -= a.user_messages;
        remDay.agent_messages -= a.agent_messages;
        for (const [c, x] of Object.entries(a.costs)) {
          remDay.costs[c] = (remDay.costs[c] ?? 0) - x;
        }
      }
      if (
        (d.agents_omitted ?? 0) > 0 &&
        (remDay.active_secs > 1 ||
          remDay.user_messages > 0 ||
          remDay.agent_messages > 0 ||
          Object.values(remDay.costs).some((x) => Math.abs(x) > 0.001))
      ) {
        const v = bump(m, KEY_OTHER);
        v.active_secs += Math.max(0, remDay.active_secs);
        v.user_messages += Math.max(0, remDay.user_messages);
        v.agent_messages += Math.max(0, remDay.agent_messages);
        for (const [c, x] of Object.entries(remDay.costs)) {
          if (Math.abs(x) > 0.001) v.costs[c] = (v.costs[c] ?? 0) + x;
        }
      }
    }
    return m;
  }

  /** Plus gros consommateur de durée active — départage stable par nom. */
  private topOf(
    m: Map<string, { active_secs: number }>,
  ): { name: string; active_secs: number } | null {
    let best: { name: string; active_secs: number } | null = null;
    for (const [name, v] of m) {
      if (
        !best ||
        v.active_secs > best.active_secs ||
        (v.active_secs === best.active_secs && name < best.name)
      )
        best = { name, active_secs: v.active_secs };
    }
    return best;
  }

  // -------------------------------------------------------------------
  // Sections
  // -------------------------------------------------------------------

  private card(label: string, value: string): string {
    return (
      `<div class="stats-card"><div class="stats-card-v">${value}</div>` +
      `<div class="stats-card-k">${esc(label)}</div></div>`
    );
  }

  /** « 12 % » / « 4,5 % » / « <1 % » — pourcentages de répartition. */
  private fmtPct(frac: number): string {
    const p = frac * 100;
    if (p <= 0) return "0 %";
    if (p < 1) return "<1 %";
    return `${p >= 10 ? Math.round(p) : Math.round(p * 10) / 10} %`;
  }

  /** Nom affichable d'une clé d'agrégat (KEY_OTHER → libellé i18n). */
  private dispName(key: string): string {
    return key === KEY_OTHER ? t("stats_others") : key;
  }

  private summaryHtml(): string {
    const tot = this.totals();
    // Dénominateur = jours CALENDAIRES de la fenêtre (série à zéros
    // pour les jours sans usage) — pas les seuls jours avec usage.
    const days = this.series().length;
    let h = `<div class="stats-sec"><div class="stats-sec-title">${esc(t("stats_sum_title"))}</div><div class="stats-cards">`;
    h += this.card(t("stats_col_active"), esc(this.fmtDur(tot.active_secs)));
    // « Sessions-jour » : la RPC découpe à minuit UTC — une session
    // utilisée 30 j compte 30 fois ; ce n'est PAS un compte de
    // sessions distinctes (non exposé par usage_stats).
    h += this.card(t("stats_sum_sessions_day"), esc(String(tot.sessions)));
    h += this.card(t("stats_col_msg_user"), esc(String(tot.user_messages)));
    h += this.card(t("stats_col_msg_agent"), esc(String(tot.agent_messages)));
    h += this.card(
      t("stats_avg_day"),
      esc(this.fmtDur(days ? tot.active_secs / days : 0)),
    );
    // Une carte par devise — jamais additionnées entre elles.
    for (const [c, v] of Object.entries(tot.costs)
      .filter(([, x]) => x !== 0)
      .sort(([a], [b]) => a.localeCompare(b))) {
      h += this.card(c, esc(v.toFixed(2)));
    }
    const ta = this.topOf(this.agentTotals());
    const tm = this.topOf(this.modelTotals());
    if (ta)
      h += this.card(
        `${t("stats_top_agent")} · ${this.dispName(ta.name) || "?"}`,
        esc(this.fmtDur(ta.active_secs)),
      );
    if (tm)
      h += this.card(
        `${t("stats_top_model")} · ${this.dispName(tm.name) || t("stats_model_unknown")}`,
        esc(this.fmtDur(tm.active_secs)),
      );
    return `${h}</div></div>`;
  }

  private chartHtml(): string {
    return (
      `<div class="stats-sec"><div class="stats-sec-title">${esc(t("stats_chart_title"))}</div>` +
      `<canvas id="stats-chart"></canvas>` +
      `<div class="stats-legend">` +
      `<span><i class="stats-dot" style="background:var(--accent)"></i>${esc(t("stats_legend_active"))}</span>` +
      `<span><i class="stats-dot" style="background:var(--warn)"></i>${esc(t("stats_legend_msgs"))}</span>` +
      `<span class="stats-legend-note">${esc(t("stats_chart_note"))}</span>` +
      `</div></div>`
    );
  }

  /** Barre de part unique (part du total de la fenêtre). */
  private shareBar(frac: number, color: string): string {
    const w = Math.max(0, Math.min(100, frac * 100));
    return (
      `<span class="stats-pbar"><i style="width:${w.toFixed(2)}%;background:${color}"></i></span>`
    );
  }

  /** Barre de composition : les enfants (agents d'un jour, modèles
   *  d'un agent) partagent `total` — le reliquat non attribué reste
   *  vide, honnêtement visible. */
  private compBar(
    parts: { name: string; active: number }[],
    total: number,
  ): string {
    if (total <= 0 || !parts.length) return `<span class="stats-pbar"></span>`;
    const segs = [...parts]
      .sort((a, b) => b.active - a.active)
      .map((p, i) => {
        const w = Math.max(0, Math.min(100, (p.active / total) * 100));
        const tip = `${p.name} — ${this.fmtDur(p.active)} (${this.fmtPct(p.active / total)})`;
        return `<i style="width:${w.toFixed(2)}%;background:${colorOf(i)}" title="${q(esc(tip))}"></i>`;
      })
      .join("");
    return `<span class="stats-pbar">${segs}</span>`;
  }

  /** Liste de répartition (agents ou modèles agrégés sur la fenêtre). */
  private distHtml(): string {
    const tot = this.totals();
    const grand = Math.max(tot.active_secs, 1e-9);
    const agents = [...this.agentTotals().entries()]
      .map(([name, v]) => ({ name: this.dispName(name), ...v }))
      .sort((a, b) => b.active_secs - a.active_secs || a.name.localeCompare(b.name));
    const models = [...this.modelTotals().entries()]
      .map(([name, v]) => ({
        name: name === KEY_OTHER ? this.dispName(name) : name || t("stats_model_unknown"),
        ...v,
      }))
      .sort((a, b) => b.active_secs - a.active_secs || a.name.localeCompare(b.name));
    const row = (
      name: string,
      active: number,
      user: number,
      agentMsgs: number,
      costs: Record<string, number>,
      i: number,
    ) => {
      const color = colorOf(i);
      return (
        `<div class="stats-dist-row">` +
        `<span class="stats-dist-name"><i class="stats-dot" style="background:${color}"></i>${esc(name)}</span>` +
        this.shareBar(active / grand, color) +
        `<span class="stats-dist-pct">${esc(this.fmtPct(active / grand))}</span>` +
        `<span class="stats-dist-val num">${esc(this.fmtDur(active))}</span>` +
        `<span class="stats-dist-msgs num">${esc(String(user))} · ${esc(String(agentMsgs))}</span>` +
        `<span class="stats-dist-costs">${this.fmtCosts(costs)}</span>` +
        `</div>`
      );
    };
    let h = `<div class="stats-sec"><div class="stats-sec-title">${esc(t("stats_dist_agents"))}</div>`;
    h += agents.map((a, i) => row(a.name, a.active_secs, a.user_messages, a.agent_messages, a.costs, i)).join("");
    h += `</div><div class="stats-sec"><div class="stats-sec-title">${esc(t("stats_dist_models"))}</div>`;
    h += models.map((m, i) => row(m.name, m.active_secs, m.user_messages, m.agent_messages, m.costs, i)).join("");
    return `${h}</div>`;
  }

  private render() {
    const body = $("stats-body");
    const cov = $("stats-cov") as HTMLElement;
    body.innerHTML = "";
    cov.hidden = true;
    this.syncNote();
    this.chartRo?.disconnect();
    this.chartRo = null;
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
    const dash = document.createElement("div");
    dash.className = "stats-dash";
    dash.innerHTML = this.summaryHtml() + this.chartHtml() + this.distHtml();
    const wrap = document.createElement("div");
    wrap.className = "stats-table-wrap";
    const tbl = document.createElement("table");
    tbl.className = "stats-table";
    const thead = document.createElement("thead");
    // Largeurs de colonnes fixes (table-layout:fixed + colgroup) —
    // les 7 colonnes restent alignées et lisibles à toute largeur,
    // le tableau scrolle horizontalement sous ~640 px (mobile).
    const colgroup = document.createElement("colgroup");
    for (const c of ["c-date", "c-share", "c-num", "c-num", "c-num", "c-num", "c-costs"]) {
      const col = document.createElement("col");
      col.className = c;
      colgroup.appendChild(col);
    }
    tbl.appendChild(colgroup);
    // Deux rangées : « Messages » regroupe user/agent — les colonnes
    // restent alignées et explicites sur les 3 niveaux de lignes.
    thead.innerHTML =
      `<tr>` +
      `<th rowspan="2">${esc(t("stats_col_date"))}</th>` +
      `<th rowspan="2">${esc(t("stats_col_share"))}</th>` +
      `<th rowspan="2" class="num">${esc(t("stats_col_active"))}</th>` +
      `<th rowspan="2" class="num">${esc(t("stats_col_sessions"))}</th>` +
      `<th colspan="2">${esc(t("stats_col_msgs"))}</th>` +
      // « Coûts » = texte (« 1.2 USD · 3 ACU »), pas une valeur
      // numérique — aligné à gauche comme les cellules .stats-costs.
      `<th rowspan="2">${esc(t("stats_col_costs"))}</th>` +
      `</tr><tr>` +
      `<th class="num">${esc(t("stats_col_msg_user"))}</th>` +
      `<th class="num">${esc(t("stats_col_msg_agent"))}</th>` +
      `</tr>`;
    tbl.appendChild(thead);
    const tbody = document.createElement("tbody");
    for (const d of this.rows) {
      tbody.appendChild(this.dayBlock(d));
    }
    tbl.appendChild(tbody);
    wrap.appendChild(tbl);
    body.appendChild(dash);
    body.appendChild(wrap);
    this.watchChart();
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

  /** Redessine le graphe quand le panneau change de largeur — le
   *  canvas suit `width:100%` en CSS, seul le backing store DPR est
   *  à recaler (pattern drawMetrics du backlog). */
  private watchChart() {
    const c = $("stats-chart") as HTMLCanvasElement | null;
    if (!c) return;
    this.chartRo = new ResizeObserver(() => this.drawChart());
    this.chartRo.observe(c);
    this.drawChart();
  }

  /** Barres = durée active / jour, courbe = messages / jour — canvas
   *  maison (pas de lib de chart), couleurs = vars thème résolues.
   *  Chaque série est normalisée à son propre max (échelles propres,
   *  noté dans la légende). */
  private drawChart() {
    const c = $("stats-chart") as HTMLCanvasElement | null;
    if (!c || !this.rows.length) return;
    // Série calendaire continue (zéros pour les jours sans usage) —
    // le graphe temporel garde les vrais écarts au lieu de collapsing
    // les journées d'usage consécutives.
    const days = this.series();
    const w = c.clientWidth || 320;
    const h = c.clientHeight || 140;
    const dpr = window.devicePixelRatio || 1;
    c.width = Math.round(w * dpr);
    c.height = Math.round(h * dpr);
    const ctx = c.getContext("2d");
    if (!ctx) return;
    ctx.scale(dpr, dpr);
    const padT = 10, padB = 18, padL = 4, padR = 4;
    const iw = w - padL - padR;
    const ih = h - padT - padB;
    let maxA = 0, maxM = 0;
    for (const d of days) {
      maxA = Math.max(maxA, d.active_secs);
      maxM = Math.max(maxM, d.user_messages + d.agent_messages);
    }
    maxA = Math.max(maxA, 1);
    maxM = Math.max(maxM, 1);

    const dim = themeRgb("--dim") ?? "#888";
    ctx.strokeStyle = dim;
    ctx.fillStyle = dim;
    ctx.lineWidth = 1;
    ctx.globalAlpha = 0.25;
    for (const g of [0, 0.5, 1]) {
      const y = padT + ih * g;
      ctx.beginPath();
      ctx.moveTo(padL, y);
      ctx.lineTo(w - padR, y);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;

    const n = days.length;
    const slot = iw / n;
    const bw = Math.min(slot * 0.62, 26);
    const accent = themeRgb("--accent") ?? "#cdb68c";
    const warn = themeRgb("--warn") ?? "#e0c996";
    days.forEach((d, i) => {
      const x = padL + i * slot + (slot - bw) / 2;
      const bh = (d.active_secs / maxA) * ih;
      if (bh > 0) {
        ctx.fillStyle = accent;
        ctx.globalAlpha = 0.85;
        ctx.fillRect(x, padT + ih - bh, bw, bh);
        ctx.globalAlpha = 1;
      }
    });
    // Courbe messages : points centrés sur chaque slot.
    ctx.strokeStyle = warn;
    ctx.lineWidth = 1.5;
    ctx.beginPath();
    days.forEach((d, i) => {
      const cx = padL + i * slot + slot / 2;
      const cy = padT + ih * (1 - (d.user_messages + d.agent_messages) / maxM);
      if (i === 0) ctx.moveTo(cx, cy);
      else ctx.lineTo(cx, cy);
    });
    ctx.stroke();
    ctx.fillStyle = warn;
    for (const [i, d] of days.entries()) {
      const m = d.user_messages + d.agent_messages;
      if (!m) continue;
      const cx = padL + i * slot + slot / 2;
      const cy = padT + ih * (1 - m / maxM);
      ctx.beginPath();
      ctx.arc(cx, cy, 1.8, 0, Math.PI * 2);
      ctx.fill();
    }
    // Étiquettes d'axe : ~8 dates max, espacées d'au moins ~34 px
    // (un « MM-DD » 9px mesure ~28 px) — sinon elles se chevauchent
    // quand la fenêtre est dense (30 j sur mobile).
    ctx.font = "9px ui-monospace, SFMono-Regular, monospace";
    ctx.fillStyle = dim;
    ctx.textAlign = "center";
    const maxTicks = Math.max(2, Math.floor(iw / 36));
    const step = Math.max(1, Math.ceil(n / maxTicks));
    const ticks: number[] = [];
    for (let i = 0; i < n; i += step) ticks.push(i);
    const lastTick = ticks[ticks.length - 1];
    // Le dernier jour n'est ajouté que s'il reste assez de place
    // après le tick précédent.
    if ((n - 1 - lastTick) * slot >= 30) ticks.push(n - 1);
    for (const i of ticks) {
      ctx.fillText(days[i].date.slice(5), padL + i * slot + slot / 2, h - 5);
    }
  }

  /** Un jour = ligne résumé cliquable + sous-lignes agents/modèles
   *  dépliées (détail honnête : chaque unité reste sous son agent).
   *  7 colonnes stables : date, répartition, durée, sessions,
   *  msgs user, msgs agent, coûts. */
  private dayBlock(d: DayRow): DocumentFragment {
    const frag = document.createDocumentFragment();
    const open = this.expanded.has(d.date);
    const tr = document.createElement("tr");
    tr.className = "stats-day";
    tr.innerHTML =
      `<td class="stats-date">${icon(open ? "chev-down" : "chev-right")}${esc(d.date)}</td>` +
      `<td class="stats-share">${this.compBar(
        d.by_agent.map((a) => ({ name: a.agent, active: a.active_secs })),
        d.active_secs,
      )}</td>` +
      `<td class="num">${esc(this.fmtDur(d.active_secs))}</td>` +
      `<td class="num">${esc(String(d.sessions))}</td>` +
      `<td class="num">${esc(String(d.user_messages))}</td>` +
      `<td class="num">${esc(String(d.agent_messages))}</td>` +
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
      `<td class="stats-share">${this.compBar(
        a.models.map((m) => ({
          name: m.model ?? t("stats_model_unknown"),
          active: m.active_secs,
        })),
        a.active_secs,
      )}</td>` +
      `<td class="num">${esc(this.fmtDur(a.active_secs))}</td>` +
      `<td class="num">${esc(String(a.sessions))}</td>` +
      `<td class="num">${esc(String(a.user_messages))}</td>` +
      `<td class="num">${esc(String(a.agent_messages))}</td>` +
      `<td class="stats-costs">${this.fmtCosts(a.costs)}</td>`;
    frag.appendChild(tr);
    for (const m of a.models) {
      const mr = document.createElement("tr");
      mr.className = "stats-model";
      mr.innerHTML =
        `<td class="stats-model-name">${esc(m.model ?? t("stats_model_unknown"))}</td>` +
        // Feuille : sa part dans la durée active de l'agent parent.
        `<td class="stats-share">${this.shareBar(
          a.active_secs > 0 ? m.active_secs / a.active_secs : 0,
          colorOf(0),
        )}</td>` +
        `<td class="num">${esc(this.fmtDur(m.active_secs))}</td>` +
        `<td class="num stats-na">—</td>` +
        `<td class="num">${esc(String(m.user_messages))}</td>` +
        `<td class="num">${esc(String(m.agent_messages))}</td>` +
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
