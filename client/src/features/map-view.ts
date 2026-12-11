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
// formes ne peuvent pas se chevaucher (secteurs disjoints ; les labels
// texte sous les nœuds peuvent encore se chevaucher sur les arbres très
// denses). Le rayon code la profondeur : démon au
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

/** Niche un <svg> complet (icon()/gemSVG()) dans le SVG du diagramme. */
const nest = (svg: string, x: number, y: number, s: number) =>
  svg.replace("<svg ", `<svg x="${x}" y="${y}" width="${s}" height="${s}" `);

const trunc = (s: string, n: number) =>
  s.length > n ? `${s.slice(0, n - 1)}…` : s;

// Mesure texte réelle (canvas 2d, fonte = stack --sans) pour le
// placement des libellés de sessions — les largeurs en dur
// sous-estimaient les titres longs et causaient les chevauchements.
let measCtx: CanvasRenderingContext2D | null = null;
const textW = (txt: string, px: number) => {
  measCtx ??= document.createElement("canvas").getContext("2d");
  measCtx!.font = `${px}px Instrument, system-ui, sans-serif`;
  return measCtx!.measureText(txt).width;
};
/** Tronque à la largeur max (px) au lieu d'un nombre de caractères —
    un libellé long occupe la place réellement disponible, pas plus. */
const fitW = (txt: string, px: number, maxW: number) => {
  if (textW(txt, px) <= maxW) return txt;
  let t2 = txt;
  while (t2.length > 1 && textW(`${t2}…`, px) > maxW) t2 = t2.slice(0, -1);
  return `${t2}…`;
};

const fmtUp = (s: number) =>
  s >= 3600
    ? `${Math.floor(s / 3600)}h${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}`
    : s >= 60
      ? `${Math.floor(s / 60)}m${String(Math.floor(s % 60)).padStart(2, "0")}`
      : `${Math.floor(s)}s`;

type Pt = [number, number];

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

    // --- Zones de groupe (champ `group` des sessions) ----------------
    // Cadre labellé = hull convexe paddé autour des membres placés :
    // les racines portant le même groupe sont adjacentes (ordre ci-
    // dessus) → la zone reste compacte ; un groupe couvrant plusieurs
    // arbres les englobe où qu'ils tombent. Sessions sans groupe : pas
    // de cadre (zone à part par exclusion). Clic sur le cadre ou le
    // label → repli en chip « nom · N » (les nœuds et arêtes des
    // membres sont masqués, l'espace angulaire reste réservé → pas de
    // saut de layout au repli).
    const GRP_PAD = 34; // R_SESS + label en dessous du nœud
    const byGrp = new Map<string, Pt[]>();
    const sessGrp = new Map<string, string>(); // session id → groupe
    for (const s of sess) {
      if (!s.group) continue;
      const sp = pos.get(`s:${s.id}`);
      if (!sp) continue;
      sessGrp.set(s.id, s.group);
      const a = byGrp.get(s.group) ?? [];
      a.push(sp);
      byGrp.set(s.group, a);
    }
    const centroid = (pts: Pt[]): Pt => {
      let x = 0;
      let y = 0;
      for (const p of pts) {
        x += p[0];
        y += p[1];
      }
      return [x / pts.length, y / pts.length];
    };
    // Monotone chain — hull convexe des positions (≥3 points).
    const hull = (pts: Pt[]): Pt[] => {
      const p = [...pts].sort((a, b) => a[0] - b[0] || a[1] - b[1]);
      const cross = (o: Pt, a: Pt, b: Pt) =>
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
      const scan = (arr: Pt[]): Pt[] => {
        const h: Pt[] = [];
        for (const pt of arr) {
          while (
            h.length >= 2 &&
            cross(h[h.length - 2], h[h.length - 1], pt) <= 0
          )
            h.pop();
          h.push(pt);
        }
        return h;
      };
      const lo = scan(p);
      const hi = scan([...p].reverse());
      lo.pop();
      hi.pop();
      return [...lo, ...hi];
    };
    // Padding approché : chaque sommet est repoussé radialement depuis
    // le centroïde — suffisant pour un cadre visuel (pas un offset).
    const padded = (h: Pt[], c: Pt, pad: number): Pt[] =>
      h.map(([x, y]) => {
        const dx = x - c[0];
        const dy = y - c[1];
        const d = Math.hypot(dx, dy) || 1;
        return [x + (dx / d) * pad, y + (dy / d) * pad];
      });
    const groups: string[] = [];
    // Libellés de groupes rendus dans la couche `map-top` — au-dessus
    // des nœuds et des arêtes (sinon les chips de sessions les
    // masquaient, M-6/m-10). Chaque libellé garde son `data-group`
    // pour le clic de repli.
    const top: string[] = [];
    // Chips des groupes repliés — rendues dans la couche `nodes` (au-
    // dessus des nœuds, contrairement aux cadres qui restent dessous).
    const grpChips: string[] = [];
    const hiddenIds = new Set<string>();
    // Membres des groupes repliés — pré-calculé : leurs nœuds ne sont
    // pas des obstacles (masqués) et leurs sessions ne sont pas rendues.
    for (const s of sess)
      if (s.group && this.collapsed.has(s.group)) hiddenIds.add(s.id);
    // Position de la chip de chaque groupe replié — les arêtes « spawned »
    // vers un parent masqué en partent (au lieu du point fantôme).
    const grpChipPos = new Map<string, Pt>();
    // Boîtes (unités SVG) des obstacles au placement des libellés :
    // nœuds, chips, libellés de groupe et libellés déjà posés.
    interface Box {
      x: number;
      y: number;
      w: number;
      h: number;
      owner?: string;
    }
    const obstacles: Box[] = [];
    const rectHit = (b: Box, pad: number, owner?: string) =>
      obstacles.some(
        (o) =>
          o.owner !== owner &&
          b.x - pad < o.x + o.w &&
          b.x + b.w + pad > o.x &&
          b.y - pad < o.y + o.h &&
          b.y + b.h + pad > o.y,
      );
    // Nœuds (démon, programmes, sessions) = obstacles posés AVANT les
    // libellés de groupe : un libellé de groupe glissé hors de son
    // cadre ne doit pas recouvrir un nœud voisin, et réciproquement.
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
    for (const s of sess) {
      const sp = pos.get(`s:${s.id}`);
      if (!sp || hiddenIds.has(s.id)) continue;
      obstacles.push({
        x: sp[0] - R_SESS - 6,
        y: sp[1] - R_SESS - 6,
        w: 2 * (R_SESS + 6),
        h: 2 * (R_SESS + 6),
        owner: s.id,
      });
    }
    // Cadre capsule commun : 2 membres, ou hull dégénéré (≥3 membres
    // colinéaires — chaîne spawned_by linéaire = même angle, rayons
    // croissants → hull réduit à ses 2 extrémités).
    const capsule = (x1: number, y1: number, x2: number, y2: number) =>
      `<line class="grp-caps" x1="${x1.toFixed(1)}" y1="${y1.toFixed(1)}" ` +
      `x2="${x2.toFixed(1)}" y2="${y2.toFixed(1)}" stroke-width="${2 * GRP_PAD}"/>`;
    const grpLabel = (
      g: string,
      lx: number,
      ly: number,
      lbl: string,
      tip: string,
    ) => {
      const w = Math.min(240, textW(lbl, 11) + 10);
      // Glissement horizontal le long du haut du cadre si le libellé
      // déborde sur un nœud voisin (le texte est plus large que le
      // cadre pour les petits groupes).
      for (const dx of [0, 30, -30, 60, -60, 90, -90, 120, -120]) {
        const b: Box = { x: lx + dx - w / 2 - 2, y: ly - 13, w: w + 4, h: 17 };
        if (rectHit(b, 3)) continue;
        lx += dx;
        break;
      }
      obstacles.push({
        x: lx - w / 2 - 2,
        y: ly - 13,
        w: w + 4,
        h: 17,
      });
      top.push(
        `<g class="grp-lbl" data-group="${q(esc(g))}">` +
          `<title>${esc(tip)}</title>` +
          `<text class="grp-label" x="${lx.toFixed(1)}" y="${ly.toFixed(1)}">${lbl}</text></g>`,
      );
    };
    for (const [g, pts] of [...byGrp].sort((a, b) =>
      a[0].localeCompare(b[0]),
    )) {
      const [cx, cy] = centroid(pts);
      if (this.collapsed.has(g)) {
        for (const s of sess)
          if (s.group === g) hiddenIds.add(s.id);
        grpChipPos.set(g, [cx, cy]);
        const w = Math.max(86, trunc(g, 16).length * 7.2 + 66);
        obstacles.push({
          x: cx - w / 2 - 5,
          y: cy - CHIP_H / 2 - 5,
          w: w + 10,
          h: CHIP_H + 10,
        });
        grpChips.push(
          `<g class="n n-grp" transform="translate(${cx.toFixed(1)} ${cy.toFixed(1)})" ` +
            `data-group="${q(esc(g))}" role="button" tabindex="0">` +
            `<title>${esc(pts.length === 1 ? t("map_grp_expand_1") : t("map_grp_expand", { n: String(pts.length) }))}</title>` +
            `<rect class="nc" x="${(-w / 2).toFixed(1)}" y="${-CHIP_H / 2}" ` +
            `width="${w.toFixed(1)}" height="${CHIP_H}" rx="9"/>` +
            nest(icon("folder"), -w / 2 + 7, -8, 16) +
            `<text class="nt" x="${(-w / 2 + 28).toFixed(1)}" y="4.5">` +
            `${esc(trunc(g, 16))} · ${pts.length}</text></g>`,
        );
        continue;
      }
      const lbl = esc(trunc(g, 20));
      const tip = t("map_grp_collapse");
      const head = `<g class="grp" data-group="${q(esc(g))}" role="button" tabindex="0">` +
        `<title>${esc(tip)}</title>`;
      if (pts.length === 1) {
        // Membre unique : cadre circulaire autour du nœud.
        const [x, y] = pts[0];
        groups.push(
          `${head}<circle class="grp-hull" cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="${GRP_PAD}"/></g>`,
        );
        grpLabel(g, x, y - GRP_PAD - 7, lbl, tip);
      } else {
        const h = padded(hull(pts), [cx, cy], GRP_PAD);
        if (h.length < 3) {
          const [[x1, y1], [x2, y2]] = h;
          // Tous les membres confondus → ligne nulle = rien de rendu :
          // fallback cercle, même gabarit que le membre unique.
          if (x1 === x2 && y1 === y2)
            groups.push(
              `${head}<circle class="grp-hull" cx="${x1.toFixed(1)}" cy="${y1.toFixed(1)}" ` +
                `r="${GRP_PAD}"/></g>`,
            );
          else groups.push(`${head}${capsule(x1, y1, x2, y2)}</g>`);
          grpLabel(
            g,
            (x1 + x2) / 2,
            Math.min(y1, y2) - GRP_PAD - 7,
            lbl,
            tip,
          );
        } else {
          // Cadre ovoïde : ellipse orientée sur l'axe principal de la
          // covariance 2×2 des positions (direction propre de λmax —
          // atan2(0,0)=0 → cas isotrope : axe arbitraire). Demi-axes =
          // étendue projetée + GRP_PAD, puis scale uniforme jusqu'à
          // containment de tous les membres (un fit naïf peut exclure
          // un point excentrique).
          let sxx = 0;
          let sxy = 0;
          let syy = 0;
          for (const [x, y] of pts) {
            const dx = x - cx;
            const dy = y - cy;
            sxx += dx * dx;
            sxy += dx * dy;
            syy += dy * dy;
          }
          const tr = (sxx + syy) / 2;
          const rt = Math.sqrt(Math.max(0, tr * tr - (sxx * syy - sxy * sxy)));
          const th = Math.atan2(tr + rt - sxx, sxy);
          const ca = Math.cos(th);
          const sa = Math.sin(th);
          const prj: Pt[] = pts.map(([x, y]) => {
            const dx = x - cx;
            const dy = y - cy;
            return [dx * ca + dy * sa, -dx * sa + dy * ca];
          });
          let ea = GRP_PAD;
          let eb = GRP_PAD;
          for (const [u, v] of prj) {
            ea = Math.max(ea, Math.abs(u) + GRP_PAD);
            eb = Math.max(eb, Math.abs(v) + GRP_PAD);
          }
          let k = 0;
          for (const [u, v] of prj)
            k = Math.max(k, (u * u) / (ea * ea) + (v * v) / (eb * eb));
          if (k > 1) {
            const f = Math.sqrt(k) + 1e-3;
            ea *= f;
            eb *= f;
          }
          // Label en haut de la bounding box de l'ellipse orientée :
          // demi-hauteur = √((a·sinθ)² + (b·cosθ)²).
          const hb = Math.hypot(ea * sa, eb * ca);
          const deg = (th * 180) / Math.PI;
          groups.push(
            `${head}<ellipse class="grp-hull" cx="${cx.toFixed(1)}" ` +
              `cy="${cy.toFixed(1)}" rx="${ea.toFixed(1)}" ry="${eb.toFixed(1)}" ` +
              `transform="rotate(${deg.toFixed(1)} ${cx.toFixed(1)} ${cy.toFixed(1)})"/></g>`,
          );
          grpLabel(g, cx, cy - hb - 7, lbl, tip);
        }
      }
    }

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
    const CAND = [0, 40, -40, 80, -80, 120, -120]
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
    const placed = new Map<string, Placed>();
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
        if (!rectHit(b, 4, s.id)) {
          pick = c;
          break;
        }
      }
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
          `<title>${esc(`${sessionDisplayTitle(s)}\n${sessionStateLabel(s.state)} · ${s.agent}${s.origin ? `\n${t("via")} ${s.origin}` : ""}`)}</title>` +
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
    // croppe et la vue reste pannable/zoomable (map-gestures).
    const M = Math.ceil(Math.max(RC + dmax * STEP + R_SESS + 58, 220));
    const body = $("map-body");
    const minDim = Math.min(body.clientWidth, body.clientHeight) || 2 * M;
    let D = Math.max(M, minDim / 2.4); // échelle max ≈ 1.2
    if (minDim / (2 * M) < 0.9)
      // Trop petit pour tout montrer lisiblement → zoom avant, pan.
      D = Math.min(D, Math.max(minDim / 1.8, M * 0.5));
    const svg = $("map-svg");
    svg.setAttribute("viewBox", `${-D} ${-D} ${2 * D} ${2 * D}`);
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
  }
}
