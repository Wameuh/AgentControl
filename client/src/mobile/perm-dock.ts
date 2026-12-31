// ---------------------------------------------------------------------------
// Dock de permission (S3) : carte ancrée au-dessus du composer tant qu'une
// permission ou une question attend une réponse — plus besoin de chercher
// la carte dans le fil. Les boutons du dock délèguent aux boutons réels
// de la carte (le RPC respond reste dans renderPermission/renderQuestion).
// ---------------------------------------------------------------------------

import { $, esc } from "../core/dom";
import { app } from "../core/state";
import { t } from "../i18n";
import { icon } from "../ui/icons";
import { findPending } from "./pending";
import {
  permPrimaryIndex,
  sortPermOptions,
} from "../features/perm";

type JumpFn = (seq: number) => Promise<boolean>;

let jumpToSeq: JumpFn;
let idx = 0;
let lastCount = 0;
let lastSid: string | null = null;
let lastRid: string | null = null;
/** Saisie du dock question par rid — préservée à travers les re-rendus
 *  (mutations du fil sans rapport) et la navigation ‹/›. */
const savedQ = new Map<string, string>();

/** Hauteur du dock exposée en CSS var — #btn-bottom reste au-dessus. */
function setDockH(d: HTMLElement) {
  document.body.style.setProperty(
    "--dock-h", d.hidden ? "0px" : `${d.offsetHeight}px`);
}

export function initPermDock(jump: JumpFn) {
  jumpToSeq = jump;
  // Les cartes perm vivent dans #events et passent .done à la résolution —
  // observer enfants + changements de classe, regroupés par rAF.
  let queued = false;
  const mo = new MutationObserver(() => {
    if (queued) return;
    queued = true;
    requestAnimationFrame(() => { queued = false; sync(); });
  });
  mo.observe($("events"), {
    childList: true,
    subtree: true,
    attributes: true,
    attributeFilter: ["class"],
  });
}

function dock() { return $("perm-dock"); }

function pendingCards(): HTMLElement[] {
  return [...$("events").querySelectorAll<HTMLElement>(".ev.perm[data-req]:not(.done)")];
}

function sync() {
  const d = dock();
  const cards = pendingCards();
  // Le dock est la surface actionnable : les cartes permission du fil
  // se réduisent à un rappel tant qu'il est affiché — jamais deux
  // copies de la même demande avec deux ordres. (Seules les questions
  // à formulaire structuré .q-form, hors de portée du dock, gardent
  // leur formulaire complet dans le fil.)
  const willShow = cards.length > 0 || app.current?.state === "waiting_input";
  // Une carte peut être repliée (.pd-owned) quand le dock la prend en
  // charge : permissions toujours ; questions seulement si le dock sait
  // y répondre (saisie libre simple — le formulaire structuré .q-form
  // reste dans le fil, le dock n'affiche alors qu'un bouton « Afficher »).
  const dockable = (c: HTMLElement) =>
    !c.classList.contains("question") ||
    (!!c.querySelector(".q-input") && !c.querySelector(".q-form"));
  for (const c of $("events").querySelectorAll<HTMLElement>(
    ".ev.perm[data-req]:not(.done)")) {
    c.classList.toggle("pd-owned", willShow && dockable(c));
  }
  for (const c of $("events").querySelectorAll<HTMLElement>(".ev.perm.pd-owned")) {
    if (!willShow || c.classList.contains("done") || !dockable(c))
      c.classList.remove("pd-owned");
  }
  if (!cards.length) {
    // Aucune carte dans le DOM mais l'agent attend une saisie : la demande
    // est plus haut dans l'historique (paginée) → ligne « Afficher ».
    if (app.current?.state === "waiting_input") {
      idx = 0;
      lastRid = null;
      d.innerHTML =
        `<div class="pd-off">${icon("question")}<span>${esc(t("perm_dock_offscreen"))}</span>` +
        `<button type="button" class="pd-show">${esc(t("perm_dock_show"))}</button></div>`;
      d.querySelector<HTMLElement>(".pd-show")!.onclick = () => void showOffscreen();
      d.hidden = false;
      setDockH(d);
      return;
    }
    lastRid = null;
    d.hidden = true;
    setDockH(d);
    return;
  }
  // Une nouvelle demande remonte en tête (ordre DOM = chronologique) ;
  // la navigation ‹/› de l'utilisateur tient tant que le compte est stable.
  const sid = app.current?.id ?? null;
  if (sid !== lastSid || idx >= cards.length || cards.length > lastCount)
    idx = cards.length - 1;
  lastSid = sid;
  lastCount = cards.length;
  const card = cards[idx];
  d.hidden = false;
  // Saisie en cours dans le dock question : la préserver à travers les
  // re-rendus déclenchés par des mutations sans rapport du fil.
  const curQ = d.querySelector<HTMLInputElement>(".pd-qrow input");
  if (curQ && lastRid) savedQ.set(lastRid, curQ.value);
  // Sans request_id les cartes sont anonymes : une clé vide ferait
  // réinjecter la saisie d'une carte remplacée dans une autre.
  const rid = card.dataset.req ?? "";
  const prevQ = rid ? (savedQ.get(rid) ?? "") : "";
  lastRid = rid || null;
  // Ne garder que les saisies des rids encore affichées (file bornée).
  const liveRids = new Set(cards.map((c) => c.dataset.req ?? ""));
  for (const k of savedQ.keys()) if (!liveRids.has(k)) savedQ.delete(k);
  d.innerHTML = "";
  const node = card.classList.contains("question")
    ? renderQuestion(card, cards.length)
    : renderPerm(card, cards.length);
  d.appendChild(node);
  if (prevQ) {
    const inp = node.querySelector<HTMLInputElement>(".pd-qrow input");
    if (inp) inp.value = prevQ;
  }
  setDockH(d);
}

/** La demande est hors DOM : remonter à la carte via les derniers events. */
async function showOffscreen() {
  const s = app.current;
  if (!s) return;
  const reqs = await findPending(s);
  const target = reqs[reqs.length - 1];
  if (target) void jumpToSeq(target.seq);
  else {
    // Résolue entre-temps sans mutation #events : la ligne ne doit pas
    // rester en façade d'un no-op.
    dock().hidden = true;
    setDockH(dock());
  }
}

// ── Rendu ─────────────────────────────────────────────────────────────────

function head(card: HTMLElement, count: number, icn: "lock" | "question") {
  const h = document.createElement("div");
  h.className = "pd-head";
  // dataset.ptitle posé au rendu : textContent de .perm-title concatène
  // le chip kind au titre. Repli sur l'ancien chemin pour les cartes
  // rendues avant ce champ.
  const title = card.dataset.ptitle
    ?? card.querySelector(".perm-title")?.textContent?.trim() ?? "";
  const kind = card.querySelector(".perm-kind")?.textContent?.trim() ?? "";
  h.innerHTML = `${icon(icn)}<span class="pd-title">${esc(title)}</span>` +
    (kind ? `<span class="pd-kind">${esc(kind)}</span>` : "");
  if (count > 1) {
    const navd = document.createElement("span");
    navd.className = "pd-nav";
    navd.innerHTML =
      `<button type="button" class="pd-arrow" data-d="-1" aria-label="‹">${icon("chev-down", "pd-rot")}</button>` +
      `<span class="pd-count">${esc(t("perm_dock_count", { i: idx + 1, n: count }))}</span>` +
      `<button type="button" class="pd-arrow" data-d="1" aria-label="›">${icon("chev-down")}</button>`;
    for (const a of navd.querySelectorAll<HTMLButtonElement>(".pd-arrow")) {
      a.onclick = () => { idx = (idx + Number(a.dataset.d) + count) % count; sync(); };
    }
    h.appendChild(navd);
  }
  // Tap sur le titre → remonter à la carte dans le fil.
  h.querySelector<HTMLElement>(".pd-title")!.onclick = () =>
    card.scrollIntoView({ block: "center" });
  return h;
}

function renderPerm(card: HTMLElement, count: number): HTMLElement {
  const w = document.createElement("div");
  w.className = "pd-card";
  // Envoi du respond en vol côté carte : le dock suit — boutons
  // désactivés, pas de second clic (le RPC reste sur la carte).
  const pending = card.classList.contains("pending");
  if (pending) w.classList.add("pending");
  w.appendChild(head(card, count, "lock"));
  const detail = card.querySelector(".perm-detail")?.textContent;
  if (detail) {
    const det = document.createElement("details");
    det.className = "pd-detail";
    det.innerHTML = `<summary>${esc(detail.split("\n")[0].slice(0, 80))}</summary><pre>${esc(detail)}</pre>`;
    w.appendChild(det);
  }
  const opts = document.createElement("div");
  opts.className = "pd-opts";
  // Même ordre que la carte « À traiter » de l'accueil (sortPermOptions) :
  // refus à gauche, allow_once à droite en action principale (accent).
  // Le type vient de data-kind (renderPermission), pas de l'ordre du DOM :
  // un agent qui annonce « toujours » en premier ne doit pas le mettre
  // sous le pouce. Sans allow_once, aucune action n'est mise en avant.
  const orig = [...card.querySelectorAll<HTMLButtonElement>(".perm-opts button")];
  const ordered = sortPermOptions(orig.map((o) => ({
    o,
    kind: o.dataset.kind ?? (o.classList.contains("btn-reject") ? "reject" : ""),
    option_id: o.dataset.oid,
  })));
  // Même action principale que la carte du fil : allow_once en dernier
  // (trié), plein accent — permPrimaryIndex calcule le repli.
  const primaryIdx = permPrimaryIndex(ordered);
  ordered.forEach(({ o }, i) => {
    const b = document.createElement("button");
    b.type = "button";
    // Libellé déjà localisé par kind côté carte (features/perm) —
    // jamais le texte brut de l'agent.
    b.textContent = o.textContent;
    const tip = o.title;
    if (tip) b.title = tip;
    b.className = o.classList.contains("btn-reject") ? "btn-reject" : "btn-allow";
    if (i === primaryIdx) b.classList.add("pd-primary");
    b.disabled = pending;
    b.onclick = () => o.click(); // le RPC respond reste côté carte
    opts.appendChild(b);
  });
  w.appendChild(opts);
  return w;
}

function renderQuestion(card: HTMLElement, count: number): HTMLElement {
  const w = document.createElement("div");
  w.className = "pd-card pd-question";
  const pending = card.classList.contains("pending");
  if (pending) w.classList.add("pending");
  w.appendChild(head(card, count, "question"));
  // Formulaire structuré (.q-form — AskUserQuestion…) : ses champs
  // libres portent aussi .q-input (.q-free), donc on détecte le
  // formulaire par .q-form — pas de réponse rapide au pouce, on amène
  // à la carte dans le fil.
  const origInput = card.querySelector<HTMLInputElement>(".q-input:not(.q-free)");
  if (card.querySelector(".q-form") || !origInput) {
    const show = document.createElement("button");
    show.type = "button";
    show.className = "btn-allow pd-primary pd-showq";
    show.textContent = t("perm_dock_show");
    show.onclick = () =>
      card.scrollIntoView({ block: "center", behavior: "smooth" });
    w.appendChild(show);
    return w;
  }
  const row = document.createElement("div");
  row.className = "pd-qrow";
  const inp = document.createElement("input");
  inp.placeholder = origInput.placeholder;
  inp.disabled = pending;
  const ans = document.createElement("button");
  ans.type = "button";
  ans.className = "btn-allow pd-primary";
  ans.textContent = card.querySelector(".btn-allow")?.textContent ?? "";
  ans.disabled = pending;
  ans.onclick = () => {
    origInput.value = inp.value;
    card.querySelector<HTMLButtonElement>(".btn-allow")?.click();
  };
  inp.addEventListener("keydown", (e) => {
    if (e.key === "Enter") ans.click();
  });
  const ign = document.createElement("button");
  ign.type = "button";
  ign.className = "btn-reject";
  ign.textContent = card.querySelector(".btn-reject")?.textContent ?? "";
  ign.disabled = pending;
  ign.onclick = () => card.querySelector<HTMLButtonElement>(".btn-reject")?.click();
  row.append(inp, ign, ans);
  w.appendChild(row);
  return w;
}
