// ---------------------------------------------------------------------------
// Vue diagramme : graphe radial des composants et des sessions autour du
// démon (spec docs/components-integration.md §2.7). Overlay plein #chat
// (mécanique settings-view : inert + nav.push), SVG vanilla sans dep, poll
// ~3 s uniquement tant que la vue est ouverte — pas de canal d'events
// daemon-wide (le Subscribe proto est par-session). Fond transparent : le
// mesh animé de l'app reste visible (classe .map-open sur #chat — le contenu
// recouvert est masqué, pas seulement inerte).
//
// Layout déterministe = arbre radial sectorisé : chaque racine (composant
// ou session sans parent) reçoit un secteur angulaire proportionnel à son
// nombre de feuilles, subdivisé récursivement entre ses enfants — les
// formes ne peuvent pas se chevaucher (secteurs disjoints) et les
// libellés sont placés par collision (map-svg.ts) — décalés avec un
// leader quand la place nominale est prise. Le rayon code la profondeur : démon au
// centre, programmes (chips) sur l'anneau interne, agents (cercles) à
// RC + profondeur·STEP. Parent : `origin = component:<name>` (#24/§2.3.1),
// la session `spawned_by`, le démon sinon.
// Rôles distincts : programme = chip rectangulaire, agent = cercle,
// démon = gemme ; arêtes typées (supervision / observé / spawn) + légende.
// ---------------------------------------------------------------------------

import { isAndroid } from "../core/chrome";
import { $, esc, q } from "../core/dom";
import { call } from "../core/rpc";
import type { CompItem, CompStatus, PrEntry, SessionMeta } from "../core/types";
import { t, type Key } from "../i18n";
import { hydrateIcons, icon, type IconName } from "../ui/icons";
import { nav } from "../ui/nav";
import { dotCls, dotIcon, sessionDisplayTitle, sessionStateLabel } from "./status";
import { gemSVG } from "../crystal";
import { groupZones } from "./map-groups";
import {
  fitW,
  nest,
  rectHit,
  textW,
  trunc,
  type Box,
  type Pt,
} from "./map-svg";

const R_DAEMON = 27;
const R_SESS = 15;
/** Hauteur des chips programme (largeur calculée sur le nom). */
const CHIP_H = 30;
/** Pas radial entre deux profondeurs de sessions. */
const STEP_MIN = 96;
/** Corde minimale entre deux nœuds voisins de même profondeur. */
const PITCH_MIN = 44;

/** Icône par kind de composant (kind inconnu → tool, le plus passif). */
const KIND_ICON: Record<string, IconName> = {
  internal: "sys",
  process: "terminal",
  external: "external",
  tool: "tool",
};

/** États wire du proto (snake_case) — whitelist pour l'attribut class.
 *  `installed`/`absent` sont les états d'observation des `tool` (pas de
 *  cycle de vie). */
const COMP_STATES = new Set([
  "starting", "running", "degraded", "stopped", "failed",
  "installed", "absent",
]);
const compCls = (s?: string) => (s && COMP_STATES.has(s) ? s : "stopped");

/** États de session « en vol » → arête parente animée (flux actif). */
const ACTIVE = new Set(["working", "running", "starting"]);

const fmtUp = (s: number) =>
  s >= 3600
    ? `${Math.floor(s / 3600)}h${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}`
    : s >= 60
      ? `${Math.floor(s / 60)}m${String(Math.floor(s % 60)).padStart(2, "0")}`
      : `${Math.floor(s)}s`;

export interface MapDeps {
  /** Clé connKey de la connexion liée — "" tant que rien n'est bindé. */
  conn: () => string;
  /** Capability `components` du démon de cette conn (daemon_status). */
  componentsCapable: (conn: string) => boolean;
  /** Clic sur un nœud session → ouvrir son chat. */
  openSession: (id: string, conn: string) => void;
  /** La vue s'apprête à s'ouvrir : les autres overlays de #chat
   *  (paramètres, vue connexion) doivent se fermer — même motif que
   *  settings-view/conn-view (injecté par le bootstrap). */
  onOpening: () => void;
  /** Ouverture/fermeture effective — la sidebar y reflète son onglet
   *  « Diagramme » (sv-map), qui lance cette vue. */
  onToggle: (open: boolean) => void;
}

export class MapView {
  private deps: MapDeps = {
    conn: () => "",
    componentsCapable: () => false,
    openSession: () => {},
    onOpening: () => {},
    onToggle: () => {},
  };
  private timer: ReturnType<typeof setInterval> | null = null;
  /** Dernier jeu de données du poll — re-rendu de la carte info au tick. */
  private data = { sess: [] as SessionMeta[], prs: [] as PrEntry[], comps: [] as CompItem[] };
  /** Composant dont la carte info est ouverte ("" = refermée). */
  private infoComp = "";
  /** Signature JSON du dernier rendu — évite le rebuild si le poll
   *  n'a rien changé. */
  private lastSig = "";
  /** Idem pour la carte info — un tick qui ne change que les autres
   *  composants ne doit pas détruire le focus sur son bouton close. */
  private lastInfoSig = "";
  /** Groupes repliés (clic sur le cadre/label) — état mémoire, survit
   *  au re-rendu par poll tant que la vue est ouverte. */
  private collapsed = new Set<string>();
  /** La légende a été repliée/dépliée à la main — ne plus appliquer le
   *  défaut « repliée sur étroit » aux ouvertures suivantes. */
  private legendTouched = false;
  /** Demi-tail du graphe en unités SVG (posée par render) — viewBox
   *  recalculé par applyViewBox à chaque ouverture/resize. */
  private graphM = 0;

  bind(d: MapDeps) {
    this.deps = d;
  }

  private isOpen() {
    return !$("map-view").hidden;
  }

  private setChatInert(v: boolean) {
    for (const el of [...$("chat").children]) {
      if (el.id !== "map-view") (el as HTMLElement).inert = v;
    }
  }

  open() {
    if (this.isOpen()) return;
    this.deps.onOpening();
    const view = $("map-view");
    view.hidden = false;
    this.setChatInert(true);
    // Fond transparent → masquer le contenu du chat recouvert (le mesh
    // animé apparaît à travers la vue) — visibility conserve layout et
    // positions de scroll pour le retour à la discussion.
    $("chat").classList.add("map-open");
    view.focus({ preventScroll: true });
    nav.push("map");
    this.deps.onToggle(true);
    this.applyLegendDefault();
    this.applyViewBox(); // viewBox à l'échelle actuelle dès la 1re frame
    void this.load();
    this.timer = setInterval(() => void this.load(), 3000);
  }

  close() {
    const was = this.isOpen();
    $("map-view").hidden = true;
    $("chat").classList.remove("map-open");
    // Ne lever l'inert que si les autres overlays #chat sont aussi
    // fermés — sinon on ré-expose #input derrière conn-view/settings/
    // components (frappes invisibles, le bug exact que l'inert prévient).
    if ($("conn-view").hidden && $("settings-view").hidden && $("components-view").hidden && $("logs-view").hidden && $("plugin-view").hidden) {
      this.setChatInert(false);
    }
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    this.hideInfo();
    nav.close("map");
    if (was) this.deps.onToggle(false);
    if (!was) return;
    if (!isAndroid()) ($("input") as HTMLTextAreaElement).focus();
  }

  toggle() {
    if (this.isOpen()) this.close();
    else this.open();
  }

  /** Légende : repliée par défaut sur Android et quand la carte est
   *  trop étroite pour qu'elle ne recouvre pas le graphe (m-11/c-10) —
   *  un appui sur le chevron la déplie. */
  private applyLegendDefault() {
    const leg = $("map-legend");
    if (this.legendTouched) return;
    const narrow = isAndroid() || $("map-body").clientWidth < 950;
    leg.classList.toggle("map-leg-min", narrow);
  }

  /** viewBox selon la place disponible dans #map-body — voir render.
   *  Rejoué au resize pour que l'échelle suive la fenêtre (rotation
   *  Android, redimensionnement) sans attendre un tick de données. */
  private applyViewBox() {
    const M = this.graphM;
    if (!M) return;
    const body = $("map-body");
    const minDim = Math.min(body.clientWidth, body.clientHeight) || 2 * M;
    let D = Math.max(M, minDim / 2.4); // échelle max ≈ 1.2
    if (minDim / (2 * M) < 0.9)
      // Trop petit pour tout montrer lisiblement → zoom avant, pan.
      D = Math.min(D, Math.max(minDim / 1.8, M * 0.5));
    $("map-svg").setAttribute("viewBox", `${-D} ${-D} ${2 * D} ${2 * D}`);
  }

  // --- Données -----------------------------------------------------------

  private async load() {
    const conn = this.deps.conn();
    const [sess, prs, comps] = await Promise.all([
      call<SessionMeta[]>("list_sessions").catch(() => [] as SessionMeta[]),
      call<PrEntry[]>("pr_list").catch(() => [] as PrEntry[]),
      conn && this.deps.componentsCapable(conn)
        ? call<CompItem[]>("list_components", { conn }).catch(
            () => [] as CompItem[],
          )
        : Promise.resolve([] as CompItem[]),
    ]);
    if (!this.isOpen()) return;
    // Sentinelle `{conn, conn_error:true}` injectée par la fusion quand la
    // sonde d'une conn timeout — pas une session : à filtrer avant le tri
    // (created_at absent → localeCompare lèverait).
    const alive = sess.filter(
      (s) => !(s as { conn_error?: boolean }).conn_error,
    );
    // Tri stable → positions identiques d'un poll à l'autre (le graphe ne
    // saute pas à chaque rafraîchissement). Copie : le tableau retourné
    // par le RPC peut être partagé avec d'autres consommateurs.
    const sorted = [...alive].sort(
      (a, b) =>
        a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id),
    );
    this.data = {
      sess: conn ? sorted.filter((s) => (s.conn ?? conn) === conn) : sorted,
      prs: conn ? prs.filter((p) => !p.conn || p.conn === conn) : prs,
      comps,
    };
    // Signature : un tick sans changement ne re-rend pas — le rebuild
    // innerHTML détruirait sinon le focus clavier et le :hover à chaque
    // poll. `conn` et la capability sont inclus : ils pilotent le rendu
    // (filtre sessions, map-empty, note « aucun composant ») sans faire
    // partie des données — sinon leur changement laisserait un rendu
    // périmé tant que la data ne bouge pas.
    const sig =
      JSON.stringify(this.data) +
      "|" + conn +
      "|" + (conn ? this.deps.componentsCapable(conn) : "");
    if (sig !== this.lastSig) {
      this.lastSig = sig;
      this.render();
    }
    this.renderInfo();
  }

  // --- Rendu -------------------------------------------------------------

  private render() {
    const { sess, prs, comps } = this.data;
    const conn = this.deps.conn();
    const pos = new Map<string, Pt>([["daemon", [0, 0]]]);

    // Composants triés par nom → déterministe, et largeur de chip par nom.
    const cs = [...comps].sort((a, b) => a.name.localeCompare(b.name));
    const chipW = new Map<string, number>();
    for (const c of cs) {
      chipW.set(c.name, Math.max(58, trunc(c.name, 17).length * 7.4 + 34));
    }

    // Parent de chaque session : le composant nommé par `origin`
    // (component:<name> et composant réellement listé — un nom inconnu
    // tombe sur le fallback spawned_by/démon), la session `spawned_by`,
    // le démon sinon.
    const compNames = new Set(cs.map((c) => c.name));
    const sessIds = new Set(sess.map((s) => s.id));
    const under = new Map<string, SessionMeta[]>();
    const roots: SessionMeta[] = [];
    for (const s of sess) {
      const oc = s.origin?.startsWith("component:")
        ? s.origin.slice("component:".length)
        : "";
      const pk =
        oc && compNames.has(oc)
          ? `c:${oc}`
          : s.spawned_by && sessIds.has(s.spawned_by)
            ? `s:${s.spawned_by}`
            : "";
      if (pk) {
        const a = under.get(pk) ?? [];
        a.push(s);
        under.set(pk, a);
      } else roots.push(s);
    }

    // --- Arbre sectorisé ---------------------------------------------------
    // Chaque racine (composant ou session sans parent) reçoit un secteur
    // angulaire proportionnel à son nombre de feuilles, subdivisé
    // récursivement entre ses enfants : deux nœuds ne peuvent jamais se
    // chevaucher (secteurs disjoints), quelle que soit la topologie.
    interface TNode {
      key: string;
      leaf: number;
      kids: TNode[];
    }
    const build = (key: string, stack: Set<string>): TNode | null => {
      if (stack.has(key)) return null; // cycle spawned_by → non placé
      stack.add(key);
      const tk: TNode[] = [];
      for (const s of under.get(key) ?? []) {
        const t = build(`s:${s.id}`, stack);
        if (t) tk.push(t);
      }
      stack.delete(key);
      return {
        key,
        leaf: Math.max(1, tk.reduce((a, t) => a + t.leaf, 0)),
        kids: tk,
      };
    };
    // Les clés `c:` ne sont jamais enfants → build non nul ; la garde de
    // cycle ne peut rejeter que des sessions inaccessibles depuis les
    // racines (elles restent simplement non rendues, comme avant).
    const compTrees = cs
      .map((c) => build(`c:${c.name}`, new Set()))
      .filter((t): t is TNode => t !== null);
    const sessTrees = roots
      .map((s) => build(`s:${s.id}`, new Set()))
      .filter((t): t is TNode => t !== null);
    // Unités de slot de chaque racine : session = son nombre de feuilles ;
    // composant = max(feuilles, la place que prend sa chip sur l'anneau) —
    // un slot = PITCH_MIN px d'arc, la corde est toujours < l'arc → deux
    // racines voisines ne peuvent pas se toucher quelle que soit la
    // topologie. Les enfants subdivisent le secteur parent ∝ feuilles.
    const compU = new Map<string, number>();
    let U = sessTrees.reduce((a, t) => a + t.leaf, 0);
    for (const t of compTrees) {
      const u = Math.max(
        t.leaf,
        Math.ceil((chipW.get(t.key.slice(2))! + 16) / PITCH_MIN),
      );
      compU.set(t.key, u);
      U += u;
    }
    U = Math.max(1, U);
    const spanU = (2 * Math.PI) / U;
    // Anneau interne des programmes : chaque unité = PITCH_MIN d'arc.
    // Contrainte corde : deux chips voisines sur l'anneau ne doivent pas
    // se toucher — pour les grands secteurs la corde sature (< l'arc),
    // d'où le calcul exact par paires adjacentes plutôt que l'arc seul.
    const pairNeed = (a: TNode, b: TNode) => {
      const ang = ((compU.get(a.key)! + compU.get(b.key)!) / 2) * spanU;
      const need =
        chipW.get(a.key.slice(2))! / 2 + chipW.get(b.key.slice(2))! / 2 + 10;
      return need / (2 * Math.sin(Math.min(Math.PI / 2, ang / 2)));
    };

    // --- Ordre des racines : contiguïté par groupe ---------------------
    // Les sous-arbres sont contraints par la topologie (un enfant reste
    // dans le secteur de son parent), mais l'ordre des RACINES sur le
    // cercle est libre : les arbres portant le même groupe doivent être
    // adjacents, sinon la zone (hull des positions) s'étire entre des
    // secteurs opposés — #82 : les agents spawnés par un composant
    // (origin component:backlog-orchestrator) tombaient à l'opposé des
    // autres membres de leur groupe. Groupe porteur d'un arbre = groupe
    // majoritaire parmi ses sessions (récursif — un composant hérite du
    // groupe de ses descendants, sans membre groupé → pas de porteur).
    const sessById = new Map(sess.map((s) => [s.id, s]));
    const carrier = (t: TNode): string | undefined => {
      const cnt = new Map<string, number>();
      const walk = (n: TNode) => {
        if (n.key.startsWith("s:")) {
          const g = sessById.get(n.key.slice(2))?.group;
          if (g) cnt.set(g, (cnt.get(g) ?? 0) + 1);
        }
        for (const k of n.kids) walk(k);
      };
      walk(t);
      let best: string | undefined;
      let bn = 0;
      for (const [g, n] of cnt) {
        if (n > bn || (n === bn && g < (best ?? g))) {
          best = g;
          bn = n;
        }
      }
      return best;
    };
    // Une seule séquence de racines : le rayon diffère par arbre (chip
    // sur l'anneau RC, sessions à RC+STEP) mais l'ordre angulaire est
    // libre — intercaler permet la contiguïté composant↔sessions d'un
    // même groupe. Blocs : chaque groupe converge vers la position de
    // son premier membre dans l'ordre courant, les non-groupés gardent
    // leur place relative → sans aucun groupe, l'ordre est strictement
    // inchangé (composants triés par nom, sessions par created_at).
    const seq = [
      ...compTrees.map(
        (t): { t: TNode; u: number; comp: boolean; g?: string } => ({
          t,
          u: compU.get(t.key)!,
          comp: true,
          g: carrier(t),
        }),
      ),
      ...sessTrees.map(
        (t): { t: TNode; u: number; comp: boolean; g?: string } => ({
          t,
          u: t.leaf,
          comp: false,
          g: carrier(t),
        }),
      ),
    ];
    const firstIdx = new Map<string, number>();
    seq.forEach((e, i) => {
      if (e.g !== undefined && !firstIdx.has(e.g)) firstIdx.set(e.g, i);
    });
    const ordered = seq
      .map((e, i) => ({ e, k: e.g === undefined ? i : firstIdx.get(e.g)!, i }))
      .sort((a, b) => a.k - b.k || a.i - b.i)
      .map((x) => x.e);
    // La contrainte arc porte sur le rayon des SESSIONS (RC+STEP) — les
    // chips n'ont besoin que de pairNeed ; le −STEP évite ~96 px de rayon
    // superflu sur les gros graphes. Paires adjacentes réelles : deux
    // chips ne se contraignent que si voisines dans la séquence finale.
    let RC = Math.max(
      120,
      (U * PITCH_MIN) / (2 * Math.PI) - STEP_MIN,
    );
    for (let i = 1; i < ordered.length; i++) {
      if (ordered[i - 1].comp && ordered[i].comp)
        RC = Math.max(RC, pairNeed(ordered[i - 1].t, ordered[i].t));
    }
    // Paire de bouclage : adjacente seulement si les deux extrémités de
    // la séquence sont des chips.
    if (ordered.length > 1 && ordered[0].comp && ordered[ordered.length - 1].comp) {
      RC = Math.max(RC, pairNeed(ordered[ordered.length - 1].t, ordered[0].t));
    }
    const STEP = STEP_MIN;
    // Profondeur max en nombre de sessions (la racine composant ne compte
    // pas — ses enfants démarrent au rayon RC + STEP comme les sessions
    // racines) : borne le rayon externe.
    const tdepth = (t: TNode): number =>
      1 + Math.max(0, ...t.kids.map(tdepth));
    const dmax = Math.max(
      1,
      ...sessTrees.map(tdepth),
      ...compTrees.map((t) => tdepth(t) - 1),
    );
    const place = (t: TNode, r: number, a0: number, span: number) => {
      pos.set(t.key, [r * Math.cos(a0 + span / 2), r * Math.sin(a0 + span / 2)]);
      let cur = a0;
      for (const k of t.kids) {
        const ks = (span * k.leaf) / t.leaf;
        place(k, r + STEP, cur, ks);
        cur += ks;
      }
    };
    let cur = -Math.PI / 2;
    for (const e of ordered) {
      const s = spanU * e.u;
      place(e.t, e.comp ? RC : RC + STEP, cur, s);
      cur += s;
    }

    // Demi-tail du graphe en unités SVG : portée max des nœuds + marge
    // pour les libellés sous les nœuds, les hulls de groupe et les
    // bombés d'arêtes. Les libellés décalés sont CONTRAINTS dans cette
    // borne (placement des sessions + glissement des libellés de
    // groupe) — le viewBox contient donc tout ce qui est affiché.
    const bound = RC + dmax * STEP + R_SESS + 58;

    // --- Zones de groupe (champ `group` des sessions) ----------------
    // Cadres + libellés + chips de repli — voir map-groups.ts. Les
    // obstacles de placement (nœuds, chips, libellés de groupes)
    // sont remplis en passant : le placement des libellés de sessions
    // ci-dessous les consomme.
    const obstacles: Box[] = [];
    // Démon + chips programmes = obstacles (les nœuds sessions sont
    // ajoutés par groupZones, qui connaît les groupes repliés).
    obstacles.push({
      x: -R_DAEMON - 8,
      y: -R_DAEMON - 8,
      w: 2 * (R_DAEMON + 8),
      h: 2 * (R_DAEMON + 8),
    });
    for (const c of cs) {
      const cp = pos.get(`c:${c.name}`)!;
      const w = chipW.get(c.name)!;
      obstacles.push({
        x: cp[0] - w / 2 - 6,
        y: cp[1] - CHIP_H / 2 - 6,
        w: w + 12,
        h: CHIP_H + 12,
      });
    }
    const {
      groups,
      top,
      grpChips,
      hiddenIds,
      grpChipPos,
      sessGrp,
    } = groupZones({
      sess,
      pos,
      collapsed: this.collapsed,
      chipH: CHIP_H,
      sessR: R_SESS,
      bound,
      obstacles,
    });

    // --- Arêtes ---
    // daemon→programme : « supervises » (kind process, cycle de vie géré)
    // ou « observes » (internal/external/tool — connu, pas de process).
    const edges: string[] = [];
    for (const c of cs) {
      const [x, y] = pos.get(`c:${c.name}`)!;
      const st = compCls(c.status?.state);
      const k = c.kind in KIND_ICON ? c.kind : "tool";
      const manage = c.kind === "process";
      edges.push(
        `<line class="e e-dc ${manage ? "e-manage" : "e-know"} k-${k} st-${st}` +
          `${st === "running" ? " flow" : ""}" ` +
          `x1="0" y1="0" x2="${x.toFixed(1)}" y2="${y.toFixed(1)}">` +
          `<title>${esc(manage ? t("map_leg_manage") : `${c.kind} · ${t("map_leg_know")}`)}</title></line>`,
      );
    }
    // parent→session : arête « spawned » courbe, couleur = état de
    // l'enfant, flux animé si la session travaille.
    const sessEdge = (s: SessionMeta, pk: string, i: number) => {
      const pp = pos.get(pk);
      const sp = pos.get(`s:${s.id}`);
      // Chaîne spawned_by cyclique (donnée démon) : les nœuds du cycle
      // n'ont pas de position — ni arête ni nœud pour eux.
      if (!pp || !sp) return;
      if (hiddenIds.has(s.id)) return; // membre d'un groupe replié
      let [px, py] = pp;
      // Parent masqué (groupe replié) : l'arête part de la chip du
      // groupe — sinon elle pointerait vers un point vide du graphe.
      if (pk.startsWith("s:") && hiddenIds.has(pk.slice(2))) {
        const c = grpChipPos.get(sessGrp.get(pk.slice(2)) ?? "");
        if (c) [px, py] = c;
      }
      const [x, y] = sp;
      // Arc quadratique : contrôle = milieu + normale, signe alterné par
      // index → les fratries s'écartent au lieu de se superposer.
      const dx = x - px;
      const dy = y - py;
      const len = Math.hypot(dx, dy) || 1;
      const sgn = i % 2 ? 1 : -1;
      const cx = (px + x) / 2 + (-dy / len) * len * 0.14 * sgn;
      const cy = (py + y) / 2 + (dx / len) * len * 0.14 * sgn;
      const st = dotCls(s.state, s.last_error);
      edges.push(
        `<path class="e e-s st-${st}${ACTIVE.has(s.state) ? " flow" : ""}" ` +
          `d="M ${px.toFixed(1)} ${py.toFixed(1)} Q ${cx.toFixed(1)} ${cy.toFixed(1)} ${x.toFixed(1)} ${y.toFixed(1)}">` +
          `<title>${esc(t("map_leg_spawn"))}</title></path>`,
      );
    };
    for (const [pk, kids] of under) kids.forEach((s, i) => sessEdge(s, pk, i));
    roots.forEach((s, i) => sessEdge(s, "daemon", i));

    // --- Nœuds ---
    const nodes: string[] = [];
    nodes.push(
      `<g class="n n-daemon"><title>agentcontrol-daemon</title>` +
        `<circle class="nc" r="${R_DAEMON}"/>` +
        nest(gemSVG("agent"), -16, -16, 32) +
        `<text class="nl" y="${R_DAEMON + 16}">${esc(t("map_daemon"))}</text></g>`,
    );
    // Programme = chip rectangulaire (icône kind + nom dans la chip,
    // pastille d'état en coin) — visuellement distinct des agents.
    for (const c of cs) {
      const [x, y] = pos.get(`c:${c.name}`)!;
      const st = compCls(c.status?.state);
      const k = c.kind in KIND_ICON ? c.kind : "tool";
      const w = chipW.get(c.name)!;
      const label = trunc(c.name, 17);
      // État localisé (comp_st_*) plutôt que la valeur brute du
      // proto — info-bulle identique au panneau Composants. Un état
      // absent ou inconnu (compCls replie sur « stopped » pour la
      // classe) n'est PAS traduit comme un état réel : on montre la
      // valeur brute, ou « ? » si le démon n'en fournit pas.
      const rawSt = c.status?.state;
      const stLabel =
        rawSt && COMP_STATES.has(rawSt)
          ? t(`comp_st_${rawSt}` as Key)
          : (rawSt ?? "?");
      const tip = [
        c.name,
        `${c.kind} · ${stLabel}`,
        c.status?.version ?? "",
        c.status?.version_outdated
          ? `⚠ ${t("comp_outdated", { v: c.status.version_min ?? "?" })}`
          : "",
        c.status?.uptime_s ? `${t("map_uptime")} ${fmtUp(c.status.uptime_s)}` : "",
        c.description ?? "",
      ]
        .filter(Boolean)
        .join("\n");
      nodes.push(
        `<g class="n n-comp st-${st}" transform="translate(${x.toFixed(1)} ${y.toFixed(1)})" ` +
          `data-comp="${q(c.name)}" role="button" tabindex="0">` +
          `<title>${esc(tip)}</title>` +
          `<rect class="nc" x="${(-w / 2).toFixed(1)}" y="${-CHIP_H / 2}" ` +
          `width="${w.toFixed(1)}" height="${CHIP_H}" rx="9"/>` +
          nest(icon(KIND_ICON[k]), -w / 2 + 7, -8, 16) +
          `<text class="nt" x="${(-w / 2 + 28).toFixed(1)}" y="4.5">${esc(label)}</text>` +
          `<circle class="nd" cx="${(w / 2 - 2).toFixed(1)}" cy="${-CHIP_H / 2}" r="4.5"/></g>`,
      );
    }
    const prOf = new Map<string, number>();
    for (const p of prs)
      // Une PR merged/closed ne badge plus la session sur la map —
      // même filtre que l'onglet Repos.
      if (p.session && p.pr && p.status !== "merged" && p.status !== "closed")
        prOf.set(p.session, p.pr);

    // --- Placement des libellés de sessions -------------------------
    // Sous un graphe dense les libellés (2 lignes sous le nœud)
    // chevauchaient nœuds et entre eux (M-6/m-10) : on mesure le texte
    // réel et on glisse chaque libellé vers la première position libre
    // — sous le nœud, puis décalages latéraux, puis au-dessus — avec
    // un leader quand il quitte sa place nominale. Ordre déterministe
    // = ordre de rendu des sessions.
    const LABEL_H = 30; // titre 12px + sous-titre 10px + interligne
    const LABEL_CY = R_SESS + 16; // centre de la boîte sous le nœud
    // Candidats = centre de la boîte relatif au nœud, triés par
    // distance à la place nominale (sous le nœud).
    const CAND = [0, 40, -40, 80, -80, 120, -120, 160, -160, 200, -200]
      .flatMap((dx) => [LABEL_CY, -R_SESS - 17].map((dy) => ({ dx, dy })))
      .sort(
        (a, b) =>
          Math.hypot(a.dx, a.dy - LABEL_CY) - Math.hypot(b.dx, b.dy - LABEL_CY),
      );
    interface Placed {
      dx: number;
      dy: number;
      w: number;
      h: number;
    }
    // La boîte doit rester dans `PB` — borne de placement élargie :
    // le viewBox (`ext` ci-dessous) s'adapte ensuite aux libellés
    // réellement posés, donc un libellé peut déborder de `bound`
    // (portée des nœuds) sans jamais être rogné. Sans cette marge,
    // un nœud de bord n'avait aucune position libre et le repli
    // chevauchait son voisin.
    const PB = bound + 160;
    const B = PB - 6;
    const inside = (b: Box) =>
      Math.abs(b.x) <= B &&
      Math.abs(b.x + b.w) <= B &&
      Math.abs(b.y) <= B &&
      Math.abs(b.y + b.h) <= B;
    const placed = new Map<string, Placed>();
    // Étendue réelle du graphe : `bound` couvre nœuds/hulls/arêtes ;
    // les libellés décalés peuvent aller jusqu'à PB — le viewBox
    // prend le max pour ne rogner aucun libellé.
    let ext = bound;
    for (const s of sess) {
      const sp = pos.get(`s:${s.id}`);
      if (!sp || hiddenIds.has(s.id)) continue;
      const pr = prOf.get(s.id);
      const title = fitW(sessionDisplayTitle(s), 12, 180);
      const sub = fitW(s.agent, 10, 150);
      const w =
        Math.max(
          textW(title, 12) + (pr ? textW(`#${pr}`, 10) + 6 : 0),
          textW(sub, 10),
        ) + 10;
      let pick = { dx: 0, dy: LABEL_CY };
      for (const c of CAND) {
        const b: Box = {
          x: sp[0] + c.dx - w / 2,
          y: sp[1] + c.dy - LABEL_H / 2,
          w,
          h: LABEL_H,
        };
        if (inside(b) && !rectHit(obstacles, b, 4, s.id)) {
          pick = c;
          break;
        }
      }
      const lb = {
        x: sp[0] + pick.dx - w / 2,
        y: sp[1] + pick.dy - LABEL_H / 2,
        w,
        h: LABEL_H,
      };
      ext = Math.max(
        ext,
        Math.abs(lb.x),
        Math.abs(lb.x + lb.w),
        Math.abs(lb.y),
        Math.abs(lb.y + lb.h),
      );
      placed.set(s.id, { ...pick, w, h: LABEL_H });
      obstacles.push({
        x: sp[0] + pick.dx - w / 2,
        y: sp[1] + pick.dy - LABEL_H / 2,
        w,
        h: LABEL_H,
        owner: s.id,
      });
    }
    // Agent = cercle (icône d'état), titre sous le nœud + nom de l'agent
    // en sous-titre + badge PR éventuel. Le libellé est rendu dans un
    // <g> décalé (placement ci-dessus) ; un leader relie le nœud à la
    // boîte quand elle n'est plus sous lui.
    for (const s of sess) {
      const sp = pos.get(`s:${s.id}`);
      if (!sp || hiddenIds.has(s.id)) continue; // cycle / groupe replié
      const [x, y] = sp;
      const st = dotCls(s.state, s.last_error);
      const pr = prOf.get(s.id);
      const pl = placed.get(s.id)!;
      const title = fitW(sessionDisplayTitle(s), 12, 180);
      const sub = fitW(s.agent, 10, 150);
      // Leader : du bord du cercle au bord de la boîte de libellé.
      let lead = "";
      if (pl.dx !== 0 || pl.dy !== LABEL_CY) {
        const dl = Math.hypot(pl.dx, pl.dy) || 1;
        const ux = pl.dx / dl;
        const uy = pl.dy / dl;
        const tBox = Math.min(
          Math.abs(ux) > 1e-6 ? pl.w / 2 / Math.abs(ux) : Infinity,
          Math.abs(uy) > 1e-6 ? pl.h / 2 / Math.abs(uy) : Infinity,
        );
        lead =
          `<line class="nl-lead" x1="${(ux * (R_SESS + 3)).toFixed(1)}" ` +
          `y1="${(uy * (R_SESS + 3)).toFixed(1)}" ` +
          `x2="${(pl.dx - ux * tBox).toFixed(1)}" ` +
          `y2="${(pl.dy - uy * tBox).toFixed(1)}"/>`;
      }
      nodes.push(
        `<g class="n n-sess st-${st}" transform="translate(${x.toFixed(1)} ${y.toFixed(1)})" ` +
          `data-session="${q(s.id)}" role="button" tabindex="0">` +
          `<title>${esc(`${sessionDisplayTitle(s)}\n${sessionStateLabel(s.state, s.last_error)} · ${s.agent}${s.origin ? `\n${t("via")} ${s.origin}` : ""}`)}</title>` +
          `<circle class="nc" r="${R_SESS}"/>` +
          nest(dotIcon(s.state, s.last_error), -10, -10, 20) +
          lead +
          `<g class="nlbl" transform="translate(${pl.dx.toFixed(1)} ` +
            `${(pl.dy - LABEL_CY).toFixed(1)})">` +
            `<text class="nl" y="${R_SESS + 14}">${esc(title)}` +
            (pr ? ` <tspan class="npr">#${pr}</tspan>` : "") +
            `</text>` +
            `<text class="nl nl-sub" y="${R_SESS + 26}">${esc(sub)}</text></g></g>`,
      );
    }
    nodes.push(...grpChips);

    // viewBox : ni trop zoomé sur grand écran (nœuds et légende
    // prennent des tailles démesurées — c-10), ni trop petit sur écran
    // étroit (libellés ~7 px — m-44) : sous le seuil de lisibilité on
    // croppe et la vue reste pannable/zoomable (map-gestures). Le
    // calcul vit dans applyViewBox — rejoué au resize (observer dans
    // init) sans attendre un changement de données. `ext` = max(bound,
    // libellés décalés) : le viewBox couvre tout ce qui est affiché.
    this.graphM = Math.max(220, Math.ceil(ext));
    this.applyViewBox();
    const svg = $("map-svg");
    svg.innerHTML =
      `<g class="map-groups">${groups.join("")}</g>` +
      `<g class="edges">${edges.join("")}</g>` +
      `<g class="nodes">${nodes.join("")}</g>` +
      `<g class="map-top">${top.join("")}</g>` +
      (conn
        ? ""
        : `<text class="map-empty" x="0" y="${R_DAEMON + 44}">${esc(t("map_empty"))}</text>`);
    $("map-stats").textContent = t("map_stats", {
      comps: String(comps.length),
      sess: String(sess.length),
    });
    // Composants absents : l'expliciter dans la légende plutôt qu'un
    // anneau silencieusement vide — rien de configuré, ou démon trop
    // ancien pour les ReqKind Component* (gate capability). Sans
    // connexion, map-empty porte déjà le message.
    const nc = $("map-nocomps");
    nc.hidden = !conn || comps.length > 0;
    if (!nc.hidden) {
      nc.textContent = t(
        this.deps.componentsCapable(conn) ? "map_nocomps" : "map_nocomps_old",
      );
    }
  }

  // --- Interactions ------------------------------------------------------

  private activate(g: Element) {
    const sid = g.getAttribute("data-session");
    if (sid) {
      this.deps.openSession(sid, this.deps.conn());
      this.close();
      return;
    }
    const cn = g.getAttribute("data-comp");
    if (cn) {
      this.infoComp = this.infoComp === cn ? "" : cn;
      this.renderInfo();
      return;
    }
    const gn = g.getAttribute("data-group");
    if (gn) {
      if (this.collapsed.has(gn)) this.collapsed.delete(gn);
      else this.collapsed.add(gn);
      // Le rebuild innerHTML détruit l'élément focalisé — capturer puis
      // refocaliser sa nouvelle incarnation (navigation clavier).
      const hadFocus =
        document.activeElement === g || g.contains(document.activeElement);
      this.render();
      if (hadFocus)
        $("map-svg")
          .querySelector<SVGGElement>(`[data-group="${CSS.escape(gn)}"]`)
          ?.focus();
    }
  }

  private hideInfo() {
    this.infoComp = "";
    this.lastInfoSig = "";
    $("map-info").hidden = true;
  }

  /** Carte d'info du composant sélectionné (interim du panneau §2.6 —
   *  la gestion start/stop viendra avec la vue dédiée). Re-rendue à
   *  chaque poll pour suivre l'état en direct. */
  private renderInfo() {
    const el = $("map-info");
    const c = this.data.comps.find((x) => x.name === this.infoComp);
    if (!c) {
      this.infoComp = "";
      this.lastInfoSig = "";
      el.hidden = true;
      return;
    }
    const sig = this.infoComp + JSON.stringify(c);
    if (sig === this.lastInfoSig) return;
    this.lastInfoSig = sig;
    const st: Partial<CompStatus> = c.status ?? {};
    const row = (k: string, v?: string | number) =>
      v === undefined || v === ""
        ? ""
        : `<div class="mi-row"><span>${esc(k)}</span><b>${esc(String(v))}</b></div>`;
    el.innerHTML =
      `<header><b>${esc(c.name)}</b><span class="badge">${esc(c.kind)}</span>` +
      `<button id="mi-x" data-icon="close" title="${q(esc(t("close")))}"></button></header>` +
      (c.description ? `<p class="mi-desc">${esc(c.description)}</p>` : "") +
      `<div class="mi-rows">` +
      row(t("map_state"), st.state) +
      row(t("map_version"), st.version) +
      row(t("map_health"), st.health) +
      row("PID", st.pid) +
      row(t("map_uptime"), st.uptime_s ? fmtUp(st.uptime_s) : undefined) +
      row(t("map_restarts"), st.restarts) +
      row(t("map_last_exit"), st.last_exit) +
      row(
        t("map_autostart"),
        c.autostart === undefined ? undefined : c.autostart ? "✓" : "—",
      ) +
      row(t("map_source"), c.source) +
      `</div>`;
    el.hidden = false;
    hydrateIcons(el);
    ($("mi-x") as HTMLButtonElement).onclick = () => this.hideInfo();
  }

  init() {
    $("tb-map").onclick = () => this.toggle();
    // Entrée labellée du sélecteur de vues — l'endroit où l'on cherche
    // les vues (barre basse mobile : le diagramme s'ouvre par-dessus).
    $("sv-map").onclick = () => {
      this.toggle();
    };
    $("map-close").onclick = () => this.close();
    $("map-leg-toggle").onclick = () => {
      this.legendTouched = true;
      $("map-legend").classList.toggle("map-leg-min");
    };
    // Délégation : les nœuds sont réécrits à chaque poll — un handler par
    // nœud mourrait avec le DOM précédent.
    $("map-svg").addEventListener("click", (e) => {
      const g = (e.target as Element).closest?.(
        "[data-session],[data-comp],[data-group]",
      );
      if (g) this.activate(g);
      else this.hideInfo();
    });
    $("map-view").addEventListener("keydown", (e) => {
      if (e.key !== "Enter") return;
      const g = (e.target as Element).closest?.(
        "[data-session],[data-comp],[data-group]",
      );
      if (g) this.activate(g);
    });
    // Même garde que settings : Échap ferme la vue sauf si un dialogue
    // modal est ouvert par-dessus.
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && this.isOpen() && !document.querySelector("dialog[open]"))
        this.close();
    });
    // viewBox et repli de la légende dépendent de la taille de
    // #map-body : redimensionnement/rotation → recalcul (le poll de
    // données ne les recalcule pas, sa signature est inchangée).
    let rz = 0;
    new ResizeObserver(() => {
      window.clearTimeout(rz);
      rz = window.setTimeout(() => {
        if (this.isOpen()) {
          this.applyViewBox();
          this.applyLegendDefault();
        }
      }, 120);
    }).observe($("map-body"));
  }
}
