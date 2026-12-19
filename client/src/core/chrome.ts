// ---------------------------------------------------------------------------
// Environnement applicatif : plateforme (Android/desktop), thème, fond,
// fenêtre custom (drag, min/max/close), ouverture de liens externes.
// ---------------------------------------------------------------------------

import { invoke, isWeb } from "./bridge";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { gemSVG } from "../crystal";
import { t } from "../i18n";
import { icon } from "../ui/icons";
import { $ } from "./dom";
import { connLabel } from "./conn";
import { copyText, logUi, notify } from "./dom";

const mesh = (window as {
  MeshBackground?: {
    setMood: (m: string, o: object) => void;
    setAnimated: (on: boolean, persist?: boolean) => void;
    isAnimated: () => boolean;
    getMood?: () => { base: number[]; light: number[]; agent: number[] };
  };
}).MeshBackground;
export const bgMood = () => (document.documentElement.classList.contains("light") ? "paper" : "sand");

/* Sonde de résolution couleur : getPropertyValue rend les tokens bruts
   (les var() sont substitués, pas les color-mix) — seule une vraie
   propriété donne la valeur utilisée. Réutilisée par le mesh (triplets
   canvas) et le thème xterm (chaîne résolue). */
let probeEl: HTMLElement | null = null;
function cssColor(varName: string): string {
  if (!probeEl) {
    probeEl = document.createElement("i");
    probeEl.style.display = "none";
    document.body.appendChild(probeEl);
  }
  probeEl.style.color = "";
  probeEl.style.color = `var(${varName})`;
  return getComputedStyle(probeEl).color;
}
/** --var résolue → [r, g, b] 0-255 (« rgb(…) » direct ; « color(srgb …) » = 0-1).
 *  null si la var n'existe pas — la sonde hériterait sinon une couleur
 *  légitime (faux positif silencieux). */
function rgbOf(varName: string): number[] | null {
  if (!getComputedStyle(document.documentElement)
        .getPropertyValue(varName).trim()) return null;
  const v = cssColor(varName);
  const nums = v.match(/[\d.]+/g)?.map(Number);
  if (!nums || nums.length < 3) return null;
  const f = v.startsWith("color(") ? 255 : 1;
  return nums.slice(0, 3).map((n) => Math.round(n * f));
}
/** --var résolue en « rgb(r, g, b) » — sûre pour canvas (xterm). */
export function themeRgb(varName: string): string | null {
  const rgb = rgbOf(varName);
  return rgb ? `rgb(${rgb[0]}, ${rgb[1]}, ${rgb[2]})` : null;
}

// Couleurs du mesh = palette résolue courante (--bg + --accent, dérivés
// du thème en base.css). Conservées en état : tout appel meshSetMood les
// repasse — sinon un update « agents » écraserait la teinte d'accent.
let meshColors: { base?: number[]; light?: number[]; agentTint?: number[] } = {};
// Fond figé (« Fond animé » off) : pas de repaint — mais la cible de mood
// suit quand même (freeze) pour que la réactivation reparte à jour.
export const meshSetMood = (o: object) => {
  const freeze = mesh?.isAnimated() === false;
  mesh?.setMood(bgMood(), { ...meshColors, ...(freeze ? { freeze } : {}), ...o });
};
/** [r,g,b] 0-255 → [h 0-360, s 0-100, l 0-100]. */
function rgbToHsl([r, g, b]: number[]): [number, number, number] {
  r /= 255; g /= 255; b /= 255;
  const max = Math.max(r, g, b), min = Math.min(r, g, b);
  const l = (max + min) / 2;
  if (max === min) return [0, 0, l * 100];
  const d = max - min;
  const s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
  const h = max === r ? ((g - b) / d + (g < b ? 6 : 0))
    : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
  return [h * 60, s * 100, l * 100];
}
/** [h 0-360, s 0-100, l 0-100] → [r,g,b] 0-255. */
function hslToRgb([h, s, l]: number[]): number[] {
  h /= 360; s /= 100; l /= 100;
  if (s === 0) { const v = Math.round(l * 255); return [v, v, v]; }
  const q = l < 0.5 ? l * (1 + s) : l + s - l * s;
  const p = 2 * l - q;
  const chan = (t: number) => {
    if (t < 0) t += 1;
    if (t > 1) t -= 1;
    if (t < 1 / 6) return p + (q - p) * 6 * t;
    if (t < 1 / 2) return q;
    if (t < 2 / 3) return p + (q - p) * (2 / 3 - t) * 6;
    return p;
  };
  return [chan(h + 1 / 3), chan(h), chan(h - 1 / 3)].map((n) => Math.round(n * 255));
}
/** Teinte des lumières « agents » dérivée de l'accent — même pipeline que
 *  la palette de surfaces (#43) : petite rotation analogue, désaturation
 *  et assombrissement (deltas proches de ceux des presets, qui décalent
 *  la lumière principale vers une teinte voisine plus sourde). Reste dans
 *  la famille de l'accent : rouge → facettes rouges, jamais de vert. */
function meshAgentRgb(light: number[]): number[] {
  const [h, s, l] = rgbToHsl(light);
  return hslToRgb([(h - 30 + 360) % 360, s * 0.55, l * 0.93]);
}
/** Profondeur du résidu en lumière « négative » (thème clair) : la
 *  facette converge vers `base×(1−k) + accent×DEPTH×k` — DEPTH 0.6
 *  garde un voile accentué sobre, jamais saturé. */
const PAPER_DEPTH = 0.6;

/** Re-lit la palette résolue et la pousse au mesh : sa lumière principale
 *  = accent (thème, ou couleur de connexion quand l'instance est liée),
 *  sa base = --bg dérivé. « sauge » retombe pile sur les presets.
 *  Appel direct à setMood (pas meshSetMood) : changement de couleur
 *  explicite → repaint immédiat même quand l'animation est off — le
 *  freeze n'est que pour les mises à jour de fond (compteur agents). */
function syncMeshAccent() {
  const base = rgbOf("--bg");
  const light = rgbOf("--accent");
  if (base && light) {
    meshColors = { base, light };
    // Accent choisi (classe theme-*) : la teinte des lumières agents suit
    // l'accent — sinon elles resteraient sur le vert des presets et les
    // facettes tourneraient vert sous un accent rouge. Accent par défaut :
    // le preset bicolore sable/sauge (identité app) est conservé —
    // sauf en intensité forte (accent-strong), où « sauge » devient une
    // olive saturée dérivée comme les autres accents.
    const themed = [...document.documentElement.classList]
      .some((c) => c.startsWith("theme-") || c === "accent-strong");
    if (themed) meshColors.agentTint = meshAgentRgb(light);
    // Thème clair (« paper », mood.dark) : la couleur des lumières est
    // SOUSTRAITE de la base (sgn<0 dans mesh-bg#shade) — envoyer
    // l'accent brut fait tourner le résidu vers sa complémentaire
    // (violet → facettes VERTES, rouge → cyan…). On envoie la couleur
    // à soustraire pour que le résidu reste dans la famille de
    // l'accent : light = base − accent×DEPTH → facet ≈ base(1−k) +
    // accent×DEPTH×k. Accent par défaut non touché : le preset paper
    // (sepia → résidu gris-bleu) est son rendu voulu.
    if (themed && bgMood() === "paper") {
      const neg = (c: number[]) =>
        base.map((b, i) => Math.max(0, Math.round(b - c[i] * PAPER_DEPTH)));
      meshColors.light = neg(light);
      if (meshColors.agentTint) meshColors.agentTint = neg(meshColors.agentTint);
    }
  }
  mesh?.setMood(bgMood(), { ...meshColors, intensity: 0.55 });
}

/** Thème persisté — « dark » si absent ou inconnu (défaut du boot). */
export const themePref = (): "dark" | "light" =>
  localStorage.getItem("ac-theme") === "light" ? "light" : "dark";

export function applyTheme(name: "dark" | "light", persist = true) {
  document.documentElement.classList.toggle("light", name === "light");
  if (persist) localStorage.setItem("ac-theme", name);
  // La palette dérivée dépend du mode : recalcul après le toggle.
  syncMeshAccent();
  // Barres système Android (Y4) : icônes sombres en thème clair, claires
  // en thème sombre — plugin natif ac-device ; erreurs avalées (web,
  // plugin indisponible). Desktop inchangé.
  if (android) {
    void invoke("plugin:ac-device|set_system_bars", {
      light: name === "light",
    }).catch(() => {});
  }
}

// Couleur d'accent — dimension orthogonale à dark/light (cf. styles/base.css).
// « sauge » = défaut, famille khaki/olive de la gemme neutre (identité app).
export type Accent = "sage" | "gold" | "grey" | "violet" | "red";
const ACCENTS: Accent[] = ["sage", "gold", "grey", "violet", "red"];

/** Accent valide ou undefined — validation d'un champ libre (cfg conn). */
export const accentOf = (v: unknown): Accent | undefined =>
  (ACCENTS as string[]).includes(v as string) ? (v as Accent) : undefined;

/** Accent persisté, « sage » si absent ou inconnu. */
export function accentPref(): Accent {
  const v = localStorage.getItem("ac-accent");
  return (ACCENTS as string[]).includes(v ?? "") ? (v as Accent) : "sage";
}

/** Accent réellement appliqué à l'UI — les classes theme-* reflètent
 *  applyAccent, donc la couleur de connexion et l'aperçu stagé des
 *  réglages sont couverts ; « sage » (aucune classe) par défaut. */
export function currentAccent(): Accent {
  const cl = document.documentElement.classList;
  for (const a of ACCENTS) if (a !== "sage" && cl.contains(`theme-${a}`)) return a;
  return "sage";
}

/** Applique l'accent ; `persist:false` pour un accent temporaire (couleur
 *  de connexion — le réglage global ac-accent n'est pas écrasé). */
export function applyAccent(name: Accent, persist = true) {
  const el = document.documentElement;
  for (const a of ACCENTS) if (a !== "sage") el.classList.toggle(`theme-${a}`, name === a);
  if (persist) localStorage.setItem("ac-accent", name);
  syncMeshAccent();
}

// Intensité d'accent — dimension orthogonale (classe :root.accent-strong,
// cf. base.css) : « douce » = défaut, « forte » = variantes saturées.
export const accentStrongPref = (): boolean =>
  localStorage.getItem("ac-accent-strong") === "1";

/** Applique l'intensité ; indépendante de l'accent actif (global ou
 *  couleur de connexion) — la classe n'est jamais retirée par
 *  applyAccent. */
export function applyAccentStrong(on: boolean, persist = true) {
  document.documentElement.classList.toggle("accent-strong", on);
  if (persist) localStorage.setItem("ac-accent-strong", on ? "1" : "0");
  syncMeshAccent();
}

/** Chrome par connexion liée (modèle multi-instances : 1 instance = 1
 *  connexion) : accent propre à la conn (sinon celui des réglages),
 *  liseré d'identification (:root.conn-tinted, styles/layout.css) et
 *  titre de fenêtre « AgentControl — hôte » (taskbar + titlebar custom).
 *  Arbitrage couleur : la couleur de connexion DEVIENT l'accent de
 *  l'instance — elle a la priorité sur l'accent global partout (palette
 *  de surfaces et fond mesh inclus), ce qui fait de toute la fenêtre
 *  l'identifiant visuel de la connexion. Sans couleur de conn, l'accent
 *  global des réglages s'applique.
 *  conn = clé connKey ; null = aucune connexion liée (retour au neutre). */
/** Accent stagé dans les réglages (#190) : choisi en aperçu mais pas
 *  encore enregistré. Il prime sur la préférence persistée comme repli
 *  dans applyConnChrome — la couleur de conn garde la priorité, donc
 *  l'aperçu montre le rendu tel qu'il sera après « Enregistrer ». */
let stagedAccent: Accent | null = null;
export const stageAccent = (a: Accent | null) => {
  stagedAccent = a;
};

export function applyConnChrome(conn: string | null, color?: Accent | null) {
  document.documentElement.classList.toggle("conn-tinted", !!color);
  applyAccent(color ?? stagedAccent ?? accentPref(), false);
  const label = conn && conn !== "web" ? ` — ${connLabel(conn)}` : "";
  const title = `AgentControl${label}`;
  document.title = title;
  const tt = $("titlebar-title");
  if (tt) tt.textContent = title;
  void appWin?.setTitle(title).catch(() => {});
}

/** « Fond animé » : setAnimated applique + persiste (propriétaire unique) ;
 *  `persist:false` pour un aperçu non enregistré (staging réglages). */
export function applyBgAnim(on: boolean, persist = true) {
  mesh?.setAnimated(on, persist);
}

/** État effectif du fond animé (résout ac-bganim / reduced-motion / Android). */
export const bgAnimOn = () => mesh?.isAnimated() ?? false;

/** Réglage « fond animé » persisté résolu comme au boot (absent → suit
 *  prefers-reduced-motion ; toujours off sous Android) — bgAnimOn reflète
 *  l'état live, impropre à re-lire la valeur enregistrée après un aperçu. */
export function bgAnimPrefOn(): boolean {
  const stored = localStorage.getItem("ac-bganim");
  const on =
    stored === null
      ? !window.matchMedia("(prefers-reduced-motion: reduce)").matches
      : stored === "1";
  return on && !isAndroid();
}

/** Gemme cristal : verte (neutral) = identité app ; dorée (human) = travail. */
export function initGems() {
  for (const id of ["titlebar-gem", "about-gem", "empty-gem"]) {
    const el = document.getElementById(id);
    if (el) el.innerHTML = gemSVG("neutral");
  }
  const cg = document.getElementById("chat-gem");
  if (cg) {
    cg.dataset.role = "human";
    cg.innerHTML = gemSVG("human");
  }
}

// Plateforme (android | windows | macos | linux) — gates UI mobile.
// Détection synchrone par UA (avant le resolve de platform()).
let android = /Android/i.test(navigator.userAgent);
export const isAndroid = () => android;
// Windows + Android : les schémas custom sont servis en
// http://<scheme>.localhost (pas <scheme>://…) — forme de l'URL acvideo.
let windows = /Windows/i.test(navigator.userAgent);
export const isWindows = () => windows;

/** L'app est-elle au premier plan ? Canal « seulement hors de l'app »
 *  (sons, notifications OS) et tick haptique. Desktop : le focus de la
 *  fenêtre — une fenêtre visible mais non focusée notifie quand même.
 *  Android : document.hasFocus() n'est pas fiable dans la WebView —
 *  visibilityState « visible » est le signal de foreground correct
 *  (hidden = arrière-plan). */
export const appInForeground = () =>
  android
    ? document.visibilityState === "visible"
    : document.hasFocus();

export function applyAndroidChrome() {
  // Pas de fenêtre à minimizer/drag sous Android : ⋮ seulement — le ☰
  // reste masqué depuis la phase 3 (le drawer a disparu : accueil plein
  // écran + barre basse + retour ←).
  $("tb-more").hidden = false;
  $("chat-more").hidden = false;
  ($("input") as HTMLTextAreaElement).enterKeyHint = "send";
  ($("input") as HTMLTextAreaElement).placeholder = t("input_ph_mobile");
  // Page fichiers → flèche retour. dataset.icon + innerHTML : déclaratif et
  // rendu d'un coup, quel que soit l'ordre avec hydrateIcons() du boot.
  $("file-close").dataset.icon = "back";
  $("file-close").innerHTML = icon("back");
  // Terminal plein écran (S5) : idem — le ✕ devient la flèche retour.
  $("btn-term-hide").dataset.icon = "back";
  $("btn-term-hide").innerHTML = icon("back");
  // Envoyer devient un rond ↑ : retirer data-i18n sinon applyStatic() le
  // réécrit en texte « Send » à chaque changement de langue (C1). L'aria-
  // label passe par data-i18n-aria pour suivre le changement de langue.
  const send = $("btn-send");
  delete send.dataset.i18n;
  send.dataset.i18nTitle = "send";
  send.innerHTML = icon("up");
  send.dataset.i18nAria = "send";
  send.setAttribute("aria-label", t("send"));
}

export function initPlatform() {
  // Web : le navigateur gère sa fenêtre — pas de chrome custom ni de
  // connexion multi-démons (le démon qui sert la page est celui piloté).
  if (isWeb) document.body.classList.add("web");
  invoke<string>("platform").then((p) => {
    android = p === "android";
    windows = p === "windows";
    document.body.classList.toggle("android", android);
    if (android) applyAndroidChrome();
  }).catch(() => {});
  document.body.classList.toggle("android", android);
  if (android) applyAndroidChrome();
}

/// Ouvre une URL externe (commande `open_url_ext` — plugin opener sous
/// le capot hors Linux ; le repli Linux vérifie les launchers et
/// propage l'échec). Avant : invoke muet `.catch(() => {})` — un
/// xdg-open absent ou sans handler par défaut laissait le clic mort
/// sans trace (#372). Désormais l'erreur va dans client.log et le lien
/// est copié avec un toast d'avertissement.
export async function shellOpen(url: string) {
  try {
    await invoke("open_url_ext", { url });
  } catch (e) {
    logUi("error", `open_url ${url} : ${e}`);
    await copyText(url).catch(() => {});
    notify("warn", t("link_open_failed"));
  }
}

/// Délégation globale des liens externes : les <a href> produits par le
/// rendu (format.ts : ulink, liens md, images cliquables) portent
/// target="_blank" — dans la webview wry sans newWindow handler, le clic
/// est mort (voire navigue la webview et perd l'app). Un listener document
/// en bubbling : les handlers d'élément tournent avant (flink, about-gh,
/// pin-tag…) et marquent e.defaultPrevented → skip ; sinon http(s) et
/// mailto passent par l'opener, les ancres #… gardent la navigation
/// par défaut et tout autre schéma (file:, agentcontrol:, javascript:,
/// relatif) est bloqué AVEC retour explicite — plus de webview
/// naviguée ni de clic muet. En mode web le même invoke aboutit à
/// window.open (bridge) : un seul chemin.
export function initExternalLinks() {
  document.addEventListener("click", (e) => {
    if (e.defaultPrevented) return;
    const a = (e.target as HTMLElement).closest?.("a[href]");
    const href = a?.getAttribute("href")?.trim() ?? "";
    if (!a || !href || href.startsWith("#")) return;
    e.preventDefault();
    if (/^(?:https?|mailto):/i.test(href)) {
      void shellOpen(href);
    } else {
      logUi("warn", `lien non externe bloqué : ${href}`);
      void copyText(href).catch(() => {});
      notify("warn", t("link_not_external"));
    }
  });
}

// Fenêtre custom (decorations: false) : drag natif via startDragging()
// explicite — pas de data-tauri-drag-region : son handler WRY n'est pas
// gardé par e.detail et relancerait un move-drag au double-clic (grab
// tué par toggleMaximize → curseur "main fermée" résiduel sous Wayland).
// En webview navigateur (isWeb), getCurrentWindow() lèverait — gardé.
const appWin = isWeb ? null : getCurrentWindow();

// dragDropEnabled:false → WebView2 garde AllowExternalDrop=true : un
// fichier OS droppé sur la fenêtre ferait naviguer la webview vers
// file:///… — on avale les drops de fichiers au niveau window (les
// cibles internes ont déjà traité les leurs en amont). Types couverts :
// « Files » (navigateur/Tauri) ET les drags URI (text/uri-list,
// x-special/gnome-copied-files) — le gestionnaire de fichiers Linux
// n'expose pas « Files » (#257). Le drop n'est avalé que sur cible non
// éditable : sur une zone texte il est laissé passer pour que l'URI
// s'insère (comportement composer) — sans ça, un drop de lien sur
// #sess-filter-input ou #input serait mangé.
const ATT_DRAG_TYPES = ["Files", "text/uri-list", "x-special/gnome-copied-files"];
const isAttDrag = (e: DragEvent) => {
  const types = e.dataTransfer?.types;
  return !!types && ATT_DRAG_TYPES.some((t) => types.includes(t));
};

/// Cible de drop capable de recevoir du texte : textarea, input TEXTUEL
/// ou contenteditable réel — les checkbox/select/range (settings,
/// conn-view…) ne peuvent pas insérer et retomberaient sur le défaut UA
/// (navigation). Partagé avec le composer (attachments.ts).
export function isTextDropTarget(e: DragEvent): boolean {
  const t = e.target as HTMLElement | null;
  return (
    t instanceof HTMLTextAreaElement ||
    (t instanceof HTMLInputElement &&
      /^(text|search|url|password|email|tel|number)$/.test(t.type)) ||
    !!t?.isContentEditable
  );
}

export function initWindowChrome() {
  if (!appWin) return; // navigateur : la fenêtre n'est pas pilotable
  $("tb-min").onclick = () => appWin.minimize();
  $("tb-max").onclick = () => appWin.toggleMaximize();
  $("tb-close").onclick = () => appWin.close();

  window.addEventListener("dragover", (e) => { if (isAttDrag(e)) e.preventDefault(); });
  window.addEventListener("drop", (e) => {
    if (!isAttDrag(e) || e.defaultPrevented) return;
    if (e.dataTransfer?.types.includes("Files") || !isTextDropTarget(e)) {
      e.preventDefault();
    }
  });

  $("titlebar").addEventListener("dblclick", (e) => {
    if (!android && !(e.target as HTMLElement).closest("button")) appWin.toggleMaximize();
  });
  // Drag fenêtre explicite (garantit le garde-fou e.detail, absent de
  // l'attribut WRY). e.detail === 1 : au double-clic, le 2e mousedown
  // relancerait un move-drag pendant que toggleMaximize() change la
  // géométrie — le grab WM tué en plein vol laisse le curseur "main
  // fermée" collé sous Wayland/GTK (famille des drags interrompus).
  $("titlebar").addEventListener("mousedown", (e) => {
    if (!android && e.button === 0 && e.detail === 1 &&
        !(e.target as HTMLElement).closest("button"))
      void appWin.startDragging();
  });
  document.querySelectorAll<HTMLElement>(".resize-edge").forEach((el) => {
    el.addEventListener("mousedown", (e) => {
      e.preventDefault();
      void appWin.startResizeDragging(el.dataset.dir as never);
    });
  });
}
