// ---------------------------------------------------------------------------
// Groupes nommés par connexion : persistés côté client (les sessions portent
// leur groupe dans meta.json ; le store conserve aussi les groupes VIDES).
// Un groupe est un CHEMIN "a/b/c" : les sous-groupes vivent dans le nom —
// le démon n'a pas besoin de connaître la hiérarchie (set_session_group
// prend la chaîne telle quelle). Les anciens groupes sans "/" restent des
// groupes racine : rétrocompatible.
// ---------------------------------------------------------------------------

import { $, showErr } from "../core/dom";
import { call } from "../core/rpc";
import { app } from "../core/state";
import type { SessionMeta } from "../core/types";
import { t } from "../i18n";
import { sessionStateLabel } from "./status";

const GKEY = (c: string) => `ac-groups:${c}`;

/** Profondeur max d'un chemin — garde-fou contre une saisie/libellé de
 *  méta pathologique (rendu récursif + poids visuel). Au-delà, les
 *  segments excédentaires sont tronqués à la normalisation. */
const GRP_MAX_DEPTH = 8;

/** Normalise un chemin de groupe : trim les segments, supprime les segments
 *  vides ("a//b" → "a/b", "/a/" → "a"), borne la profondeur. "" = pas de
 *  groupe. */
export const grpNorm = (p: string): string =>
  p.split("/").map((s) => s.trim()).filter(Boolean).slice(0, GRP_MAX_DEPTH).join("/");

/** Dernier segment du chemin ("a/b" → "b"). */
export const grpLeaf = (p: string): string => p.slice(p.lastIndexOf("/") + 1);

/** Chemin parent ("a/b" → "a", "a" → ""). */
export const grpParent = (p: string): string =>
  p.includes("/") ? p.slice(0, p.lastIndexOf("/")) : "";

/** Tous les préfixes ancêtres, racine d'abord ("a/b/c" → ["a", "a/b"]). */
export const grpAncestors = (p: string): string[] => {
  const out: string[] = [];
  let acc = "";
  for (const seg of p.split("/")) {
    acc = acc ? `${acc}/${seg}` : seg;
    out.push(acc);
  }
  return out.slice(0, -1);
};

/** p est-il dans le sous-arbre de root (root inclus) ? */
export const inSubtree = (p: string, root: string): boolean =>
  p === root || p.startsWith(root + "/");

/** Assignation optimiste en vol : la valeur locale est déjà posée,
 *  `promise` porte le RPC `set_session_group`, `before` est le
 *  snapshot du store pour le rollback (undoAssign). */
interface AssignOp {
  s: SessionMeta;
  g: string | undefined;
  prev: string | undefined;
  conn: string;
  before: Set<string>;
  promise: Promise<unknown>;
}

export class GroupStore {
  /** Rafraîchit la sidebar après une mutation (injecté — évite la dépendance
   *  circulaire groups ↔ sidebar). */
  refresh: () => void = () => {};
  /** Suppression d'une session du sous-arbre — injectée par la sidebar
   *  (tombstones pendingDel, markGone, RPC delete_session) : même
   *  pattern que refresh, la dissolution destructive reste ici. */
  deleteSession: (s: SessionMeta) => Promise<void> = (s) =>
    call("delete_session", { session: s.id, conn: s.conn });

  stored(conn: string): string[] {
    try {
      return (JSON.parse(localStorage.getItem(GKEY(conn)) ?? "[]") as string[])
        .map(grpNorm).filter(Boolean);
    } catch { return []; }
  }
  private save(conn: string, grps: string[]) {
    localStorage.setItem(GKEY(conn), JSON.stringify([...new Set(grps)].sort()));
  }
  /** Enregistre un chemin ET ses ancêtres : un parent explicite survit à la
   *  disparition de ses enfants (même règle que les groupes vides gardés). */
  add(conn: string, name: string) {
    const p = grpNorm(name);
    if (p) this.save(conn, [...this.stored(conn), ...grpAncestors(p), p]);
  }

  /** Purge les groupes nommés + états de collapse persistés d'une connexion
   *  supprimée (appelé par ConnectionManager.delete). */
  clearConn(conn: string) {
    localStorage.removeItem(GKEY(conn));
    localStorage.removeItem(`ac-grp-${conn}`);
    for (const k of Object.keys(localStorage)) {
      if (k.startsWith(`ac-grp-${conn}::`)) localStorage.removeItem(k);
    }
  }

  /** Réécrit le préfixe de tous les chemins stockés sous `from` (inclus) vers
   *  `to` — sous-arbres des groupes vides compris. Les clés de collapse
   *  suivent le chemin complet : elles sont migrées au passage (sinon un
   *  header renommé hériterait de l'état plié d'un groupe sans rapport). */
  private remapStored(conn: string, from: string, to: string | undefined) {
    from = grpNorm(from); // garde-fou : appelants futurs au chemin brut
    const next = this.stored(conn).flatMap((g) => {
      if (!inSubtree(g, from)) return [g];
      return to === undefined ? [] : [to + g.slice(from.length)];
    });
    this.save(conn, next);
    for (const k of Object.keys(localStorage)) {
      const pre = `ac-grp-${conn}::${from}`;
      if (k === pre || k.startsWith(pre + "/")) {
        const v = localStorage.getItem(k)!;
        localStorage.removeItem(k);
        if (to !== undefined) {
          localStorage.setItem(`ac-grp-${conn}::${to}${k.slice(pre.length)}`, v);
        }
      }
    }
  }

  // Dialogue groupe : mode "session" (assigner), "rename" (renommer/dissoudre),
  // "new" (créer un groupe — parent renseigné = sous-groupe de ce chemin).
  private target: SessionMeta | null = null;
  private mode: "session" | "rename" | "new" = "session";
  private ctx = { conn: "", name: "", parent: "" };

  openDlg(mode: "session" | "rename" | "new", s: SessionMeta | null, conn = "", name = "", parent = "") {
    this.mode = mode;
    this.target = s;
    this.ctx = { conn, name, parent };
    const dlg = $("dlg-group") as HTMLDialogElement;
    dlg.querySelector("h3")!.textContent =
      t(mode === "rename" ? "rename_group" : mode === "new" ? (parent ? "new_subgroup" : "new_group") : "group_h");
    // En mode "new" avec parent : l'input est prérempli du préfixe parent/
    // — l'utilisateur n'a qu'à taper le nom du sous-groupe. En rename, le
    // chemin complet est éditable (renomme la feuille OU déplace : "a/b" →
    // "x" remonte le groupe à la racine, descendants compris).
    ($("g-name") as HTMLInputElement).value =
      mode === "session" ? (s?.group ?? "") : mode === "new" ? (parent ? parent + "/" : "") : name;
    ($("g-none") as HTMLButtonElement).hidden = mode === "new";
    ($("g-none") as HTMLButtonElement).textContent =
      t(mode === "rename" ? "dissolve_group" : "group_none");
    const dl = $("g-list");
    dl.innerHTML = "";
    call<SessionMeta[]>("list_sessions").then((ls) => {
      const conns = mode === "session" ? [s?.conn ?? ""] : [conn];
      const all = new Set(conns.flatMap((c) => this.stored(c)));
      // Les chemins issus des sessions contribuent leurs ancêtres aussi :
      // proposer "a" quand seule "a/b" existe évite de recréer le parent.
      for (const g of ls.filter((x) => x.group).map((x) => x.group!)) {
        const ng = grpNorm(g); // méta mal formée ("a//b") → pas de suggestion fantôme
        if (!ng) continue;
        all.add(ng);
        for (const a of grpAncestors(ng)) all.add(a);
      }
      for (const g of all) { const o = document.createElement("option"); o.value = g; dl.appendChild(o); }
    }).catch(() => {}); // suggestions en rab — fusion multi-conns, pas de toast
    dlg.showModal();
  }

  /** Mutation locale + RPC en arrière-plan : `s.group`, le store et le
   *  rendu sont posés AVANT tout await — l'affichage reflète le
   *  déplacement sans round-trip démon. Renvoie l'op en vol (undo pour
   *  le rollback, promise pour le suivi). */
  private assignOp(s: SessionMeta, group?: string): AssignOp {
    const g = group ? grpNorm(group) : undefined;
    const conn = s.conn ?? "default";
    const op: AssignOp = {
      s, g, conn, prev: s.group,
      before: new Set(this.stored(conn)),
      promise: call("set_session_group", { session: s.id, conn: s.conn, group: g }),
    };
    s.group = g;
    // Store aligné localement : les opérations chaînées sur un
    // sous-arbre (rename/dissolve) relisent s.group avant que la
    // réconciliation démon n'arrive. En cas d'échec RPC, undo()
    // retire les chemins introduits restés orphelins.
    if (g) this.add(conn, g);
    return op;
  }

  /** Rollback d'un op en échec : restaure `s.group` SEULEMENT si la
   *  valeur locale est encore celle posée par cette opération — une
   *  mutation plus récente de l'utilisateur n'est jamais écrasée —
   *  et retire du store les chemins que l'add() optimiste a pu
   *  introduire sans être référencés (un groupe vide préexistant
   *  survit toujours). Retourne true si l'affichage a changé. */
  private undoAssign(op: AssignOp): boolean {
    const restored = op.s.group === op.g;
    if (restored) op.s.group = op.prev;
    let changed = restored;
    if (op.g) {
      // Candidats introduits par l'add() = ancêtres de g + g, moins
      // ceux déjà stockés avant l'opération.
      const fresh = [...grpAncestors(op.g), op.g].filter((c) => !op.before.has(c));
      if (fresh.length) {
        const referenced = (c: string) =>
          app.lastSessions.some((x) =>
            (x.conn ?? "default") === op.conn && !!x.group &&
            inSubtree(grpNorm(x.group), c)) ||
          this.stored(op.conn).some((p) => op.before.has(p) && inSubtree(p, c));
        const drop = new Set(fresh.filter((c) => !referenced(c)));
        if (drop.size) {
          this.save(op.conn, this.stored(op.conn).filter((p) => !drop.has(p)));
          changed = true;
        }
      }
    }
    return changed;
  }

  /** Attend un lot d'assignations déjà posées en local : RPC en
   *  parallèle (allSettled — le fond se solde en ~1 RTT quel que
   *  soit N), rollback par membre en échec et toast agrégé. */
  private async settleAssigns(ops: AssignOp[]) {
    this.refresh();
    const res = await Promise.allSettled(ops.map((o) => o.promise));
    let failed = 0;
    res.forEach((r, i) => {
      if (r.status === "rejected") {
        this.undoAssign(ops[i]);
        failed++;
      }
    });
    if (failed) {
      this.refresh();
      showErr(t("grp_assign_failed", { n: failed }));
    }
  }

  /** Enfants directs par `spawned_by` sur UNE connexion : la cascade de
   *  déplacement ne traverse jamais les frontières de connexion (meta
   *  sans rapport possible — spawned_by est un id de session). */
  private spawnedChildren(conn: string): Map<string, SessionMeta[]> {
    const ids = new Set(
      app.lastSessions.filter((x) => (x.conn ?? "default") === conn).map((x) => x.id),
    );
    const kids = new Map<string, SessionMeta[]>();
    for (const s of app.lastSessions) {
      if ((s.conn ?? "default") !== conn || !s.spawned_by || !ids.has(s.spawned_by)) continue;
      const a = kids.get(s.spawned_by);
      if (a) a.push(s); else kids.set(s.spawned_by, [s]);
    }
    return kids;
  }

  /** Étend des assignations explicites (graines) à tout l'arbre
   *  `spawned_by` : chaque descendant non couvert suit son parent.
   *  Cible d'un descendant `d` (groupe courant `dOld`) : on cherche le
   *  plus proche ancêtre spawné dont l'ANCIEN groupe (`aOld`) contient
   *  `dOld` dans son sous-arbre — `d` garde alors le même suffixe sous
   *  le nouveau groupe de cet ancêtre ("A/tests" → "B/tests"), ce qui
   *  préserve l'organisation relative quel que soit le niveau
   *  d'imbrication spawné. Sans ancêtre contenant (descendant resté
   *  hors du sous-arbre d'origine — reliquat d'un déplacement
   *  partiel), `d` rejoint simplement le nouveau groupe de son parent
   *  spawné : l'arbre reste soudé, choix assumé (l'attente par défaut
   *  est que le descendant suive aussi). Ancêtre sans groupe → pas de
   *  base de suffixe : le descendant suit à la racine.
   *  Garde-fous : `seen` rend la marche anti-cycle (meta corrompu) —
   *  un nœud n'est assigné qu'une fois, aucune session ne disparaît ;
   *  une graine sans changement réel (to == groupe courant) n'ouvre
   *  pas de cascade. Toutes les mutations locales sont posées avant
   *  le retour ; les RPC restent parallèles via settleAssigns
   *  (~1 RTT pour N sessions, rollback par membre en échec). */
  private planAssigns(seeds: { s: SessionMeta; to?: string }[]): AssignOp[] {
    const conn = seeds[0]?.s.conn ?? "default";
    const kids = this.spawnedChildren(conn);
    const ops: AssignOp[] = [];
    const seen = new Set<string>();
    interface Move { oldG?: string; newG?: string }
    interface Node extends Move { s: SessionMeta; anc: Move[] }
    const queue: Node[] = [];
    for (const seed of seeds) {
      if (seen.has(seed.s.id)) continue;
      seen.add(seed.s.id);
      const oldG = seed.s.group ? grpNorm(seed.s.group) : undefined;
      const newG = seed.to ? grpNorm(seed.to) || undefined : undefined;
      if (newG === oldG) continue; // no-op : ne pas aspirer les descendants
      queue.push({ s: seed.s, oldG, newG, anc: [] });
    }
    while (queue.length) {
      const n = queue.shift()!;
      ops.push(this.assignOp(n.s, n.newG));
      // Chaîne d'ancêtres du point de vue d'un enfant : parent direct
      // en tête, puis ses propres ancêtres (plus proche d'abord).
      const childAnc: Move[] = [{ oldG: n.oldG, newG: n.newG }, ...n.anc];
      for (const c of kids.get(n.s.id) ?? []) {
        if (seen.has(c.id)) continue;
        seen.add(c.id);
        const cOld = c.group ? grpNorm(c.group) : undefined;
        let cNew: string | undefined;
        const anchor = childAnc.find(
          (a) => cOld && a.oldG && inSubtree(cOld, a.oldG),
        );
        if (anchor) {
          const suffix = cOld!.slice(anchor.oldG!.length);
          cNew = anchor.newG === undefined ? undefined : anchor.newG + suffix;
        } else {
          cNew = n.newG;
        }
        queue.push({ s: c, oldG: cOld, newG: cNew, anc: childAnc });
      }
    }
    return ops;
  }

  /** Assignation d'une session isolée (drop, dialogue, ctx menu) :
   *  locale d'abord, RPC attendu pour le toast d'erreur — l'UI n'a
   *  déjà plus besoin d'attendre (refresh() posée dans assignOp).
   *  La cascade `spawned_by` (planAssigns) déplace aussi tout l'arbre
   *  des sous-sessions — même chemin pour le drag desktop et les
   *  dialogues/menus Android. */
  async applyAssign(s: SessionMeta, group?: string) {
    const ops = this.planAssigns([{ s, to: group }]);
    this.refresh();
    await this.settleAssigns(ops);
  }

  /** Membres du sous-arbre : sessions dont le groupe est `path` ou un de
   *  ses descendants (le collapse/dissolve/déplacement agissent sur tout
   *  le sous-arbre — la sémantique choisie, documentée ici). */
  private subtreeMembers(conn: string, path: string): SessionMeta[] {
    return app.lastSessions.filter(
      (s) => (s.conn ?? "default") === conn && s.group && inSubtree(grpNorm(s.group), path),
    );
  }
  subtreeSize(conn: string, path: string): number {
    return this.subtreeMembers(conn, path).length;
  }

  /** Dissout un sous-arbre entier : toutes les sessions sous `path` (le
   *  nœud inclus) sont dégroupées, les chemins stockés du sous-arbre et
   *  leurs états de collapse sont oubliés (menu ctx ET dialogue rename). */
  async dissolve(conn: string, path: string) {
    const p = grpNorm(path);
    // planAssigns : les membres perdent leur groupe ET leurs
    // sous-sessions spawned_by hors du sous-arbre les suivent
    // (l'arbre reste soudé — même règle que applyAssign).
    const ops = this.planAssigns(
      this.subtreeMembers(conn, p).map((s) => ({ s, to: undefined })),
    );
    // Chemins stockés + collapse oubliés localement dès maintenant :
    // le sous-arbre disparaît de l'affichage sans attendre les RPC.
    this.remapStored(conn, p, undefined);
    await this.settleAssigns(ops);
  }

  /** Cible du dialogue « dissoudre et supprimer » en attente de
   *  confirmation (chemin déjà normalisé). */
  private delCtx: { conn: string; path: string } | null = null;

  /** « Dissoudre et supprimer » : confirmation explicite (nombre de
   *  sessions + états, sessions d'orchestrateur, waiters ac-wait) puis
   *  delete_session de chaque membre du sous-arbre et oubli des
   *  chemins/collapse. Groupe vide persisté (store seul, aucune
   *  session) → suppression directe des chemins : rien de destructif
   *  côté sessions, pas de dialogue. */
  openDelDlg(conn: string, path: string) {
    const p = grpNorm(path);
    const members = this.subtreeMembers(conn, p);
    if (members.length === 0) {
      this.remapStored(conn, p, undefined);
      this.refresh();
      return;
    }
    this.delCtx = { conn, path: p };
    const counts = new Map<string, number>();
    // Libellé effectif (last_error) : une erreur à reprise auto compte
    // à part sous « reprise auto » plutôt qu'un « erreur » générique.
    for (const s of members) {
      const lbl = sessionStateLabel(s.state, s.last_error);
      counts.set(lbl, (counts.get(lbl) ?? 0) + 1);
    }
    const states = [...counts.entries()].map(([st, n]) => `${n} ${st}`).join(", ");
    $("gd-summary").textContent = t("grpdel_summary", { n: members.length, grp: p, states });
    const warns = $("gd-warns");
    warns.innerHTML = "";
    const busy = members.filter((s) => GRPDEL_BUSY.has(s.state)).length;
    if (busy) warns.appendChild(grpdelWarn(t("grpdel_busy", { n: busy })));
    const orch = members.filter(isOrchSession).length;
    if (orch) warns.appendChild(grpdelWarn(t("grpdel_orch", { n: orch })));
    const waiting = members.filter((s) => s.state === "wait" || !!s.wait).length;
    if (waiting) warns.appendChild(grpdelWarn(t("grpdel_acwait", { n: waiting })));
    ($("dlg-grpdel") as HTMLDialogElement).showModal();
  }

  /** Exécute la dissolution destructive confirmée par dlg-grpdel :
   *  delete_session de chaque membre courant du sous-arbre (re-lu à
   *  l'exécution — un groupe a pu changer depuis l'ouverture), puis
   *  oubli des chemins/collapse même en cas d'échecs partiels. */
  private async runDel() {
    const ctx = this.delCtx;
    this.delCtx = null;
    if (!ctx) return;
    const members = this.subtreeMembers(ctx.conn, ctx.path);
    // Suppressions en parallèle — même fan-out que les assignations.
    const res = await Promise.allSettled(members.map((s) => this.deleteSession(s)));
    const failed = res.filter((r) => r.status === "rejected").length;
    this.remapStored(ctx.conn, ctx.path, undefined);
    this.refresh();
    if (failed) showErr(t("grpdel_failed", { n: failed }));
  }

  /** Renomme/déplace un sous-arbre : `to` est le nouveau CHEMIN COMPLET
   *  (rename "a/b"→"a/c" change la feuille ; "a/b"→"x" la remonte à la
   *  racine). Préfixe remplacé sur les sessions, les chemins stockés et
   *  les clés de collapse. Fusion autorisée : si `to` existe déjà, les
   *  deux sous-arbres cohabitent sous le même chemin. */
  async rename(conn: string, from: string, to: string): Promise<boolean> {
    const src = grpNorm(from); // les appelants passent le chemin tel quel
    const dst = grpNorm(to);
    if (!src) return false;
    if (!dst) { await this.dissolve(conn, src); return true; }
    if (dst === src) return true;
    if (inSubtree(dst, src)) return false; // un groupe ne peut pas entrer dans son propre sous-arbre
    // Toutes les mutations locales (s.group + store + collapse) sont
    // posées d'abord via assignOp/remapStored, les RPC membres partent
    // en parallèle dans settleAssigns — ~1 RTT quel que soit N.
    // planAssigns : les membres gardent leur cible = remap de préfixe
    // (la règle de sous-arbre prime) et chaque arbre spawned_by est
    // ensuite chaîné — un descendant resté hors du sous-arbre de
    // groupe (déplacement individuel antérieur) suit son parent.
    const ops = this.planAssigns(
      this.subtreeMembers(conn, src).map((s) => ({
        // Suffixe lu sur le chemin NORMALISÉ (le brut peut être mal formé).
        s,
        to: dst + grpNorm(s.group!).slice(src.length),
      })),
    );
    this.remapStored(conn, src, dst);
    this.add(conn, dst);
    await this.settleAssigns(ops);
    return true;
  }

  /** Déplace un sous-arbre sous un nouveau parent ("" = racine) — DnD. */
  async move(conn: string, src: string, dstParent: string): Promise<boolean> {
    const s = grpNorm(src), dp = grpNorm(dstParent);
    if (grpParent(s) === dp) return true; // déjà à cet endroit
    if (dp && inSubtree(dp, s)) return false; // pas dans son propre sous-arbre
    return this.rename(conn, s, dp ? `${dp}/${grpLeaf(s)}` : grpLeaf(s));
  }

  init() {
    ($("dlg-group") as HTMLDialogElement).addEventListener("close", async (e) => {
      const rv = (e.target as HTMLDialogElement).returnValue;
      if (rv === "cancel") return;
      const name = ($("g-name") as HTMLInputElement).value.trim();
      if (this.mode === "session" && this.target) {
        await this.applyAssign(this.target, rv === "none" ? undefined : name || undefined);
      } else if (this.mode === "rename" && this.ctx.name) {
        if (rv === "none" || !name) {
          // Champ vidé (ou bouton Dissoudre) = dissolution du SOUS-ARBRE
          // entier — sémantique « vide = dissoudre » héritée du rendu
          // plat, étendue aux descendants : assumée (le dialogue
          // affiche le chemin complet, la cible est sans ambiguïté).
          await this.dissolve(this.ctx.conn, this.ctx.name);
        } else if (!(await this.rename(this.ctx.conn, this.ctx.name, name))) {
          showErr(t("group_path_invalid"));
        }
      } else if (this.mode === "new" && name) {
        this.add(this.ctx.conn, name);
      }
      this.refresh();
    });
    ($("g-ok") as HTMLButtonElement).onclick = () => {
      ($("dlg-group") as HTMLDialogElement).close("ok");
    };
    // type=button → fermeture explicite ; Enter active g-ok (seul submit restant).
    $("g-none").onclick = () => ($("dlg-group") as HTMLDialogElement).close("none");
    $("g-cancel").onclick = () => ($("dlg-group") as HTMLDialogElement).close("cancel");
    const dd = $("dlg-grpdel") as HTMLDialogElement;
    dd.addEventListener("close", (e) => {
      if ((e.target as HTMLDialogElement).returnValue === "ok") void this.runDel();
    });
    $("gd-cancel").onclick = () => dd.close("cancel");
    $("gd-ok").onclick = () => dd.close("ok");
  }
}

/** États « en cours » pour la confirmation dissolve+delete : la
 *  suppression tue le process agent — l'utilisateur doit le savoir
 *  avant de confirmer (idle/asleep/dead n'ont rien à interrompre). */
const GRPDEL_BUSY = new Set(["working", "compacting", "waiting_input", "starting"]);

/** `origin` des sessions « service » : workers/planners/implémenteurs
 *  de l'orchestrateur (`component:backlog-orchestrator`), sessions
 *  Manager (`feature:backlog-manager`) et reviewers de PR
 *  (`feature:pr-review`) — constantes partagées avec le démon
 *  (orch.rs / orch_review.rs). Le repli sur le titre couvre les
 *  sessions spawnées avant le suivi d'origin et les préfixes
 *  configurables. */
const ORCH_ORIGINS = new Set([
  "component:backlog-orchestrator",
  "feature:backlog-manager",
  "feature:pr-review",
]);
const isOrchSession = (s: SessionMeta) =>
  ORCH_ORIGINS.has(s.origin ?? "") ||
  /^(Backlog-|PRReview-|Manager · )/.test(s.title);

/** Ligne d'avertissement du dialogue dissolve+delete (texte brut —
 *  jamais d'HTML interpolé). */
function grpdelWarn(msg: string): HTMLElement {
  const p = document.createElement("p");
  p.className = "gd-warn";
  p.textContent = msg;
  return p;
}
