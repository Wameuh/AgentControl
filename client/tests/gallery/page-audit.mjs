// Contrôles exécutés DANS la page après la mise en scène d'un écran. Les
// fonctions sont sérialisées (toString) puis évaluées par capture.mjs :
// elles restent pures et sans accès au module (ni import, ni closure).

export function measure() {
  const vw = innerWidth;
  const vis = (e) => {
    const r = e.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) return false;
    const s = getComputedStyle(e);
    return s.visibility !== "hidden" && s.display !== "none" && +s.opacity > 0.05;
  };
  const els = [...document.querySelectorAll("button, select, input:not([type=hidden]), textarea, [role=button], [role=tab], a[href]")].filter(vis);
  const name = (e) => (e.innerText || e.value || e.placeholder || "").trim();
  const iconOnly = els.filter((e) => e.tagName === "BUTTON" && !name(e));
  const small = els.filter((e) => { const r = e.getBoundingClientRect(); return r.width < 24 || r.height < 24; });
  // Hors écran = vraiment coupé. Un élément dans une bande à défilement
  // horizontal (overflow-x auto/scroll tenant dans l'écran) est compté à
  // part : voulu, mais sans indice visuel si la barre est masquée.
  const inScroller = (e) => {
    for (let a = e.parentElement; a && a !== document.body; a = a.parentElement) {
      const ox = getComputedStyle(a).overflowX;
      // Bande = rangée basse (puces, cartes). Un conteneur haut qui défile
      // (feuille, panneau) ne rend pas un débordement latéral « voulu ».
      const r = a.getBoundingClientRect();
      if ((ox === "auto" || ox === "scroll") && r.right <= vw + 1 && r.height <= 160) return true;
    }
    return false;
  };
  const beyond = els.filter((e) => e.getBoundingClientRect().right > vw + 1);
  const over = beyond.filter((e) => !inScroller(e));
  const scrolled = beyond.filter(inScroller);
  const lbl = (e) => e.id || e.getAttribute("title") || name(e).slice(0, 30) || e.className;
  return {
    controls: els.length, iconOnly: iconOnly.length, small: small.length, overflow: over.length,
    scrolled: scrolled.length, scrolledList: scrolled.map(lbl),
    iconOnlyList: iconOnly.slice(0, 40).map(lbl),
    smallList: small.slice(0, 40).map((e) => `${lbl(e)} ${Math.round(e.getBoundingClientRect().width)}×${Math.round(e.getBoundingClientRect().height)}`),
    overflowList: over.map(lbl),
  };
}

// Lint d'overflow (#453) : pour chaque écran rendu, parcours du DOM —
// tout élément dont le contenu déborde de sa boîte est une faute, sauf
// cas explicitement voulu :
//   - bande défilante (overflow-x/y auto|scroll) : le contenu y est
//     atteint par scroll, pas perdu ;
//   - troncature déclarée (text-overflow: ellipsis, line-clamp) :
//     l'info est atténuée, pas perdue ;
//   - [data-lint-ok] sur l'élément ou un ancêtre : opt-out explicite.
// Deux formes : « spill » (overflow visible — le texte sort de son
// conteneur et recouvre les voisins) et « clip » (overflow hidden/clip
// sans ellipsis — le texte est coupé sans recours). Le remonte-rapport
// des scrollWidth/Height fait que les ancêtres d'un fautif sont aussi
// fautifs : on ne garde que les fautifs sans fautif descendant (le plus
// précis — la feuille fautive, pas toute sa chaîne d'ancêtres).
export function lintOverflow() {
  const TOL = 1;
  const label = (e) => {
    const tag = e.tagName.toLowerCase();
    const id = e.id ? `#${e.id}` : "";
    const cls = typeof e.className === "string"
      ? e.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join(".")
      : "";
    return `${tag}${id}${cls ? "." + cls : ""}`;
  };
  const snippet = (e) =>
    (e.textContent || "").trim().replace(/\s+/g, " ").slice(0, 48);
  const bad = [];
  for (const e of document.querySelectorAll("body *")) {
    if (!(e instanceof HTMLElement)) continue; // SVG et cie
    // [data-lint-ok] : opt-out global, ou scopé par axe
    // (data-lint-ok="x" / "y") — ex. #toasts n'exempte que le débordement
    // horizontal transitoire de son animation d'entrée.
    const okEl = e.closest("[data-lint-ok]");
    const okV = okEl ? okEl.getAttribute("data-lint-ok") || "" : null;
    const okX = okV !== null && (okV === "" || okV.includes("x"));
    const okY = okV !== null && (okV === "" || okV.includes("y"));
    const r = e.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) continue;
    const cs = getComputedStyle(e);
    if (cs.display === "none" || cs.visibility === "hidden" || +cs.opacity <= 0.01)
      continue;
    // « spill » = overflow visible : si un ancêtre défile sur cet axe,
    // le contenu débordant reste atteint par scroll. En x on exige une
    // BANDE courte (table, rangée de puces) : une grande pane qui
    // défile horizontalement pour révéler du texte spilled reste une
    // faute — le scroll y est le mécanisme naturel des flux verticals.
    const scroller = (axis) => {
      for (let a = e.parentElement; a && a !== document.body; a = a.parentElement) {
        const cs2 = getComputedStyle(a);
        const o = axis === "x" ? cs2.overflowX : cs2.overflowY;
        if (o !== "auto" && o !== "scroll") continue;
        if (axis === "y" || a.getBoundingClientRect().height <= 200) return true;
      }
      return false;
    };
    if (!okX && e.scrollWidth > e.clientWidth + TOL) {
      if (cs.overflowX === "visible" && !scroller("x"))
        bad.push({ e, kind: "spill-x", detail: `${e.scrollWidth}>${e.clientWidth}` });
      else if ((cs.overflowX === "hidden" || cs.overflowX === "clip") &&
               cs.textOverflow !== "ellipsis")
        bad.push({ e, kind: "clip-x", detail: `${e.scrollWidth}>${e.clientWidth}` });
      // auto|scroll : bande défilante voulue.
    }
    if (!okY && e.scrollHeight > e.clientHeight + TOL) {
      if (cs.overflowY === "visible" && !scroller("y"))
        bad.push({ e, kind: "spill-y", detail: `${e.scrollHeight}>${e.clientHeight}` });
      else if ((cs.overflowY === "hidden" || cs.overflowY === "clip") &&
               !(cs.webkitLineClamp && cs.webkitLineClamp !== "none"))
        bad.push({ e, kind: "clip-y", detail: `${e.scrollHeight}>${e.clientHeight}` });
    }
  }
  const set = new Set(bad.map((b) => b.e));
  const leaf = bad.filter((b) => {
    for (const d of b.e.querySelectorAll("*")) if (set.has(d)) return false;
    return true;
  });
  // Un fautif dont TOUT le débordement est porté par des sous-arbres
  // [data-lint-ok] (barre d'actions sticky, poignée, calque décoratif)
  // n'est pas une faute de ce conteneur : l'opt-out vise la source du
  // débordement, pas ses ancêtres. Un débordement sans aucun descendant
  // en cause (texte nu) n'est jamais excusé.
  const covered = (b) => {
    const e = b.e;
    const x = b.kind.endsWith("x");
    const limit = x ? e.getBoundingClientRect().right : e.getBoundingClientRect().bottom;
    let exemptCause = false, realCause = false;
    for (const d of e.querySelectorAll("*")) {
      if (!(d instanceof HTMLElement)) continue;
      const dr = d.getBoundingClientRect();
      const over = x ? dr.right > limit + TOL : dr.bottom > limit + TOL;
      if (!over) continue;
      const axis = x ? "x" : "y";
      const dov = d.closest("[data-lint-ok]");
      const dv = dov ? dov.getAttribute("data-lint-ok") || "" : null;
      if (dv !== null && (dv === "" || dv.includes(axis))) exemptCause = true;
      else realCause = true;
    }
    return exemptCause && !realCause;
  };
  return leaf.filter((b) => !covered(b)).map((b) => {
    const r = b.e.getBoundingClientRect();
    return {
      kind: b.kind, sel: label(b.e),
      text: snippet(b.e), detail: b.detail,
      box: { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) },
    };
  });
}

// Sanity de capture : le thème réellement appliqué (classe .light sur
// <html> — ce que l'utilisateur voit, pas la valeur demandée) et la
// quantité de contenu texte. Utilisé pour refuser les pages blanches
// et les captures au mauvais thème (race localStorage entre pages
// parallèles — régression possible même avec contextes isolés).
export function sanity() {
  return {
    themeLight: document.documentElement.classList.contains("light"),
    textLen: (document.body?.innerText ?? "").trim().length,
  };
}

// Carte DOM jointe à une capture : éléments visibles porteurs de texte ou
// interactifs, avec boîte (px CSS, rognée par les ancêtres qui coupent),
// sélecteur court et style de texte. Sert à ancrer un finding visuel sur
// un élément du code, à vérifier qu'un texte cité existe, et au calcul
// exact du contraste.
export function domMap() {
  const CTL = "button, select, input, textarea, a[href], [role=button], [role=tab], summary";
  const name = (e) => {
    if (e.id) return `#${e.id}`;
    const cls = typeof e.className === "string" ? e.className : e.className?.baseVal ?? "";
    const c = cls.trim().split(/\s+/).filter(Boolean).slice(0, 2).join(".");
    return e.tagName.toLowerCase() + (c ? `.${c}` : "");
  };
  const path = (e) => {
    const out = [];
    for (let n = e; n && n !== document.body && out.length < 4; n = n.parentElement) {
      out.unshift(name(n));
      if (n.id) break;
    }
    return out.join(" > ");
  };
  const out = [];
  for (const e of document.querySelectorAll("body *")) {
    const own = [...e.childNodes].filter((n) => n.nodeType === 3)
      .map((n) => n.data).join(" ").replace(/\s+/g, " ").trim();
    const ctl = e.matches(CTL);
    if (!own && !ctl) continue;
    if (!e.checkVisibility?.({ opacityProperty: true, visibilityProperty: true })) continue;
    const r = e.getBoundingClientRect();
    let x0 = r.left, y0 = r.top, x1 = r.right, y1 = r.bottom;
    let opacity = 1, scrolled = false;
    for (let a = e; a && a !== document.documentElement; a = a.parentElement) {
      const cs = getComputedStyle(a);
      opacity *= +cs.opacity;
      if (a === e || (cs.overflowX === "visible" && cs.overflowY === "visible")) continue;
      const b = a.getBoundingClientRect();
      // Coupé par un ancêtre qui défile sur cet axe : le geste le révèle.
      // Mesuré sur la boîte déjà rognée — ce qu'un conteneur fixe a coupé
      // plus bas ne se rattrape pas en défilant.
      const scrolls = (o, over) => (o === "auto" || o === "scroll") && over > 1;
      scrolled ||= (scrolls(cs.overflowX, a.scrollWidth - a.clientWidth) && (x0 < b.left - 1 || x1 > b.right + 1)) ||
        (scrolls(cs.overflowY, a.scrollHeight - a.clientHeight) && (y0 < b.top - 1 || y1 > b.bottom + 1));
      x0 = Math.max(x0, b.left); x1 = Math.min(x1, b.right);
      y0 = Math.max(y0, b.top); y1 = Math.min(y1, b.bottom);
    }
    x0 = Math.max(0, x0); y0 = Math.max(0, y0);
    x1 = Math.min(innerWidth, x1); y1 = Math.min(innerHeight, y1);
    if (x1 - x0 < 2 || y1 - y0 < 2) continue;
    // Recouvert en son centre par un élément étranger (dialogue, menu) :
    // ses pixels ne sont pas les siens.
    const top = document.elementFromPoint((x0 + x1) / 2, (y0 + y1) / 2);
    const covered = !!top && !e.contains(top) && !top.contains(e);
    const cs = getComputedStyle(e);
    out.push({
      sel: path(e), ctl,
      text: (own || e.value || e.placeholder || e.getAttribute("aria-label") || e.title || "").slice(0, 160),
      own: !!own, covered, scrolled,
      x: Math.round(x0), y: Math.round(y0), w: Math.round(x1 - x0), h: Math.round(y1 - y0),
      color: cs.color, opacity: Math.round(opacity * 100) / 100,
      px: parseFloat(cs.fontSize), bold: +cs.fontWeight >= 600,
      off: e.matches(":disabled, [aria-disabled=true]") || !!e.closest(":disabled, [aria-disabled=true]"),
    });
  }
  return out;
}
