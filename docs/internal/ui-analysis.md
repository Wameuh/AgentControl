# AgentControl : problèmes d'interface et remèdes

Date : 2026-12-06 · branche `next_release` (2c0e1f96) · cible : `client/` (desktop Tauri + Android)

**Ce document n'est qu'une liste.** Aucun code n'a été modifié. Pour chaque problème, il donne le remède proposé.

**Méthode**
- Client compilé, puis affiché dans Chromium headless avec le mock du démon (`client/tests/tauri-mock.js`).
- Captures prises en thème sombre et en thème clair, à trois largeurs : 1440 px, 1100 px et 412 px (Android).
- Inventaire automatique des contrôles visibles, avec leur taille et leur infobulle.
- Lecture du code de chaque bouton ambigu.
- Passage du détecteur Impeccable sur l'app rendue.

Toutes les sessions du mock affichent la même conversation. C'est un artefact du mock, pas un défaut de l'UI.

**Galerie UI (système de visualisation).** `client/tests/ui-gallery.mjs` rend chaque écran dans plusieurs contextes et produit une page index navigable : `ui-gallery/index.html`.
- **Scénarios :** démo (mock des tests) ou réaliste (`client/tests/fixtures/ui-scenario.js`).
- **Vues :** desktop 1440, grand écran 2000, desktop étroit 1100, Android 412.
- **Thèmes :** sombre et clair.

La page propose :
- un filtre par scénario, vue, thème et nom d'écran ;
- un mode « Comparer », qui aligne un même écran dans tous les contextes ;
- une visionneuse avec les mesures de chaque capture : contrôles, icônes sans texte, cibles < 24 px, éléments hors écran, erreurs JS.

Pour la générer :
```bash
cd client && npm run build && node tests/ui-gallery.mjs
```
Options : `--only <écran>`, `--views desktop,android`, `--themes dark`, `--scenarios real`, `--lang en`.

**Capture réelle.** Une capture prise sur un environnement réel (connexion vpsH, sessions devin et claude) complète l'analyse : section R. Le mock ne reproduit pas les flux réels (changements d'état, messages du démon, options d'agent), donc la section R prime sur les autres en cas de doute.

**Priorités**
- **P1** : gêne réelle ou risque d'erreur.
- **P2** : confusion ou rendu qui ne correspond pas à ce qu'on attend.
- **P3** : finition.

**À garder tel quel.** Ces éléments servent de modèle aux remèdes :
- le menu Options et la page Paramètres (#452) ;
- l'accueil mobile « À traiter » ;
- la feuille Session mobile, avec ses actions libellées ;
- la vue Orchestrateur, en surfaces pleines avec un bouton « Apply » plein.

**Les priorités, une fois la capture réelle et la galerie prises en compte :**
1. R1, le bruit système dans le fil ;
2. R3, le mode « Bypass Permissions » qui ne se distingue pas ;
3. G1 et A9, la session qui attend ta réponse est la moins visible ;
4. R4 et G3, l'en-tête saturé de menus sans libellé, jusqu'à tronquer le titre ;
5. A5 et G2, les boutons de permission (ordre, libellés de l'agent en anglais) ;
6. A1 et A2, les verbes du cycle de vie et la suppression derrière un ✕ ;
7. B1, la mosaïque sous le texte.

---

## R. Vu en environnement réel (capture vpsH, desktop, interface en anglais)

Le mock ne produit ni changements d'état, ni messages du démon, ni options dynamiques d'agent, ni dizaine de sessions et de groupes. La capture réelle révèle donc des problèmes que les premières passes ne voyaient pas. J'ai vérifié chacun dans le code.

**R1 [P1] · La conversation est noyée sous des lignes techniques.**
- Chaque changement d'état est écrit dans le fil : « state → idle », « state → working », « state → interrupted » (`event-renderers.ts:249`, `status_changed`).
- Les messages internes du démon y sont ajoutés, par exemple :
  - « agent launched — ACP handshake… »
  - « resuming the native session — loading context… »
  - « very long native session — loading context… 11729 events replayed »
  - « agent respawned (session/load=true, resumed — 11734 events replayed) »
  - « ac.compact_enabled=off — effective compact threshold: disabled »
- Sur la capture, il y a environ 15 lignes de ce type pour 6 messages utiles. Le bas de l'écran, la zone qu'on regarde le plus, n'est que du log.

→ Ne plus écrire les changements d'état dans le fil, puisque l'en-tête les affiche déjà. Regrouper les événements techniques consécutifs en une seule ligne repliée (« Agent relancé · contexte rechargé · détails ») et renvoyer le détail vers Logs. Ne garder dans le fil que ce qui change quelque chose pour l'utilisateur : erreur, interruption, contexte perdu.

**R2 [P2] · Ces lignes ne sont jamais traduites et parlent le langage interne.** Le démon les envoie en anglais codé en dur (`agent.rs:418`, `:596-604`, `:851`, `:929` ; `config.rs:972`). Elles restent donc en anglais dans une interface française, avec du jargon : ACP handshake, native session, `session/load=true`. Seule la flèche « state → » est traduite, la valeur d'état reste brute.
→ Le démon envoie un code d'événement et ses paramètres, et le client rédige la phrase dans la langue de l'utilisateur, en termes d'usage (« Reprise de la conversation… 11 729 événements »).

**R3 [P1] · « Bypass Permissions » s'affiche comme un réglage ordinaire.** Dans ce mode, l'agent agit sans jamais demander l'autorisation. C'est le réglage le plus risqué de l'app, et pourtant c'est un menu déroulant gris parmi d'autres. Rien ne le signale sur la ligne de session.
→ Afficher une pastille d'alerte permanente (ambre ou rouge, « Sans confirmation ») dans l'en-tête et sur la ligne de session. Demander une confirmation au moment d'activer ce mode.

**R4 [P1] · L'en-tête réel compte environ 17 contrôles, et la plupart des menus n'ont pas de libellé.**
- Il aligne `idle`, `156k/262k`, 7 icônes, « auto-compact » suivi de « disabled », puis Bypass Permissions, SWE-21-Free, Max, Standard, et une dernière icône isolée.
- Les menus « Max » et « Standard » n'affichent que leur valeur. Sans survol, impossible de savoir qu'il s'agit de l'effort de raisonnement ou d'une autre option de l'agent : les options dynamiques n'ont qu'un `title` (`chat-view.ts:1075`).
- La dernière icône, isolée en bout de rangée, n'a pas de libellé.

→ Remplacer cette rangée par un seul bouton résumé, « devin · SWE-21-Free ▾ ». Il ouvre un panneau « Réglages de l'agent » où chaque option est libellée (Mode, Modèle, Effort, Vitesse, Auto-compact), sur le modèle de la feuille Session mobile. L'en-tête ne garde que l'état, la jauge de contexte et les actions (cf. A6).

**R5 [P2] · « 156k/262k » est une jauge de contexte sans mot ni barre.** Seule une infobulle l'explique.
→ Afficher « Contexte 60 % » avec une mini-barre. Le passage en couleur au-delà de 80 % (`ctx-hot`) existe déjà.

**R6 [P2] · Sur grand écran, la conversation se coupe en deux.** Les réponses de l'agent restent dans une colonne d'environ 680 px à gauche. Les messages de l'utilisateur sont collés au bord droit de la fenêtre, avec environ 600 px de vide entre les deux, et l'œil fait des allers-retours.
→ Centrer une colonne de lecture (environ 900 px au maximum) et aligner les bulles de l'utilisateur à droite de cette colonne, pas de la fenêtre.

**R7 [P2] · On ne distingue pas les sessions entre elles.** Trois sessions s'appellent « session ». Les gemmes ont presque toutes le même gris, si bien que rien ne dit lesquelles travaillent, dorment ou attendent.
→ Dériver le titre par défaut du premier message ou du dossier de travail, et écrire l'état en toutes lettres sur la deuxième ligne de la session (cf. A10).

**R8 [P2] · « 17 h 53 » se lit comme une heure.** Affiché à côté de certaines sessions, c'est en fait la durée depuis la mise en veille (#473), sans icône ni mot.
→ Écrire « en veille · 17 h » ou « 💤 depuis 17 h ».

**R9 [P2] · Les groupes sont moins visibles que les sessions qu'ils contiennent.** Les noms de groupe (Afferent, AgentBacklog, AgentControl, AgentReviewer, JDR, WoW_Ext) sont en gris pâle, en 9-10 px. Le bouton « AGENT » est répété 7 fois. Le groupe vide JDR s'affiche sans aucune indication.
→ Titres de groupe plus contrastés que les métadonnées, « + » qui n'apparaît qu'au survol, groupes vides repliés ou marqués « vide ».

**R10 [P2] · La barre d'état est saturée de métriques.** Elle affiche « mem 58 MB · cpu 0.0% · ↓0 B/s ↑0 B/s · host 35.0% · 6.7/15.6 GB · sys load 1.74 · daemon 0.0% · 23 MB » : utile au mainteneur, du bruit au quotidien. La pastille de connexion passe à la ligne au-dessus de « vpsH » (C1, confirmé en réel).
→ Ne montrer qu'un indicateur de santé (point + nom de l'hôte) et renvoyer les métriques au survol ou dans Paramètres → Diagnostic.

**R11 [P2] · Le contraste général est trop faible.** Les groupes, les réflexions de l'agent, les lignes système et les métadonnées sont en gris sur quasi-noir. L'écran manque de points d'ancrage.
→ Relever les gris secondaires jusqu'à un contraste de 4,5:1, et garder le gris le plus pâle pour ce qui est vraiment accessoire.

**R12 [P3] · Les réflexions de l'agent sont coupées en milieu de phrase.** Les lignes 💡 en italique tiennent sur une seule ligne, et seul un petit › indique qu'on peut les déplier.
→ Grouper les réflexions dans un bloc repliable « Réflexion · afficher ».

**R13 [P3] · Le sens d'Entrée dépend d'un réglage invisible.** Ici, Entrée injecte pendant le tour et Alt+Entrée met en file, l'inverse du réglage par défaut. Seul le placeholder le dit.
→ Cf. A7 : un libellé de bouton qui suit l'effet.

**R14 [P3] · La sidebar élargie étire les lignes de session.** Le nom est à gauche, l'agent et le ✕ environ 600 px plus loin. L'icône ≡ à côté du filtre (Capacités des agents) n'a pas de libellé.
→ Limiter la largeur utile des lignes ou coller les métadonnées au titre, et libeller l'icône ≡ (ou la déplacer dans Options).

---

## G. Vu dans la galerie avec le scénario réaliste

Ces écrans viennent de la galerie (`ui-gallery/index.html`, scénario « Réaliste »). Elle simule un parc proche de la capture réelle : 14 sessions en 6 groupes, sous-agent d'orchestrateur, sessions en veille, morte ou en démarrage, mode Bypass, options dynamiques.

**Ce que mesure la galerie (scénario réaliste, thème sombre).**

| Écran | Contrôles | Icônes sans texte | Cibles < 24 px |
|---|---|---|---|
| Desktop, session ouverte | 48 | 27 | 21 |
| Desktop, panneau file d'attente | 70 | 47 | 40 |
| Desktop, Paramètres → Notifications | 65 | 24 | 36 |
| Desktop, accueil | 36 | 20 | 21 |
| Android, session | 14 | 3 | 0 |
| Android, feuille Session | 41 | 4 | 0 (mais 2 actions hors écran) |

Le desktop porte, à lui seul, environ 20 cibles de moins de 24 px sur chaque écran : les ✕ de suppression (24×12) et les boutons GROUPE / AGENT (60×15) de la sidebar. Sur Android, la quasi-totalité des cibles fait plus de 24 px. L'écart desktop/mobile se mesure donc, il ne relève pas de l'impression.

**G1 [P1] · La session qui attend ta réponse est la moins lisible de la sidebar.** Le worker #429 (sous-agent de l'orchestrateur, en `waiting_input`) n'affiche aucun titre : seulement « via backlog-… » et « claude ». C'est pourtant la seule session qui demande une action. Dès qu'une PR est rattachée aux sessions (cas courant en réel), c'est pire :
- la ligne « Afférent - road map » n'affiche plus qu'un « . » à la place du titre ;
- « Orchestrator » et « Manager » tombent à 5 lettres (« Orche… », « Mana… ») ;
- la ligne du worker déborde de la sidebar (l'agent est coupé et le ✕ disparaît).

→ Ne jamais tronquer le titre au profit de l'origine ou de l'agent : passer à deux lignes (A10). Remonter cette session dans « À traiter » (A9).

**G2 [P1] · Les boutons de permission reprennent tels quels le texte de l'agent.** Avec Claude, cela donne « Always Allow · Allow · Reject » en anglais dans une UI française, et « Allow » ne précise pas « une fois ». Vérifié dans l'adaptateur : il envoie ces trois options dans cet ordre (`crates/acp-claude/src/permission.rs:89`). Pour la sortie du mode plan, il envoie même « Yes, and auto-accept edits (option+tab) », un raccourci du CLI Claude qui n'a pas de sens dans AgentControl. Sur desktop, « Always Allow » arrive en premier ; sur mobile, « Allow » est le bouton principal.
→ Dériver les libellés du `kind` de chaque option : `allow_once` → « Autoriser une fois », `allow_always` → « Toujours autoriser… », `reject_once` → « Refuser ». Garder le texte de l'agent en infobulle. Appliquer le même ordre partout (A5).

**G3 [P2] · Le titre de la session est tronqué dans son propre en-tête dès 1440 px** (« Manager — … », « Admin … », « Worker #429 — coûts des modèles — clau… »). Les cinq menus déroulants lui prennent la place. À 1100 px, l'en-tête passe même sur deux lignes, sans que l'explorateur soit ouvert.
→ Donner la priorité au titre : regrouper les réglages derrière un bouton résumé (R4). Les menus déroulants sont aussi dimensionnés sur leur option la plus longue (« Normal » occupe la largeur de « Bypass Permissions »).

**G4 [P2] · Une session en veille affiche « Reprendre » alors qu'un simple message suffit à la réveiller.** Il y a deux chemins et rien ne dit lequel choisir. Vérifié dans le code : en veille, le process est libéré, `is_alive()` est faux (`agent.rs:1736`), et `btn-resume` s'affiche.
→ Supprimer le bouton et afficher un état explicite : « En veille — ton prochain message la réveille ».

**G5 [P2] · Sur une session morte, l'erreur et la reprise sont éloignées.** L'erreur est une ligne rouge en anglais dans le fil (« agent process exited (code 137) — killed by OOM? »), et le bouton « Reprendre » est en haut à droite. Mode et Modèle sont remplacés par un champ libre « modèle… ».
→ Afficher un bandeau d'erreur dans le fil, avec la cause en clair et le bouton « Relancer » juste à côté. Garder les réglages de l'agent affichés comme d'habitude.

**G6 [P2] · Pendant un démarrage long, rien n'explique ce qui se passe.** On ne voit que trois lignes système en anglais et un bouton « Contexte neuf » dans l'en-tête, sans progression ni explication du choix.
→ Afficher un bandeau de chargement dans le fil : « Reprise de la conversation… 4 210 événements », avec l'option « C'est long ? Repartir d'un contexte vide (historique conservé) ».

**G7 [P3] · Android, accueil : la rangée de compteurs d'état défile sans indice** (« 1 attend · 3 En cours · 4 En veille · 6 … », coupée au bord) dès que 4 états coexistent. C'est voulu : bande `overflow-x: auto`, mais avec `scrollbar-width: none` (`mobile/sidebar.css:199`), donc rien n'indique qu'on peut glisser.
→ Laisser la rangée passer à la ligne, ou afficher des compteurs compacts (gemme + chiffre). À défaut, ajouter un fondu en bord droit.

**G8 [P2] · Android : le sous-titre de session colle des identifiants bruts** (« devin · swe-21-free-max · 156k/262k ») : modèle et effort fusionnés en minuscules, ratio de tokens.
→ Écrire « devin · SWE-21-Free · effort max · contexte 60 % ».

**G9 [P2] · Android, feuille Session : le bon modèle pour le desktop, mais pas encore fini.** Les options y sont libellées, ce qui en fait la référence pour R4. Restent quatre défauts :
- les libellés viennent de l'agent sans traduction (SPEED, AUTO-COMPACT, Low/Medium/High) ;
- « Bypass Permissions » n'a aucune alerte ;
- la feuille est si longue que les Actions et « Arrêter l'agent » passent sous la ligne de flottaison ;
- la grille d'actions déborde encore (C6 ; avec les Étapes, ce sont 3 actions hors écran).

→ Traduire les noms d'options connus, signaler Bypass, replier les options avancées et placer les actions en haut.

**G10 [P2] · Le diagramme devient illisible avec 14 sessions.**
- Les ellipses de groupe se chevauchent.
- Des nœuds recouvrent les noms de groupe : « AgentBacklog » est caché sous « General », « Timer » est posé sur l'anneau de WoW_Ext.
- Des étiquettes coupent les anneaux.

→ Disposer les groupes en grappes séparées, avec un halo sous les étiquettes (B14). Au-delà de N sessions, replier chaque groupe en un nœud avec un compteur.

**G12 [P1] · Android : la même demande de permission s'affiche deux fois à l'écran, avec deux ordres différents.**
- Dans le fil : « Always Allow · Allow · Reject », dans l'ordre de l'agent, sans bouton principal.
- Dans le dock du bas : « Reject · Always Allow · **Allow** », triée, avec un bouton principal. Son titre y est coupé sur une ligne (« …agentcontrol-c »).

On ne sait pas laquelle des deux utiliser, et le même geste n'atterrit pas au même endroit.
→ Quand le dock est affiché, réduire la carte du fil à un rappel (« En attente de ta réponse ↓ »). Appliquer un seul ordre partout, et laisser le titre passer sur deux lignes.

**G14 [P2] · Les onglets Repos et Backlog s'entassent dans la sidebar de 250 px pendant que la zone principale reste vide.** On y voit le fond, l'en-tête « — » et un composer actif sans destinataire. Les titres de PR sont coupés (« #433 docs: cap de fr… », « #431 fix(daemon): pagin… »), tout comme les branches et les sessions liées. Il n'y a de place ni pour l'état de la CI, ni pour les reviews, ni pour le graphique Backlog.
→ Quand on choisit Repos ou Backlog, afficher la liste dans la zone principale avec un panneau de détail : PR (CI, reviews, session liée, actions) ou item (description, dépendances, worker). La sidebar ne garde que le filtre et les compteurs.

**G13 [P3] · Backlog : un item dont la session a disparu affiche un identifiant brut** (« s2 », « s-orphan… »).
→ Afficher « session supprimée » en grisé, avec l'identifiant en infobulle.

**G11 [P3] · Android, accueil : le bouton flottant « Nouvel agent » recouvre la dernière ligne de la liste.**
→ Ajouter en bas de liste une marge égale à la hauteur du bouton.

---

## A. Comprendre les boutons et ce qu'ils font

**A1 [P1] · Sept verbes pour le cycle de vie d'un agent.** On trouve Stop, Reprendre, Contexte neuf, ⟳ Recharger, Endormir, Arrêter l'agent et ✕. Ils sont répartis sur l'en-tête, le clic droit et la ligne de session. « Stop » et « Arrêter » se ressemblent mais n'agissent pas au même niveau.
→ **Remède : un verbe par niveau.**

| Niveau | Effet réel | Verbe |
|---|---|---|
| Tour | `cancel` | **Interrompre** |
| Process | `sleep_session` (réveil automatique au prochain message) | **Mettre en veille** |
| Process (secours) | `kill_session` | **Forcer l'arrêt** |
| Process mort | `resume_session` | **Relancer**, dans un bandeau du fil |
| Démarrage long | `resume_session` avec `fresh` | **Repartir d'un contexte vide**, dans le bandeau de chargement |
| Session | suppression + purge | **Supprimer la session…** |
| Affichage | rechargement sans cache | **Recharger l'affichage**, dans le menu ⋯ |

**A2 [P1] · Le ✕ d'une ligne de session supprime définitivement la session, fichiers compris.** La cible fait 24×12 px et la confirmation se résume à « suppr ? » pendant 2,5 s. Sur desktop, le clic droit ne propose pas « Supprimer », alors qu'Android le fait.
→ Retirer le ✕ des lignes. Mettre « Supprimer la session… » dans le menu ⋯ et le clic droit, avec une confirmation qui nomme ce qui sera perdu.

**A3 [P1] · ✕ a six sens.** Il ferme la fenêtre, ferme un panneau, retire un message de la file, supprime une session, supprime une connexion et arrête un composant.
→ ✕ ne sert plus qu'à fermer. 🗑 pour supprimer, ■ pour arrêter, « Retirer » en texte dans la file.

**A4 [P1] · ⤒ a deux sens.** Dans l'en-tête, il remonte au premier message. Dans la file, il envoie le message maintenant et interrompt le tour en cours, sans confirmation (`queue_promote`).
→ Donner à « Envoyer maintenant » sa propre icône (⏭ ou ⚡) et un libellé visible.

**A5 [P1] · Sur desktop, la carte de permission garde l'ordre fourni par l'agent et n'a aucun bouton principal** (`event-renderers.ts:667`). Dans le cas capturé, « Toujours autoriser » arrive en premier. Le mobile, lui, trie les options (`perm-dock.ts:177`).
→ Appliquer le même tri partout : **Refuser · Toujours autoriser… · Autoriser une fois** (bouton principal plein). Afficher la portée réelle de « Toujours » telle que l'agent la fournit.

**A6 [P1] · Trop d'icônes seules.** Sur l'écran de session, 22 contrôles sur 41 sont des icônes sans texte, dont les 3 boutons de fenêtre et 4 ✕. L'en-tête aligne 10 contrôles sans groupement.
→ Organiser l'en-tête en trois grappes :
- **Identité** : gemme, titre ▾, état traduit.
- **Réglages** : Mode ▾, Modèle ▾.
- **Actions** : ■ Interrompre (libellé), 🔍, 📁 Fichiers, ▣ Terminal, ⋯.

Le menu ⋯ regroupe Premier message, Épinglés, Étapes, Recharger, Renommer, Mettre en veille et Supprimer.

**A7 [P2] · Le bouton d'envoi change d'effet sans prévenir.**
- Le bouton ↳/⏱ change de sens selon un réglage caché dans Paramètres → Chat.
- « Envoyer » change d'effet pendant un tour (mise en file), mais garde le même libellé.
- Trois raccourcis d'envoi ne sont documentés que dans le placeholder.

→ Le libellé suit l'effet : « Envoyer » quand l'agent est libre, « Mettre en file ▾ » pendant un tour. Le menu ▾ propose « Injecter dans le tour » et « Interrompre et envoyer », avec leurs raccourcis. Le placeholder devient « Message à l'agent… ( / pour les commandes) ».

**A8 [P2] · Les états restent des identifiants anglais bruts.** L'en-tête affiche `working`, `idle` ou `waiting_input` ; les outils affichent `done` ou `running`.
En réel, on les retrouve aussi dans le fil (« state → idle », cf. R1 et R2).
→ Traduire : « En cours », « Au repos », « Attend ta réponse », « Terminé », « En cours… ».

**A9 [P2] · Le desktop n'a pas d'accueil.** Quand aucune session n'est ouverte, l'écran affiche le fond, un « — », un badge vide et ⟳. Le composer accepte du texte sans destinataire. La session qui attend une réponse ne se repère qu'à sa gemme rouge.
→ Ajouter une section « À traiter » en tête de la sidebar (reprise de `mobile/inbox.ts`) et une vue d'accueil. Désactiver le composer et masquer ⟳ tant qu'aucune session n'est ouverte.

**A10 [P2] · Les titres de session sont illisibles.** Ils sont coupés vers 8 caractères (« Fix login… ») parce que les badges #PR, l'origine, l'agent et le ✕ occupent la ligne. La session #88 n'a plus de titre visible.
→ Passer chaque session sur deux lignes : le titre en pleine largeur, puis une ligne de métadonnées (« En cours · devin · #42 · via backlog »).

**A11 [P2] · Les onglets de la sidebar sont des icônes seules** (🤖 ⑂ ☰ ⑃), et leurs chiffres n'ont pas de légende. Le 4ᵉ, Diagramme, n'est pas un onglet : il ouvre une vue principale et la sidebar garde la liste précédente (« Filtrer la file… »).
→ Libeller les onglets comme sur mobile. Sortir Diagramme des onglets (le mettre dans Options) ou lui donner un vrai contenu de sidebar.

**A12 [P2] · Le dialogue « Nouvel agent » est déroutant.**
- Mode et Modèle sont en texte libre, alors que la session propose des listes.
- Il demande un « ID natif » à reprendre.
- Il ne dit pas sur quel serveur ni dans quel groupe l'agent sera créé.
- Le chemin se tape à la main.
- Les placeholders ressemblent à des valeurs (« /home/agent/projet », « défaut »).
- « Créer » n'est pas mis en avant.

→ Mettre des listes, replier les champs avancés et afficher le serveur cible. Proposer un sélecteur ou les chemins récents. Préfixer les placeholders par « ex. » et faire de Créer le bouton principal.

**A13 [P3] · Dans le clic droit, « Forker » est grisé sans explication.**
→ Ajouter l'infobulle « Indisponible : l'agent n'a pas d'identifiant de session natif ».

**A14 [P3] · Chaque connexion récente porte 5 icônes seules** (▷ ↗ ⊞ ✎ ✕). ▷ reste visible même une fois connecté, et ✕ (supprimer) est collé à ✎.
→ Afficher un état ou un bouton texte « Connecter », et mettre le reste dans un menu ⋯.

**A15 [P3] · Composants : les actions ✕ ⟳ ▣ ✎ sont des icônes seules, et ici ✕ veut dire « arrêter ».**
→ Utiliser des libellés : Arrêter, Redémarrer, Logs, Modifier.

**A16 [P3] · La sidebar Backlog mélange réglages globaux (Workers max, Reviews PR max) et suivi.**
→ Déplacer les réglages dans Orchestrateur.

**A17 [P3] · Renommer passe par un double-clic sur le titre, que rien ne signale.**
→ Rendre le titre cliquable (▾) avec un menu Renommer.

**A18 [P3] · Il n'y a ni aide ni liste des raccourcis.**
→ Ajouter un raccourci Ctrl+/ et une entrée « Raccourcis clavier » dans Options.

**A19 [P3] · Le dialogue d'appairage a trois champs sans libellé** (dev / pi5.local / 22) et un bouton « Generate » alors que le QR est déjà affiché.
→ Libeller les champs Utilisateur, Hôte et Port SSH, et renommer le bouton « Régénérer ».

**A20 [P3] · On ne sait pas où on est dans l'Orchestrateur.** Ouvert depuis Options → Orchestrateur, il s'affiche sous l'en-tête « Composants · Installés · Catalogue ». Les colonnes de l'équipe de workers n'ont que des placeholders (opus, high, mode).
→ Ajouter un fil d'Ariane « Composants › Orchestrateur » et des en-têtes de colonnes.

**A21 [P3] · Des textes restent non traduits ou en jargon.**
- « STEER », « Stop », « LEAD TIME » ;
- `title="Supprimer"` codé en dur (`sidebar.ts:1318`) ;
- « (respawn + session/load) » dans `/resume` ;
- « Reprendre ID natif ».

→ Passer ces textes par l'i18n et les reformuler pour l'utilisateur.

---

## B. Esthétique : ce qui ne correspond pas à ce qu'on attend

**B1 [P1] · Le fond en mosaïque passe sous la conversation.**
- Les cartes semi-transparentes laissent voir des polygones très contrastés : clairs au centre en thème sombre, bleu-gris en thème clair.
- Lire un long message sur ce motif fatigue.
- L'app ressemble plus à un fond d'écran qu'à un outil de travail.

La vue Orchestrateur, en surfaces pleines, est d'ailleurs la plus lisible de l'app.
→ Réserver la mosaïque à l'accueil et aux zones vides. Sous le fil, poser un voile quasi opaque ; les messages passent en surface pleine.

**B2 [P1] · Le desktop n'a pas de hiérarchie de boutons.** Envoyer, Créer, Connecter, Stop, Annuler et les icônes sont tous des rectangles bordés du même poids. Le style principal existe pourtant déjà : « Autoriser une fois » et ↑ sur mobile, « Apply » dans l'Orchestrateur.
→ Définir trois niveaux :
- **Principal plein** : Envoyer, Créer, Connecter, Autoriser une fois, Enregistrer.
- **Secondaire bordé.**
- **Tertiaire et icônes** : sans bordure.

**B3 [P2] · Le thème clair se contredit.**
- L'UI est crème et dorée (chaude), mais la mosaïque est gris-lavande-bleu (froide).
- Les cartes de l'assistant sont teintées mauve.
- Les blocs de code sont kaki.
- Les bulles utilisateur sont brun olive foncé, avec du texte crème.

Le résultat est terne, « boueux ».
→ Dériver la mosaïque de la palette chaude, ou la couper en thème clair. Mettre les cartes en blanc cassé neutre, le code sur un gris très clair, et les bulles utilisateur en teinte claire de l'accent avec du texte foncé.

**B4 [P2] · Trop de couleurs d'accent se font concurrence.** L'or sert à l'accent, aux bulles et aux bordures ; s'y ajoutent :
- du violet pour les liens de fichiers, le badge STEER et « via backlog » ;
- du vert sauge pour les liens web ;
- du rouge et du vert pour les boutons de permission.

Le violet sur or des bulles utilisateur tombe à 4,3:1 de contraste (3,4:1 pour STEER).
→ Une seule couleur de lien, dérivée de l'accent, avec une petite icône pour distinguer fichier et web. Le violet sert à une seule signification, ou disparaît.

**B5 [P2] · La police mono sert de décor aux métadonnées.** Elle habille les états (`working`, `done`), les agents (`mock`, `devin`), l'origine, les #PR et l'en-tête du menu de connexion. L'ensemble ressemble à une sortie de debug.
→ Utiliser la police d'UI pour les métadonnées, et le mono seulement pour le code, les chemins et les commandes.

**B6 [P2] · Il y a des majuscules espacées partout dans la sidebar.** C'est le cas de « GROUPE », « AGENT », « ACTIVITÉ », « EN COURS » et « LEAD TIME MOYEN ». Même le nom d'hôte devient « SSH:PI5.LOCAL:22 », alors que le menu affiche « ssh:pi5.local:22 ».
→ Ne jamais transformer les identifiants. Réserver les capitales à un seul niveau de titre de section.

**B7 [P2] · La hiérarchie de la sidebar est inversée.** « Nouvelle connexion », action rare, est en haut, avec bordure et texte dorés. « Nouvel agent », action fréquente, est en bas, en pointillés, comme une zone de dépôt ou un emplacement vide.
→ Inverser : « Nouvel agent » en principal ; la connexion passe dans la puce de connexion ou dans Options.

**B8 [P2] · L'en-tête du chat est lourd et monotone.** Il aligne 6 carrés bordés identiques, Stop et 2 menus déroulants. Ces menus ont un chevron natif épais, alors que « Options ⌄ » a un chevron fin dessiné. Le menu INFO des Logs est un contrôle natif non stylé (bordure blanche carrée).
→ Utiliser des icônes sans bordure, groupées (cf. A6), et un seul style de menu déroulant, calqué sur le bouton Options.

**B9 [P2] · Tous les événements du fil sont des boîtes de même poids.** Appels d'outils (Read, Edit, Run), messages, permission et résumé sont tous encadrés, avec du code dans une boîte, elle-même dans une boîte. Les outils pèsent autant que les réponses.
→ Afficher les outils en lignes compactes sans cadre (icône, commande, statut), regroupables en « 3 actions ». Réserver les cartes aux réponses et aux demandes.

**B10 [P2] · La largeur de lecture est incohérente.** Dans le mock, un message court de l'assistant s'étire sur environ 800 px pendant que le résumé voisin en fait 540. En réel, l'écart vient surtout de la coupure gauche/droite (R6).
→ Limiter le texte à environ 72 caractères dans une colonne centrée ; seuls le code et les tableaux prennent toute la largeur.

**B11 [P2] · La carte de permission se fond dans le fil, alors que c'est l'élément le plus important.** Ses boutons sont collés (environ 2 px d'écart). Elle ne se distingue que par un liseré gauche de 3 px avec des coins arrondis, motif relevé par le détecteur. Aucun bouton n'est plein.
→ Lui donner un fond teinté et un en-tête, espacer les boutons de 8 px et en rendre un principal (cf. A5).

**B12 [P3] · La file d'attente ressemble à une barre de debug.** C'est une rangée de micro-pastilles : ⏱ 1, le texte, puis 4 icônes de 23×15 px.
→ La remplacer par un bandeau « 1 message en attente · Compile aussi la doc… » avec deux boutons texte et un menu ⋯.

**B13 [P3] · Le graphique de la sidebar Backlog est illisible.**
- Des courbes en dents de scie se superposent dans 200 px.
- La légende est cassée sur 2 lignes (« En / attente »).
- Les tuiles sont en capitales, sur 2 lignes.

→ Déplacer le graphique dans une vue pleine page et ne garder dans la sidebar que 3 chiffres sur une ligne.

**B14 [P3] · Dans le Diagramme, les arêtes traversent les étiquettes** (« Refactor API clie… » est barré par le pointillé). Les nœuds grisés sont pâles, et la légende tient en 2 lignes de micro-items.
→ Ajouter un halo derrière les étiquettes, passer les arêtes sous les labels et rendre la légende repliable.

**B15 [P3] · Les vues pleine page sont collées à gauche avec un grand vide.** La liste des Composants fait 720 px sur 1190, le formulaire de Connexion 560 px. Les Logs vides n'affichent que « … ». L'aperçu de fichier est vide, sans consigne. L'ensemble fait inachevé.
→ Centrer une colonne d'environ 800 px, ou passer en deux colonnes liste/détail. Ajouter des états vides explicites (« Choisis un fichier »).

**B16 [P3] · Le dialogue À propos contient une ligne de debug** (« Chromium 156 · field-sizing:+ content-visibility:+ … »). À l'ouverture, le focus pose un rectangle blanc sur le lien GitHub.
→ Déplacer cette ligne dans Diagnostic et donner le focus initial au bouton Fermer.

---

## C. Défauts d'affichage (bugs visuels)

**C1 [P2] · Barre d'état : la pastille de connexion passe sur sa propre ligne,** au-dessus de « pi5.local », et la barre fait donc deux lignes. Cause : `.conn-st .ic { display:block }` (`sidebar.css:186`) s'applique aussi dans le `span` en ligne de `#sb-left`.
→ Mettre `display:inline-block`, ou un conteneur flex dans `#sb-left`.

**C2 [P2] · Le bouton 📌 « Désépingler » recouvre la fin du texte d'un message épinglé** (« base). »).
→ Réserver une marge à droite, ou afficher le bouton au survol, dans la marge.

**C3 [P3] · Sur la ligne de la session #88, le ✕ est coupé par le bord de la sidebar.**
→ Disparaît avec A2 et A10.

**C4 [P2] · À l'ouverture de l'explorateur, l'en-tête du chat passe sur 2 lignes** (Mode et Modèle descendent), et le placeholder du composer aussi.
→ Laisser l'en-tête se réduire : basculer les actions dans ⋯ au lieu de les faire passer à la ligne.

**C5 [P2] · Mobile : un anneau de chargement se superpose sous la gemme de l'en-tête de session et mord sur le texte du fil.** Le fil défile sous l'en-tête sans voile.
→ Intégrer l'anneau à la gemme et poser un fond ou un flou sur l'en-tête mobile.

**C6 [P1] · Mobile : la grille d'actions de la feuille Session déborde à droite.** À 412 px, Terminal et Recharger sont hors écran (3 actions avec les Étapes), et les tuiles ont des largeurs inégales. Ce n'est pas une bande défilante. La cause : `grid-template-columns: repeat(4, 1fr)` (`mobile/session.css:296`) avec des libellés `nowrap` ; `1fr` ne descend pas sous la largeur minimale du contenu.
→ Colonnes `minmax(0, 1fr)` (ou `min-width: 0` sur `.ss-act`), ou une grille de 3 colonnes qui revient à la ligne.

**C7 [P3] · Mobile : le bouton ■ (Interrompre) de l'en-tête n'est qu'un petit carré blanc,** sans cadre ni libellé.
→ Bouton de 44 px avec une infobulle ou un libellé.

**C8 [P3] · Mobile : Diagramme apparaît à la fois dans la barre du bas et dans le menu ⋮, et Orchestrateur manque dans ⋮.**
→ Aligner sur le menu Options du desktop.

---

## Annexe 1 · Ce que fait réellement chaque bouton

| Zone | Bouton | Ce qu'il fait (d'après le code) |
|---|---|---|
| Barre de titre | Options ▾ | Paramètres (Ctrl+,), Composants, Orchestrateur, Logs (Ctrl+⇧+L), Mises à jour…, À propos |
| Sidebar | Nouvelle connexion | Ouvre la vue « Connexion au démon » |
| Sidebar | 🤖 · ⑂ n · ☰ n · ⑃ | Agents · Repos (PR par dépôt) · Backlog · Diagramme |
| Groupe | GROUPE · AGENT | Crée un sous-groupe / un agent dans ce groupe |
| Ligne de session | clic · clic droit | Ouvrir · Renommer, Forker, Groupe…, Endormir, Arrêter l'agent |
| Ligne de session | gemme · #95 · via backlog · agent | État · PR liée · origine orchestrateur · agent |
| Ligne de session | ✕ | **Supprime la session** (tue l'agent et purge ses fichiers), au 2ᵉ clic |
| En-tête | titre (double-clic) | Renommer |
| En-tête | 🔍 · ⤒ · 📌 · ☰ · ▣ · 📁 | Recherche · premier message · épinglés · étapes · terminal · fichiers |
| En-tête | ⟳ | Recharge l'affichage en ignorant le cache |
| En-tête | Stop | Annule le tour ; l'agent reste vivant |
| En-tête | Reprendre · Contexte neuf | Relance l'agent mort · repart d'un contexte vide pendant un démarrage long |
| En-tête | Normal ▾ · modèle ▾ | Mode et modèle de l'agent |
| Composer | + · ↳/⏱ · Envoyer | Joindre · injecter **ou** mettre en file (selon le réglage) · envoyer (mise en file pendant un tour) |
| Composer | Alt+Entrée · Ctrl+Entrée | Action alternative · annule le tour et met le message en tête (`prompt.rs:355`) |
| File | ↳ · ✎ · ⤒ · ✕ | Injecter · modifier · envoyer maintenant (interrompt le tour) · retirer |
| Connexions | ▷ · ↗ · ⊞ · ✎ · ✕ | Connecter ici · nouvelle instance · appairer un appareil · modifier · supprimer |
| Composants | ✕ · ⟳ · ▣ · ✎ | Arrêter · redémarrer · logs · modifier |

## Annexe 2 · Score (heuristiques de Nielsen, desktop)

| Heuristique | Score | Heuristique | Score |
|---|---|---|---|
| Visibilité de l'état | 2 | Reconnaissance plutôt que rappel | 2 |
| Langage de l'utilisateur | 2 | Flexibilité, efficacité | 3 |
| Contrôle et liberté | 3 | Esthétique, minimalisme | 2 |
| Cohérence | 1 | Récupération d'erreurs | 3 |
| Prévention des erreurs | 2 | Aide et documentation | 1 |

**Total : 21/40 (acceptable).** Le mobile seul obtiendrait nettement plus.

**Détecteur (app rendue).**
- **Constats réels :**
  - 9 textes fonctionnels sous 11 px ;
  - un contraste de 3,4:1 sur le badge STEER ;
  - un contraste de 4,3:1 sur les liens de la bulle utilisateur ;
  - le motif « liseré latéral » de la carte de permission.
- **Faux positifs :** 4 alertes de contraste mesurées contre un fond blanc supposé, alors que le fond réel est un canvas sombre.

Captures (dossier temporaire) : `/tmp/claude-1000/-workspace/f78f5082-0292-4756-8715-d59ac43a4d71/scratchpad/shots/` et `…/shots2/` (gros plans et thème clair).
