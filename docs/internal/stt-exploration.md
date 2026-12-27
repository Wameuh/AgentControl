# STT vocal on-device (Android) — exploration

Document d'exploration daté **2026-11-01** (record interne,
`docs/internal/`) — backlog #127. Objectif :
commander les agents à la voix depuis le client Android — **dictée live
(partials en continu) ou push-to-talk → texte injecté dans le composer**
(pas de wake word en v1, cf. §8). MAJ 2026-11-01 : live streaming
natif possible (Nemotron 3.5 multilingue, PR sherpa-onnx #3671 du
12/06/2026) + état des lieux GPU/NPU précis (§3, §11).

## 1. Contexte et invariants (vérifiés dans le code)

- **Client Tauri 2** : webview (TS vanilla) + backend Rust
  (`src-tauri`). Android : pas de binaire ssh, transport
  `Transport::SshNative` (russh), chemins racinés sur
  `app_data_dir` (`client_core::init_paths`, `lib.rs`).
- **`gen/android` n'est PAS commité** : la CI (`client-android` dans
  `build.yml`) fait `npx tauri android init --ci` puis **patche le
  manifest généré par `sed`** pour `CAMERA` (scan QR d'appairage) et
  copie les icônes commitées (`cp -r src-tauri/icons/android/* …`) —
  deux patterns existants et réutilisables pour `RECORD_AUDIO` et
  d'éventuels fichiers Kotlin copiés.
- **APK CI = aarch64 uniquement** (`--target aarch64`,
  `aarch64-linux-android`) — une seule ABI de libs natives suffit.
- **Le grant webview marche déjà** : `pairing.ts` utilise
  `navigator.mediaDevices.getUserMedia` pour la caméra — wry
  (`onPermissionRequest`) relaie le grant. Même graphe possible pour le
  micro **à condition** que la permission OS `RECORD_AUDIO` soit
  accordée à l'app (getUserMedia échoue sinon — même exigence que
  CAMERA : déclaration manifest + grant runtime).
- **Composer** (`features/composer.ts`) : textarea `#input` +
  boutons (`btn-send`, `btn-alt`, `btn-expand`, `btn-cancel`…) — un
  bouton micro `btn-mic` s'y insère ; `isAndroid` (`core/chrome.ts`)
  existe déjà pour le conditionner.
- **i18n = 4 locales** depuis #215 (en/fr/es/de, `src/i18n/*.ts`) —
  toutes les nouvelles chaînes ×4.
- **Pas de canal d'events daemon-wide** : la carte sonde par polling —
  le STT est purement local au client, aucun impact proto/démon.

Exigences implicites : offline (cohérent avec l'esprit self-hosted du
produit), FR+EN au minimum (app localisée), latence perçue « instantanée »
sur une dictée de commande (2–10 s), licence redistribuable.

## 2. Ce que la feature doit faire

| Étape | Détail |
|---|---|
| UX | Toggle `btn-mic` → **partials live injectés en continu dans `#input`** pendant la dictée, figés à l'arrêt (pas d'envoi auto — l'utilisateur relit avant `sendInput`) |
| Audio | 16 kHz mono PCM (entrée des moteurs) — capture native ou webview + rééchantillonnage |
| Modèle | ~685 Mo à récupérer **à la demande depuis les settings** (hors APK — cf. §6.1) dans `app_data/models/stt/` |
| Permission | `RECORD_AUDIO` : manifest (sed CI, pattern CAMERA) + grant runtime |
| Session cible | Aucune — le texte reste dans le composer, envoyé par le flux existant |

## 3. Moteurs et modèles candidats

### Moteurs on-device

| Moteur | Licence | Android | Streaming | Notes |
|---|---|---|---|---|
| **sherpa-onnx** (k2-fsa) | Apache-2.0 | AAR JitPack `com.github.k2-fsa.sherpa-onnx:sherpa-onnx:v1.13.8` (jniLibs arm64 embarquées) ; crate Rust officiel `sherpa-onnx` 2.x (docs.rs : Android ✔ toutes ABI, libs prebuilt auto-téléchargées, shared-linking Android ajouté PR #3739) ; WASM existe | offline + online (`OnlineRecognizer`) ; Parakeet = **non-streaming** → « simulated streaming » = silero VAD (~2 Mo) + décode par segments ; **Nemotron 3.5 multilingue = vrai streaming natif depuis le 12/06/2026 (PR #3671)** | Le plus complet : ASR, VAD, KWS (wake word, cf. §8), hotwords, API Kotlin/Java/Rust/WASM. Mainteneur unique (csukuangfj) mais très actif (v1.13.x, 2026). |
| **whisper.cpp** (ggml) | MIT | exemple Android officiel (JNI + AudioRecord) | exemples stream (buffer tournant) | Backend **Vulkan** : ~4.3× plus rapide que CPU sur Adreno 840 (Snapdragon 8 Elite Gen5, 120 s → 28 s en `small`). Intégration = JNI à écrire soi-même. |
| **SpeechRecognizer** (API système) | — | `createOnDeviceSpeechRecognizer` (API 31+), `isOnDeviceRecognitionAvailable` | partial results natifs | On-device sur Pixel / Android System Intelligence ; langues téléchargeables par locale (fr dispo sur appareils sélectionnés). Zéro octet, mais modèle et dispo hors contrôle. |
| **ML Kit GenAI Speech Recognition** | — | Play Services | flux Kotlin | Basic ≈ SpeechRecognizer ; Advanced = Gemini Nano on-device (appareils sélectionnés). fr-FR + en-US. Dépendance Google + source fermée. |

### Modèles (pour sherpa-onnx / whisper.cpp)

| Modèle | Taille embarquée | Licence | Langues | Qualité / remarques |
|---|---|---|---|---|
| **parakeet-tdt-0.6b-v3-int8** (sherpa) | **671 Mo** (enc 652 + dec 11,8 + join 6,4 + tokens) | CC-BY-4.0 | **25 langues EU dont fr + en**, auto-détect | Export officiel sherpa (PR #2500, août 2025) depuis nvidia/parakeet-tdt-0.6b-v3. SOTA open ASR, ponctuation+casse, timestamps. |
| parakeet-tdt-0.6b-v2-int8 (sherpa) | 661 Mo | CC-BY-4.0 | **en uniquement** | Idem v3 mais anglais seul — disqualifié pour une app FR. |
| whisper tiny (ggml) | 75 Mo | MIT | multilingue | WER moyen ; sur mid-range release ~0,46×RTF (11 s → 5,1 s). |
| whisper base / small (ggml) | 142 / 466 Mo | MIT | multilingue | small + Vulkan ≈ 0,23×RTF sur SD8-Elite ; CPU ~1×RTF sur mid-range. |
| nvidia canary-1b | ~1 G | CC-BY | en/de/es/fr | sherpa-onnx le supporte (`OfflineCanaryModelConfig`) ; plus gros, alternative si Parakeet pose problème sur fr. |
| **nemotron-3.5-asr-streaming-0.6b-int8** (sherpa, **streaming natif**) | **~685 Mo** (enc 627 + dec 14 + join 9,1 + tokens) | OpenMDW-1.1 (NVIDIA — vérifier redistribution) | **40 locales dont fr/en/es/de**, auto-détect ou langue forcée par stream (`setOption(stream,"language","fr")`) | Export officiel `*-2026-06-11` (PR #3671, mergée 12/06/2026). Variantes de chunk **80/160/560/1120 ms** (latence ↔ précision). `OnlineRecognizer` → partials en continu + endpointing intégré. APKs démo officiels (build Flutter) dispo pour arm64. |
| streaming zipformer **Kroko** fr / en / es / de (sherpa) | **~71 Mo int8 par langue** | à vérifier (Banafo/Kroko-ASR) | 1 modèle par langue | Vrai streaming ultra-léger (PR #2453, août 2025) ; qualité correcte mais < Nemotron/Parakeet. Option « poids plume ». |
| Moonshine tiny (sherpa) | ~50 Mo | — | **en uniquement** | Très léger mais anglais seul → non retenu. |
| SenseVoice (sherpa) | ~230 Mo | MIT | zh/en/ja/ko/yue | Pas de français → écarté. |

### Accélération matérielle (Android)

| Chemin | État réel | Gain | Contrainte |
|---|---|---|---|
| CPU int8 (XNNPACK/ORT) | le défaut, marche partout | RTF ~0,12 sur émulateur arm64 (175 ms pour 1,5 s — bench Soniqo parakeet v3), mieux sur vrai matos | Aucune. Suffisant pour push-to-talk. |
| **NNAPI** (onnxruntime EP) | champ `provider` présent dans la config (`"cpu"` → `"nnapi"`, issue #895) **mais** l'AAR officiel est compilé `SHERPA_ONNX_ANDROID_PLATFORM=android-21` → **fork + rebuild natif à api-27 requis** ; dépend aussi de la présence de l'EP NNAPI dans le `libonnxruntime.so` prébuild (`csukuangfj/onnxruntime-libs` v1.28.2 — à vérifier, sinon build ORT `--use_nnapi` en plus) | ~2–3× vs CPU (mesures Soniqo), parfois plus lent | Dispo/driver variable (Snapdragon 8 Gen1+, Tensor G2+, Exynos 2200+). Probe runtime + fallback CPU obligatoire. |
| **QNN / HTP** (Qualcomm NPU) | support sherpa-onnx natif **sans onnxruntime** — mais par **binaire de contexte précompilé par SoC** (`model.bin` QnnConfig{backend_lib, context_binary, system_lib}), publié par k2-fsa pour quelques modèles (sense-voice, zipformer, moonshine) et SoCs (SM8350+, QCS9100…) | significatif (NPU) | Pas de binaire QNN **parakeet ni nemotron** publié → compiler soi-même via QNN SDK (lourd : compte Qualcomm, SDK sous licence, export par SoC cible, libs runtime à embarquer). Non réaliste en v1. |
| GPU (Vulkan) | **Aucun EP GPU/Vulkan dans ONNX Runtime mobile** → pas de chemin GPU pour sherpa-onnx | — | whisper.cpp a un vrai chemin **Vulkan** (4×+) — seul GPU réel, autre moteur, mauvais fit live (non-streaming + hallucinations sur partials). |

⇒ Pour du push-to-talk **et pour du live**, le **CPU int8 suffit
largement** : 5 s de parole → ~0,5–1 s de décode offline ; en streaming
le modèle 0.6b int8 est conçu pour le temps réel (décode incrémental de
petits chunks — le GPU n'y apporterait quasiment rien, c'est la
latence chunking/endpointing qui domine, pas le compute). Le NPU ne
servirait qu'à économiser la batterie sur de longues écoutes. Verdict :
**GPU/NPU = plan B**, seulement si les benchs CPU sur device réel sont
décevants (et alors : fork NNAPI d'abord, QNN jamais en v1).

## 4. Architectures d'intégration (cœur du choix)

### A. Plugin Tauri Kotlin + AAR sherpa-onnx + AudioRecord

Un plugin first-party `ac-stt` (pattern officiel Tauri mobile) :

- Classe Kotlin `SttPlugin : Plugin` (`@TauriPlugin(permissions =
  [Permission(strings=[Manifest.permission.RECORD_AUDIO],
  alias="microphone")])`) — `checkPermissions`/`requestPermissions`
  gèrent le grant runtime natif.
- `AudioRecord` (source `VOICE_RECOGNITION`, 16 kHz mono PCM16) →
  `OnlineRecognizer` (**live** : partials en continu + endpointing
  intégré, modèle Nemotron streaming) ou `OfflineRecognizer`
  (push-to-talk / simulated streaming, modèle Parakeet) de l'AAR
  sherpa-onnx (dep JitPack, jniLibs arm64 incluses dans l'AAR — rien à
  copier à la main).
- Partials + résultat → `trigger`/events vers la webview
  (`stt_partial`, `stt_result`) ; push-to-talk → retour direct de la
  commande `plugin:ac-stt|transcribe`.
- Téléchargement du modèle : `HttpURLConnection`/DownloadManager dans
  le plugin, 4 GET HTTPS (HF `resolve/main/*.onnx`, Range/resumable) →
  `files/models/stt/` ; progression → events JS.
- Manifest : `RECORD_AUDIO` via le **manifeste du module plugin**
  (merger automatique) ou la ligne `sed` CI existante ; Kotlin livré
  soit en module gradle de plugin inclus par `tauri android init`,
  soit en fichier copié dans `gen/` à la CI (même pattern que les
  icônes). **À valider au 1er PoC** : inclusion auto d'un plugin local
  par `tauri android init --ci`.
- Coûts : +25–40 Mo d'APK (onnxruntime + jni arm64), une couche
  Kotlin nouvelle dans le projet (aucune aujourd'hui), langue
  supplémentaire à maintenir.

### B. Capture webview + décode Rust (crate `sherpa-onnx`)

Zéro Kotlin métier :

- `getUserMedia({audio:true})` dans la webview (grant webview déjà
  éprouvé par le scan QR ; grant OS `RECORD_AUDIO` à ajouter —
  manifest sed + request via un mini-helper ou le flux wry).
- `AudioContext`/`ScriptProcessor` → Float32 48 kHz →
  `OfflineAudioContext(1, n, 16000)` rééchantillonne proprement →
  PCM int16 → `invoke("stt_transcribe", {pcm})` →
  `OfflineRecognizer` du **crate Rust officiel `sherpa-onnx`**
  (`features=["shared"]` → télécharge les `.so` prebuilt Android).
- Packaging : copier `libsherpa-onnx-c-api.so` + `libonnxruntime.so`
  dans `gen/android/app/src/main/jniLibs/arm64-v8a/` à la CI (pattern
  `cp` existant) avant `tauri android build`.
- Points à vérifier : présence exacte des `.so` dans
  `sherpa-onnx-v*-android.tar.bz2` pour arm64 (documenté : oui) ;
  comportement du getUserMedia audio dans wry/Android (AEC/AGC
  appliqués — plutôt un plus pour la parole) ; grant OS
  `RECORD_AUDIO` **indispensable** que le chemin soit Kotlin ou
  webview.
- Coûts : code en Rust (cohérent avec src-tauri), surface native
  minimale, mais deux zones nouvelles (capture web + crate cross-
  compilée) au lieu d'une (plugin Kotlin).

### C. Tout-webview : sherpa-onnx WebAssembly

`getUserMedia` → PCM → `sherpa-onnx` compilé WASM dans la webview
(ses builds wasm-asr existent pour plusieurs modèles ; disponibilité
parakeet-tdt-v3 **à confirmer** — sinon export soi-même). Zéro code
natif ajouté. Limites : ~1 Go RAM webview supplémentaire, perfo WASM
sur un encodeur 652 Mo à mesurer (SIMD ok, probablement 2–3× le temps
natif → acceptable pour 5 s de parole), taille de heap. Repli honnête
si A et B bloquent.

### D. SpeechRecognizer système (baseline)

`createOnDeviceSpeechRecognizer` + `Intent(ACTION_RECOGNIZE_SPEECH)` —
Kotlin léger (~150 lignes de plugin), zéro modèle, partials natifs.
Mais : **disponibilité variable hors Pixel**, modèle de Google non
contrôlé, langues par locale à télécharger côté système, qualité
inconnue pour du jargon technique (« merge la PR », « stash », noms de
sessions). Bon **repli gratuit** (« utiliser la reco système si
disponible »), pas la cible.

### E. ML Kit GenAI Speech Recognition

Même verdict que D avec une couche Play Services en plus : Basic =
SpeechRecognizer, Advanced = Gemini Nano sur quelques appareils.
Dépendance Google + API encore jeune. Écarté en principal.

### F. whisper.cpp natif (JNI/Vulkan)

Le seul vrai chemin **GPU** (Vulkan 4×). Mais : intégration JNI à
écrire, whisper small 466 Mo ≈ même ordre que parakeet avec WER
meilleur pour parakeet sur parole de commande, hallucinations
whisper connues sur audio court/bruité. Repli si Parakeet est bloqué
(unlikely : CC-BY-4.0, usage commercial autorisé explicitement).

### G. Fallback serveur (upload → whisper côté démon)

Le téléphone envoie l'audio au démon qui transcribe (whisper.cpp
serveur). Latence réseau + vie privée (la voix quitte l'appareil) +
exige d'opérer whisper côté serveur + hors-ligne impossible.
Documenté comme possibilité, écarté en principal — en contradiction
avec l'esprit on-device de la demande.

## 5. Tableau comparatif

| Critère | A. Plugin Kotlin+AAR | B. Webview+crate Rust | C. WASM webview | D. SpeechRecognizer | F. whisper.cpp | G. Serveur |
|---|---|---|---|---|---|---|
| Offline total | ★★★ | ★★★ | ★★★ | ★★ (modèle Google, dispo var.) | ★★★ | ✗ |
| FR+EN même modèle | ★★★ (v3 auto-détect) | ★★★ | ★★★ | ★★ (par locale) | ★★★ | ★★★ |
| Latence 5 s de parole | ★★★ (~0,5–1 s) | ★★★ | ★★ (~1,5–3 s) | ★★★ (partials) | ★★ (small ~1–2 s CPU) | ★ (réseau) |
| Tailles natives/code neuf | module Kotlin + AAR | .so ×2 + glue web | rien (RAM webview) | ~150 l. Kotlin | JNI C++ à écrire | endpoint démon |
| Maturité du chemin | ★★★ (APKs/AAR officiels) | ★★ (crate jeune mais officielle, Android ajouté 2026) | ★★ (parakeet wasm à confirmer) | ★★★ | ★★ | ★★★ |
| Contrôle modèle/qualité | ★★★ | ★★★ | ★★★ | ★ | ★★★ | ★★★ |
| RAM ajoutée | ~700 Mo | ~700 Mo | ~1 Go webview | 0 | ~400–900 Mo | 0 |
| Dépendance externe | aucune | aucune | aucune | Google/ASI | aucune | serveur ASR |
| Risque d'intégration | inclusion plugin local (CI) | packaging .so + grant OS | heap/perfo | dispo device | effort JNI | privacy |

## 6. Points tranchés

1. **APK vs téléchargement** : ~670–690 Mo dans l'APK = rédhibitoire →
   **rien d'embarqué, download à la demande depuis les settings**
   (entrée dédiée : nom du modèle, taille affichée, bouton
   télécharger, progression, supprimer ; wifi de préférence). 4 GET
   directs HF `resolve/main/{encoder,decoder,joiner}.int8.onnx +
   tokens.txt` (Range/resumable, checksum) → `files/models/stt/` — pas
   d'archive à décompresser. Source alternative : release GitHub
   `asr-models` (tar.bz2, nécessite bzip2). La même UI de download
   sert pour les deux modèles candidats (cf. §6.2).
2. **Streaming / live** : trois niveaux possibles —
   a. **Live natif** : `OnlineRecognizer` + **nemotron-3.5-asr-streaming
      multilingue** (partials émis en continu, endpointing intégré,
      chunk 80→1120 ms configurable) — dispo depuis le 12/06/2026
      (PR #3671). C'est le choix « live ».
   b. **Simulated streaming** : silero VAD (~2 Mo) + re-décode
      périodique du segment en cours (Parakeet) — rendu live à
      l'écran avec la meilleure qualité brute, plus de CPU.
   c. **Push-to-talk** : `OfflineRecognizer` + Parakeet, décode à la
      release — le plus simple.
   Architecture commune (option A) : même plugin, même download — le
   choix du modèle détermine live vs non-live.
3. **Langue** : parakeet v3 auto-détecte parmi 25 langues, nemotron
   streaming auto-détecte parmi **40 locales** — FR+EN couverts sans
   sélecteur ; les 4 locales de l'app (en/fr/es/de) sont dans les deux
   sets. Nemotron permet aussi de **forcer la langue par stream**
   (`setOption("language","fr")`) — utile si l'auto-détect se trompe
   sur énoncés courts.
4. **Permission** : `RECORD_AUDIO` = runtime permission → déclaration
   manifest (sed CI ou manifeste de module plugin) + `requestPermissions`
   (helper `@TauriPlugin` en A ; ActivityCompat/webview-grant en B).
   État `mic_denied` à gérer proprement (bouton désactivé + hint).
5. **Offline** : total après téléchargement — cohérent avec le
   self-hosting. Le download initial exige le réseau (évidemment).
6. **Batterie** : en live, CPU soutenu pendant la dictée (décode
   incrémental continu, un cœur large) — marginal pour des dictées de
   commande (10–60 s) ; garder le recognizer chargé après le 1er usage
   (~700 Mo RAM, unload sur `trimMemory`/sortie du chat).
7. **i18n** : chaînes `stt_*` ×4 locales (mic, écoute…, téléchargement
   du modèle, erreurs).
8. **GPU/NPU** : pas en v1 — cf. §3 Accélération + §11. CPU int8
   suffit ; un éventuel fork NNAPI serait un plan B mesuré, pas un
   prérequis.

## 7. Recommandation

**Phase 1 (MVP) — Option A : plugin Kotlin `ac-stt` + AAR sherpa-onnx +
`OnlineRecognizer` + nemotron-3.5-asr-streaming-0.6b-int8 (560 ms)
téléchargé à la demande depuis les settings — dictée live dès la v1.**

Parakeet-tdt-0.6b-v3 reste disponible comme **second modèle
téléchargeable** (même flux settings) si la qualité FR de Nemotron se
révèle insuffisante ou si on veut un mode push-to-talk « qualité max » —
le runtime embarqué est identique, seuls le type de recognizer et les
fichiers du modèle changent.

Pourquoi A plutôt que B (les deux aboutissent au même moteur) :

- C'est le **chemin upstream documenté** de bout en bout : AAR JitPack
  officiel (jniLibs arm64 incluses → zéro packaging manuel de `.so`),
  API Kotlin `OnlineRecognizer`/`OfflineRecognizer` stable et utilisée
  par les APKs de démo officiels, `@TauriPlugin` gère le grant
  `RECORD_AUDIO` nativement.
- La capture `AudioRecord` donne du **PCM 16 kHz mono natif** — pas de
  rééchantillonnage, pas d'incertitude sur la chaîne audio de la
  webview (source `VOICE_RECOGNITION` accordée pour l'ASR).
- En B, l'inconnue dominante (grant OS via getUserMedia + packaging
  `.so` cross-compilé + crate Rust Android récente) est plus large
  qu'en A où chaque pièce est un artefact officiel éprouvé.
- B reste un **excellent repli** si l'inclusion d'un plugin local dans
  `tauri android init --ci` s'avère bloquante — la surface de commande
  `stt_*` côté webview est conçue pour être interchangeable.
- D = repli « zéro install » à proposer dans les settings quand
  `isOnDeviceRecognitionAvailable` (bonus, ~150 lignes, pas un
  concurrent).

Plan d'implémentation suggéré (CPU, modèle téléchargé — rien dans
l'APK hors le moteur) :

1. **Spike plugin** : `plugins/ac-stt` (ou Kotlin copié dans gen/ à la
   CI) — vérifier inclusion gradle par `tauri android init --ci` +
   manifest merger/`sed` RECORD_AUDIO + grant runtime.
2. **Capture+décode live** : `AudioRecord` (16 kHz mono PCM16) →
   boucle `stream.acceptWaveform` → `OnlineRecognizer` config
   nemo_transducer nemotron-3.5 (chunk 560 ms, `language=auto` ou
   forcée) ; commandes `stt_state`, `stt_start`, `stt_stop`,
   `stt_set_language` ; events `stt_level`, `stt_partial`,
   `stt_result` (+ endpoint → segment finalisé).
3. **Download modèle (settings)** : entrée « Reconnaissance vocale »
   dans les settings — liste des modèles (nom, taille ~685 Mo, état),
   bouton télécharger → 4 GET HF `resolve/main` (Range/resumable) →
   `app_data/models/stt/` + event progression + vérif taille/sha256 ;
   actions supprimer / re-télécharger ; état persisté.
4. **UX composer** : `btn-mic` Android-only (`isAndroid`), toggle
   (le live rend le hold moins nécessaire — l'utilisateur voit le
   texte se former et peut couper quand il veut), état « écoute »
   (anneau pulsant + niveau), **partials injectés en direct dans
   `#input`** (segment finalisé figé, segment courant remplacé à
   chaque update), focus à la fin.
5. **Polish** : i18n ×4, gestion `mic_denied`/modèle absent (hint →
   settings), unload mémoire, fallback langue forcée si auto-détect
   en échec, Parakeet offline en 2e modèle si besoin qualité.

## 8. Hors scope v1 — wake word

Pas de wake word en v1. Pour la suite : sherpa-onnx inclut le **KWS**
(keyword spotting, modèles entraînables sur keyword custom) — piste la
plus cohérente avec le moteur déjà embarqué ; alternatives
openWakeWord (tFLite) / Picovoice Porcupine (propriétaire). Exige
micro en continu → batterie + privacy à documenter séparément.

## 9. Risques

| Risque | Gravité | Mitigation |
|---|---|---|
| Plugin local non inclus par `tauri android init --ci` | bloque A | Spike §7.1 en premier ; fallback = Kotlin copié dans `gen/` par la CI (pattern icônes) ou option B |
| RAM webview + 700 Mo de modèle sur entrée de gamme | moyenne | unload recognizer hors usage, message « 700 Mo requis », modèle optionnel jamais forcé |
| Download 670 Mo interrompu | moyenne | Range/resume, checksum, retry, état persisted |
| Qualité FR réelle décevante (jargon, noms propres) | moyenne | **À valider en premier** (§11) : nemotron jamais testé sur FR ici — fallback = Parakeet offline/simulated (même plugin, 2e modèle téléchargeable), hotwords sherpa, SpeechRecognizer en settings |
| Auto-détect 40 langues se trompe sur énoncés courts | moyenne | forcer `language` par stream (setting ou locale de l'app) |
| Besoin GPU/NPU surestimé | faible | CPU suffit pour le streaming (cf. §3) ; fork NNAPI = plan B mesuré uniquement |
| `RECORD_AUDIO` refusé | — | bouton désactivé + hint i18n, jamais de crash |

## 10. Sources consultées

- k2-fsa/sherpa-onnx — README, docs (prebuilt APKs, VAD+ASR, QNN),
  PR #2500 (export parakeet v3, août 2025), PR #3739 (shared-linking
  Android crate Rust, juil. 2026), `android/SherpaOnnxAar` (AAR +
  jniLibs), `SherpaOnnxJavaDemo` (`com.github.k2-fsa.sherpa-onnx:
  sherpa-onnx:v1.13.8` JitPack). Versions récentes : v1.13.x (mvn
  JitPack, 2026).
- HuggingFace : `nvidia/parakeet-tdt-0.6b-v2` (en, CC-BY-4.0, .nemo
  2,47 G), `nvidia/parakeet-tdt-0.6b-v3` (25 langues EU, CC-BY-4.0),
  `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8` (**671 Mo**)
  et `-v2-int8` (661 Mo).
- Android Developers : `SpeechRecognizer` (createOnDeviceSpeech-
  Recognizer, isOnDeviceRecognitionAvailable, API 31+), ML Kit GenAI
  Speech Recognition (Basic/Advanced, fr-FR).
- whisper.cpp : README (tailles modèles tiny 75 M / base 142 M /
  small 466 M, Vulkan `GGML_VULKAN`), exemples android/stream ;
  discussion #3943 (Adreno 840 Vulkan ≈4,3× CPU sur `small`) ;
  app tierce VoiceSkip (benchmark Vulkan, ~4×RT small).
- Crate Rust : docs.rs `sherpa-onnx` 2.0.1 (plateformes Android ✔,
  prebuilt auto-download, `SHERPA_ONNX_LIB_DIR`/`ARCHIVE_DIR`) ;
  `sherpa-rs` (thewh1teagle) **archivé/déprécié** → redirige vers le
  crate officiel. Son exemple tauri-app montre le pattern jniLibs
  `gen/android/app/src/main/jniLibs/arm64-v8a`.
- Tauri v2 docs : Develop an Android Plugin (`@TauriPlugin`,
  `Permission`, `checkPermissions`/`requestPermissions`,
  `register_android_plugin`).
- Benchs publics : Soniqo parakeet v3 Android RTF ~0,12 (émulateur,
  CPU) / NNAPI 2–3× ; VoicePing benchmark STT offline (RTF par
  modèle) ; notes de bench Pixel 8a parakeet v3 GGUF (NeMo-Speech.cpp).
- Streaming multilingue (MAJ 2026-11) : PR #3671 (support
  `nvidia/nemotron-3.5-asr-streaming-0.6b`, 40 locales, `prompt_index`,
  `setOption(stream,"language",…)`), doc
  `k2-fsa.github.io/sherpa/onnx/nemo/nemotron-streaming.html`, modèle
  `releases/download/asr-models/sherpa-onnx-nemotron-3.5-asr-streaming-
  0.6b-560ms-int8-2026-06-11.tar.bz2` (~685 Mo), issue #3664.
- GPU/NPU (MAJ 2026-11) : issue #895 (NNAPI = `provider:"nnapi"` +
  `SHERPA_ONNX_ANDROID_PLATFORM=android-27`, AAR officiel buildé api-21),
  `build-android-arm64-v8a.sh` (ORT prebuild `csukuangfj/onnxruntime-
  libs` v1.28.2 — présence EP NNAPI à vérifier), release
  `asr-models-qnn*` (binaires de contexte QNN par SoC : moonshine,
  sense-voice, zipformer — **pas** parakeet/nemotron), issue #1068
  (les `nemo-fast-conformer-transducer-*` ne sont PAS streaming).
- Démos/tests (MAJ 2026-11) : space HF
  `k2-fsa/automatic-speech-recognition` = **zoo multi-modèles** (le
  choix « French » = vieux zipformer 2023 médiocre, issue #3144 ;
  nemotron-3.5 multilingue absent de la liste) → pas un banc d'essai ;
  APK démo officiel du modèle exact : build Flutter
  `releases/download/flutter/flutter-streaming_asr-sherpa-onnx-
  nemotron-3.5-asr-streaming-0.6b-{560,1120}ms-int8-2026-06-11-
  arm64-v8a.apk` ; Kroko PR #2453 (~71 Mo/langue).
- Repo : `build.yml` (job client-android : `tauri android init --ci`,
  sed CAMERA, cp icônes, `--target aarch64`), `composer.ts` (#input,
  boutons), `pairing.ts` (getUserMedia caméra), `lib.rs` (plugins,
  `init_paths` Android), `src/i18n/` (en/fr/es/de).

## 11. Annexe — tester sans coder et piste GPU/NPU

**Test qualité sans développement** : installer l'APK démo Flutter
officiel Nemotron 3.5 multilingue (560 ms, arm64) sur un téléphone →
dictée FR/EN de commandes type (« merge la PR 42 », noms de sessions).
C'est le modèle exact de la reco §7 — si la qualité déçoit, on rebascule
sur Parakeet (simulated streaming) sans rien perdre de l'archi.

**Si un accélérateur devenait nécessaire** (benchs CPU décevants) :

1. **Fork sherpa-onnx → NNAPI** (effort modéré) : rebuild natif avec
   `SHERPA_ONNX_ANDROID_PLATFORM=android-27` + `provider="nnapi"` dans
   la config modèle. Prérequis : vérifier que le `libonnxruntime.so`
   prebuild (onnxruntime-libs v1.28.2) contient l'EP NNAPI — sinon
   builder onnxruntime `--use_nnapi` d'abord. Coûts : AAR custom à
   héberger (JitPack ne sert que l'officiel), portage à chaque release,
   probe + fallback CPU (NNAPI parfois plus lent).
2. **QNN (NPU Qualcomm)** : lourd — QNN SDK sous licence + compilation
   de binaires de contexte par SoC cible (rien de publié pour nemotron/
   parakeet) + libs runtime embarquées. Uniquement si on cible des
   Snapdragon précis et que c'est mesuré nécessaire.
3. **GPU Vulkan** : inexistant pour sherpa-onnx (pas d'EP ORT) — le
   seul chemin GPU réel est whisper.cpp, autre moteur, inadapté au
   live (non-streaming + hallucinations sur partials).
