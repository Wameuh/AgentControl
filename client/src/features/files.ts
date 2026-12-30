// ---------------------------------------------------------------------------
// Explorateur de fichiers du workspace (list_dir/read_file/write_file/
// delete_path) : panneau latéral, arborescence paresseuse, viewer
// texte/image/vidéo — texte chargé par tranches (fichiers de toute taille) —
// éditeur intégré (coloration live, encodage, garde anti-écrasement mtime),
// menu contextuel et téléchargement par tranches.
// ---------------------------------------------------------------------------

import { invoke, isWeb, listen } from "../core/bridge";
import { wsClient } from "../core/wsclient";
import { save } from "@tauri-apps/plugin-dialog";
import { $, copyText, esc, notify, showErr } from "../core/dom";
import { fmtSize, highlight, IMG_MIME, VID_MIME } from "../core/format";
import {
  b64decode,
  b64encode,
  defaultEncoding,
  encode,
  ENCODINGS,
  makeDecoder,
  sniffBinary,
  sniffBom,
  type Encoding,
} from "../core/encoding";
import { call, callBg } from "../core/rpc";
import { readFileBytes } from "../core/filefetch";
import { app } from "../core/state";
import { pushRecentFile, recentsId } from "../core/recent-files";
import { cwdRelPath, relUnderRoot } from "../core/paths";
import { isAndroid, isWindows } from "../core/chrome";
import { setFileTitle, renderRecents } from "../mobile/files-head";
import type { DirEntry } from "../core/types";
import { t } from "../i18n";
import { icon, type IconName } from "../ui/icons";
import { MdView } from "./md-view";
import { PdfView } from "./pdf-view";
import { bindCtx, hideMenu, menuBtn, placeMenu } from "../ui/ctxmenu";
import { nav } from "../ui/nav";
import { TreeFloat } from "./tree-float";

/** URL du schéma custom acvideo — forme imposée par plateforme :
 *  http://acvideo.localhost sous Windows/Android, acvideo:// ailleurs.
 *  En mode web : endpoint HTTP natif /media du démon (ranges réelles,
 *  token en query — le navigateur ne peut pas poser de header sur <video>). */
function videoUrl(path: string): string {
  const q = new URLSearchParams({ session: app.current?.id ?? "", path });
  if (isWeb) {
    q.set("token", wsClient.token() ?? "");
    return `/media?${q}`;
  }
  if (app.current?.conn) q.set("conn", app.current.conn);
  const base = isAndroid() || isWindows() ? "http://acvideo.localhost/" : "acvideo://localhost/";
  return `${base}?${q}`;
}

/** Stoppe le <video> du viewer — le stream démon s'arrête avec lui
 *  (sinon la lecture/bufferisation continue sur un élément détaché). */
function stopVideo() {
  const v = $("file-view").querySelector("video");
  if (v) { v.pause(); v.removeAttribute("src"); v.load(); }
}

/** Tranche réseau du pipeline progressif. */
const PAGE = 256 * 1024;
/** Au-delà, pas de re-coloration en édition (highlight() est O(n)). */
const HL_MAX = 1500 * 1024;
/** Gouttière de numéros : recomptée à la frappe — capée pour la perf. */
const NUMS_MAX = 300_000;
/** Plancher de largeur du fil quand le panneau fichiers est docké
 *  (#485) : en dessous, le composer redevient inutilisable (champ
 *  ~80 px, « Envoyer » déformé) — la discussion passe avant
 *  l'explorateur. */
const CHAT_MIN_W = 400;
/** Sous CHAT_MIN_W + FP_MIN_W de place disponible, docker le panneau
 *  ne laisserait ni fil ni explorateur lisibles → il passe en overlay
 *  flottant (classe .fp-overlay, styles/files.css). */
const FP_MIN_W = 300;

// ---- Undo/redo de l'éditeur : pile custom d'états (même mécanisme que
// le composer, #223/#304). Chaque état = valeur + sélection complètes :
// un pas par rafale de frappe (debounce), un pas par collage/coupure/
// dépôt, un pas par Tab. Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y interceptés
// dans le keydown ; jamais pendant une composition IME.
// Gardes : pile seulement quand le fichier est entièrement chargé
// (sinon un undo restaurerait un buffer sans les tranches arrivées
// entre-temps → save_edit amputerait la zone chargée) et sous
// UNDO_MAX_CHARS (les gros fichiers gardent l'undo natif du textarea).
interface EditState {
  v: string;
  s: number;
  e: number;
}
/// Frappe : deux edits espacés de plus que ce délai ouvrent un pas
/// d'undo distinct (sinon toute la saisie = un seul Ctrl+Z).
const UNDO_DEBOUNCE_MS = 800;
/// Borne de la pile — chaque pas stocke le buffer entier.
const UNDO_MAX = 60;
/// Au-delà, pas de pile custom (mémoire) : Ctrl+Z retombe sur l'undo
/// natif du textarea, comme avant.
const UNDO_MAX_CHARS = 256 * 1024;
/// Largeur du viewer à partir de laquelle l'aperçu md passe en
/// split vertical (côte-à-côte) plutôt qu'empilé.
const SPLIT_ROW_MIN = 600;
/// Splitter explorateur ↔ preview : bornes en px et clé de persistance
/// (largeur de #ft-side en pixels, globale à toutes les sessions).
const FT_SIDE_MIN = 150;
const FT_VIEW_MIN = 200;
const FT_W_KEY = "ac-ft-width";

/** Fichier texte ouvert dans le viewer — chargé progressivement. */
interface CurFile {
  rel: string;
  abs: string;              // chemin résolu renvoyé par le démon
  ext: string;
  sid: string;              // session/conn figées à l'ouverture (le write
  conn?: string;            //   vise toujours le bon serveur)
  enc: Encoding;
  bom: boolean;             // BOM détectée sur la 1re tranche → ré-écrite
  crlf: boolean;            // fins de ligne CRLF → ré-écrites à la sauvegarde
  size: number;             // taille disque à la dernière tranche lue
  mtimeMs: number;          // mtime disque à la dernière tranche lue (garde)
  ogen: number;             // génération d'ouverture (garde noteResolvedPath)
  loaded: number;           // octets du fichier chargés (curseur read)
  decoder: ((b: Uint8Array, last?: boolean) => string) | null;
  chunks: string[];         // texte décodé par tranche (jamais re-joint)
  binary: boolean;          // sniffé binaire → vue seule, pas d'édition
  fetching: boolean;        // tranche réseau en vol
  done: boolean;            // loaded >= size
  failed: boolean;          // erreur de lecture → pas d'auto-édition
  gen: number;              // ++ à chaque save → tranches en vol invalidées
}

export class FileExplorer {
  private ctx = $("fctx");
  private treeOpen = false;
  /** Chargement racine en vol (ou résolu) — await par revealInTree avant
   *  de déplier l'arbre, sinon expandTo tomberait sur un arbre vide. */
  private treeReady: Promise<void> | null = null;
  /** Watch FS actifs côté démon, clé `${sid}\0${rel}` — posés au
   *  dépliage d'un dossier affiché, retirés au repli/fermeture/switch.
   *  session+conn épinglés : l'unwatch vise toujours le bon démon même
   *  après un switch de session. */
  private watches = new Map<string, { sid: string; conn?: string; rel: string }>();
  /** Conns dont le démon ne connaît pas watch_dir (vieux) : plus de
   *  tentatives — le refresh manuel reste le recours (compat). */
  private watchDead = new Set<string>();
  /** cwd absolu de la session (rempli par loadTreeRoot) — sert à
   *  reconstruire le chemin absolu des résultats de recherche. */
  private treeRootDir = "";
  /** Révélation arbre du fichier ouvert (#474) : `openRel` = chemin
   *  relatif au cwd (null = hors workspace), `openAbs` = chemin absolu
   *  candidat — recalé sur le chemin renvoyé par le démon dès qu'il
   *  arrive (cur.abs, readFileBytes, pdf). `openRelTrusted` = openRel
   *  issu d'un argument RELATIF : faisant foi dans l'espace des rels
   *  de l'arree, un chemin absolu non canonique ne doit pas
   *  l'écraser (le `path` du démon est un cwd.join non canonicalisé). */
  private openRel: string | null = null;
  private openAbs: string | null = null;
  private openRelTrusted = false;
  /** Génération d'ouverture : les résolutions asynchrones (1re tranche,
   *  readFileBytes, pdf) ne sont admises que pour l'ouverture qui les
   *  a demandées — une réponse tardive d'avant un switch de session
   *  ou un nouvel openFilePanel est ignorée. */
  private openGen = 0;
  /** Sérialise les révélations (expandTo concurrents → .fchildren en
   *  double) et invalide une révélation dépassée par une plus récente. */
  private revealSeq = 0;
  private revealChain: Promise<void> = Promise.resolve();
  private cur: CurFile | null = null;
  /** Chemin complet affiché par #fv-path (et copié au clic) — le chemin
   *  résolu par le démon quand il est connu, sinon le chemin demandé. */
  private viewPath = "";
  private editOn = false;
  private dirty = false;
  /** Pile d'undo / redo de l'éditeur (états {valeur, sélection}). */
  private undoStack: EditState[] = [];
  private redoStack: EditState[] = [];
  /** État connu du textarea — référence « avant » pour la frappe :
   *  l'event input arrive APRÈS la mutation. */
  private lastKnown: EditState = { v: "", s: 0, e: 0 };
  private lastEditAt = 0;
  /** Contenu « propre » du buffer : valeur attendue sans édition
   *  utilisateur (texte chargé + tranches ajoutées en édition +
   *  dernier save) — sert à recalculer dirty après un undo/redo. */
  private editClean = "";
  private pdf = new PdfView();
  private mdView = new MdView({
    // En édition, l'aperçu live lit le buffer du textarea (les chunks
    // disque sont figés à l'entrée en édition).
    text: () => this.editOn
      ? ($("file-edit") as HTMLTextAreaElement).value
      : (this.cur?.chunks.join("") ?? ""),
    done: () => this.cur?.done ?? true,
    openFile: (rel) => void this.openFilePanel(rel),
    more: () => this.maybeMore(),
  });
  private cleanRes: ((ok: boolean) => void) | null = null;
  private saving = false;
  /** Colonne arborescence détachable en fenêtre flottante (#ft-float) —
   *  desktop seulement ; géométrie et mode persistés par TreeFloat. */
  private float = new TreeFloat({
    dock: () => this.setTreeFloat(false),
    hide: () => this.setTreeVisible(false),
  });
  private hlTimer: ReturnType<typeof setTimeout> | undefined;
  private numsTimer: ReturnType<typeof setTimeout> | undefined;
  private deps = {
    /** Ligne de progression de téléchargement dans le fil. */
    sysline: (_text: string, _ic?: IconName): HTMLElement => document.createElement("div"),
    /** Ouverture d'un fichier = navigation : les vues plein #chat
     *  (Dépôts/Backlog desktop) doivent céder — sinon le panneau
     *  fichiers (overlay ou docké) s'ouvrirait sous elles. */
    onFileNav: () => {},
  };

  bind(d: Partial<typeof this.deps>) {
    Object.assign(this.deps, d);
  }

  /** Préférence « rendu Markdown par défaut » changée dans les
   *  paramètres — propagée au viewer pour basculer la vue courante. */
  setMdRender(on: boolean) {
    this.mdView.setRender(on);
    this.updateSplitLayout();
  }

  /** L'arbre suit le workspace de la session nouvellement ouverte. */
  onSessionOpened() {
    // Les watches épinglent l'ancienne session — les lâcher même si le
    // panneau est masqué (reconnexion : ils sont morts côté démon de
    // toute façon, l'unwatch tombe alors à 0, sans effet).
    this.unwatchAll();
    // L'arbre change de workspace : le fichier affiché (figé sur
    // l'ancienne session) n'a plus de rel pertinent ici — et une
    // révélation en vol ne doit pas sélectionner dans le nouvel arbre.
    this.openRel = null;
    this.openAbs = null;
    this.openRelTrusted = false;
    this.revealSeq++;
    this.openGen++;
    if (this.treeOpen) {
      this.clearSearch();
      this.treeReady = this.loadTreeRoot();
    }
  }

  async openFilePanel(path: string, opts?: { edit?: boolean; enc?: Encoding }) {
    if (!app.current) return;
    if (!(await this.ensureClean())) return;
    this.deps.onFileNav();
    this.resetView();
    // Ouverture réelle (la garde dirty est passée) → tête des récents
    // de la palette quick-open. Chemins relatifs et absolus enregistrés.
    pushRecentFile(recentsId(app.current.id, app.current.conn), path);
    if ($("file-panel").hidden) {
      $("file-panel").hidden = false;
      nav.push("files");
      this.syncFilePanelLayout();
      // Ré-ouverture : les watches ont été lâchés à la fermeture et
      // l'arbre affiché peut être périmé — reload si la colonne est on.
      // Exception : arbre dans le flottant détaché — ses watches sont
      // restées actives à la fermeture du panneau → pas périmé, et un
      // reload détruirait les dossiers dépliés à chaque fichier ouvert.
      if (this.treeOpen && $("ft-float").hidden) {
        this.treeReady = this.loadTreeRoot();
      }
    }
    this.setViewPath(this.displayPath(path));
    // Android : le viewer glisse par-dessus la liste (navigation plein écran).
    if (isAndroid()) {
      $("file-viewer").classList.add("open");
      $("fv-name").textContent = path.split("/").pop() ?? path;
      nav.push("fileview");
    }
    $("file-path").textContent = path;
    $("file-path").title = path;
    stopVideo();
    $("file-view").textContent = "…";
    // Révélation arbre du fichier ouvert (#474) — fire-and-forget,
    // remplace l'ancienne boucle .sel (rel/abs + ancêtres dépliés).
    this.noteOpenedFile(path);
    // Génération courante pour les résolutions asynchrones ci-dessous
    // (readFileBytes image, pdf, première tranche texte via cur.ogen).
    const ogen = this.openGen;
    const ext = /\.([a-zA-Z0-9]+)$/.exec(path)?.[1]?.toLowerCase() ?? "";
    if (ext === "pdf") {
      // Rendu canvas pdf.js — module dédié (hors pipeline texte/image).
      await this.pdf.open(path, (p) => {
        this.setViewPath(p);
        this.noteResolvedPath(p, ogen);
      });
      return;
    }
    if (VID_MIME[ext]) {
      // Lecteur streamé : le schéma acvideo sert des ranges HTTP
      // (tranches read_file démon) — la webview ne télécharge que ce
      // qu'elle bufferise (métadonnées + premières secondes, ranges de
      // seek ensuite), jamais le fichier entier.
      const view = $("file-view");
      view.innerHTML = "";
      const v = document.createElement("video");
      v.className = "fv-vid";
      v.controls = true;
      v.preload = "metadata";
      v.playsInline = true;
      v.onerror = () => {
        view.innerHTML = `<div class="fv-msg">${esc(t("video_error"))}</div>`;
      };
      v.src = videoUrl(path);
      view.appendChild(v);
      return;
    }
    try {
      if (IMG_MIME[ext]) {
        // Lecture par tranches : le démon borne chaque frame sous le
        // cap protocole (#415) — l'ancienne réponse unitaire ~2 Mio
        // n'existe plus. Plafond client = l'ancien CAP binaire (1,5 Mio).
        const r = await readFileBytes(app.current.id, app.current.conn, path, 1536 * 1024);
        $("file-path").title = r.path || path;
        this.setViewPath(r.path || path);
        if (r.path) this.noteResolvedPath(r.path, ogen);
        if (!r.truncated && r.bytes.length) {
          // Propriétés DOM — jamais injecté en markup.
          const img = document.createElement("img");
          img.className = "fv-img";
          img.src = `data:${IMG_MIME[ext]};base64,${b64encode(r.bytes)}`;
          img.alt = path;
          const view = $("file-view");
          view.innerHTML = "";
          view.appendChild(img);
        } else {
          $("file-view").innerHTML =
            `<div class="fv-msg">${esc(t("img_too_big", { size: fmtSize(r.size ?? 0) }))}</div>`;
        }
        return;
      }
      // Texte : pipeline progressif — la 1re page s'affiche tout de suite,
      // la suite arrive au fil du scroll (ou « tout charger »).
      const cur: CurFile = {
        rel: path, abs: "", ext,
        sid: app.current.id, conn: app.current.conn,
        enc: opts?.enc ?? defaultEncoding(),
        bom: false, crlf: false, size: 0, mtimeMs: 0, loaded: 0,
        ogen,
        decoder: null, chunks: [], binary: false,
        fetching: false, done: false, failed: false, gen: 0,
      };
      this.cur = cur;
      this.mdView.attach(path, ext);
      this.syncEncSelect();
      this.updateStatus();
      await this.fetchChunk(cur);
      // Édition directe : tout fichier texte non-markdown éditable
      // s'ouvre dans l'éditeur (le contenu affiché EST le textarea) —
      // fini le bouton « Éditer » à chercher. Le md garde son flux
      // explicite (split source/aperçu live). Sans focus forcé : un
      // clic dans la zone pose le caret, la sélection/copier reste
      // libre et aucun caractère ne part à l'ouverture (clavier
      // virtuel Android épargné aussi).
      const direct =
        this.cur === cur && !cur.failed && !this.mdView.isMd;
      if (this.cur === cur && this.editable() && (opts?.edit || direct)) {
        this.enterEdit(!!opts?.edit);
      }
    } catch (e) {
      this.mdView.detach();
      $("file-view").textContent = String(e);
    }
  }

  /** `path` demandé → chemin complet pour #fv-path : les chemins
   *  relatifs (arbre, .flink md, récents relatifs) sont raccrochés à la
   *  racine du workspace quand elle est connue ; le chemin résolu par
   *  le démon prend le relais dès la première réponse (setViewPath). */
  private displayPath(path: string): string {
    if (/^(\/|~|\\\\|[a-zA-Z]:[\\/])/.test(path)) return path;
    return this.treeRootDir ? `${this.treeRootDir}/${path}` : path;
  }

  /** Affiche/copie #fv-path : texte = chemin complet, title = chemin
   *  entier + hint (l'ellipsis CSS masque le début des longs paths). */
  private setViewPath(p: string) {
    this.viewPath = p;
    const el = $("fv-path");
    el.textContent = p;
    el.title = `${p}\n${t("fv_copy_path")}`;
    el.hidden = !p;
  }

  /** Ramène viewer + état d'édition à zéro (changement de fichier). */
  private resetView() {
    this.cur = null;
    this.viewPath = "";
    $("fv-path").hidden = true;
    this.editOn = false;
    this.dirty = false;
    this.clearEditHistory();
    this.mdView.detach();
    this.pdf.detach();
    $("file-edwrap").hidden = true;
    $("file-view").hidden = false;
    $("file-view").innerHTML = "";
    $("fv-edit").hidden = true;
    $("fv-edit").classList.remove("on");
    $("fv-save").hidden = true;
    $("fv-conflict").hidden = true;
    $("fv-loadall").hidden = true;
    $("fv-status").textContent = "";
    this.updateSplitLayout();
  }

  // ------------------------------------------------------------------
  // Chargement progressif (read_file offset/limit → base64 → décodage)
  // ------------------------------------------------------------------

  /** Récupère la tranche suivante et l'ajoute au rendu courant. Sérialisé :
   *  un fetch en vol fait attendre l'appelant (loadAll ne peut pas spinner) ;
   *  un save en vol aussi — une tranche lue pendant write_file serait un
   *  mélange ancien/nouveau (la taille inchangée passerait le garde gen). */
  private async fetchChunk(cur: CurFile) {
    while (cur.fetching || this.saving) await new Promise((r) => setTimeout(r, 30));
    if (this.cur !== cur || cur.done || cur.binary) return;
    cur.fetching = true;
    const gen = cur.gen;
    try {
      const r = await callBg<{
        path: string; offset: number; size: number; data: string;
        mtime_ms?: number;
      }>("read_file", {
        session: cur.sid, conn: cur.conn, path: cur.rel,
        offset: cur.loaded, limit: PAGE,
      });
      // Tranche de l'ANCIEN fichier : saveEdit a bumpé gen pendant le vol
      // → on jette, le prochain fetch repart du nouveau curseur.
      if (this.cur !== cur || cur.gen !== gen) return;
      const bytes = b64decode(r.data ?? "");
      // Course avec un autre changement de curseur : la tranche attendue
      // n'est plus à cet offset → on la jette pareil.
      if (r.offset !== cur.loaded) return;
      cur.size = r.size;
      if (r.mtime_ms != null) cur.mtimeMs = r.mtime_ms;
      cur.loaded = r.offset + bytes.length;
      if (cur.abs === "") {
        // Première tranche : chemin résolu + BOM (vide → rien à sniffer).
        cur.abs = r.path;
        $("file-path").title = r.path;
        if (r.path) {
          this.setViewPath(r.path);
          this.noteResolvedPath(r.path, cur.ogen);
        }
        const bomEnc = sniffBom(bytes);
        cur.bom = bomEnc != null;
        if (bomEnc) cur.enc = bomEnc;
        this.syncEncSelect();
      }
      if (!bytes.length) {
        cur.done = true;
        this.updateStatus();
        return;
      }
      cur.decoder ??= makeDecoder(cur.enc);
      const text = cur.decoder(bytes, cur.loaded >= cur.size);
      if (cur.chunks.length === 0) cur.crlf = text.includes("\r\n");
      if (cur.loaded === bytes.length && sniffBinary(text)) {
        cur.binary = true;
        cur.done = true;
        this.mdView.detach();
        $("file-view").innerHTML =
          `<div class="fv-msg">${esc(t("binary_file", { size: fmtSize(cur.size) }))}</div>`;
        this.updateStatus();
        return;
      }
      cur.chunks.push(text);
      if (cur.loaded >= cur.size) cur.done = true;
      this.appendChunk(cur, text);
      this.updateStatus();
    } catch (e) {
      cur.done = true;
      cur.failed = true;
      if (this.cur === cur) {
        // En mode rendu, #file-view est masqué → l'erreur serait invisible
        // (« … » éternel ou document tronqué en silence) : retomber en vue
        // source comme pour un binaire.
        this.mdView.detach();
        $("file-view").textContent = String(e);
        this.updateStatus();
      }
    } finally {
      cur.fetching = false;
    }
  }

  /** Proche du bas de la zone chargée → tranche suivante. */
  private maybeMore() {
    const cur = this.cur;
    if (!cur || cur.fetching || cur.done || cur.binary) return;
    void this.fetchChunk(cur);
  }

  /** « Tout charger » : tranches séquentielles jusqu'au bout du fichier. */
  private async loadAll() {
    const cur = this.cur;
    if (!cur) return;
    while (this.cur === cur && !cur.done && !cur.binary) {
      await this.fetchChunk(cur);
    }
  }

  /** Ajoute le texte décodé à la représentation visible (viewer coloré
   *  ou buffer d'édition + overlay). */
  private appendChunk(cur: CurFile, text: string) {
    if (this.editOn) {
      const ta = $("file-edit") as HTMLTextAreaElement;
      // setRangeText préserve le caret — append en fond pendant la frappe.
      ta.setRangeText(text, ta.value.length, ta.value.length);
      // L'append n'est pas une édition utilisateur : pas de pas d'undo,
      // juste resync de la référence (le prochain geste repart de là).
      this.lastKnown = this.editSnapshot();
      this.editClean += text;
      this.scheduleHl();
      this.scheduleNums();
    } else {
      $("file-view").insertAdjacentHTML("beforeend", highlight(text, cur.ext));
    }
    this.mdView.changed();
  }

  /** Éditable : texte non-binaire dont le chemin résolu reste dans le cwd
   *  de la session (write_file est borné au workspace côté démon). Le
   *  `path` renvoyé par read_file n'est pas canonisé → segments `..`
   *  normalisés ici avant le test de préfixe. */
  private editable(): boolean {
    const cur = this.cur;
    if (!cur || cur.binary || !app.current) return false;
    if (!cur.abs) return !cur.rel.startsWith("/"); // en attente du 1er octet
    const norm = (p: string) =>
      "/" + p.split("/").reduce<string[]>((acc, seg) => {
        if (seg === "..") acc.pop();
        else if (seg !== "." && seg !== "") acc.push(seg);
        return acc;
      }, []).join("/");
    const cwd = norm(app.current.cwd).replace(/\/+$/, "");
    const abs = norm(cur.abs);
    return abs.startsWith(cwd + "/") || abs === cwd;
  }

  private updateStatus() {
    const st = $("fv-status");
    const cur = this.cur;
    if (!cur) { st.textContent = ""; return; }
    if (this.dirty) {
      st.textContent = `● ${t("fv_dirty")}`;
    } else if (!cur.done && !cur.binary) {
      // Chargement en cours : spinner + progression — « 0 B/0 B » nu
      // laissait croire le viewer gelé (revue m-5).
      st.innerHTML =
        `${icon("loader")} ${esc(fmtSize(cur.loaded))} / ${esc(fmtSize(cur.size))}`;
    } else {
      st.textContent = fmtSize(cur.size);
    }
    ($("fv-save") as HTMLButtonElement).disabled = !this.dirty;
    $("fv-edit").hidden = !(this.editOn || this.editable());
    $("fv-loadall").hidden = cur.done || cur.binary;
    this.syncFvBarFade();
  }

  private syncEncSelect() {
    const cur = this.cur;
    if (cur) ($("fv-enc") as HTMLSelectElement).value = cur.enc;
  }

  // ------------------------------------------------------------------
  // Éditeur : textarea transparente sur overlay coloré + gouttière
  // ------------------------------------------------------------------

  /** `focus` : l'entrée explicite (bouton, menu ctx, nouveau fichier)
   *  place le caret ; l'auto-édition à l'ouverture laisse la zone
   *  cliquable — le premier clic/tap y pose le curseur. */
  private enterEdit(focus = true) {
    const cur = this.cur;
    // `abs` vide = première tranche pas encore arrivée → on attend
    // (éditer un buffer vide sur un fichier existant = insertion en tête).
    if (!cur || this.editOn || !this.editable() || !cur.abs) return;
    this.editOn = true;
    const ta = $("file-edit") as HTMLTextAreaElement;
    ta.value = cur.chunks.join("");
    // Split source/aperçu live : desktop seulement — sur mobile la
    // place manque, on garde la bascule simple (fv-md / fv-edit).
    this.mdView.setSplit(!isAndroid());
    this.mdView.setEditing(true);
    this.clearEditHistory();
    this.editClean = ta.value;
    this.lastKnown = this.editSnapshot();
    $("file-view").hidden = true;
    $("file-edwrap").hidden = false;
    $("fv-edit").classList.add("on");
    $("fv-save").hidden = false;
    this.refreshHl();
    this.refreshNums();
    this.updateStatus();
    this.updateSplitLayout();
    // Aperçu md live : force le re-rendu sur le buffer courant.
    this.mdView.changed();
    if (focus) ta.focus();
  }

  private exitEdit() {
    if (!this.editOn) return;
    void (async () => {
      if (!(await this.ensureClean())) return;
      this.exitEditNow();
    })();
  }

  /** Sortie effective : le viewer re-rend le contenu courant (sauvegardé
   *  = buffer édité, abandonné = chunks disque). */
  private exitEditNow() {
    const cur = this.cur;
    this.editOn = false;
    this.dirty = false;
    this.clearEditHistory();
    $("file-edwrap").hidden = true;
    $("file-view").hidden = false;
    $("fv-edit").classList.remove("on");
    $("fv-save").hidden = true;
    $("fv-conflict").hidden = true;
    if (cur) {
      const view = $("file-view");
      view.innerHTML = "";
      for (const c of cur.chunks) {
        view.insertAdjacentHTML("beforeend", highlight(c, cur.ext));
      }
    }
    // Le buffer sauvegardé peut différer des chunks affichés avant
    // l'édition → rendu Markdown à refaire avant de le ré-afficher.
    this.mdView.changed();
    this.mdView.setEditing(false);
    this.updateStatus();
    this.updateSplitLayout();
  }

  private onEditInput(e?: InputEvent) {
    if (!this.editOn) return;
    if (e) this.noteUserEdit(e);
    this.dirty = true;
    this.updateStatus();
    this.scheduleHl();
    this.scheduleNums();
    // Aperçu md live : le rendu suit la frappe (debouncé côté MdView).
    this.mdView.changed();
  }

  // ---- Undo/redo ----

  private editSnapshot(): EditState {
    const ta = $("file-edit") as HTMLTextAreaElement;
    const s = ta.selectionStart ?? ta.value.length;
    return { v: ta.value, s, e: ta.selectionEnd ?? s };
  }

  /** La pile custom n'a de sens que sur un buffer complet (pas de
   *  tranche en vol) et borné — sinon on laisse l'undo natif du
   *  textarea gérer (comportement d'avant). */
  private undoCapable(): boolean {
    const cur = this.cur;
    if (!cur?.done) return false;
    const ta = $("file-edit") as HTMLTextAreaElement;
    return ta.value.length <= UNDO_MAX_CHARS;
  }

  /** Empile un état comme pas d'undo (sommet identique = no-op ignoré)
   *  et vide la pile de redo — toute nouvelle édition invalide le futur. */
  private pushState(s: EditState) {
    const top = this.undoStack[this.undoStack.length - 1];
    if (top && top.v === s.v) return;
    if (this.undoStack.length >= UNDO_MAX) this.undoStack.shift();
    this.undoStack.push(s);
    this.redoStack = [];
  }

  /** Frappe/collage natif (event input) : un pas par rafale via debounce ;
   *  collage, coupure et dépôt forment leur propre pas immédiat. La
   *  composition IME et les historyUndo/Redo natifs ne passent pas par
   *  la pile — on se contente de resynchroniser la référence. */
  private noteUserEdit(e: InputEvent) {
    const cur = this.editSnapshot();
    const it = e.inputType ?? "";
    if (
      e.isComposing ||
      it === "insertCompositionText" ||
      it === "historyUndo" ||
      it === "historyRedo" ||
      !this.undoCapable()
    ) {
      this.lastKnown = cur;
      return;
    }
    const ownStep =
      it === "insertFromPaste" ||
      it === "insertFromDrop" ||
      it === "insertFromYank" ||
      it === "insertReplacementText" ||
      it === "deleteByCut" ||
      it === "deleteByDrag" ||
      it === "deleteByDrop";
    if (ownStep || Date.now() - this.lastEditAt > UNDO_DEBOUNCE_MS) {
      // lastKnown = état d'avant CET edit (mis à jour en fin de handler).
      this.pushState(this.lastKnown);
    }
    this.lastEditAt = Date.now();
    this.lastKnown = cur;
  }

  /** Écriture programmatique (Tab) : pas d'undo immédiat — le Ctrl+Z
   *  suivant revient à l'état d'avant le Tab. */
  private pushStep() {
    if (this.undoCapable()) this.pushState(this.editSnapshot());
  }

  private undo() {
    const s = this.undoStack.pop();
    if (!s) return;
    this.pushRedo(this.editSnapshot());
    this.restore(s);
  }

  private redo() {
    const s = this.redoStack.pop();
    if (!s) return;
    this.pushUndoRaw(this.editSnapshot());
    this.restore(s);
  }

  /** Symétrique de pushState pour la pile de redo (pas de clear redo —
   *  c'est la pile d'undo qui l'alimente). */
  private pushRedo(s: EditState) {
    if (this.redoStack.length >= UNDO_MAX) this.redoStack.shift();
    this.redoStack.push(s);
  }

  /** Empile sur undo SANS vider redo — utilisé par redo() lui-même. */
  private pushUndoRaw(s: EditState) {
    if (this.undoStack.length >= UNDO_MAX) this.undoStack.shift();
    this.undoStack.push(s);
  }

  /** Réapplique un état complet (valeur + sélection) — pas d'event
   *  input, pas de nouveau pas d'undo. dirty est recalculé contre le
   *  contenu « propre » : revenir pile au contenu sauvegardé/nettoie
   *  le marqueur au lieu de le laisser sale à tort. */
  private restore(s: EditState) {
    const ta = $("file-edit") as HTMLTextAreaElement;
    const st = ta.scrollTop;
    const sl = ta.scrollLeft;
    ta.value = s.v;
    const len = s.v.length;
    ta.setSelectionRange(Math.min(s.s, len), Math.min(s.e, len));
    ta.scrollTop = st;
    ta.scrollLeft = sl;
    this.lastKnown = this.editSnapshot();
    this.lastEditAt = 0; // la frappe suivante ouvre une nouvelle rafale
    const norm = (x: string) => x.replace(/\r\n?/g, "\n");
    this.dirty = norm(ta.value) !== norm(this.editClean);
    this.updateStatus();
    this.scheduleHl();
    this.scheduleNums();
    this.mdView.changed();
  }

  /** La pile est propre à la session d'édition : changement de fichier,
   *  sortie ou reload → les états d'un autre buffer ne doivent ni être
   *  restaurés ni recevoir le buffer comme pas d'undo. */
  private clearEditHistory() {
    this.undoStack = [];
    this.redoStack = [];
    this.lastEditAt = 0;
    this.editClean = "";
  }

  /** Split source/aperçu md : deux vues visibles → le conteneur passe
   *  en ligne (côte-à-côte) si le panneau est assez large, empilé
   *  sinon. Hors édition ou aperçu masqué → une seule vue, colonne. */
  private updateSplitLayout() {
    const main = $("file-main");
    const both = this.editOn && this.mdView.rendered;
    main.classList.toggle("fv-split", both);
    main.classList.toggle("fv-row", both && $("file-viewer").clientWidth >= SPLIT_ROW_MIN);
    this.syncFvBarFade();
  }

  // ---- Layout dock ↔ overlay du panneau (#485) ----
  // Le panneau est un item flex à largeur fixe : sans borne, il peut
  // comprimer le fil jusqu'à rendre le composer inutilisable (narrow
  // 1100 px → ~245 px de chat). Deux garde-fous : en mode docké sa
  // largeur est plafonnée pour laisser CHAT_MIN_W au fil ; sous le
  // seuil FP_MIN_W de place, il passe en overlay flottant au-dessus du
  // chat (la sidebar reste visible, le panneau garde sa poignée).

  /** Largeur disponible pour fil + panneau = fenêtre − sidebar. */
  private filePanelAvail(): number {
    return window.innerWidth - ($("sidebar").offsetWidth || 0);
  }

  private filePanelOverlay(): boolean {
    return !isAndroid() && this.filePanelAvail() < CHAT_MIN_W + FP_MIN_W;
  }

  /** Borne haute de largeur du panneau dans le mode courant. Docké :
   *  tout ce qui dépasse du plancher du fil. Overlay : toute la place
   *  moins un filet pour la sidebar — le panneau est modal, le fil
   *  réapparaît intact dès sa fermeture. */
  private filePanelMaxW(): number {
    if (isAndroid()) return Number.POSITIVE_INFINITY;
    return this.filePanelOverlay()
      ? Math.max(260, this.filePanelAvail() - 8)
      : Math.max(240, this.filePanelAvail() - CHAT_MIN_W);
  }

  /** Largeur « voulue » du panneau : préférence persistée par le drag,
   *  défaut 700 px (à 620 l'explorateur + le viewer laissaient ~350 px
   *  de preview — trop étroit pour lire un fichier, revue m-9).
   *  Source unique du dimensionnement :
   *  le plafond du mode courant borne l'AFFICHAGE, jamais la
   *  préférence — ré-agrandissement = restauration (#485 review). */
  private fpWantedW(): number {
    const saved = Number(localStorage.getItem("ac-filepanel-w"));
    // 700 px par défaut : à 620 l'explorateur + le viewer laissaient
    // ~350 px de preview — trop étroit pour lire un fichier (revue m-9).
    return saved > 0 ? saved : 700;
  }

  /** Applique le mode (dock ↔ overlay) et la largeur = préférence
   *  « voulue » bornée par le mode courant. Ne touche JAMAIS
   *  localStorage : le re-plafonnement passif ne doit pas écraser la
   *  largeur choisie — seul le drag la persiste. */
  private syncFilePanelLayout() {
    if (isAndroid()) return;
    const p = $("file-panel");
    if (p.hidden) return;
    const overlay = this.filePanelOverlay();
    const w = Math.round(Math.min(this.fpWantedW(), this.filePanelMaxW()));
    const changed = p.classList.contains("fp-overlay") !== overlay
      || Math.abs((parseFloat(p.style.width) || 0) - w) > 0.5;
    p.classList.toggle("fp-overlay", overlay);
    p.style.width = `${w}px`;
    // Largeur/mode réellement changés → les mesures qui en dépendent
    // (orientation du split md, fondu fv-bar) se rejouent sur la
    // nouvelle géométrie (#485 review).
    if (changed) this.updateSplitLayout();
  }

  /** Indice de débordement de #fv-bar (m-45) : la barre défile en
   *  horizontal quand le panneau est étroit et sa scrollbar est masquée
   *  — sans indice, les actions de droite (éditer/enregistrer)
   *  semblent coupées sans recours. Le fondu .fv-more marque qu'il reste
   *  du contenu à révéler. */
  private syncFvBarFade() {
    const bar = $("fv-bar");
    bar.classList.toggle(
      "fv-more",
      bar.scrollLeft + bar.clientWidth < bar.scrollWidth - 1,
    );
  }

  /** Re-coloration debouncée : highlight() est un regex global O(n) —
   *  au-delà de HL_MAX on bascule en miroir plain (le texte reste éditable). */
  private scheduleHl() {
    clearTimeout(this.hlTimer);
    this.hlTimer = setTimeout(() => this.refreshHl(), 140);
  }

  private refreshHl() {
    const cur = this.cur;
    if (!cur) return;
    const ta = $("file-edit") as HTMLTextAreaElement;
    const hl = $("file-hl");
    // \n final : le textarea « voit » une ligne de plus quand le texte
    // finit par \n — le pre doit avoir la même hauteur de scroll.
    if (ta.value.length > HL_MAX) {
      hl.textContent = ta.value + "\n";
    } else {
      hl.innerHTML = highlight(ta.value, cur.ext) + "\n";
    }
  }

  private scheduleNums() {
    clearTimeout(this.numsTimer);
    this.numsTimer = setTimeout(() => this.refreshNums(), 150);
  }

  private refreshNums() {
    const ta = $("file-edit") as HTMLTextAreaElement;
    const nums = $("file-nums");
    // Comptage sans split : au-delà du cap on sort tôt (pas d'allocation
    // de tableau de lignes sur un fichier énorme).
    const v = ta.value;
    let lines = v === "" ? 0 : 1;
    for (let i = 0; i < v.length && lines <= NUMS_MAX; i++) {
      if (v.charCodeAt(i) === 10) lines++;
    }
    if (lines > NUMS_MAX) {
      nums.hidden = true;
      return;
    }
    nums.hidden = false;
    nums.textContent = Array.from({ length: Math.max(lines, 1) }, (_, i) => i + 1).join("\n");
  }

  /** Scroll du textarea → overlay + gouttière suivent ; proche du bas →
   *  tranche suivante du fichier. */
  private syncEditScroll() {
    const ta = $("file-edit") as HTMLTextAreaElement;
    $("file-hl").scrollTop = ta.scrollTop;
    $("file-hl").scrollLeft = ta.scrollLeft;
    $("file-nums").scrollTop = ta.scrollTop;
    if (ta.scrollTop + ta.clientHeight >= ta.scrollHeight * 0.85) this.maybeMore();
  }

  /** Le buffer = préfixe du fichier disque : sauvegarder remplace les
   *  `cur.loaded` premiers octets par le buffer encodé — inutile d'avoir
   *  tout chargé pour sauver (le reliquat disque est conservé). */
  private async saveEdit(force = false) {
    const cur = this.cur;
    if (!cur || !this.editOn || this.saving) return;
    this.saving = true;
    // Invalide les tranches réseau en vol : elles portent du contenu de
    // l'ancien fichier et souilleraient le buffer édité.
    cur.gen++;
    const ta = $("file-edit") as HTMLTextAreaElement;
    // Le textarea normalise les fins de ligne en \n — on ré-écrit \r\n
    // si le fichier était CRLF (sinon diffs parasites sur tout le fichier).
    const text = cur.crlf ? ta.value.replace(/\r?\n/g, "\r\n") : ta.value;
    const bytes = encode(cur.enc, text, cur.bom);
    const b = $("fv-save") as HTMLButtonElement;
    b.disabled = true;
    let saved = false;
    try {
      const r = await call<{ path: string; size: number; mtime_ms?: number }>(
        "write_file",
        {
          session: cur.sid, conn: cur.conn, path: cur.rel,
          offset: 0, delete_len: cur.loaded, data: b64encode(bytes),
          ...(force || !cur.mtimeMs ? {} : { if_mtime_ms: cur.mtimeMs }),
        },
      );
      if (r.mtime_ms != null) cur.mtimeMs = r.mtime_ms;
      cur.size = r.size;
      cur.loaded = bytes.length;
      cur.chunks = [ta.value];
      this.editClean = ta.value;
      // Frontière octets neuve : une éventuelle séquence multi-octets à
      // cheval sur l'ancienne frontière ne doit pas se rejouer.
      cur.decoder = null;
      this.dirty = false;
      $("fv-conflict").hidden = true;
      saved = true;
    } catch (e) {
      const msg = String(e);
      if (msg.includes("conflict:") || msg.includes("conflit:")) {
        $("fv-conflict").hidden = false;
      } else {
        showErr(String(e));
      }
    } finally {
      this.saving = false;
      this.updateStatus();
      // « ✓ enregistré » posé après updateStatus (il réécrit le statut).
      if (saved) $("fv-status").textContent = `✓ ${t("fv_saved")}`;
    }
  }

  /** Bandeau conflit : disque changé depuis la lecture — Recharger
   *  (ré-ouvre, jette le buffer) ou Écraser (renvoi sans garde). */
  private async reloadFile() {
    const cur = this.cur;
    this.dirty = false;
    const edit = this.editOn;
    if (cur) await this.openFilePanel(cur.rel, { edit, enc: cur.enc });
  }

  // ------------------------------------------------------------------
  // Garde « modifications non enregistrées »
  // ------------------------------------------------------------------

  /** false → l'action appelante doit s'arrêter (dialog affiché). */
  private ensureClean(): Promise<boolean> {
    if (!this.dirty) return Promise.resolve(true);
    const dlg = $("dlg-filedirty") as HTMLDialogElement;
    if (dlg.open) {
      // Un ensureClean est déjà en cours — la même résolution s'applique.
      return new Promise((res) => {
        const prev = this.cleanRes;
        this.cleanRes = (ok) => { prev?.(ok); res(ok); };
      });
    }
    return new Promise((res) => {
      this.cleanRes = res;
      dlg.showModal();
    });
  }

  private resolveClean(ok: boolean) {
    const r = this.cleanRes;
    this.cleanRes = null;
    const dlg = $("dlg-filedirty") as HTMLDialogElement;
    if (dlg.open) dlg.close();
    r?.(ok);
  }

  /** Panneau flottant (.fp-overlay — fenêtre trop étroite pour docker)
   *  ouvert : à fermer quand un panneau plein #chat (Dépôts/Backlog)
   *  prend la zone — son z-index 30 le garde au premier plan, il
   *  recouvrirait la vue demandée. Le mode docké n'est pas concerné :
   *  il occupe sa colonne à droite, hors #chat. */
  closeOverlay() {
    const p = $("file-panel");
    if (!p.hidden && p.classList.contains("fp-overlay")) {
      void this.closeFilePanel();
    }
  }

  private closeFilePanel() {
    void (async () => {
      if (!(await this.ensureClean())) return;
      // Coupe la lecture en cours — sinon le stream acvideo continue en
      // tâche de fond après fermeture du panneau.
      stopVideo();
      this.resetView();
      // Le viewer glissé par-dessus doit être dépilé aussi (pile back propre).
      nav.close("fileview");
      $("file-viewer").classList.remove("open");
      nav.close("files");
      $("file-panel").hidden = true;
      this.clearSearch();
      // Panneau fermé : aucun dossier affiché → zéro watch — sauf si
      // l'arbre vit dans le flottant détaché, toujours visible (ses
      // watches FS doivent continuer de le rafraîchir).
      if ($("ft-float").hidden) this.unwatchAll();
      // Le panneau se cache : si l'arbre n'est plus visible (pas de
      // flottant), une révélation en vol est annulée — rejouée à la
      // prochaine ouverture.
      this.revealOpened();
    })();
  }

  /** Nœud de l'arbre : dossier (pliable) ou fichier (ouvre le viewer). */
  private treeNode(rel: string, name: string, en: DirEntry, depth: number, abs: string): HTMLElement {
    const d = document.createElement("div");
    d.className = "fnode" + (en.dir ? " is-dir" : "") + (name.startsWith(".") ? " fdot" : "");
    d.style.paddingLeft = `${6 + depth * 14}px`;
    d.dataset.rel = rel;
    d.dataset.abs = abs;
    d.innerHTML =
      `<span class="farrow">${en.dir ? "\u25b8" : ""}</span>` +
      `<span class="fico">${icon(en.dir ? "folder" : "file")}</span>` +
      `<span class="fname">${esc(name)}</span>` +
      (en.dir ? "" : `<span class="fsize">${fmtSize(en.size)}</span>`);
    d.title = abs;
    if (en.dir) {
      d.onclick = () => this.toggleDir(d);
    } else {
      d.onclick = () => this.openFilePanel(rel);
    }
    bindCtx(d, (x, y) => this.openFileCtx(x, y, d));
    return d;
  }

  // ------------------------------------------------------------------
  // Auto-refresh via watch FS démon (watch_dir → push dir-changed)
  // ------------------------------------------------------------------

  /** Abonne un dossier affiché — fire-and-forget : plafond démon
   *  atteint ou vieux démon sans watch_dir → non suivi, silencieux. */
  private watchDir(sid: string, conn: string | undefined, rel: string) {
    const ck = conn ?? "";
    if (this.watchDead.has(ck)) return;
    const key = `${sid}\0${rel}`;
    if (this.watches.has(key)) return;
    const entry = { sid, conn, rel };
    this.watches.set(key, entry);
    void callBg<{ watching?: boolean }>("watch_dir", {
      session: sid, conn, path: rel,
    })
      .then((r) => {
        // Réponse tardive : ne retirer que si l'entrée est toujours la
        // nôtre — un repli→dépliage a pu poster un watch plus récent.
        if (r.watching === false && this.watches.get(key) === entry) {
          this.watches.delete(key);
        }
      })
      .catch((e) => {
        if (this.watches.get(key) === entry) this.watches.delete(key);
        // Démon trop vieux pour watch_dir → ne plus jamais tenter.
        // Motif volontairement étroit (erreur de CAPACITÉ seulement) :
        // « session inconnue » est transitoire et ne doit pas empoisonner
        // la conn — même garde que le repli find_files ci-dessous.
        if (/unknown variant|parse:/i.test(String(e))) {
          this.watchDead.add(ck);
        }
      });
  }

  /** Désabonne un dossier — fire-and-forget. */
  private unwatchDir(sid: string, conn: string | undefined, rel: string) {
    if (!this.watches.delete(`${sid}\0${rel}`)) return;
    void callBg("unwatch_dir", { session: sid, conn, path: rel }).catch(() => {});
  }

  /** Boîte d'enfants retirée de l'affichage : tous les dossiers dépliés
   *  qu'elle contient ne sont plus montrés → unwatch du sous-arbre. */
  private unwatchBox(box: HTMLElement, sid: string, conn: string | undefined) {
    for (const n of box.querySelectorAll<HTMLElement>(".fnode.is-dir")) {
      const nx = n.nextElementSibling;
      if (nx?.classList.contains("fchildren") && n.dataset.rel != null) {
        this.unwatchDir(sid, conn, n.dataset.rel);
      }
    }
  }

  /** Tous les watches (fermeture/masquage/switch) — un appel par
   *  session, `path` absent = tous ses watches côté démon. */
  private unwatchAll() {
    const bySid = new Map<string, string | undefined>();
    for (const [k, w] of this.watches) {
      bySid.set(w.sid, w.conn);
      this.watches.delete(k);
    }
    for (const [sid, conn] of bySid) {
      void callBg("unwatch_dir", { session: sid, conn }).catch(() => {});
    }
  }

  /** `.fchildren` déplié du dossier `rel`, null si replié ou absent. */
  private expandedBox(rel: string): HTMLElement | null {
    for (const n of $("file-tree").querySelectorAll<HTMLElement>(".fnode")) {
      if (n.dataset.rel === rel) {
        const nx = n.nextElementSibling;
        return nx?.classList.contains("fchildren") ? (nx as HTMLElement) : null;
      }
    }
    return null;
  }

  /** Push dir_changed : recharge chirurgicalement le dossier déplié —
   *  scroll, sélection et sous-arbres dépliés préservés (leurs watches
   *  propres les rafraîchiront), contenu inchangé = zéro retouche DOM.
   *  Panneau/arbre masqué ou autre session : ignoré — le rechargement
   *  à l'affichage couvre la staleness (dirty sans travail pour rien). */
  private onDirChanged(m: { session?: string; path?: string }) {
    if (!app.current || m.session !== app.current.id) return;
    if (!this.treeOpen) return;
    // Arbre visible : panneau fichiers ouvert (mode docké) ou flottant
    // affiché (mode détaché — le panneau peut être fermé).
    if ($("file-panel").hidden && $("ft-float").hidden) return;
    const rel = m.path ?? "";
    const box = rel === "" ? $("file-tree") : this.expandedBox(rel);
    if (!box) return;
    void this.refreshBox(box, rel);
  }

  /** Reconcile des entrées directes de `box` avec le list_dir courant :
   *  ajouts insérés triés, disparitions retirées (+ leur sous-arbre et
   *  ses watches), tailles rafraîchies — rien d'autre n'est touché. */
  private async refreshBox(box: HTMLElement, rel: string) {
    const sid = app.current?.id;
    if (!sid) return;
    let r: { dir: string; entries: DirEntry[] };
    try {
      r = await callBg<{ dir: string; entries: DirEntry[] }>("list_dir", {
        session: sid, path: rel,
      });
    } catch {
      return; // dossier parti/perms — le watch du parent fera le ménage
    }
    // Arbre reconstruit ou session changée pendant l'appel → la boîte
    // détachée n'est plus la cible.
    if (!box.isConnected || app.current?.id !== sid) return;
    const depth = rel ? rel.split("/").length : 0;
    const conn = app.current.conn;
    const cur = new Map<string, HTMLElement>();
    for (const ch of Array.from(box.children)) {
      const h = ch as HTMLElement;
      // .fnew = saisie de nom en cours : pas de data-rel, hors listing —
      // le reconcile ne doit pas tuer la frappe de l'utilisateur.
      if (h.classList.contains("fnode") && !h.classList.contains("fnew")) {
        cur.set(h.dataset.rel ?? "", h);
      }
    }
    for (const en of r.entries) {
      const childRel = rel ? `${rel}/${en.name}` : en.name;
      const el = cur.get(childRel);
      if (el) {
        cur.delete(childRel);
        if (el.classList.contains("is-dir") !== en.dir) {
          // fichier ↔ dossier : le nœud est recréé (classe + handler
          // distincts), sa boîte d'enfants et ses watches partent —
          // le sien inclus s'il était déplié.
          const nx = el.nextElementSibling;
          if (nx?.classList.contains("fchildren")) {
            this.unwatchBox(nx as HTMLElement, sid, conn);
            nx.remove();
            this.unwatchDir(sid, conn, childRel);
          }
          const node = this.treeNode(childRel, en.name, en, depth, `${r.dir}/${en.name}`);
          if (el.classList.contains("sel")) node.classList.add("sel");
          el.replaceWith(node);
        } else if (!en.dir) {
          const sz = el.querySelector(".fsize");
          if (sz) sz.textContent = fmtSize(en.size);
        }
        continue;
      }
      this.insertSorted(box, this.treeNode(childRel, en.name, en, depth, `${r.dir}/${en.name}`));
    }
    // Entrées disparues : nœud + boîte d'enfants + watches (sous-arbre
    // déplié ET le dossier lui-même, sinon fuite de watch démon).
    for (const el of cur.values()) {
      const nx = el.nextElementSibling;
      if (nx?.classList.contains("fchildren")) {
        this.unwatchBox(nx as HTMLElement, sid, conn);
        nx.remove();
        const rel = el.dataset.rel;
        if (rel != null) this.unwatchDir(sid, conn, rel);
      }
      el.remove();
    }
    box.querySelector(":scope > .fempty")?.remove();
    box.querySelector(":scope > .ferr")?.remove();
    if (!box.querySelector(":scope > .fnode")) {
      box.insertAdjacentHTML("beforeend", `<div class="fempty">${t("tree_empty")}</div>`);
    }
  }

  /** Ouvre/replie un dossier — chargement paresseux à chaque expansion
   *  (le contenu change pendant que l'agent travaille, pas de cache). */
  private async toggleDir(el: HTMLElement) {
    const arrow = el.querySelector<HTMLElement>(".farrow")!;
    const next = el.nextElementSibling;
    if (next?.classList.contains("fchildren")) {
      // Repli : le dossier et tout son sous-arbre déplié quittent
      // l'affichage → unwatch (descendants d'abord, puis le dossier).
      const box = next as HTMLElement;
      const sid = app.current?.id;
      const conn = app.current?.conn;
      if (sid) {
        this.unwatchBox(box, sid, conn);
        const rel = el.dataset.rel;
        if (rel != null) this.unwatchDir(sid, conn, rel);
      }
      box.remove();
      arrow.textContent = "\u25b8";
      return;
    }
    await this.expandDir(el);
  }

  /** Charge les enfants d'un dossier (lazy) et renvoie la boîte `.fchildren`
   *  — ou celle déjà ouverte. null si le nœud a été détaché entre-temps
   *  ou si `valid` devient faux pendant le list_dir (révélation dépassée
   *  → ni boîte ni watch insérés dans un arbre qui n'en veut plus). */
  private async expandDir(el: HTMLElement, valid?: () => boolean): Promise<HTMLElement | null> {
    const next = el.nextElementSibling;
    if (next?.classList.contains("fchildren")) return next as HTMLElement;
    const arrow = el.querySelector<HTMLElement>(".farrow")!;
    const rel = el.dataset.rel ?? "";
    const sid = app.current?.id;
    const conn = app.current?.conn;
    if (!sid) { arrow.textContent = "\u25b8"; return null; }
    arrow.textContent = "…";
    const box = document.createElement("div");
    box.className = "fchildren";
    try {
      const r = await callBg<{ dir: string; entries: DirEntry[] }>("list_dir", {
        session: sid,
        path: rel,
      });
      if (!r.entries.length) {
        box.innerHTML = `<div class="fempty">${t("tree_empty")}</div>`;
      }
      const depth = rel ? rel.split("/").length : 0;
      for (const en of r.entries) {
        const childRel = rel ? `${rel}/${en.name}` : en.name;
        box.appendChild(this.treeNode(childRel, en.name, en, depth, `${r.dir}/${en.name}`));
      }
    } catch (e) {
      box.innerHTML = `<div class="ferr">${esc(String(e))}</div>`;
    }
    if (!el.isConnected || (valid && !valid())) return null;
    // Un expandDir concurrent (clic manuel, quick-open, recherche,
    // révélation auto — revealChain ne sérialise que cette dernière)
    // a pu insérer sa boîte pendant notre list_dir : réutiliser celle-ci
    // plutôt qu'empiler un doublon (.fchildren jumeaux + double watch).
    const raced = el.nextElementSibling;
    if (raced?.classList.contains("fchildren")) return raced as HTMLElement;
    el.after(box);
    arrow.textContent = "\u25be";
    // Dossier désormais affiché → watch FS (silencieux si non suivi).
    this.watchDir(sid, conn, rel);
    return box;
  }

  /** Racine = cwd canonique de la session (renvoyé par list_dir ""). */
  private async loadTreeRoot() {
    const tree = $("file-tree");
    // Reconstruction complète : les dossiers dépliés affichés changent
    // → tous les watches repartent (le re-watch de "" suit juste après).
    this.unwatchAll();
    tree.innerHTML = "";
    if (!app.current) return;
    try {
      const r = await callBg<{ dir: string; entries: DirEntry[] }>("list_dir", {
        session: app.current.id,
        path: "",
      });
      const hd = document.createElement("div");
      hd.className = "froot";
      hd.dataset.rel = "";
      hd.dataset.abs = r.dir;
      hd.innerHTML = `<span class="fico">${icon("folder")}</span><span class="fname">${esc(r.dir)}</span>`;
      hd.title = r.dir;
      this.treeRootDir = r.dir;
      if (isAndroid() && app.current) {
        setFileTitle(r.dir);
        renderRecents(app.current.id, app.current.conn, (p) => void this.openFilePanel(p));
      }
      bindCtx(hd, (x, y) => this.openFileCtx(x, y, hd));
      tree.appendChild(hd);
      for (const en of r.entries) {
        tree.appendChild(this.treeNode(en.name, en.name, en, 0, `${r.dir}/${en.name}`));
      }
      if (!r.entries.length) {
        tree.insertAdjacentHTML("beforeend", `<div class="fempty">${t("tree_empty")}</div>`);
      }
      // La racine est toujours affichée quand l'arbre l'est → watchée.
      this.watchDir(app.current.id, app.current.conn, "");
    } catch (e) {
      tree.innerHTML = `<div class="ferr">${esc(String(e))}</div>`;
    }
    // Racine (re)chargée : treeRootDir canonique frais — recalcul du rel
    // du fichier ouvert puis révélation dans l'arbre reconstruit (couvre
    // aussi la première ouverture de la colonne après un openFilePanel).
    this.refreshOpenRel();
    this.revealOpened();
  }

  private setTreeVisible(v: boolean) {
    this.treeOpen = v;
    $("ft-side").hidden = !v;
    $("btn-tree-refresh").hidden = !v;
    this.syncFloat();
    this.clearSearch();
    // Le chargement ne dépend plus du panneau : en mode détaché l'arbre
    // vit dans le flottant, visible même panneau fichiers fermé.
    if (v && (!$("file-panel").hidden || this.float.isDetached())) {
      this.treeReady = this.loadTreeRoot();
    }
    // Arbre masqué : plus aucun dossier affiché → zéro watch (dirty
    // sans travail ; le re-affichage recharge de toute façon).
    if (!v) this.unwatchAll();
    // La colonne arborescence prend/restitue de la largeur → le split
    // md (côte-à-côte ↔ empilé) se ré-évalue.
    this.updateSplitLayout();
    // Visibilité de l'arbre changée : (re)tente la révélation du
    // fichier ouvert — différée tant que l'arbre n'était pas visible.
    this.revealOpened();
  }

  /** Visibilité du flottant = arbre affiché ET mode détaché. Le bouton
   *  pop-out reflète le mode (état actif). */
  private syncFloat() {
    $("ft-float").hidden = !(this.treeOpen && this.float.isDetached());
    $("btn-tree-pop").classList.toggle("on", this.float.isDetached());
  }

  /** Bascule colonne dockée ↔ fenêtre flottante. Activer implique
   *  l'arbre visible ; le contenu déjà chargé n'est pas re-fetché. */
  private setTreeFloat(on: boolean) {
    if (isAndroid()) return;
    if (on === this.float.isDetached()) {
      // Déjà dans le mode demandé : n'agir que si l'arbre est masqué
      // (setTreeVisible(true) sur un arbre déjà ouvert rechargerait
      // l'arbre et perdrait les dossiers dépliés).
      if (on && !this.treeOpen) this.setTreeVisible(true);
      return;
    }
    if (on) {
      const wasOpen = this.treeOpen;
      const panelHidden = $("file-panel").hidden;
      if (!wasOpen) this.setTreeVisible(true);
      this.float.attach();
      // Arbre affiché pour la première fois panneau fermé : le
      // setTreeVisible ci-dessus n'a pas pu charger (ni panneau ni
      // flottant visible à ce moment) → chargement maintenant.
      if (!wasOpen && panelHidden) this.treeReady = this.loadTreeRoot();
    } else {
      this.float.dock();
    }
    this.syncFloat();
    // La colonne change de place → le split md se ré-évalue.
    this.updateSplitLayout();
    // Le flottant attache/détache change la visibilité effective de
    // l'arbre → (re)tente la révélation du fichier ouvert.
    this.revealOpened();
  }

  /** Palette quick-open : révèle un dossier dans l'arbre — panneau et
   *  arborescence ouverts, chargement racine attendu avant le dépliage.
   *  btn-files.click() fait déjà setTreeVisible(true) → pas de second
   *  loadTreeRoot à chaîner ici. */
  async revealInTree(rel: string) {
    if ($("file-panel").hidden) $("btn-files").click();
    else if (!this.treeOpen) this.setTreeVisible(true);
    await this.treeReady;
    void this.revealDir(rel);
  }

  // -- Recherche par nom de fichier (find_files démon) -----------------------

  private searchSeq = 0;
  private searchTimer = 0;

  /** Debounce la recherche à la frappe. */
  private onSearchInput() {
    window.clearTimeout(this.searchTimer);
    this.searchTimer = window.setTimeout(() => void this.runSearch(), 250);
  }

  /** Vide la recherche et rend sa place à l'arbre (annule aussi la
   *  requête en vol via searchSeq). */
  private clearSearch() {
    window.clearTimeout(this.searchTimer);
    this.searchSeq++;
    const q = $("ft-q") as HTMLInputElement;
    if (q.value) q.value = "";
    $("file-hits").hidden = true;
    $("file-hits").innerHTML = "";
    $("file-tree").hidden = false;
  }

  /** Recherche récursive côté démon ; repli sur le filtrage local des
   *  dossiers déjà ouverts si le démon ne connaît pas find_files. */
  private async runSearch() {
    const q = ($("ft-q") as HTMLInputElement).value.trim();
    const seq = ++this.searchSeq;
    if (!q) {
      $("file-hits").hidden = true;
      $("file-tree").hidden = false;
      return;
    }
    if (!app.current) return;
    const sid = app.current.id;
    $("file-tree").hidden = true;
    $("file-hits").hidden = false;
    try {
      const r = await callBg<{
        matches: { path: string; dir: boolean; size: number }[];
        truncated: boolean;
      }>("find_files", { session: sid, query: q });
      if (seq !== this.searchSeq || app.current?.id !== sid) return;
      this.renderHits(r.matches, r.truncated);
    } catch (e) {
      if (seq !== this.searchSeq || app.current?.id !== sid) return;
      // Démon sans find_files → erreur « parse: unknown variant …» ;
      // client hybride sans le bras req_from → « méthode inconnue ».
      // Volontairement étroit : « session inconnue » etc. ne doivent
      // pas tomber dans le repli.
      if (/unknown variant|méthode inconnue/i.test(String(e))) {
        this.localSearch(q.toLowerCase());
      } else {
        $("file-hits").innerHTML = `<div class="ferr">${esc(String(e))}</div>`;
      }
    }
  }

  /** Rendu des résultats : clic fichier → viewer, clic dossier → déplie
   *  l'arbre jusqu'au nœud. */
  private renderHits(matches: { path: string; dir: boolean; size: number }[], truncated: boolean) {
    const hits = $("file-hits");
    hits.innerHTML = "";
    for (const m of matches) hits.appendChild(this.hitNode(m.path, m.dir, fmtSize(m.size)));
    if (!matches.length) {
      hits.innerHTML = `<div class="fempty">${esc(t("file_search_none"))}</div>`;
    } else if (truncated) {
      hits.insertAdjacentHTML("beforeend", `<div class="fempty">${esc(t("file_search_trunc"))}</div>`);
    }
  }

  private hitNode(rel: string, dir: boolean, sizeText: string): HTMLElement {
    const name = rel.split("/").pop() ?? rel;
    const parent = rel.includes("/") ? rel.slice(0, rel.lastIndexOf("/")) : "";
    const d = document.createElement("div");
    d.className = "fhit" + (dir ? " is-dir" : "") + (name.startsWith(".") ? " fdot" : "");
    d.dataset.rel = rel;
    d.dataset.abs = this.treeRootDir ? `${this.treeRootDir}/${rel}` : rel;
    d.innerHTML =
      `<span class="fico">${icon(dir ? "folder" : "file")}</span>` +
      `<span class="fname">${esc(name)}</span>` +
      `<span class="fhdir">${esc(parent)}</span>` +
      (dir ? "" : `<span class="fsize">${esc(sizeText)}</span>`);
    d.title = rel;
    d.onclick = () => {
      if (dir) void this.revealDir(rel);
      else void this.openFilePanel(rel);
    };
    bindCtx(d, (x, y) => this.openFileCtx(x, y, d));
    return d;
  }

  /** Vieux démon sans find_files : filtre les nœuds déjà chargés dans
   *  l'arbre (dossiers ouverts seulement), avec un bandeau d'info. */
  private localSearch(lq: string) {
    const hits = $("file-hits");
    hits.innerHTML = `<div class="fempty">${esc(t("file_search_local"))}</div>`;
    for (const n of $("file-tree").querySelectorAll<HTMLElement>(".fnode")) {
      const name = n.dataset.rel?.split("/").pop() ?? "";
      if (!name.toLowerCase().includes(lq)) continue;
      const isDir = n.classList.contains("is-dir");
      const size = n.querySelector(".fsize")?.textContent ?? "";
      hits.appendChild(this.hitNode(n.dataset.rel ?? name, isDir, size));
    }
  }

  // -- Révélation du fichier ouvert dans l'arbre (#474) -----------------

  /** `abs` ramené au cwd de l'arbre ('/'-rel) — null si hors workspace
   *  ou racine inconnue. Deux bases : treeRootDir (cwd canonique,
   *  prioritaire) et le cwd BRUT de session — les chemins observés
   *  (liens .flink, `path` du démon = cwd.join non canonicalisé) sont
   *  exprimés dans l'espace du cwd saisi, symlink éventuel compris ;
   *  comparer canonique-à-brut ratait le cas `/lien/ws` → `/real/ws`.
   *  rootSegs/relUnderRoot gèrent '\', verbatim Windows et la casse. */
  private absToTreeRel(abs: string): string | null {
    const ci = isWindows();
    for (const root of [this.treeRootDir, app.current?.cwd ?? ""]) {
      const rel = relUnderRoot(abs, root, ci);
      if (rel !== null) return rel;
    }
    return null;
  }

  /** Mémorise le fichier ouvert et tente la révélation immédiate.
   *  `path` = argument d'openFilePanel : relatif au cwd → rel direct
   *  (faisant foi) ; absolu → comparé aux racines (ci-dessus) ;
   *  '~' → en attente du chemin résolu du démon. */
  private noteOpenedFile(path: string) {
    this.openGen++;
    this.openAbs = null;
    this.openRel = null;
    this.openRelTrusted = false;
    if (path.startsWith("~")) {
      // Home du démon inconnu côté client → hors workspace jusqu'à ce
      // que le chemin résolu du démon arrive (noteResolvedPath).
    } else if (/^(\/|\\\\|[a-zA-Z]:[\\/])/.test(path)) {
      this.openAbs = path;
      this.openRel = this.absToTreeRel(path);
    } else {
      this.openRel = cwdRelPath(path);
      this.openRelTrusted = true;
    }
    this.revealOpened();
  }

  /** Le démon a renvoyé le chemin absolu du fichier ouvert (read_file,
   *  readFileBytes, pdf — cwd.join côté serveur, PAS canonicalisé) :
   *  il fait foi quand il tombe dans le workspace (utile pour '~'
   *  expandé), mais un résultat « hors workspace » peut être un faux
   *  négatif (cwd via symlink ≠ treeRootDir canonique) → ne jamais
   *  écraser un openRel issu d'un argument relatif. `gen` attache la
   *  réponse à son ouverture : une résolution partie avant un switch
   *  de session ou un nouvel openFilePanel est ignorée. */
  private noteResolvedPath(abs: string, gen: number) {
    if (!abs || gen !== this.openGen) return;
    this.openAbs = abs;
    const rel = this.absToTreeRel(abs);
    const prev = this.openRel;
    if (rel !== null || !this.openRelTrusted) this.openRel = rel;
    if (this.openRel !== prev) this.revealOpened();
  }

  /** Recalcule openRel depuis openAbs avec la racine courante — appelé
   *  après chaque loadTreeRoot (treeRootDir canonique fraîche). Un
   *  openRel issu d'un argument relatif est conservé tel quel. */
  private refreshOpenRel() {
    if (this.openAbs && !this.openRelTrusted) {
      this.openRel = this.absToTreeRel(this.openAbs);
    }
  }

  /** Arbre effectivement visible : colonne affichée ET (panneau
   *  fichiers ouvert OU flottant détaché affiché) — même critère que
   *  onDirChanged. Déplier un arbre masqué créerait des watches pour
   *  rien (le cycle de vie veut zéro watch arbre caché) → la
   *  révélation est différée, rejouée aux transitions de visibilité
   *  (setTreeVisible/setTreeFloat/closeFilePanel/loadTreeRoot). */
  private treeVisible(): boolean {
    return this.treeOpen && (!$("file-panel").hidden || !$("ft-float").hidden);
  }

  /** Révèle le fichier ouvert dans l'arbre — fire-and-forget : attend le
   *  chargement racine en vol (treeReady), déplie les ancêtres,
   *  sélectionne et scroll. Arbre/colonne fermés : aucune navigation
   *  forcée et aucun watch — l'état (openRel) est conservé et la
   *  révélation rejouée à la prochaine visibilité. Hors workspace
   *  (openRel null) : retire le .sel mensonger. Une recherche active
   *  est vidée par revealDir. */
  private revealOpened() {
    const rel = this.openRel;
    const seq = ++this.revealSeq;
    for (const n of $("file-tree").querySelectorAll<HTMLElement>(".fnode.sel")) {
      n.classList.remove("sel");
    }
    if (rel == null) return;
    this.revealChain = this.revealChain
      .then(async () => {
        if (seq !== this.revealSeq) return;
        await this.treeReady;
        if (seq !== this.revealSeq || this.openRel !== rel) return;
        if (!this.treeVisible()) return;
        // `valid` propage l'invalidation DANS expandTo : une révélation
        // dépassée (autre fichier ouvert, panneau masqué, session
        // changée) avorte avant chaque niveau et avant le .sel final.
        await this.revealDir(rel, () =>
          seq === this.revealSeq &&
          this.openRel === rel &&
          this.treeVisible());
      })
      .catch(() => {});
  }

  /** Déplie les ancêtres de `rel` dans l'arbre (chargement lazy niveau
   *  par niveau), sélectionne le nœud et le rend visible. `valid` est
   *  revalidé après chaque attente et avant le .sel — une révélation
   *  dépassée ne laisse ni sélection ni expansion en vol. */
  private async revealDir(rel: string, valid?: () => boolean) {
    const node = await this.expandTo(rel, valid);
    if (!node || (valid && !valid())) return;
    // La recherche ne couvre que la vue arbre : vidée une fois la
    // révélation acquise — un expandTo avorté n'y touche pas.
    this.clearSearch();
    for (const n of $("file-tree").querySelectorAll<HTMLElement>(".fnode.sel")) {
      n.classList.remove("sel");
    }
    node.classList.add("sel");
    node.scrollIntoView({ block: "nearest" });
  }

  /** Déplie les ancêtres de `rel` et renvoie son nœud — null si un
   *  segment a disparu entre-temps, n'est pas un dossier, ou si `valid`
   *  devient faux en cours de route (révélation dépassée). */
  private async expandTo(rel: string, valid?: () => boolean): Promise<HTMLElement | null> {
    const segs = rel.split("/");
    let container: HTMLElement = $("file-tree");
    let node: HTMLElement | null = null;
    for (let i = 0; i < segs.length; i++) {
      if (valid && !valid()) return null;
      const cur = segs.slice(0, i + 1).join("/");
      node = null;
      for (const ch of Array.from(container.children)) {
        const h = ch as HTMLElement;
        if (h.classList.contains("fnode") && h.dataset.rel === cur) {
          node = h;
          break;
        }
      }
      if (!node) return null;
      if (i < segs.length - 1) {
        if (!node.classList.contains("is-dir")) return null;
        const box = await this.expandDir(node, valid);
        if (!box || (valid && !valid())) return null;
        container = box;
      }
    }
    return node;
  }

  private hideFileCtx() {
    hideMenu(this.ctx, "fctx");
  }

  /** Menu contextuel clic droit : nouveau fichier/dossier, éditer /
   *  copier contenu / chemin absolu / supprimer. Android : rendu en
   *  action-sheet ancré en bas. */
  private openFileCtx(x: number, y: number, el: HTMLElement) {
    const rel = el.dataset.rel ?? "";
    const abs = el.dataset.abs ?? rel;
    const isDir = el.classList.contains("is-dir");
    // Racine (en-tête cwd) ou fond de l'arbre : création seulement.
    const isRoot = el.classList.contains("froot") || el.id === "file-tree";
    this.ctx.innerHTML = abs ? `<div class="fctx-path">${esc(abs)}</div>` : "";
    menuBtn(this.ctx, t("ctx_new_file"), "", () => {
      this.hideFileCtx();
      void this.beginCreate(el, false);
    });
    menuBtn(this.ctx, t("ctx_new_folder"), "", () => {
      this.hideFileCtx();
      void this.beginCreate(el, true);
    });
    if (isRoot) {
      if (abs) {
        menuBtn(this.ctx, t("ctx_copy_path"), "", () => {
          this.hideFileCtx();
          void copyText(abs);
        });
      }
      placeMenu(this.ctx, "fctx", x, y);
      return;
    }
    if (!isDir) {
      menuBtn(this.ctx, t("ctx_edit"), "", () => {
        this.hideFileCtx();
        void this.openFilePanel(rel, { edit: true });
      });
      menuBtn(this.ctx, t("ctx_copy"), "", () => {
        this.hideFileCtx();
        // Lecture par tranches (cap frame #415) — 512 Kio comme avant.
        void readFileBytes(app.current!.id, app.current!.conn, rel, 512 * 1024)
          .then((r) => copyText(new TextDecoder().decode(r.bytes)))
          .catch((e) => showErr(String(e)));
      });
    }
    menuBtn(this.ctx, t("ctx_copy_path"), "", () => {
      this.hideFileCtx();
      void copyText(abs);
    });
    menuBtn(this.ctx, t("ctx_download"), "", () => {
      this.hideFileCtx();
      void this.downloadEntry(rel);
    });
    menuBtn(this.ctx, t("ctx_delete"), "danger", (b) => {
      // Double-clic armé : "Supprimer" → "confirmer ?" → suppression
      if (!b.dataset.armed) {
        b.dataset.armed = "1";
        b.textContent = t("ctx_confirm");
        return;
      }
      this.hideFileCtx();
      void call("delete_path", { session: app.current!.id, path: rel })
        .then(() => {
          // Le même chemin peut être rendu dans l'arbre ET dans les
          // résultats de recherche — retirer les deux occurrences.
          for (const host of [$("file-tree"), $("file-hits")]) {
            for (const n of host.querySelectorAll<HTMLElement>(".fnode,.fhit")) {
              if (n.dataset.rel !== rel) continue;
              const nx = n.nextElementSibling;
              if (nx?.classList.contains("fchildren")) nx.remove();
              n.remove();
            }
          }
        })
        .catch((e) => showErr(String(e)));
    });
    placeMenu(this.ctx, "fctx", x, y);
  }

  /** Entrée ctx « nouveau » : dossier cible = le dossier cliqué, le
   *  parent d'un fichier, ou la racine (en-tête cwd / fond de l'arbre).
   *  Déplie la cible puis ouvre la saisie inline du nom. */
  private async beginCreate(el: HTMLElement, dir: boolean) {
    if (!app.current) return;
    const rel = el.dataset.rel ?? "";
    const isDir =
      el.classList.contains("is-dir") ||
      el.classList.contains("froot") ||
      el.id === "file-tree";
    const parentRel = isDir
      ? rel
      : rel.includes("/")
        ? rel.slice(0, rel.lastIndexOf("/"))
        : "";
    this.clearSearch();
    let box: HTMLElement | null = $("file-tree");
    if (parentRel) {
      // Le dossier peut être encore replié (ctx depuis un résultat de
      // recherche) — dépliage lazy niveau par niveau.
      const node = await this.expandTo(parentRel);
      if (!node || !node.classList.contains("is-dir")) {
        showErr(t("tree_gone"));
        return;
      }
      box = await this.expandDir(node);
      if (!box || !box.isConnected) return;
    }
    // L'entrée va remplir la boîte — « (vide) »/erreur n'ont plus lieu
    // d'être. Enfants directs seulement : le .fempty d'un sous-dossier
    // déplié ne doit pas disparaître (restauré dans close() si annulé).
    box.querySelector(":scope > .fempty")?.remove();
    box.querySelector(":scope > .ferr")?.remove();
    this.inlineNameRow(box, parentRel, dir);
  }

  /** Ligne de saisie du nom dans `box` : Enter crée via create_path,
   *  Échap/perte de focus annule. Après création le nœud est inséré à
   *  sa place triée (pas de rechargement) et un fichier s'ouvre en
   *  édition dans le viewer. */
  private inlineNameRow(box: HTMLElement, parentRel: string, dir: boolean) {
    if (!app.current) return; // session fermée pendant le dépliage
    const depth = parentRel ? parentRel.split("/").length : 0;
    const row = document.createElement("div");
    row.className = "fnode fnew";
    row.style.paddingLeft = `${6 + depth * 14}px`;
    row.innerHTML =
      `<span class="farrow"></span>` +
      `<span class="fico">${icon(dir ? "folder" : "file")}</span>`;
    const inp = document.createElement("input");
    inp.className = "fnew-name";
    inp.placeholder = t(dir ? "new_folder_ph" : "new_file_ph");
    row.appendChild(inp);
    // En tête de boîte — sous l'en-tête .froot quand c'est la racine.
    const first = box.id === "file-tree"
      ? box.querySelector(".froot")?.nextElementSibling
      : box.firstElementChild;
    box.insertBefore(row, first ?? null);
    const sid = app.current!.id;
    const conn = app.current!.conn;
    let closed = false;
    // Appel RPC en vol : Chromium dispatche blur quand l'input focalisé
    // devient disabled (WebView2, Android) — sans ce garde le blur
    // fermerait la saisie en plein commit.
    let inflight = false;
    const close = () => {
      if (closed) return;
      closed = true;
      row.remove();
      // Restaure « (vide) » si la boîte reste sans entrée après annulation.
      if (box.isConnected && !box.querySelector(":scope > .fnode")) {
        box.insertAdjacentHTML("beforeend", `<div class="fempty">${t("tree_empty")}</div>`);
      }
    };
    const commit = async () => {
      if (closed || inflight) return;
      const name = inp.value.trim();
      if (!name) { close(); return; } // vide = annuler
      if (/[\\/]/.test(name) || name === "." || name === "..") {
        showErr(t("name_invalid"));
        inp.focus();
        return;
      }
      // Session changée pendant la saisie → annuler plutôt que créer
      // dans le mauvais workspace.
      if (app.current?.id !== sid) { close(); return; }
      const rel = parentRel ? `${parentRel}/${name}` : name;
      inflight = true;
      inp.disabled = true;
      try {
        await call("create_path", { session: sid, conn, path: rel, dir });
      } catch (e) {
        inflight = false;
        inp.disabled = false;
        showErr(String(e));
        inp.focus();
        return;
      }
      closed = true;
      row.remove();
      // Boîte remplacée ou session changée pendant l'appel : l'entrée
      // existe mais l'arbre visible n'est plus le bon — rien à insérer.
      if (app.current?.id !== sid || !box.isConnected) return;
      // Un push dir_changed a pu insérer l'entrée pendant le RPC :
      // réutiliser le nœud présent plutôt que la doubler.
      let node: HTMLElement | undefined;
      for (const n of box.querySelectorAll<HTMLElement>(":scope > .fnode")) {
        if (n.dataset.rel === rel) { node = n; break; }
      }
      if (!node) {
        const en: DirEntry = { name, dir, size: 0 };
        node = this.treeNode(rel, name, en, depth,
          this.treeRootDir ? `${this.treeRootDir}/${rel}` : rel);
        this.insertSorted(box, node);
      }
      for (const n of $("file-tree").querySelectorAll<HTMLElement>(".fnode.sel")) {
        n.classList.remove("sel");
      }
      node.classList.add("sel");
      node.scrollIntoView({ block: "nearest" });
      if (!dir) void this.openFilePanel(rel, { edit: true });
    };
    inp.addEventListener("keydown", (e) => {
      e.stopPropagation();
      if (e.key === "Enter") void commit();
      else if (e.key === "Escape") close();
    });
    inp.addEventListener("click", (e) => e.stopPropagation());
    // Perte de focus = annuler : pas de création surprise d'un nom à
    // moitié tapé. Pas pendant l'appel (blur synthétique du disabled).
    inp.addEventListener("blur", () => { if (!inflight) close(); });
    inp.focus();
    inp.scrollIntoView({ block: "nearest" });
  }

  /** Insère `node` dans `box` selon le tri du démon : dossiers d'abord,
   *  puis nom alpha insensible à la casse. */
  private insertSorted(box: HTMLElement, node: HTMLElement) {
    const dir = node.classList.contains("is-dir");
    const name = (node.dataset.rel?.split("/").pop() ?? "").toLowerCase();
    for (const ch of Array.from(box.children)) {
      const h = ch as HTMLElement;
      // .fnew exclu : la saisie de nom reste en tête, sans data-rel.
      if (!h.classList.contains("fnode") || h.classList.contains("fnew")) continue;
      const hDir = h.classList.contains("is-dir");
      if (!hDir && dir) { box.insertBefore(node, h); return; }
      if (hDir === dir) {
        const hName = (h.dataset.rel?.split("/").pop() ?? "").toLowerCase();
        if (hName > name) { box.insertBefore(node, h); return; }
      }
    }
    box.appendChild(node);
  }

  /** « Télécharger » d'un .flink du fil (chemin nu, lien md ou
   *  inline-code — relatif, absolu ou ~…) : même pipeline que
   *  downloadEntry. `~…` est d'abord résolu par le démon via read_file
   *  (limit 0 = sonde de chemin, aucune donnée lue — le client ne
   *  connaît pas le home du démon) ; tout le reste part tel quel à
   *  download_path, qui reste borné au workspace par resolve_in_cwd :
   *  un chemin hors workspace est refusé par le démon avec une erreur
   *  explicite — la borne n'est jamais contournée côté client. */
  async downloadLinkPath(raw: string) {
    if (!app.current) return;
    let path = raw;
    if (raw.startsWith("~")) {
      const sid = app.current.id;
      const conn = app.current.conn;
      const r = await call<{ path?: string }>("read_file", {
        session: sid, conn, path: raw, binary: false, offset: 0, limit: 0,
      }).catch((e) => {
        showErr(String(e));
        return null;
      });
      if (!r?.path) return;
      path = r.path;
    }
    await this.downloadEntry(path);
  }

  /** Télécharge un fichier/dossier du workspace vers le disque local :
   *  infos (nom suggéré — .zip pour un dossier) → Android : session
   *  de téléchargement (MediaStore API 29+, dossier externe app sinon)
   *  ; desktop : dialogue « Enregistrer sous » → tranches base64 démon
   *  → write_download ou media_store_download_*. Session/conn figées :
   *  un changement de
   *  session en cours de route n'envoie pas les tranches sur le mauvais
   *  serveur (la sysline disparaît au switch, le téléchargement finit). */
  private async downloadEntry(path: string) {
    if (!app.current) return;
    const sid = app.current.id;
    const conn = app.current.conn;
    const info = await call<{ name: string; dir: boolean; size: number | null }>(
      "download_path",
      { session: sid, conn, path, offset: 0, limit: 0 },
    ).catch((e) => {
      showErr(String(e));
      return null;
    });
    if (!info) return;
    if (isWeb) {
      // Navigateur : téléchargement HTTP natif via /download — le
      // navigateur gère dossier de destination, progression, reprise.
      const q = new URLSearchParams({
        session: sid, path, token: wsClient.token() ?? "",
      });
      const a = document.createElement("a");
      a.href = `/download?${q}`;
      a.download = info.name;
      a.click();
      this.deps.sysline(t("dl_done_web", { name: info.name }), "check");
      return;
    }
    let dest: string | null = null;
    let mediaId: number | null = null;
    try {
      if (isAndroid()) {
        const opened = await invoke<{ id: number; path: string }>(
          "media_store_download_open",
          { name: info.name },
        );
        mediaId = opened.id;
        dest = opened.path;
      } else {
        dest = await save({ defaultPath: info.name, title: t("ctx_download") });
      }
    } catch (e) {
      this.deps.sysline(t("dl_failed", { name: info.name, err: String(e) }), "warn");
      showErr(String(e));
      return;
    }
    if (!dest) return; // dialogue annulé
    const target = dest;
    const sys = this.deps.sysline(t("dl_progress", { name: info.name, pct: 0 }), "loader");
    let offset = 0;
    let archive: string | undefined;
    try {
      for (;;) {
        const c = await call<{ total: number; data: string; archive?: string }>(
          "download_path",
          { session: sid, conn, path, offset, limit: 1 << 20, archive },
        );
        archive ??= c.archive;
        let n: number;
        if (isAndroid()) {
          if (mediaId == null) throw new Error("media download not opened");
          n = await invoke<number>("media_store_download_write", {
            id: mediaId,
            data: c.data,
          });
        } else {
          n = await invoke<number>("write_download", {
            path: target,
            data: c.data,
            append: offset > 0,
          });
        }
        offset += n;
        sys.innerHTML = `${icon("loader")} ${esc(t("dl_progress", {
          name: info.name,
          pct: Math.round((offset * 100) / Math.max(c.total, 1)),
        }))}`;
        if (offset >= c.total) break;
      }
      if (isAndroid()) {
        if (mediaId == null) throw new Error("media download not opened");
        const closed = await invoke<{ path: string }>(
          "media_store_download_close",
          { id: mediaId },
        );
        mediaId = null;
        dest = closed.path;
      }
      sys.innerHTML = `${icon("check")} ${esc(t("dl_done", { name: info.name, dest }))}`;
    } catch (e) {
      if (mediaId != null) {
        await invoke("media_store_download_abort", { id: mediaId }).catch(() => {});
        mediaId = null;
      }
      sys.innerHTML = `${icon("warn")} ${esc(t("dl_failed", { name: info.name, err: String(e) }))}`;
      showErr(String(e));
    }
  }

  init() {
    // Push FS du démon : rafraîchit le dossier déplié concerné (reconcile
    // sans clobber — un event par watch, debouncé côté démon).
    void listen<{ session?: string; path?: string }>("dir-changed", (m) =>
      this.onDirChanged(m.payload),
    );

    // État initial du select d'encodage (options i18n-free, fixes).
    const encSel = $("fv-enc") as HTMLSelectElement;
    encSel.innerHTML = ENCODINGS.map(
      (e) => `<option value="${e.id}">${e.label}</option>`,
    ).join("");
    encSel.value = defaultEncoding();
    encSel.onchange = () => {
      const cur = this.cur;
      if (!cur) return;
      const enc = encSel.value as Encoding;
      // Encodage changé → re-télécharge et re-décode depuis le disque
      // (dirty guardé : re-décoder écraserait les éditions en cours).
      void (async () => {
        if (!(await this.ensureClean())) {
          this.syncEncSelect();
          return;
        }
        await this.openFilePanel(cur.rel, { enc, edit: this.editOn });
      })();
    };

    this.mdView.init();
    this.pdf.init();
    // Bascule rendu/source : re-évalue le split (aperçu masqué → éditeur
    // seul reprend toute la largeur, sans trait de séparation).
    $("fv-md").addEventListener("click", () => this.updateSplitLayout());
    // fv-edit = icône + label « Éditer » (affordance visible) — pas de
    // data-icon : hydrateIcons écraserait le label au boot.
    $("fv-edit").insertAdjacentHTML("afterbegin", icon("edit"));
    $("fv-edit").onclick = () => {
      if (this.editOn) this.exitEdit();
      else this.enterEdit();
    };
    ($("fv-save") as HTMLButtonElement).onclick = () => void this.saveEdit();
    $("fv-loadall").onclick = () => void this.loadAll();
    $("fv-reload").onclick = () => void this.reloadFile();
    $("fv-overwrite").onclick = () => void this.saveEdit(true);

    const ta = $("file-edit") as HTMLTextAreaElement;
    ta.addEventListener("input", (e) => this.onEditInput(e as InputEvent));
    ta.addEventListener("scroll", () => this.syncEditScroll());
    ta.addEventListener("keydown", (e) => {
      if (e.key === "Tab") {
        e.preventDefault();
        this.pushStep();
        ta.setRangeText("\t", ta.selectionStart, ta.selectionEnd, "end");
        this.lastKnown = this.editSnapshot();
        this.onEditInput();
      } else if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.isComposing) {
        const k = e.key.toLowerCase();
        // Undo/redo custom tant que la pile est active — sinon on laisse
        // le navigateur gérer (gros fichiers, buffer partiel).
        if (k === "z" && (this.undoStack.length || this.redoStack.length || this.undoCapable())) {
          e.preventDefault();
          if (e.shiftKey) this.redo(); else this.undo();
        } else if (k === "y" && (this.undoStack.length || this.redoStack.length || this.undoCapable())) {
          e.preventDefault();
          this.redo();
        } else if (k === "s") {
          e.preventDefault();
          void this.saveEdit();
        }
      } else if (e.key === "Escape") {
        e.preventDefault();
        // Scoper la touche : un Échap remontant à window fermerait
        // aussi l'overlay du panneau (#485) — même garde que l'éditeur
        // de file du composer.
        e.stopPropagation();
        this.exitEdit();
      }
    });
    $("file-view").addEventListener("scroll", (e) => {
      const el = e.target as HTMLElement;
      if (el.scrollTop + el.clientHeight >= el.scrollHeight * 0.85) this.maybeMore();
    });

    // Dialogue dirty : rester / abandonner / enregistrer-puis-continuer.
    // Fermé par Esc/back sans bouton → « rester » (la promesse ne pend pas).
    ($("dlg-filedirty") as HTMLDialogElement).addEventListener("close", () => {
      if (this.cleanRes) this.resolveClean(false);
    });
    $("fd-stay").onclick = () => this.resolveClean(false);
    $("fd-discard").onclick = () => {
      this.dirty = false;
      this.resolveClean(true);
    };
    $("fd-save").onclick = () => {
      void this.saveEdit().then(() => {
        // Conflit → dirty toujours vrai : le bandeau prend le relais.
        this.resolveClean(!this.dirty);
      });
    };

    // Back Android : véto quand le buffer est sale — la fermeture ne doit
    // pas perdre les éditions sans confirmation.
    nav.backGuard = (id) => {
      if ((id === "fileview" || id === "files") && this.dirty) {
        void this.ensureClean().then((ok) => {
          if (!ok) return;
          this.exitEditNow();
          if (id === "fileview") {
            nav.close("fileview");
            $("file-viewer").classList.remove("open");
          } else {
            this.closeFilePanel();
          }
        });
        return false;
      }
      return true;
    };

    $("file-close").onclick = () => this.closeFilePanel();
    // Retour viewer → liste (Android) : en édition, sort d'abord du mode.
    $("fv-back").onclick = () => {
      if (this.editOn) {
        this.exitEdit();
        return;
      }
      stopVideo();
      nav.close("fileview");
      $("file-viewer").classList.remove("open");
    };
    // Chemin du fichier ouvert dans la barre du viewer : clic = copie
    // du chemin complet (même geste que le menu contextuel « copier »).
    $("fv-path").onclick = () => {
      if (!this.viewPath) return;
      void copyText(this.viewPath).then(() => notify("success", t("copied")));
    };
    // Redimensionnement du panneau par son bord gauche
    const panel = $("file-panel");
    const hd = $("file-resize");
    hd.addEventListener("mousedown", (e) => {
      e.preventDefault();
      const move = (ev: MouseEvent) => {
        // Bouton relâché hors fenêtre → mouseup perdu : auto-relâcher.
        if (ev.buttons === 0) {
          up();
          return;
        }
        // « Voulu » = distance au bord droit, NON plafonné : le
        // plafond du mode courant borne l'affichage, la préférence
        // survit au ré-agrandissement (#485 review).
        const wanted = Math.min(
          Math.max(window.innerWidth - ev.clientX, 240),
          window.innerWidth - 8,
        );
        panel.style.width = `${Math.min(wanted, this.filePanelMaxW())}px`;
        localStorage.setItem("ac-filepanel-w", String(wanted));
        // Le split md (côte-à-côte ↔ empilé) dépend de la largeur.
        this.updateSplitLayout();
      };
      const up = () => {
        window.removeEventListener("mousemove", move);
        window.removeEventListener("mouseup", up);
      };
      window.addEventListener("mousemove", move);
      window.addEventListener("mouseup", up);
    });
    const saved = Number(localStorage.getItem("ac-filepanel-w"));
    if (saved > 240) panel.style.width = `${saved}px`;

    // Splitter explorateur ↔ preview (#ft-side / #file-viewer) : drag
    // borné (≥ FT_SIDE_MIN côté arbre, ≥ FT_VIEW_MIN côté preview),
    // largeur persistée, dbl-clic = retour à la largeur CSS par défaut
    // (clamp docké / 44 % overlay), flèches ←/→ quand la poignée a le
    // focus. Masqué par CSS quand #ft-side est caché ou sous
    // body.android (layout empilé, pas de split).
    const side = $("ft-side");
    const sd = $("ft-split");
    sd.setAttribute("aria-label", sd.title);
    const applyFtW = (w: number) => {
      const bodyW = $("file-body").clientWidth;
      const max = Math.max(FT_SIDE_MIN, bodyW - FT_VIEW_MIN);
      side.style.width = `${Math.min(Math.max(w, FT_SIDE_MIN), max)}px`;
      localStorage.setItem(FT_W_KEY, String(Math.round(side.getBoundingClientRect().width)));
      // La largeur de l'arbre change → le split md (côte-à-côte ↔
      // empilé) se ré-évalue.
      this.updateSplitLayout();
    };
    sd.addEventListener("pointerdown", (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      const startX = e.clientX;
      const startW = side.getBoundingClientRect().width;
      const move = (ev: PointerEvent) => {
        // Bouton/Doigt relâché hors fenêtre → up perdu : auto-relâcher.
        if (ev.buttons === 0) {
          up();
          return;
        }
        applyFtW(startW + ev.clientX - startX);
      };
      const up = () => {
        window.removeEventListener("pointermove", move);
        window.removeEventListener("pointerup", up);
        window.removeEventListener("pointercancel", up);
      };
      window.addEventListener("pointermove", move);
      window.addEventListener("pointerup", up);
      window.addEventListener("pointercancel", up);
    });
    sd.addEventListener("dblclick", () => {
      side.style.width = "";
      localStorage.removeItem(FT_W_KEY);
      this.updateSplitLayout();
    });
    sd.addEventListener("keydown", (e) => {
      if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      e.preventDefault();
      applyFtW(side.getBoundingClientRect().width + (e.key === "ArrowRight" ? 16 : -16));
    });
    // Largeur persistée : appliquée telle quelle — les bornes restent
    // garanties par min-width/max-width CSS de #ft-side.
    const savedFt = Number(localStorage.getItem(FT_W_KEY));
    if (savedFt > 0) side.style.width = `${savedFt}px`;
    // Redimensionnement fenêtre (rotation mobile, split desktop) :
    // le panneau re-bascule dock ↔ overlay et re-plafonne sa largeur
    // D'ABORD (#485 — syncFilePanelLayout rejoue les mesures dépendantes
    // quand il change quelque chose), puis le split md se ré-évalue.
    const onViewportChange = () => {
      this.syncFilePanelLayout();
      this.updateSplitLayout();
    };
    window.addEventListener("resize", onViewportChange);
    // La sidebar est redimensionnable sans event resize fenêtre : sa
    // largeur entre dans le calcul dock/overlay → on l'observe.
    new ResizeObserver(onViewportChange).observe($("sidebar"));
    // Débordement de la barre du viewer → fondu indicateur (m-45).
    $("fv-bar").addEventListener("scroll", () => this.syncFvBarFade(), { passive: true });
    // Le contenu de la barre change sans scroll ni resize (boutons zoom
    // PDF affichés/masqués, bascule encodage…) → le fondu se recalcule
    // aussi sur mutation, sinon .fv-more peut manquer à l'ouverture.
    new MutationObserver(() => this.syncFvBarFade()).observe($("fv-bar"), {
      childList: true, subtree: true, attributes: true,
      attributeFilter: ["hidden", "class", "style"],
    });
    // Panneau en overlay (#485) : mode modal — Échap le referme pour
    // rendre le fil d'une frappe (le ✕ passe par closeFilePanel, garde
    // dirty comprise). Docké : Échap ne fait rien, panneau persistant.
    // Hiérarchie : defaultPrevented = touche déjà consommée (éditeur,
    // recherche…) ; hors panneau, seuls les vrais champs éditables
    // (composer, inputs…) gardent leur Échap — boutons, liens et focus
    // body restent neutres et referment l'overlay.
    window.addEventListener("keydown", (e) => {
      const p = $("file-panel");
      if (e.key !== "Escape" || e.defaultPrevented || p.hidden
          || !p.classList.contains("fp-overlay")
          || document.querySelector("dialog[open]")) return;
      const t = e.target as HTMLElement | null;
      if (t instanceof HTMLElement && !t.closest("#file-panel")
          && t.closest("input, textarea, select, [contenteditable]")) return;
      this.closeFilePanel();
    });

    // Chemins de fichiers cliquables dans les messages → panneau latéral.
    $("events").addEventListener("click", (e) => {
      const el = (e.target as HTMLElement).closest<HTMLElement>(".flink");
      if (!el?.dataset.path) return;
      // Traité ici : la délégation globale des <a> (initExternalLinks)
      // lit defaultPrevented et laisse ce clic tranquille.
      e.preventDefault();
      void this.openFilePanel(el.dataset.path);
    });

    // 📁 dans le header : ouvre le panneau complet (arbre + viewer)
    $("btn-files").onclick = () => {
      const p = $("file-panel");
      const opening = p.hidden;
      if (opening) {
        p.hidden = false;
        nav.push("files");
        // Largeur = préférence « voulue » bornée par le mode courant +
        // bascule dock ↔ overlay selon la place réelle (sync gère les
        // deux — desktop seulement, no-op Android).
        this.syncFilePanelLayout();
        // Arbre déjà affiché dans le flottant détaché : setTreeVisible
        // rechargerait l'arbre (watches actives → pas périmé) et
        // viderait la recherche — on saute.
        if ($("ft-float").hidden || !this.treeOpen) this.setTreeVisible(true);
      } else {
        this.closeFilePanel();
      }
    };
    // 🗂 dans le panneau : bascule juste la colonne arborescence
    $("btn-tree").onclick = () => this.setTreeVisible($("ft-side").hidden);
    // ⇱ pop-out : la colonne vit dans une fenêtre flottante (desktop ;
    // bouton masqué sur Android, setTreeFloat gardé aussi).
    $("btn-tree-pop").onclick = () => this.setTreeFloat(!this.float.isDetached());
    this.float.init();
    // Mode détaché restauré au boot : synchronise visibilité/bouton
    // (l'arbre reste masqué tant que l'utilisateur ne l'ouvre pas).
    this.syncFloat();
    $("btn-tree-refresh").onclick = () => {
      this.treeReady = this.loadTreeRoot();
    };

    // Recherche par nom : debounce à la frappe, Échap efface (sans
    // déclencher les raccourcis globaux).
    const fq = $("ft-q");
    fq.addEventListener("input", () => this.onSearchInput());
    fq.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        this.clearSearch();
      }
    });

    // Le menu se ferme au clic ailleurs / Échap / scroll de l'arbre — mais un
    // clic DANS le menu ne doit pas le fermer avant l'action (delete armé).
    this.ctx.addEventListener("click", (e) => e.stopPropagation());
    window.addEventListener("click", () => this.hideFileCtx());
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape") this.hideFileCtx();
    });
    $("file-tree").addEventListener("scroll", () => this.hideFileCtx());
    $("file-hits").addEventListener("scroll", () => this.hideFileCtx());
    // Clic droit sur le fond de l'arbre = création à la racine du
    // workspace. Le filtre n'accepte que le conteneur lui-même et les
    // lignes d'état : le touch des nœuds remonterait sinon en bubbling
    // et doublerait le menu (ils ont leur propre bindCtx).
    bindCtx($("file-tree"), (x, y) => this.openFileCtx(x, y, $("file-tree")),
      (e) => {
        const t = e.target as HTMLElement;
        // Enfants directs seulement : un .fempty dans un .fchildren
        // appartient au contexte du sous-dossier, pas à la racine.
        return t === $("file-tree") ||
          (t.parentElement === $("file-tree") &&
            (t.classList.contains("fempty") || t.classList.contains("ferr")));
      });
  }
}
