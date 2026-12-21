// ---------------------------------------------------------------------------
// Feuille « Session » (S2) : bottom-sheet des réglages et actions de la
// session ouverte — remplace le menu ⋮ du header masqué sous m-in-session.
// Les <select> réels vivent dans #chat-opts (câblés par modelbar.ts) : la
// feuille ne duplique pas la logique, elle reflète leur état et délègue —
// un choix = value + dispatch "change" vers le handler d'origine. Les
// entrées d'application vivent dans le ⋮ de l'accueil (phase 3).
// ---------------------------------------------------------------------------

import { $, esc, q, showErr } from "../core/dom";
import { isAndroid } from "../core/chrome";
import { app } from "../core/state";
import { t } from "../i18n";
import { call } from "../core/rpc";
import { connLabel } from "../core/conn";
import type { SessionMeta } from "../core/types";
import { sessionBypass } from "../features/bypass";
import { renderOptsMirror } from "../features/opts-mirror";
import { mountQuotaProtect } from "../features/quota-protect";
import { autoRetryAt, dotIcon, errorAutoRetry, sessionDisplayTitle, sessionStateLabel } from "../features/status";
import { fmtDur, formatConsumption } from "../core/format";
import { icon } from "../ui/icons";
import type { SheetItem } from "../ui/nav";

export interface SessionSheetDeps {
  /** Recherche dans le journal (SessionSearch.open). */
  openSearch: () => void;
  /** « Ouvrir un chemin » (QuickOpen, mode path). */
  openPath: () => void;
  /** Terminal supporté par la conn de la session (TermPanel.supported). */
  termSupported: () => boolean;
  firstPostCapable: (conn: string) => boolean;
  pinCapable: (conn: string) => boolean;
  stepsCapable: (conn: string) => boolean;
  /** Capability `auth_agents` du démon (item #402 — auth guidée). */
  authCapable: (conn: string) => boolean;
  /** Ouvre le dialogue d'auth guidée pour la session (item #402). */
  openAuth: (s: SessionMeta) => void;
  /** Titre renommé → resync barre session + liste sidebar. */
  onRenamed: () => void;
  /** kill_session appliqué → refresh de la liste (Sidebar.refresh). */
  refreshSidebar: () => void;
}

let deps: SessionSheetDeps;

export function initSessionSheet(d: SessionSheetDeps) {
  deps = d;
  const sc = $("ss-scroll");
  sc?.addEventListener("scroll", syncSheetFade, { passive: true });
  window.addEventListener("resize", syncSheetFade);
}

/** Indice de défilement de la feuille (M-19) : #ss-fade n'apparaît que
 *  tant que du contenu reste sous la ligne de flottaison. */
function syncSheetFade() {
  const sc = $("ss-scroll");
  const fade = $("ss-fade");
  if (!sc || !fade) return;
  fade.hidden = sc.scrollHeight - sc.scrollTop - sc.clientHeight <= 4;
}

const dlg = () => $("dlg-session") as HTMLDialogElement;

/** Arme du bouton « Arrêter l'agent » : survit aux re-rendus live de la
 *  feuille (état session) — réarmé à chaque nouvelle ouverture. */
let killArmed = false;

/** Ouvre la feuille — rendue à l'ouverture puis rafraîchie par
 *  renderSessionBar tant qu'elle reste affichée. */
export function openSessionSheet() {
  if (!isAndroid() || !app.current || dlg().open) return;
  killArmed = false;
  // La zone défilante interne persiste entre ouvertures : repartir en haut.
  $("ss-scroll")?.scrollTo({ top: 0 });
  renderSheet();
  dlg().showModal();
  // Mesures de débordement impossibles tant que le dialog est fermé.
  syncSheetFade();
}

/** Re-rend la feuille si elle est ouverte (états/options/visibilités des
 *  actions suivent la meta live). Un champ en cours de saisie bloque le
 *  re-rendu — sinon le focus et le texte tapé seraient perdus. */
export function refreshSessionSheet() {
  if (!dlg().open) return;
  // Session disparue (kill depuis ailleurs, conn perdue) : une feuille
  // qui délègue à des contrôles d'une session morte n'a plus de sens.
  if (!app.current) { closeSheet(); return; }
  const ae = document.activeElement as HTMLElement | null;
  if (ae && dlg().contains(ae) && (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA")) return;
  renderSheet();
}

function closeSheet() {
  if (dlg().open) dlg().close();
}

function renderSheet() {
  const s = app.current;
  if (!s) return;
  renderHead(s);
  renderOpts();
  renderActs(s);
  syncSheetFade();
}

// ── En-tête : gemme + titre renommable + sous-ligne agent·conn·cwd ───────

function renderHead(s: SessionMeta) {
  const head = $("ss-head");
  const spin = s.state === "working" || s.state === "compacting";
  head.innerHTML =
    `<span class="ss-gem${spin ? " spin" : ""}" data-lint-ok title="${q(esc(sessionStateLabel(s.state, s.last_error)))}">${dotIcon(s.state, s.last_error)}</span>` +
    `<div id="ss-titles"><div id="ss-title-row">` +
    `<span id="ss-title">${esc(sessionDisplayTitle(s))}</span>` +
    `<button id="ss-rename" type="button" title="${esc(t("ctx_rename"))}" aria-label="${esc(t("ctx_rename"))}">${icon("edit")}</button>` +
    `</div><div id="ss-sub">${esc(subLine(s))}</div>${costChip(s)}</div>`;
  $("ss-rename").onclick = () => renameTitle(s);
}

/** Pastille consommation (#520) dans la feuille Session — parité
 *  mobile (#543) : même libellé formatConsumption et même infobulle
 *  cost_title que la pastille #chat-cost du header desktop, unité
 *  native du provider (devise ISO / ACU / credits). Absente = aucune
 *  source n'a rapporté → rien affiché (codex, vieilles sessions). */
function costChip(s: SessionMeta): string {
  const c = s.consumption;
  if (!c || !Number.isFinite(c.amount)) return "";
  const txt = formatConsumption(c.amount, c.unit);
  return `<span id="ss-cost" class="badge" title="${q(esc(t("cost_title", { amount: txt })))}">${esc(txt)}</span>`;
}

function subLine(s: SessionMeta): string {
  const parts = [s.agent];
  if (s.conn) parts.push(connLabel(s.conn));
  if (s.cwd) parts.push(s.cwd);
  // Erreur à reprise auto (#510) : compte à rebours dans la sous-ligne,
  // même vocabulaire « ↻ 4 min » que la sidebar.
  if (errorAutoRetry(s.state, s.last_error)) {
    const ra = autoRetryAt(s.state, s.last_error);
    parts.push(
      ra != null
        ? t("sess_retry_in", { d: fmtDur(ra - Date.now() / 1000) })
        : t("sess_st_retry"),
    );
  }
  // Jauge desktop = « Contexte N % » + barre : sous-ligne = tokens
  // exacts (.ctx-tok), pas le libellé pourcentage.
  const ctx = $("chat-ctx");
  const ctxTok = ctx.querySelector(".ctx-tok")?.textContent || ctx.textContent;
  if (!ctx.hidden && ctxTok) parts.push(ctxTok);
  return parts.join(" · ");
}

/** Renommage inline du titre — même flux que le dblclick de #chat-title
 *  et la ligne sidebar : input → Enter/blur sauvegarde via
 *  rename_session, Escape annule. */
function renameTitle(s: SessionMeta) {
  const tl = $("ss-title");
  const inp = document.createElement("input");
  inp.id = "ss-title-edit";
  inp.value = s.title;
  tl.replaceWith(inp);
  inp.focus();
  inp.select();
  let finished = false;
  const done = (save: boolean) => {
    if (finished) return;
    finished = true;
    const v = inp.value.trim();
    inp.replaceWith(tl);
    if (!save || !v || v === s.title) return;
    void call("rename_session", { session: s.id, title: v, conn: s.conn })
      .then(() => {
        s.title = v;
        if (app.current?.id === s.id) app.current.title = v;
        deps.onRenamed();
        refreshSessionSheet();
      })
      .catch((e) => showErr(String(e)));
  };
  inp.addEventListener("keydown", (e) => {
    if (e.key === "Enter") done(true);
    if (e.key === "Escape") done(false);
  });
  inp.addEventListener("blur", () => done(true));
}

// ── Options : miroir des contrôles de #chat-opts, dans leur ordre ───────
// Le rendu libellé des sections est partagé avec le panneau desktop
// « Réglages de l'agent » (features/opts-mirror.ts).

function renderOpts() {
  const host = $("ss-opts");
  renderOptsMirror(host, {
    // Fusion : le dialogue s'ouvre par le handler du select — la feuille
    // doit être refermée AVANT (deux modales ne se recouvrent pas).
    beforePick: (v) => { if (v === "__fusion") closeSheet(); },
    afterPick: () => refreshSessionSheet(),
  });
  // « Bypass Permissions » actif : bandeau d'alerte en tête de feuille —
  // la confirmation à l'activation ne suffit pas, l'état doit rester
  // visible tant que le mode tourne (miroir de la pastille desktop).
  // Ajouté APRÈS le miroir : renderOptsMirror reconstruit host.innerHTML.
  if (sessionBypass(app.current)) {
    const w = document.createElement("div");
    w.className = "ss-bypass";
    w.innerHTML = `${icon("warn")}<span>${esc(t("bypass_banner"))}</span>`;
    host.prepend(w);
  }
  // « Protection quota » (#544) — même section que le panneau desktop.
  mountQuotaProtect(host);
}

// ── Actions : grille adaptative + ligne danger ───────────────────────────

/** Mêmes entrées et mêmes conditions que l'ancien menu ⋮ du chat. */
function actionItems(s: SessionMeta): SheetItem[] {
  const c = s.conn ?? "default";
  const items: SheetItem[] = [
    { icon: "search", label: t("search_title"), fn: () => deps.openSearch() },
  ];
  if (deps.firstPostCapable(c))
    items.push({ icon: "top", label: t("first_post"), fn: () => $("btn-first").click() });
  if (deps.pinCapable(c))
    items.push({ icon: "pin", label: t("pins_title"), fn: () => $("btn-pins").click() });
  if (deps.stepsCapable(c))
    items.push({ icon: "steps", label: t("steps_title"), fn: () => $("btn-steps").click() });
  if (deps.termSupported())
    items.push({ icon: "terminal", label: t("term_title"), fn: () => $("btn-term").click() });
  items.push({ icon: "folder", label: t("files_title"), fn: () => $("btn-files").click() });
  items.push({ icon: "search", label: t("qo_open_path"), fn: () => deps.openPath() });
  if (!app.alive && s.state !== "starting")
    items.push({ icon: "play", label: t("resume"), fn: () => $("btn-resume").click() });
  // « Ré-authentifier » (item #402) : le header desktop cache ses
  // boutons sur Android — l'entrée vit dans cette feuille, même
  // condition (error:auth + capability auth_agents).
  if (s.last_error?.kind === "auth" && deps.authCapable(c))
    items.push({ icon: "key", label: t("auth_btn"), fn: () => deps.openAuth(s) });
  if (s.state === "starting" && s.native_session_id)
    items.push({ icon: "refresh", label: t("fresh_ctx"), fn: () => $("btn-fresh").click() });
  if (app.alive)
    items.push({ icon: "sleep", label: t("ctx_sleep"), fn: () => $("btn-sleep").click() });
  items.push({ icon: "refresh", label: t("refresh_title"), fn: () => $("btn-refresh").click() });
  return items;
}

function renderActs(s: SessionMeta) {
  const host = $("ss-acts");
  host.innerHTML = "";
  const lab = document.createElement("div");
  lab.className = "ss-label";
  lab.textContent = t("ss_actions");
  host.appendChild(lab);
  const grid = document.createElement("div");
  grid.className = "ss-grid";
  for (const it of actionItems(s)) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "ss-act";
    b.innerHTML = (it.icon ? icon(it.icon) : "") + `<span>${esc(it.label)}</span>`;
    b.onclick = () => { closeSheet(); it.fn(); };
    grid.appendChild(b);
  }
  host.appendChild(grid);
  // « Arrêter l'agent » — destructif → double-tap armé (même motif que
  // ctx_exit dans le menu session de la sidebar). L'arme vit dans un
  // flag module (killArmed) : un re-rendu live reconstruit ce bouton —
  // dataset.armed serait perdu et le premier tap devrait être refait.
  const kill = document.createElement("button");
  kill.type = "button";
  kill.className = "ss-danger";
  kill.innerHTML = `${icon("stop")}<span>${esc(killArmed ? t("ss_kill_confirm") : t("ctx_exit"))}</span>`;
  if (killArmed) kill.dataset.armed = "1";
  kill.onclick = () => {
    const lbl = kill.querySelector("span")!;
    if (!kill.dataset.armed) {
      killArmed = true;
      kill.dataset.armed = "1";
      lbl.textContent = t("ss_kill_confirm");
      return;
    }
    closeSheet();
    // Kill volontaire en starting : pas un échec de spawn à toaster.
    app.spawnWatch.delete(s.id);
    void call("kill_session", { session: s.id, conn: s.conn })
      .then(() => deps.refreshSidebar())
      .catch((e) => showErr(String(e)));
  };
  host.appendChild(kill);
}
