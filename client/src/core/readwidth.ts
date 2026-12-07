// ---------------------------------------------------------------------------
// Largeur de la colonne de lecture (#457) : préférence LOCALE (localStorage
// "ac-read-w"), jamais un réglage démon — chaque client choisit sa largeur.
// La valeur stockée est une longueur CSS : "900px" (défaut ~72 ch), "1200px",
// "100%" (pleine largeur — choix assumé, la lecture se dégrade au-delà de
// ~110 ch) ou un px libre posé par la poignée de drag (#read-col-grip).
// Deux variables pilotent le CSS : --read-col-w (max-width de la colonne,
// chat.css) et --read-col-h (sa moitié, pour le positionnement des éléments
// accrochés au bord — #btn-bottom).
// ---------------------------------------------------------------------------

import { $ } from "./dom";

export const READ_W_KEY = "ac-read-w";
/** Plancher de la poignée : en dessous la lecture et le composer deviennent
 *  ingérables (le réglage « confort » reste le défaut à 900 px). */
export const READ_W_MIN = 560;
/** Sous cette largeur de zone chat, la colonne est déjà quasi pleine —
 *  la poignée n'a plus de marge à mordre, on la masque. */
const GRIP_MIN_CHAT = 700;
const RX = /^(\d+(?:\.\d+)?)(px|%)$/;

export const READ_W_PRESETS = ["900px", "1200px", "100%"] as const;

export const isReadWidthCss = (v: string) => RX.test(v);

export function readWidthCss(): string {
  const v = localStorage.getItem(READ_W_KEY);
  return v !== null && RX.test(v) ? v : "900px";
}

/** Largeur effective en px : un % (ou une valeur invalide) = conteneur. */
function widthPx(css: string, containerW: number): number {
  const m = RX.exec(css);
  if (!m || m[2] === "%") return containerW;
  return Math.min(parseFloat(m[1]), containerW);
}

/** Moitié de la largeur pour les calculs `50% - …` du CSS — même unité. */
function halfOf(css: string): string {
  const m = RX.exec(css);
  if (!m) return "450px";
  return `${parseFloat(m[1]) / 2}${m[2]}`;
}

/** Applique la largeur (variables CSS) et la persiste sauf `persist=false`
 *  (aperçu live des Réglages, pattern staging #190). "900px" = défaut :
 *  la clé est retirée plutôt que figée. */
export function applyReadWidth(css = readWidthCss(), persist = true) {
  const root = document.documentElement;
  root.style.setProperty("--read-col-w", css);
  root.style.setProperty("--read-col-h", halfOf(css));
  if (persist) {
    if (css === "900px") localStorage.removeItem(READ_W_KEY);
    else localStorage.setItem(READ_W_KEY, css);
  }
  placeReadColGrip();
}

// --- Poignée de drag ---------------------------------------------------------

const GRIP_HIT = 14; // zone de saisie — le filet visible est plus étroit

function chatEl() {
  return $("chat") as HTMLElement;
}

function colEl() {
  return $("events") as HTMLElement;
}

/** Positionne la poignée dans la MARGE à droite de la colonne : ancrée sur
 *  le bord droit de #events, jamais sur sa scrollbar (9 px rendue dans le
 *  bord droit du conteneur scrollable — une poignée centrée sur le bord la
 *  masquerait presque entièrement). Bornée au chat : en « pleine largeur »
 *  (marge nulle) elle glisse sur le padding droit du contenu et reste
 *  saisissable pour rétrécir. Masquée sous GRIP_MIN_CHAT et sur Android.
 *  Ses bornes verticales = le viewport de #events exactement (ni la barre
 *  de recherche, ni le composer). */
export function placeReadColGrip() {
  const grip = $("read-col-grip") as HTMLElement | null;
  if (!grip) return;
  if (document.body.classList.contains("android")) {
    grip.hidden = true;
    return;
  }
  const chat = chatEl();
  const col = colEl();
  const chr = chat.getBoundingClientRect();
  if (chr.width < GRIP_MIN_CHAT) {
    grip.hidden = true;
    return;
  }
  const er = col.getBoundingClientRect();
  // Largeur de la scrollbar de #events (rect border-box − clientWidth ;
  // 0 sur les scrollbars overlay). La zone de saisie évite toujours ses
  // 9 px : dans la marge quand elle existe, sinon dans le padding droit
  // de la colonne, à gauche de la scrollbar — y compris en « Pleine
  // largeur » où la marge est nulle.
  const sbw = Math.max(0, er.width - col.clientWidth);
  const margin = chr.right - er.right;
  const leftEdge =
    margin >= GRIP_HIT + 2
      ? er.right
      : Math.max(er.right - sbw - GRIP_HIT - 2, chr.left + 2);
  grip.style.left = `${leftEdge - chr.left}px`;
  grip.style.top = `${er.top - chr.top}px`;
  grip.style.bottom = "auto";
  grip.style.height = `${er.height}px`;
  grip.hidden = false;
  // Valeur « live » (drag en cours = variables posées sans persistance) :
  // la lecture inline prime sur la préférence enregistrée.
  const cur =
    document.documentElement.style.getPropertyValue("--read-col-w").trim() ||
    readWidthCss();
  grip.setAttribute("aria-valuemin", String(READ_W_MIN));
  grip.setAttribute("aria-valuemax", String(Math.round(chr.width)));
  grip.setAttribute(
    "aria-valuenow",
    String(Math.round(widthPx(cur, chr.width))),
  );
}

/** Câble la poignée : drag horizontal (aperçu live, persisté au
 *  relâchement), flèches ±20 px / ±100 px avec Maj, Home/End = bornes. */
export function initReadColGrip() {
  const grip = $("read-col-grip") as HTMLElement | null;
  if (!grip) return;
  const chat = chatEl();
  const col = colEl();

  /** Drag en cours : géométrie figée au pointerdown — le bord droit de la
   *  colonne doit suivre le curseur 1:1 (grabDX = décalage de saisie dans
   *  la poignée), d'où une largeur = 2 × (bord − centre) pour une colonne
   *  centrée : le dx souris déplace le bord de dx et la largeur de 2·dx. */
  let drag: {
    chatLeft: number;
    chatW: number;
    grabDX: number;
    startX: number;
    moved: boolean;
  } | null = null;

  /** px → longueur stockée : au conteneur (−8 px de hisse) = pleine largeur. */
  const cssFromWidth = (w: number, chatW: number) =>
    w >= chatW - 8 ? "100%" : `${Math.round(w)}px`;

  /** Valeur « live » = ce que le dernier pointermove a posé sur la racine,
   *  relue plutôt que recalculée pour coller exactement à l'aperçu. */
  const liveCss = () =>
    getComputedStyle(document.documentElement)
      .getPropertyValue("--read-col-w")
      .trim() || readWidthCss();

  grip.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    grip.setPointerCapture(e.pointerId);
    const er = col.getBoundingClientRect();
    const chr = chat.getBoundingClientRect();
    drag = {
      chatLeft: chr.left,
      chatW: chr.width,
      grabDX: e.clientX - er.right,
      startX: e.clientX,
      moved: false,
    };
    grip.classList.add("drag");
  });

  grip.addEventListener("pointermove", (e) => {
    if (!drag) return;
    // Bord droit visé = curseur − offset de saisie ; colonne centrée :
    // largeur = 2 × distance du bord au bord gauche du chat ramenée au
    // centre — soit 2·(bord droit − chatLeft) − chatW.
    const edgeFromLeft = e.clientX - drag.grabDX - drag.chatLeft;
    const w = Math.min(
      Math.max(2 * edgeFromLeft - drag.chatW, READ_W_MIN),
      drag.chatW,
    );
    if (Math.abs(e.clientX - drag.startX) > 2) drag.moved = true;
    // Aperçu live : variables posées, persistance au relâchement.
    const css = cssFromWidth(w, drag.chatW);
    const root = document.documentElement;
    root.style.setProperty("--read-col-w", css);
    root.style.setProperty("--read-col-h", halfOf(css));
    placeReadColGrip();
  });

  const endDrag = (e: PointerEvent) => {
    if (!drag) return;
    const moved = drag.moved;
    drag = null;
    grip.classList.remove("drag");
    if (moved && e.type === "pointerup") applyReadWidth(liveCss(), true);
    else applyReadWidth(readWidthCss(), false);
  };
  grip.addEventListener("pointerup", endDrag);
  grip.addEventListener("pointercancel", endDrag);

  grip.addEventListener("keydown", (e) => {
    const step = e.shiftKey ? 100 : 20;
    const chr = chat.getBoundingClientRect();
    const base = widthPx(readWidthCss(), chr.width);
    let w: number;
    if (e.key === "ArrowRight") w = base + step;
    else if (e.key === "ArrowLeft") w = base - step;
    else if (e.key === "Home") w = READ_W_MIN;
    else if (e.key === "End") w = chr.width;
    else return;
    e.preventDefault();
    applyReadWidth(
      cssFromWidth(Math.min(Math.max(w, READ_W_MIN), chr.width), chr.width),
      true,
    );
  });

  // Repositionnement : #chat suit les changements de largeur (fenêtre,
  // sidebar) ; #events suit les changements de hauteur/bord (composer
  // qui grandit à la frappe, barre de recherche, panneaux file/épinglés/
  // étapes) — sans ça la poignée garderait des bornes périmées et
  // déborderait dans ces zones.
  const ro = new ResizeObserver(placeReadColGrip);
  ro.observe(chat);
  ro.observe(col);
  window.addEventListener("resize", placeReadColGrip);
  placeReadColGrip();
}
