// ---------------------------------------------------------------------------
// Indice de débordement pour les bandes à défilement horizontal Android
// (puces de flotte, cartes KPI backlog, raccourcis fichiers) : la classe
// `hs-more` n'est posée que tant qu'il reste du contenu à droite — le fondu
// de bord (.hs-more en CSS) disparaît à la fin du scroll au lieu de
// ressembler à un rognage (revue galerie M-23).
// ---------------------------------------------------------------------------

/** Branché sur un conteneur `overflow-x: auto` — idempotent par élément
 *  (dataset.marqué), revu au scroll, au resize et aux mutations de
 *  contenu (innerHTML re-rendu par les features). */
export function bindHScroll(el: HTMLElement) {
  if (el.dataset.hsBound) return;
  el.dataset.hsBound = "1";
  const upd = () => {
    const more = el.scrollWidth - el.clientWidth - el.scrollLeft > 4;
    el.classList.toggle("hs-more", more);
  };
  el.addEventListener("scroll", upd, { passive: true });
  new ResizeObserver(upd).observe(el);
  new MutationObserver(upd).observe(el, {
    childList: true,
    subtree: true,
    characterData: true,
  });
  // clientWidth/scrollWidth ne sont fiables qu'une fois l'élément posé.
  requestAnimationFrame(upd);
}
