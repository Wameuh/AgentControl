// ---------------------------------------------------------------------------
// Outbox du composer : messages acceptés pendant l'upload des pièces
// jointes. Le texte et le mode sont figés à l'envoi, les pièces
// revendiquées gardent leur upload en vol (progression agrégée visible
// dans la zone de file) et le payload `[fichier joint: …]` n'est composé
// qu'au flush — les chemins .ac-uploads ne sont connus qu'à la fin de
// l'upload. FIFO strict par session (même scoping que les brouillons),
// mode d'envoi conservé. Volatile : un reload perd l'outbox.
// ---------------------------------------------------------------------------

import { $, notify, showErr } from "../core/dom";
import { icon } from "../ui/icons";
import { hideMenu, menuBtn, placeMenu } from "../ui/ctxmenu";
import { call } from "../core/rpc";
import { t } from "../i18n";
import { tick } from "../mobile/haptics";
import type { SendMode } from "../core/types";
import type { Att, Attachments } from "./attachments";

/** Bouton « Retirer » textuel des entrées de file/outbox — le ✕
 *  icône-seul reste réservé à fermer. `tip` porte l'infobulle. */
function queueDropBtn(tip: string): HTMLButtonElement {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "q-drop";
  b.textContent = t("queue_drop");
  b.title = tip;
  return b;
}

/** Message accepté pendant l'upload : voir l'en-tête de fichier. */
interface OutboxEntry {
  sid: string;
  conn: string | undefined;
  text: string;
  mode: SendMode;
  atts: Att[];
  /** Échec/annulation d'upload détecté — choix utilisateur en attente
   *  (réessai / sans les pièces / brouillon / suppression). */
  blocked: boolean;
  /** Le toast de choix a déjà été montré une fois. */
  choiceShown: boolean;
  /** « Réessayer » choisi : les attach.retry attendent la fin des
   *  boucles d'abandon — l'entrée RESTE bloquée (le event terminal de
   *  l'ancienne boucle la re-marquerait sinon) jusqu'au démarrage réel
   *  des reprises. */
  retrying: boolean;
  /** sid natif de l'agent à l'envoi — /clear, /new, rebind le
   *  renouvellent (session/new) : un flush après reset enverrait le
   *  prompt de l'ancien contexte dans le neuf. Revérifié avant envoi. */
  nativeSid?: string;
  /** Envoi RPC en cours — le retrait est refusé (trop tard). */
  sending: boolean;
}

/** Dépendances côté composer : champ de saisie, brouillons, file du
 *  démon et rendu de la zone de file restent sa responsabilité. */
export interface OutboxDeps {
  attach: Attachments;
  /** Vide le champ de saisie après acceptation de l'envoi. */
  clearInput: () => void;
  /** Le texte d'un envoi refusé/repris revient au brouillon de SA
   *  session (champ si affichée, map sinon). */
  restoreDraft: (sid: string, text: string) => void;
  /** Relecture de la file du démon après un envoi flush raté. */
  refreshQueue: () => void;
  /** Ouvre le panneau d'inspection (chip cliquée). */
  showQueuePanel: () => void;
  /** Re-rend la zone de file (bande + panneau) — appelé à chaque
   *  mutation visible : progression d'upload, flush, blocage. */
  syncChrome: () => void;
}

export class Outbox {
  /** Entrées par session — FIFO strict à l'intérieur de chaque file. */
  private entries = new Map<string, OutboxEntry[]>();
  /** Flush en cours — les events attach sont fréquents (une tranche
   *  par ~300 ms), une seule pompe à la fois. */
  private flushing = false;

  constructor(private deps: OutboxDeps) {}

  /** Nombre d'entrées outbox d'une session (0 si aucune). */
  count(sid: string | null | undefined): number {
    return (sid && this.entries.get(sid)?.length) || 0;
  }

  /** Vrai si la session a des envois en attente d'upload. */
  has(sid: string | null | undefined): boolean {
    return this.count(sid) > 0;
  }

  /** Purge les sessions absentes de `known` — après CONFIRMATION
   *  session_info : la liste sessions est paginée et le tri du démon
   *  bouge entre pages, une session vivante peut manquer
   *  transitoirement (et une purge détruit message + pièces). Seul
   *  « unknown session » prouve la mort ; succès ou autre erreur
   *  (conn down, timeout) → on conserve. */
  async dropMissing(known: Set<string>) {
    const missing = [...this.entries.keys()].filter((sid) => !known.has(sid));
    await Promise.all(
      missing.map(async (sid) => {
        const conn = this.entries.get(sid)?.[0]?.conn ?? "";
        const alive = await call("session_info", {
          session: sid,
          conn,
        })
          .then(() => true)
          .catch((e) => !/unknown session/i.test(String(e)));
        if (!alive) this.dropSession(sid);
      }),
    );
  }

  /** Aperçu du 1er message en attente (puce résumé mobile/panneau
   *  ouvert) — texte tapé, sinon les noms des pièces jointes. */
  preview(sid: string | null | undefined): string | undefined {
    const e = this.list(sid)[0];
    return e?.text || e?.atts.map((a) => a.name).join(", ") || undefined;
  }

  /** Envoi différé : le texte et le mode sont figés, les pièces
   *  jointes affichées sont revendiquées (leurs uploads continuent —
   *  la progression vit dans la zone de file). Une file outbox non
   *  vide suffit à différer les envois suivants : FIFO, jamais de
   *  réordonnancement. */
  enqueue(
    sid: string,
    conn: string | undefined,
    txt: string,
    mode: SendMode,
    nativeSid?: string,
  ) {
    // Toutes les chips sont revendiquées, y compris celles déjà en
    // échec : les filtrer les perdrait silencieusement (le message
    // partirait sans la pièce, sans choix utilisateur). Une pièce err
    // au moment de l'envoi bloque l'entrée comme un échec survenu
    // après — onAttachChange pose le même état blocked + toast.
    const atts = this.deps.attach.claim();
    if (!txt && !atts.length) return;
    const entry: OutboxEntry = {
      sid,
      conn,
      text: txt,
      mode,
      atts,
      blocked: false,
      choiceShown: false,
      retrying: false,
      nativeSid,
      sending: false,
    };
    const list = this.entries.get(sid) ?? [];
    list.push(entry);
    this.entries.set(sid, list);
    this.deps.clearInput();
    // Marque blocked + notifie si une pièce est déjà en échec, puis
    // tente le flush — onAttachChange couvre les deux (et re-rend).
    this.onAttachChange();
  }

  /** Session supprimée : ses entrées partent avec elle — uploads en
   *  vol avortés, fichiers posés effacés. */
  dropSession(sid: string) {
    const list = this.entries.get(sid);
    if (!list) return;
    this.entries.delete(sid);
    for (const e of list) this.deps.attach.discard(e.atts);
  }

  /** Progression/statut d'une pièce revendiquée : agrégée sur les
   *  pièces de l'entrée (les ok comptent complètes). */
  private pct(e: OutboxEntry): number {
    const total = e.atts.reduce((n, a) => n + (a.size || 0), 0);
    if (!total) return 100;
    const sent = e.atts.reduce((n, a) => n + Math.min(a.sent, a.size || 0), 0);
    return Math.round((sent / total) * 100);
  }

  /** Vrai si l'entrée attend un choix utilisateur — pas pendant une
   *  reprise déjà lancée (l'upload repart, l'état redeviendra éligible
   *  au flush ou re-bloqué si la pièce rechute). */
  private awaitingChoice(e: OutboxEntry): boolean {
    return e.blocked && !e.retrying;
  }

  /** Libellé d'état court d'une entrée (puce de la bande). */
  private state(e: OutboxEntry): string {
    if (e.retrying) return t("outbox_uploading");
    if (e.blocked) return t("outbox_err_short");
    if (e.sending) return t("outbox_sending");
    if (e.atts.some((a) => a.status === "up")) return `${this.pct(e)} %`;
    return t("outbox_queued");
  }

  /** Libellé détaillé d'une entrée (panneau d'inspection). */
  private detail(e: OutboxEntry): string {
    if (e.retrying) return t("outbox_uploading");
    if (e.blocked) {
      const bad = e.atts
        .filter((a) => a.status === "err" || a.aborted)
        .map((a) => a.name);
      return `${t("outbox_failed")} — ${bad.join(", ")}`;
    }
    if (e.sending) return t("outbox_sending");
    if (e.atts.some((a) => a.status === "up")) {
      return `${t("outbox_uploading")} ${this.pct(e)} %`;
    }
    return t("outbox_queued");
  }

  /** Puces d'une session pour la bande de file : texte + état
   *  (progression agrégée / échec / envoi) — clic = panneau,
   *  « Retirer » = retour au brouillon. */
  chips(sid: string | null | undefined): HTMLElement[] {
    return this.list(sid).map((e) => this.chip(e));
  }

  private chip(e: OutboxEntry): HTMLElement {
    const bad = this.awaitingChoice(e);
    const d = document.createElement("div");
    // q-sum : même affordance cliquable que les puces file (curseur,
    // survol, focus clavier) — le chip porte son propre onclick.
    d.className = "q-item q-outbox q-sum" + (bad ? " q-blocked" : "");
    d.title = bad ? t("outbox_failed") : t("outbox_wait");
    d.setAttribute("role", "button");
    d.tabIndex = 0;
    const open = () => this.deps.showQueuePanel();
    d.onclick = open;
    d.onkeydown = (ev) => {
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        open();
      }
    };
    const ic = document.createElement("span");
    ic.className = "q-steer-ic" + (bad ? " q-blocked-ic" : "");
    ic.innerHTML = icon(bad ? "warn" : "up");
    const sp = document.createElement("span");
    sp.className = "q-txt";
    sp.textContent = e.text || e.atts.map((a) => a.name).join(", ") || "…";
    const st = document.createElement("span");
    st.className = "q-ob-state";
    st.textContent = this.state(e);
    d.append(ic, sp, st);
    const x = queueDropBtn(t("outbox_retract"));
    x.onclick = (ev) => {
      ev.stopPropagation();
      this.cancel(e);
    };
    d.appendChild(x);
    return d;
  }

  /** Lignes d'une session pour le panneau d'inspection : texte intégral
   *  + état détaillé ; bloquée → feuille de choix, sinon « Retirer » =
   *  retour au brouillon. */
  rows(sid: string | null | undefined): HTMLElement[] {
    return this.list(sid).map((e) => this.row(e));
  }

  private row(e: OutboxEntry): HTMLElement {
    const bad = this.awaitingChoice(e);
    const row = document.createElement("div");
    row.className = "qp-item qp-outbox" + (bad ? " qp-blocked" : "");
    const idx = document.createElement("span");
    idx.className = "qp-idx";
    idx.innerHTML = icon(bad ? "warn" : "up");
    row.appendChild(idx);
    const body = document.createElement("span");
    body.className = "qp-ob-body";
    const tx = document.createElement("span");
    tx.className = "qp-txt";
    tx.textContent = e.text || e.atts.map((a) => a.name).join(", ");
    const meta = document.createElement("span");
    meta.className = "qp-ob-meta";
    meta.textContent = this.detail(e);
    body.append(tx, meta);
    row.appendChild(body);
    const acts = document.createElement("span");
    acts.className = "qp-acts";
    if (bad) {
      const ch = document.createElement("button");
      ch.type = "button";
      ch.innerHTML = icon("more");
      ch.title = t("outbox_choices");
      ch.setAttribute("aria-label", t("outbox_choices"));
      // stopPropagation : le clic ⋮ remonterait à window où le handler
      // de fermeture du menu (clic dehors) le refermerait aussitôt.
      ch.onclick = (ev) => {
        ev.stopPropagation();
        this.showChoices(e, ch);
      };
      acts.appendChild(ch);
    }
    const x = queueDropBtn(t("outbox_retract"));
    x.onclick = () => this.cancel(e);
    acts.appendChild(x);
    for (const b of acts.querySelectorAll<HTMLButtonElement>("button")) {
      b.onmousedown = (ev) => ev.preventDefault();
    }
    row.appendChild(acts);
    return row;
  }

  private list(sid: string | null | undefined): OutboxEntry[] {
    return (sid && this.entries.get(sid)) || [];
  }

  /** Upload d'une pièce revendiquée : échec ou annulation → entrée
   *  bloquée (choix utilisateur, jamais de perte silencieuse) ; sinon
   *  une tête prête est flushée. Appelé par l'attach.onChange du
   *  composer à chaque mutation. */
  onAttachChange() {
    // Rien en outbox : la progression des chips vit dans leur propre
    // barre — re-rendre la zone de file à chaque tranche (~300 ms)
    // serait du churn pur (panneau ouvert, édition inline).
    if (!this.entries.size) return;
    for (const list of this.entries.values()) {
      for (const e of list) this.markBlocked(e);
    }
    this.deps.syncChrome();
    void this.pump();
  }

  /** Marque une entrée bloquée + notifie une fois — appelé par
   *  onAttachChange (events uploads) et par la fin d'un retry pour
   *  rattraper un échec survenu pendant l'attente des boucles
   *  d'abandon (son event terminal est passé pendant que blocked
   *  masquait encore le marquage). */
  private markBlocked(e: OutboxEntry) {
    if (e.blocked || e.sending || e.retrying) return;
    if (!e.atts.some((a) => a.status === "err" || a.aborted)) return;
    e.blocked = true;
    if (!e.choiceShown) {
      e.choiceShown = true;
      notify("warn", t("outbox_failed"));
    }
  }

  /** Flush : chaque session dans l'ordre d'envoi, tête de file
   *  seulement — une entrée qui attend ses uploads ne retarde pas les
   *  autres sessions, mais une entrée prête ne double jamais une
   *  précédente de SA session (FIFO strict). */
  private async pump() {
    if (this.flushing) return;
    this.flushing = true;
    try {
      let progress = true;
      while (progress) {
        progress = false;
        for (const list of this.entries.values()) {
          const head = list[0];
          if (!head || head.blocked || head.sending) continue;
          if (!head.atts.every((a) => a.status === "ok" && a.abs && !a.aborted))
            continue;
          await this.flush(head);
          progress = true;
          break; // re-scan : la nouvelle tête peut être déjà prête
        }
      }
    } finally {
      this.flushing = false;
      this.deps.syncChrome();
    }
  }

  /** Envoie la tête d'outbox prête : le payload `[fichier joint:]` est
   *  composé ICI — les chemins .ac-uploads ne sont connus qu'une fois
   *  l'upload terminé. Succès ou échec, l'entrée sort de la file. */
  private async flush(e: OutboxEntry) {
    const list = this.entries.get(e.sid);
    if (!list || list[0] !== e) return;
    // sending dès le départ : cancel() refuse le retrait pendant TOUT
    // le flush — y compris l'attente session_info du check de
    // génération (sinon le message partirait après un retrait accepté
    // et resterait aussi dans le brouillon).
    e.sending = true;
    try {
      // Génération de contexte : /clear, /new, rebind (session/new côté
      // démon) remettent native_session_id à None puis à un nouvel id —
      // un prompt de l'ancien cycle ne doit pas partir dans le neuf,
      // même si l'event session_cleared n'a pas été reçu (session en
      // arrière-plan, hors subscription live). Même sort que la purge :
      // ni brouillon ni envoi, pièces revendiquées détruites. Info
      // illisible → on tente quand même : le send échouera proprement
      // si la session est vraiment morte.
      if (e.nativeSid) {
        const info = await call<{ meta?: { native_session_id?: string } }>(
          "session_info",
          { session: e.sid, conn: e.conn ?? "" },
        ).catch(() => null);
        // L'attente a suspendu le flush : une purge (session_cleared,
        // delete, reconcile) a pu retirer l'entrée — ne plus rien
        // toucher si ce n'est plus la tête (ses pièces sont déjà
        // disposées, un discard ici frapperait des Att reprises).
        if (this.entries.get(e.sid)?.[0] !== e) return;
        if (info?.meta && info.meta.native_session_id !== e.nativeSid) {
          this.drop(e.sid, e);
          this.deps.attach.discard(e.atts);
          this.deps.refreshQueue();
          return;
        }
      }
      const files = e.atts
        .filter((a) => a.status === "ok" && a.abs)
        .map((a) => ({ name: a.name, path: a.abs }));
      const atLines = files
        .map((f) => `[fichier joint: ${f.name} → ${f.path}]`)
        .join("\n");
      const payload = e.text
        ? atLines
          ? `${e.text}\n\n${atLines}`
          : e.text
        : atLines;
      if (payload.trim()) {
        await call("send", {
          session: e.sid,
          text: payload,
          force: e.mode === "force",
          steer: e.mode === "steer",
          // La session peut être affichée nulle part — conn figée à
          // l'envoi ("" = défaut, jamais la conn de la vue courante).
          conn: e.conn ?? "",
        });
        tick("send");
      }
      this.drop(e.sid, e);
      // Resync de la zone : le chemin direct affiche une entrée
      // optimiste le temps du RPC — ici on dépend des events démon,
      // ce rattrapage évite le trou visuel en attendant queue_changed.
      this.deps.refreshQueue();
    } catch (err) {
      showErr(String(err));
      // Envoi refusé : rien n'est parti — texte au brouillon de sa
      // session, pièces ok/vivantes rendues aux chips. Mais si une
      // purge a retiré l'entrée pendant le send, ses pièces sont déjà
      // disposées : ne rien restaurer (double rendu de chips mortes).
      if (this.entries.get(e.sid)?.includes(e)) {
        this.drop(e.sid, e);
        this.deps.restoreDraft(e.sid, e.text);
        this.releaseAtts(e);
      }
      this.deps.refreshQueue();
    } finally {
      e.sending = false;
    }
  }

  private drop(sid: string, e: OutboxEntry) {
    const list = this.entries.get(sid);
    if (!list) return;
    const i = list.indexOf(e);
    if (i >= 0) list.splice(i, 1);
    if (!list.length) this.entries.delete(sid);
  }

  /** Retrait d'une entrée : le texte revient au brouillon de sa
   *  session et les pièces encore vivantes aux chips — rien perdu. */
  private cancel(e: OutboxEntry) {
    if (e.sending) {
      notify("info", t("outbox_sending"));
      return;
    }
    this.drop(e.sid, e);
    this.deps.restoreDraft(e.sid, e.text);
    this.releaseAtts(e);
    void this.pump();
  }

  /** Pièces d'une entrée abandonnée : ok et uploads vivants repassent
   *  dans les chips (l'upload continue), les mortes sont jetées. */
  private releaseAtts(e: OutboxEntry) {
    const live: Att[] = [];
    const dead: Att[] = [];
    for (const a of e.atts) {
      (a.status === "err" || a.aborted ? dead : live).push(a);
    }
    if (live.length) this.deps.attach.release(live);
    if (dead.length) this.deps.attach.discard(dead);
  }

  /** Choix « réessayer » : les pièces en échec sont relancées — mais
   *  SANS débloquer l'entrée tout de suite. attach.retry attend la fin
   *  des boucles d'abandon ; le event terminal de l'ancienne boucle
   *  (aborted encore vrai) re-marquerait blocked si on l'avait levé —
   *  on reste bloqué (retrying) jusqu'au démarrage réel des reprises,
   *  puis l'entrée redevient éligible au flush. Si l'entrée a été
   *  retirée entre-temps, les retries sont invalidés par génération
   *  côté Attachments et rien ne repart. */
  private retry(e: OutboxEntry) {
    if (e.sending || e.retrying) return;
    e.retrying = true;
    e.choiceShown = false;
    const bad = e.atts.filter((a) => a.status === "err" || a.aborted);
    if (!bad.length) {
      e.blocked = false;
      e.retrying = false;
      this.deps.syncChrome();
      void this.pump();
      return;
    }
    void Promise.all(bad.map((a) => this.deps.attach.retry(a))).then(() => {
      e.retrying = false;
      // Entrée retirée entre-temps (brouillon/suppression/session) :
      // les retries invalidés n'ont rien relancé — ne rien débloquer.
      if (!this.entries.get(e.sid)?.includes(e)) return;
      // Recalculer l'état réel : une reprise a pu échouer avant cette
      // continuation — son event terminal est passé pendant que
      // blocked/retrying masquaient le marquage. Sans ce passage
      // l'entrée resterait « en file » sans jamais flush ni choix.
      e.blocked = false;
      e.choiceShown = false;
      this.markBlocked(e);
      this.deps.syncChrome();
      void this.pump();
    });
  }

  /** Choix « envoyer sans les pièces en échec » : les mortes sont
   *  jetées, le message partira avec les pièces réussies. */
  private dropFailed(e: OutboxEntry) {
    if (e.sending) return;
    const bad = e.atts.filter((a) => a.status === "err" || a.aborted);
    if (bad.length) {
      e.atts = e.atts.filter((a) => !bad.includes(a));
      this.deps.attach.discard(bad);
    }
    // Plus rien à envoyer : ni texte ni pièce restante. Les survivantes
    // sont ok ou up par construction — une up attend son upload puis
    // partira (ou re-bloquera l'entrée si elle échoue), donc sa seule
    // présence suffit à garder le message.
    if (!e.text.trim() && !e.atts.length) {
      notify("warn", t("outbox_empty"));
      this.delete(e);
      return;
    }
    e.blocked = false;
    e.choiceShown = false;
    void this.pump();
  }

  /** Choix « supprimer » : message et pièces abandonnés — les fichiers
   *  déjà posés sont effacés, rien ne revient au brouillon. */
  private delete(e: OutboxEntry) {
    if (e.sending) return;
    this.drop(e.sid, e);
    this.deps.attach.discard(e.atts);
    void this.pump();
  }

  /** Feuille de choix d'une entrée bloquée : le message ne peut pas
   *  partir complet — chaque issue est explicite, rien de silencieux.
   *  Menu contextuel #obctx (même pattern que fichiers/sessions) :
   *  popover ancré sur desktop, action-sheet en bas sous Android —
   *  nav.sheet n'est stylée que pour Android. */
  private showChoices(e: OutboxEntry, anchor: HTMLElement) {
    const menu = $("obctx");
    menu.innerHTML = "";
    const head = document.createElement("div");
    head.className = "fctx-path";
    head.textContent = e.text || e.atts.map((a) => a.name).join(", ");
    menu.appendChild(head);
    const act = (fn: () => void) => () => {
      hideMenu(menu, "obctx");
      fn();
    };
    menuBtn(menu, t("outbox_retry"), "", act(() => this.retry(e)));
    menuBtn(menu, t("outbox_without"), "", act(() => this.dropFailed(e)));
    menuBtn(menu, t("outbox_draft"), "", act(() => this.cancel(e)));
    menuBtn(menu, t("outbox_delete"), "danger", act(() => this.delete(e)));
    const r = anchor.getBoundingClientRect();
    placeMenu(menu, "obctx", r.left, r.bottom + 4);
  }

  /** Referme le menu de choix (clic dehors / Échap — câblé par le
   *  composer à l'init, même pattern que hideFileCtx/hideSessCtx). */
  hideChoices() {
    hideMenu($("obctx"), "obctx");
  }
}
