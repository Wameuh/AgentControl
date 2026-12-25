// ---------------------------------------------------------------------------
// Pièces jointes du composer : bouton « + » (file picker natif, Android
// compris), glisser-déposer sur la zone chat/composer, collage depuis le
// presse-papier (images/File objects ET fichiers copiés depuis un
// gestionnaire — URI file:// lues via les commandes Tauri clipboard_* ;
// image non exposée en File sous WebKitGTK/Linux → clipboard_image_read).
// Chaque fichier part en tranches dans
// <cwd>/.ac-uploads/<sid>/<ts>-<nom> via les RPC fichiers existants
// (create_path exclusif + write_file par offset — pas de nouveau RPC) ;
// le message envoyé à l'agent liste les chemins absolus, lisibles avec
// ses outils habituels. Rétention : le sous-dossier <sid> est purgé par
// le démon à la suppression de la session (delete_session).
// ---------------------------------------------------------------------------

import { $, esc, notify, showErr } from "../core/dom";
import { icon, qIco } from "../ui/icons";
import { nav } from "../ui/nav";
import { call } from "../core/rpc";
import { invoke, isWeb } from "../core/bridge";
import { app } from "../core/state";
import { isAndroid, isTextDropTarget } from "../core/chrome";
import { fmtSize } from "../core/format";
import { t } from "../i18n";

/// Taille max d'une pièce jointe — au-delà : refus + toast.
const MAX_BYTES = 256 * 1024 * 1024;
/// Tranches d'upload (octets bruts) — base64 ×1.34 bien sous le plafond
/// write_file (~16 Mio de JSON par appel). La taille effective est
/// adaptative par pièce : ~CHUNK_TARGET_MS visé par appel pour borner
/// la latence d'annulation (aborted n'est testé qu'entre deux tranches)
/// sans multiplier les allers-retours RPC sur les liens rapides.
const CHUNK_MIN = 256 * 1024;
const CHUNK_START = 1024 * 1024;
const CHUNK_MAX = 4 * 1024 * 1024;
const CHUNK_TARGET_MS = 300;
/// Dossier d'upload dans le workspace (borné cwd côté démon — l'agent
/// lit les pièces avec ses outils fichiers habituels).
const DIR = ".ac-uploads";

/// Source d'octets pour l'upload : nom + taille + lecture de tranches
/// (File navigateur ou fichier local via clipboard_file_read).
interface UploadSrc {
  name: string;
  size: number;
  read: (start: number, end: number) => Promise<ArrayBuffer>;
}

type Status = "up" | "ok" | "err";
/** Sortie volontaire de la boucle d'upload (retrait chip / changement
 *  de session) — distingue l'annulation d'un vrai échec RPC. */
const ABORT = Symbol("att-abort");

export interface Att {
  /** Nom affiché (sanitizé : basename + caractères sûrs). */
  name: string;
  size: number;
  /** Lit la tranche [start, end) — File.slice côté navigateur, commande
   *  Tauri clipboard_file_read pour les URI file:// collées. */
  read: (start: number, end: number) => Promise<ArrayBuffer>;
  /** Session propriétaire — les RPC (upload comme delete) la visent
   *  même si l'affichage a changé entre-temps. */
  sid: string;
  /** Conn du chip — épinglée à l'attach (un switch de conn en vol ne
   *  doit pas dérouter les tranches vers un autre démon). */
  conn: string | undefined;
  /** Chemin relatif au cwd cible (`.ac-uploads/<sid>/…`) — fixé au create. */
  rel: string;
  /** Chemin absolu résolu renvoyé par create_path — va au message. */
  abs: string;
  status: Status;
  /** Octets uploadés (progression du chip). */
  sent: number;
  /** Retrait demandé : la boucle d'upload s'arrête au prochain tour. */
  aborted: boolean;
  /** Boucle d'upload en cours — retry() attend sa fin réelle avant de
   *  réinitialiser sent/rel/abs (deux boucles concurrentes sur le même
   *  Att écriraient le même fichier à des offsets croisés). */
  running: boolean;
  /** Génération d'abandon : incrémentée à chaque abandon (✕, discard,
   *  dropSession) et à chaque reprise — un retry() en attente la
   *  compare après son sleep pour ne pas relancer une pièce que
   *  l'utilisateur a abandonnée entre-temps. */
  gen: number;
  /** Progression figée au clic ✕ pendant l'upload — le chip passe en
   *  « annulation… » sans que la barre continue d'avancer. */
  cancelPct?: number;
  el: HTMLElement;
}

export class Attachments {
  /** Capacité « fichiers » du démon de la conn (injecté — démons sans
   *  write_file/create_path → bouton + masqué, drop averti). */
  capable: (conn: string | undefined) => boolean = () => true;
  private items: Att[] = [];
  /** Session propriétaire des chips affichés (les chemins visent son cwd). */
  private sid: string | null = null;
  /** Chips garés par session non affichée — repris à son retour, même
   *  scoping que le brouillon du composer. Les uploads en vol inclus
   *  continuent : chaque Att épingle sid+conn, la boucle n'a pas besoin
   *  de l'affichage pour finir. */
  private parked = new Map<string, Att[]>();
  /** Notifié à chaque mutation (progression, statut, chips) — le
   *  composer s'en sert pour la zone outbox (progression + flush). */
  onChange: (() => void) | null = null;
  /** Compteur dragenter/dragleave — évite le clignotement en traversant
   *  les enfants de #chat. */
  private dragDepth = 0;

  private emit() {
    this.onChange?.();
  }

  // ---- API consommée par le composer ----

  /** Uploads encore en vol — sendInput dévie alors l'envoi vers
   *  l'outbox (les chemins manquent encore pour le message). */
  pending(): boolean {
    return this.items.some((a) => a.status === "up");
  }

  /** Une pièce affichée est en échec — sans upload en vol, pending()
   *  ne la voit pas mais elle ne doit pas être perdue au send :
   *  sendInput la dévie vers l'outbox (état bloqué + choix). */
  failed(): boolean {
    return this.items.some((a) => a.status === "err");
  }

  /** Pièces prêtes : {name, path absolu} pour le message à l'agent. */
  ready(): { name: string; path: string }[] {
    return this.items
      .filter((a) => a.status === "ok" && a.abs)
      .map((a) => ({ name: a.name, path: a.abs }));
  }

  /** Envoi accepté : les chips de la session qui a envoyé partent (les
   *  fichiers RESTENT — l'agent les lit pendant le tour). Elle peut
   *  ne plus être affichée si l'utilisateur a basculé pendant l'envoi :
   *  ses chips sont alors garés, pas rendus — on jette sa liste. */
  sent(sid: string) {
    if (sid === this.sid) {
      this.items = [];
      this.render();
    } else {
      this.parked.delete(sid);
    }
  }

  // ---- Revendication par l'outbox du composer ----
  // Un message accepté pendant l'upload « réclame » les chips de la
  // session affichée : ils sortent de la barre (leur progression vit
  // dans la zone de file) mais les Att continuent leur upload — chacun
  // épingle sid+conn, la boucle n'a pas besoin de l'affichage.

  /** Tous les chips de la session affichée, retirés de la barre et
   *  remis à l'appelant. */
  claim(): Att[] {
    const out = this.items;
    this.items = [];
    this.render();
    return out;
  }

  /** Pièces revendiquées rendues à leur session (annulation d'une
   *  entrée outbox, envoi refusé) : le routing suit a.sid — affichée →
   *  barre, sinon garée comme un chip de session non visible. */
  release(atts: Att[]) {
    for (const a of atts) {
      if (a.sid === this.sid) {
        this.items.push(a);
      } else {
        const list = this.parked.get(a.sid) ?? [];
        list.push(a);
        this.parked.set(a.sid, list);
      }
    }
    this.render();
  }

  /** Pièces revendiquées à jeter (entrée supprimée, session morte,
   *  envoi sans les pièces en échec) : upload en vol avorté, fichier
   *  déjà posé effacé — rien d'orphelin dans .ac-uploads. */
  discard(atts: Att[]) {
    for (const a of atts) {
      a.aborted = true;
      a.gen++;
      if (a.status !== "up") this.removeRemote(a);
    }
    this.emit();
  }

  /** Re-upload d'une pièce en échec (choix « réessayer » de l'outbox).
   *  Retourne true si la reprise a réellement démarré. Si la boucle
   *  précédente n'est pas encore sortie (tranche RPC en vol au moment
   *  de l'abort), on attend sa fin : elle partage sent/rel/abs, deux
   *  boucles concurrentes corrompraient le fichier ou s'effaceraient
   *  mutuellement le delete_path. La génération est capturée à l'entrée
   *  et revérifiée après l'attente : un abandon (discard/dropSession/✕)
   *  ou une autre reprise pendant l'attente invalide ce retry — sinon
   *  il recréerait un upload orphelin pour une pièce déjà jetée. */
  async retry(a: Att): Promise<boolean> {
    const gen = a.gen;
    while (a.running) await new Promise((r) => setTimeout(r, 50));
    if (
      a.gen !== gen ||
      a.status === "ok" ||
      (a.status === "up" && !a.aborted)
    ) {
      return false;
    }
    a.sent = 0;
    a.status = "up";
    a.rel = "";
    a.abs = "";
    a.aborted = false;
    a.cancelPct = undefined;
    a.gen++;
    this.emit();
    void this.runUpload(a);
    return true;
  }

  /** La session affichée a changé : ses chips sont garés sous son id
   *  (uploads en vol poursuivis), ceux de la session affichée reviennent. */
  onSessionChanged() {
    this.syncSession();
  }

  /** Affiche ou non les contrôles (session ouverte + démon capable). */
  syncVisible() {
    const on = !!app.current && this.capable(app.current.conn);
    ($("btn-attach") as HTMLButtonElement).hidden = !on;
  }

  init() {
    this.sid = app.current?.id ?? null;
    const pick = $("attach-pick") as HTMLInputElement;
    // Android : le « + » ouvre une action-sheet (photo / vidéo / fichier)
    // dont les deux captures passent par des inputs `capture` dédiés —
    // la webview les traduit en intent caméra/caméscope. Ailleurs le
    // « + » garde le picker direct, inchangé. Le test est fait au clic :
    // le flag plateforme se résout en async après l'init.
    $("btn-attach").onclick = () =>
      isAndroid() ? this.openAttachSheet() : pick.click();
    pick.addEventListener("change", () => {
      if (pick.files?.length) this.addFiles([...pick.files]);
      pick.value = ""; // re-choisir le même fichier doit re-firer
    });
    // Captures : File unique (pas de `multiple`), nom OEM souvent
    // générique → addCapture pose un repli lisible. Annulation = pas de
    // change ou files vide → aucun chip.
    for (const [id, kind] of [
      ["attach-photo", "photo"],
      ["attach-video", "video"],
    ] as const) {
      const input = $(id) as HTMLInputElement;
      input.addEventListener("change", () => this.addCapture(input, kind));
    }
    // Collage (image copiée, fichier depuis un gestionnaire) → upload.
    $("input").addEventListener("paste", (e) => {
      const cd = e.clipboardData;
      if (!cd) return;
      // items kind=file → getAsFile couvre plus de webviews que
      // .files seul (certains ne remplissent que items).
      const fromItems = [...(cd.items ?? [])]
        .filter((i) => i.kind === "file")
        .map((i) => i.getAsFile())
        .filter((f): f is File => f !== null);
      const files = fromItems.length ? fromItems : [...(cd.files ?? [])];
      if (files.length) {
        e.preventDefault();
        this.addFiles(files);
        return;
      }
      // Fichier copié depuis un gestionnaire (surtout Linux) : pas de
      // File object — le clipboard porte des URI file:// en
      // text/uri-list / x-special/gnome-copied-files, parfois en
      // text/plain brut « copy\nfile:///… ». La webview ne lit pas les
      // chemins locaux → commandes Tauri clipboard_file_*.
      const uris = fileUris(cd);
      if (uris.length) {
        // Web : pas de lecture de chemins locaux — laisser le collage
        // texte se faire (le payload GNOME strict reste lisible) plutôt
        // qu'un toast qui le mangerait.
        if (isWeb) return;
        e.preventDefault();
        void this.addClipboardUris(uris);
        return;
      }
      // Image copiée non exposée en File : WebKitGTK/Linux ne livre ni
      // File ni URI dans le paste — repli sur la lecture directe du
      // presse-papier système (commande Tauri clipboard_image_read,
      // PNG base64). Un collage texte garde la priorité : le repli ne
      // s'arme que clipboard vide de texte.
      if (isLinuxDesktop() && !clipboardHasText(cd)) {
        e.preventDefault();
        void this.addClipboardImage();
      }
    });
    // Glisser-déposer : pas de DnD fichier sur Android (bouton seul).
    if (isAndroid()) return;
    const chat = $("chat");
    // Cibles de drop : « Files » (navigateur/Tauri) OU drag URI — sous
    // Linux/WebKitGTK le gestionnaire de fichiers expose text/uri-list
    // (voire x-special/gnome-copied-files) sans type Files et souvent
    // sans File object dans dataTransfer.files. getData n'est lisible
    // qu'au drop : impossible de distinguer fichier file:// et lien
    // http(s) pendant le dragover → highlight optimiste, tranché au
    // drop (URI non-fichier → pas de preventDefault, le texte s'insère).
    const isDropTarget = (e: DragEvent) => {
      const types = e.dataTransfer?.types;
      return (
        !!types &&
        (types.includes("Files") ||
          types.includes("text/uri-list") ||
          types.includes("x-special/gnome-copied-files"))
      );
    };
    chat.addEventListener("dragenter", (e) => {
      if (!isDropTarget(e)) return;
      e.preventDefault();
      this.dragDepth++;
      chat.classList.add("att-drop");
      $("drop-hint").hidden = false;
    });
    chat.addEventListener("dragover", (e) => {
      if (!isDropTarget(e)) return;
      e.preventDefault(); // requis pour autoriser le drop
      if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
    });
    chat.addEventListener("dragleave", (e) => {
      if (!isDropTarget(e)) return;
      if (--this.dragDepth <= 0) this.endDrag();
    });
    chat.addEventListener("drop", (e) => {
      if (!isDropTarget(e)) return;
      // Reset inconditionnel : aucun dragleave n'est émis après un drop —
      // sans lui, hint + .att-drop resteraient affichés (drag de lien
      // compris, intercepté ou non).
      this.endDrag();
      const dt = e.dataTransfer;
      const files = dt?.files;
      if (files?.length) {
        e.preventDefault();
        this.addFiles([...files]);
        return;
      }
      // Drag URI sans File objects (gestionnaire Linux) : les file://
      // partent en pièces jointes via les commandes Tauri
      // clipboard_file_* ; une uri-list sans file:// (lien http(s)
      // draggé depuis un navigateur…) n'est PAS interceptée — le drop
      // retombe sur l'insertion texte par défaut.
      const uris = dt ? fileUris(dt) : [];
      if (uris.length && !isWeb) {
        e.preventDefault();
        void this.addClipboardUris(uris);
        return;
      }
      // URI non-fichier (lien http(s)…) : le drop n'insère du texte que
      // sur une cible éditable — ailleurs le défaut UA serait une
      // NAVIGATION de la webview vers l'URL (perte de l'UI). « Éditable »
      // = isTextDropTarget (textarea / input textuel / contenteditable
      // réel — les checkbox/select de #settings-view et #conn-view,
      // enfants de #chat, sont exclus). « Files » sans liste exploitable
      // garde l'ancien preventDefault (rien à insérer).
      if (!isTextDropTarget(e) || dt?.types.includes("Files")) {
        e.preventDefault();
      }
    });
  }

  private endDrag() {
    this.dragDepth = 0;
    $("chat").classList.remove("att-drop");
    $("drop-hint").hidden = true;
  }

  /** Les chips appartiennent à la session qui les a reçues : changement
   *  de session → les siens sont garés (un upload en vol continue — ses
   *  tranches visent toujours la bonne session), ceux de la session
   *  affichée sont réinstallés. */
  private syncSession() {
    const cur = app.current?.id ?? null;
    if (cur === this.sid) return;
    if (this.sid && this.items.length) this.parked.set(this.sid, this.items);
    this.items = (cur && this.parked.get(cur)) || [];
    if (cur) this.parked.delete(cur);
    this.sid = cur;
    this.render();
  }

  /** Session supprimée : ses chips partent avec elle — upload en vol
   *  abandonné (sa boucle nettoiera son reliquat), pièce déjà posée
   *  retirée au mieux pour ne pas orpheliner .ac-uploads. Cas défensif :
   *  si la session visée est encore affichée, ses chips sont jetés. */
  dropSession(id: string) {
    const kill = (items: Att[]) => {
      for (const a of items) {
        a.aborted = true;
        a.gen++;
        if (a.status !== "up") this.removeRemote(a);
      }
    };
    if (id === this.sid) {
      kill(this.items);
      this.items = [];
      this.render();
    }
    const items = this.parked.get(id);
    if (items) {
      this.parked.delete(id);
      kill(items);
    }
    this.emit();
  }

  /** Action-sheet du « + » sur Android : trois entrées, chacune délègue
   *  à un input file dédié (captures `capture` ou picker multiple). */
  private openAttachSheet() {
    nav.sheet([
      {
        icon: "camera",
        label: t("att_take_photo"),
        fn: () => ($("attach-photo") as HTMLInputElement).click(),
      },
      {
        icon: "video",
        label: t("att_take_video"),
        fn: () => ($("attach-video") as HTMLInputElement).click(),
      },
      {
        icon: "file",
        label: t("att_pick_file"),
        fn: () => ($("attach-pick") as HTMLInputElement).click(),
      },
    ]);
  }

  /** Fichier issu d'une capture caméra : entre dans la pipeline
   *  standard (chips, tranches, chemins dans le message) avec un nom
   *  de repli quand l'OEM livre un nom générique sans extension. */
  private addCapture(input: HTMLInputElement, kind: "photo" | "video") {
    const files = [...(input.files ?? [])];
    input.value = ""; // re-capture du même média doit re-firer
    if (!files.length) return; // capture annulée : rien à signaler
    this.addSources(
      files.map((f) => ({
        name: captureName(f, kind),
        size: f.size,
        read: (s: number, e: number) => f.slice(s, e).arrayBuffer(),
      })),
    );
  }

  addFiles(files: File[]) {
    this.addSources(
      files.map((f) => ({
        name: f.name,
        size: f.size,
        read: (s: number, e: number) => f.slice(s, e).arrayBuffer(),
      })),
    );
  }

  /** Fichiers collés depuis un gestionnaire (URI file:// du
   *  clipboard) : stat via la commande Tauri dédiée puis mêmes
   *  tranches que les File — lecture bornée au scheme file:. */
  private async addClipboardUris(uris: string[]) {
    this.syncSession();
    if (!this.sid) {
      notify("warn", t("att_no_session"));
      return;
    }
    if (isWeb) {
      // Pas de lecture de chemins locaux dans un navigateur — le
      // bouton « + » et le drag-drop restent le chemin web.
      notify("warn", t("att_clip_web"));
      return;
    }
    if (!this.capable(app.current?.conn)) {
      notify("warn", t("att_unsupported"));
      return;
    }
    for (const uri of uris) {
      try {
        const st = await invoke<{ name: string; size: number }>(
          "clipboard_file_stat",
          { uri },
        );
        if (st.size > MAX_BYTES) {
          notify(
            "warn",
            t("att_too_big", { name: st.name, max: fmtSize(MAX_BYTES) }),
          );
          continue;
        }
        this.addSources([
          {
            name: st.name,
            size: st.size,
            read: async (s, e) =>
              unb64(
                await invoke<string>("clipboard_file_read", {
                  uri,
                  offset: s,
                  limit: e - s,
                }),
              ),
          },
        ]);
      } catch (e) {
        showErr(t("att_clip_fail") + " — " + String(e));
      }
    }
  }

  /** Image du presse-papier lue côté système (repli WebKitGTK/Linux) :
   *  la commande Tauri renvoie un PNG base64 — reconstruit en File
   *  pour la pipeline d'upload standard (mêmes tranches, mêmes chips).
   *  Silencieux quand le presse-papier ne porte pas d'image : l'event
   *  était vide de texte, le preventDefault a suffi. */
  private async addClipboardImage() {
    this.syncSession();
    if (!this.sid) {
      notify("warn", t("att_no_session"));
      return;
    }
    if (!this.capable(app.current?.conn)) {
      notify("warn", t("att_unsupported"));
      return;
    }
    try {
      const img = await invoke<{ mime: string; data: string } | null>(
        "clipboard_image_read",
      );
      if (!img) return;
      const file = new File([unb64(img.data)], `${t("att_img_name")}.png`, {
        type: img.mime || "image/png",
      });
      this.addFiles([file]);
    } catch {
      // Clipboard indisponible ou image illisible : rien à joindre.
    }
  }

  private addSources(srcs: UploadSrc[]) {
    this.syncSession();
    if (!this.sid) {
      notify("warn", t("att_no_session"));
      return;
    }
    if (!this.capable(app.current?.conn)) {
      notify("warn", t("att_unsupported"));
      return;
    }
    for (const src of srcs) {
      if (src.size > MAX_BYTES) {
        notify(
          "warn",
          t("att_too_big", { name: src.name, max: fmtSize(MAX_BYTES) }),
        );
        continue;
      }
      void this.attachOne(src);
    }
  }

  // ---- Pipeline d'un fichier : chip → create exclusif → chunks ----

  private async attachOne(src: UploadSrc) {
    const a: Att = {
      name: sanitizeName(src.name),
      size: src.size,
      read: src.read,
      sid: this.sid!,
      conn: app.current?.conn,
      rel: "",
      abs: "",
      status: "up",
      sent: 0,
      aborted: false,
      running: false,
      gen: 0,
      el: document.createElement("div"),
    };
    this.items.push(a);
    this.render();
    await this.runUpload(a);
  }

  /** Boucle d'upload d'une pièce — partagée par l'ajout (chip dans la
   *  barre) et la reprise outbox (pièce revendiquée, hors barre). */
  private async runUpload(a: Att) {
    const conn = a.conn;
    a.running = true;
    try {
      // ✕ cliqué pendant l'attente du chip : ne rien créer du tout.
      if (a.aborted) throw ABORT;
      // Dossiers d'uploads : .ac-uploads/<sid>/ (un par session — le
      // démon purge ce sous-dossier à delete_session). create exclusif
      // → collision = présent (already exists ou EEXIST OS), toute
      // autre erreur est fatale.
      for (const d of [DIR, `${DIR}/${a.sid}`]) {
        await call("create_path", {
          session: a.sid,
          path: d,
          dir: true,
          // "" = défaut explicite : conn undefined laisserait call()
          // injecter la conn AFFICHÉE — l'upload doit rester épinglé
          // à la session du chip (arrière-plan, changement de session).
          conn: conn ?? "",
        }).catch((e) => {
          if (!isExistsError(e)) throw e;
        });
      }
      // Nom unique : .ac-uploads/<sid>/<ts>-<nom> ; collision → suffixe
      // -2, -3… avant l'extension (create_path est O_EXCL — jamais
      // d'écrasement silencieux).
      const stamp = Date.now().toString(36);
      for (let n = 0; ; n++) {
        const rel = `${DIR}/${a.sid}/${stamp}-${suffixName(a.name, n)}`;
        try {
          const r = await call<{ path: string }>("create_path", {
            session: a.sid,
            path: rel,
            conn: conn ?? "",
          });
          a.rel = rel;
          a.abs = r.path;
          break;
        } catch (e) {
          if (!isExistsError(e)) throw e;
          if (n >= 99) throw e;
        }
      }
      let chunk = CHUNK_START;
      while (a.sent < a.size) {
        if (a.aborted) throw ABORT;
        const buf = await a.read(a.sent, a.sent + chunk);
        // Fichier clipboard tronqué/modifié en vol : une tranche vide
        // bouclerait sans fin — échec franc.
        if (!buf.byteLength) throw new Error("lecture vide");
        // L'utilisateur a pu cliquer ✕ pendant la lecture : ne pas
        // envoyer une tranche de plus après sa demande.
        if (a.aborted) throw ABORT;
        const t0 = performance.now();
        await call("write_file", {
          session: a.sid,
          path: a.rel,
          conn: conn ?? "",
          offset: a.sent,
          delete_len: 0,
          data: b64(buf),
        });
        const dt = performance.now() - t0;
        a.sent += buf.byteLength;
        // Calibrage : tranche dimensionnée pour ~CHUNK_TARGET_MS par
        // appel — un lien lent descend vers CHUNK_MIN (annulation
        // réactive), un lien rapide remonte à CHUNK_MAX.
        if (dt > 0) {
          chunk = Math.min(
            CHUNK_MAX,
            Math.max(
              CHUNK_MIN,
              Math.round(buf.byteLength * (CHUNK_TARGET_MS / dt)),
            ),
          );
        }
        this.paintChip(a);
        this.emit();
      }
      // Abort arrivé pendant la dernière tranche — ou, pour un fichier
      // vide, pendant create_path : sans ce test la boucle sortirait
      // en « ok » et le fichier complet resterait orphelin dans
      // .ac-uploads (l'entrée outbox qui l'a réclamé ne le référence plus).
      if (a.aborted) throw ABORT;
      a.status = "ok";
    } catch (e) {
      if (e === ABORT || a.aborted) {
        // Retrait utilisateur ou changement de session : nettoyer le
        // reliquat, pas de toast (action voulue).
        this.removeRemote(a);
        this.dropChip(a);
        a.running = false;
        return;
      }
      a.status = "err";
      showErr(t("att_fail", { name: a.name }) + " — " + String(e));
      this.removeRemote(a); // reliquat partiel : inutilisable par l'agent
    }
    this.paintChip(a);
    this.emit();
    a.running = false;
  }

  /** Suppression distante best-effort (reliquat ou pièce retirée) — un
   *  échec (session morte, droits) n'est pas remonté. Vise la session
   *  du chip, pas l'affichée (elle a pu changer entre-temps). */
  private removeRemote(a: Att) {
    if (!a.rel) return;
    void call("delete_path", {
      session: a.sid,
      path: a.rel,
      conn: a.conn ?? "",
    }).catch(() => {});
  }

  private dropChip(a: Att) {
    let i = this.items.indexOf(a);
    if (i >= 0) {
      this.items.splice(i, 1);
    } else {
      // Chip garé (session non affichée — abort ou erreur en vol) :
      // le retirer de la liste de sa session.
      for (const items of this.parked.values()) {
        i = items.indexOf(a);
        if (i >= 0) {
          items.splice(i, 1);
          break;
        }
      }
    }
    this.render();
  }

  /** ✕ du chip : annule l'upload en vol ou retire la pièce prête (le
   *  fichier déjà posé est supprimé — rien d'orphelin dans .ac-uploads). */
  private removeChip(a: Att) {
    a.aborted = true;
    a.gen++;
    if (a.status === "up") {
      // Feedback immédiat : l'abort n'agit qu'à la fin de la tranche
      // en vol — sans repère visuel le clic ✕ semble inerte et
      // l'utilisateur attend la fin de l'upload pour « réessayer ».
      a.cancelPct = a.size ? Math.round((a.sent / a.size) * 100) : 0;
      this.paintChip(a);
      return; // la boucle le verra et nettoiera
    }
    if (a.status === "ok") this.removeRemote(a);
    this.dropChip(a);
  }

  // ---- Rendu : barre de chips (nom, taille, progression, ✕) ----

  private render() {
    const bar = $("attach-bar");
    // Rebuild complet : les chips des items retirés ne doivent pas
    // rester dans le DOM (dropChip, sent, changement de session).
    bar.innerHTML = "";
    for (const a of this.items) {
      bar.appendChild(a.el);
      this.paintChip(a);
    }
    bar.hidden = !this.items.length;
    this.emit();
  }

  private paintChip(a: Att) {
    const live = a.size ? Math.round((a.sent / a.size) * 100) : 0;
    const cancelling = a.status === "up" && a.aborted;
    const pct = cancelling ? (a.cancelPct ?? live) : live;
    a.el.className = `att-chip att-${a.status}${cancelling ? " att-cancel" : ""}`;
    a.el.innerHTML =
      icon("file") +
      `<span class="n">${esc(a.name)}</span>` +
      `<span class="s">${
        cancelling ? t("att_cancel")
        : a.status === "up" ? `${fmtSize(a.sent)} / ${fmtSize(a.size)}`
        : a.status === "err" ? t("att_err")
        : fmtSize(a.size)
      }</span>` +
      (a.status === "up" ? `<i class="pg" style="width:${pct}%"></i>` : "");
    // ✕ masqué pendant l'annulation : la demande est déjà enregistrée,
    // un second clic n'ajouterait rien.
    if (cancelling) return;
    const x = qIco("close", t("att_remove"));
    x.className = "x";
    x.onclick = () => this.removeChip(a);
    a.el.appendChild(x);
  }
}

/// Collision create_path : le démon répond « already exists » sur son
/// pré-check, mais la course entre le check et create_new/create_dir
/// remonte l'erreur OS brute (« File exists (os error 17) », Windows
/// « os error 80/183 ») — les trois forment sont des collisions à
/// dédupliquer, pas des échecs.
function isExistsError(e: unknown): boolean {
  return /existe déjà|already exists|file exists|os error (17|80|183)|eexist/i.test(
    String(e),
  );
}

/// Nom sûr pour le workspace : basename (aucun `../`) + caractères
/// réduits aux usuels ; vide → « fichier ».
function sanitizeName(name: string): string {
  const base = name.split(/[\\/]/).pop() ?? "";
  const safe = base.replace(/[^\p{L}\p{N} ._+()-]/gu, "_").trim();
  return safe && safe !== "." && safe !== ".." ? safe : "fichier";
}

/// Nom d'une capture caméra : le File OEM peut être anonyme ou porter un
/// nom sans extension (« image », « video ») — repli lisible
/// `photo-<ts>.<ext MIME>` / `video-<ts>.<ext MIME>` pour que le chemin
/// donné à l'agent reste parlant.
function captureName(f: File, kind: "photo" | "video"): string {
  const n = (f.name ?? "").trim();
  if (n && /\.[A-Za-z0-9]{1,8}$/.test(n)) return n;
  const sub = (f.type || "").split("/")[1]?.split("+")[0] ?? "";
  const ext =
    (sub === "jpeg" ? "jpg" : sub || (kind === "photo" ? "jpg" : "mp4"))
      .replace(/[^a-z0-9]/gi, "") || (kind === "photo" ? "jpg" : "mp4");
  return `${kind}-${Date.now().toString(36)}.${ext.toLowerCase()}`;
}

/// Collision : `rapport.pdf` → `rapport-2.pdf`, `rapport-3.pdf`…
/// (n=0 = nom tel quel).
function suffixName(name: string, n: number): string {
  if (!n) return name;
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return `${name}-${n + 1}`;
  return `${name.slice(0, dot)}-${n + 1}${name.slice(dot)}`;
}

/// Desktop Linux (WebKitGTK) : la webview n'expose pas toujours l'image
/// collée en File — le repli clipboard_image_read n'a de sens que là
/// (le chemin File couvre Windows/macOS, Android a sa WebView, le web
/// n'a pas de clipboard système). Détection UA synchrone, même
/// convention que core/chrome.
function isLinuxDesktop(): boolean {
  return (
    !isWeb && !isAndroid() && /Linux/i.test(navigator.userAgent)
  );
}

/// Le clipboard du paste porte-t-il du texte que la webview insérerait
/// par défaut ? Oui → le repli image ne s'arme pas (un collage mixte
/// texte+image garde le comportement texte). Seuls text/plain et
/// text comptent : une copie d'image depuis un navigateur dépose
/// image/* + text/html (balise <img>) SANS text/plain — inclure
/// text/html rendrait le repli inopérant pour ce cas courant, et les
/// copies riches destinées au texte portent de toute façon une forme
/// plain. Présence de données, pas contenu non blanc : un collage
/// d'espaces doit garder son insertion par défaut.
function clipboardHasText(cd: DataTransfer): boolean {
  return ["text/plain", "text"].some((mime) => {
    try {
      return cd.getData(mime).length > 0;
    } catch {
      return false;
    }
  });
}

/// URI file:// portées par un DataTransfer (clipboard du paste ou
/// drop). Deux régimes :
/// - MIME dédiés (text/uri-list, x-special/gnome-copied-files) :
///   toute ligne file:// compte — ces types ne charrient que des
///   fichiers/URI par construction.
/// - text/plain/text : le format GNOME uniquement — première ligne
///   « copy »/« cut » puis UNIQUEMENT des URI file://. Sans cette
///   restriction, coller du texte contenant une ligne file:///
///   détournerait le collage (texte mangé + fichier uploadé sans
///   action explicite).
function fileUris(cd: DataTransfer): string[] {
  const out = new Set<string>();
  for (const mime of ["text/uri-list", "x-special/gnome-copied-files"]) {
    for (const u of clipboardUriLines(cd, mime)) out.add(u);
  }
  for (const mime of ["text/plain", "text"]) {
    const lines = clipboardUriLines(cd, mime, true);
    for (const u of lines) out.add(u);
  }
  return [...out];
}

/// Lignes file:// d'un type clipboard. `strict` (text/plain) n'accepte
/// que le payload GNOME « copy|cut\nfile://…\nfile://… » — toute autre
/// ligne non vide rejette le payload entier (retour vide).
function clipboardUriLines(
  cd: DataTransfer,
  mime: string,
  strict = false,
): string[] {
  let data = "";
  try {
    data = cd.getData(mime);
  } catch {
    return []; // type non exposé par cette webview
  }
  const lines = data
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith("#")); // commentaire uri-list
  if (!lines.length) return [];
  if (strict) {
    const head = lines[0].toLowerCase();
    if (head !== "copy" && head !== "cut") return [];
    lines.shift();
    if (!lines.length || lines.some((l) => !l.startsWith("file://"))) {
      return [];
    }
  }
  return lines.filter((l) => l.startsWith("file://"));
}

/// Base64 → ArrayBuffer (réponse clipboard_file_read).
function unb64(s: string): ArrayBuffer {
  const bin = atob(s);
  const u8 = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
  return u8.buffer;
}

/// Base64 d'un ArrayBuffer (String.fromCharCode borné par sous-tableaux
/// — le spread direct dépasserait la pile d'arguments sur 4 Mio).
function b64(buf: ArrayBuffer): string {
  const u8 = new Uint8Array(buf);
  let s = "";
  for (let i = 0; i < u8.length; i += 0x8000) {
    s += String.fromCharCode(...u8.subarray(i, i + 0x8000));
  }
  return btoa(s);
}
