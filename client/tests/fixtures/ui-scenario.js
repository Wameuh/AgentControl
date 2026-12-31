// Scénario « réaliste » pour la galerie UI (tests/ui-gallery.mjs).
// Surcouche posée APRÈS tests/tauri-mock.js : enveloppe invoke() et
// remplace les RPC de session par un parc proche d'un usage réel —
// une quinzaine de sessions en groupes, états variés (working, asleep
// depuis des heures, waiting_input, dead, starting, compacting),
// journaux bavards (status_changed, lignes système du démon, pensées,
// outils), options de config dynamiques (Bypass Permissions, effort,
// vitesse, auto-compact) et jauge de contexte. Le mock partagé par les
// tests reste intact ; les RPC non couvertes ici retombent sur lui.
//
// Dimension « agent » : ui-gallery.mjs pose window.__GALLERY_AGENT
// avant ce script ("" = flotte mixte). Les sessions que les écrans de
// la galerie ouvrent (SCEN du runner : r3,r4,r5,r6,r8,r12,r15)
// prennent alors les caps de cet agent — modes, modèles, effort,
// kinds de permission et syslines de spawn varient par profil
// (AGENT_DEFS, calqué sur les profils built-in/registre du démon :
// agents_cfg.rs + agents_auto.rs, et l'annonce réelle d'acp-claude).
(function () {
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const CONN = /Android/i.test(navigator.userAgent)
    ? "ssh-native:pi5.local:22" : "ssh:pi5.local:22";
  const WANT = window.__GALLERY_AGENT || "";
  const now = Date.now() / 1000;
  const H = 3600;

  // ── Couverture #497 : env par écran + état mutable ─────────────────
  // ui-gallery.mjs injecte window.__GAL_ENV (JSON) avant ce script pour
  // les écrans qui changent le MONDE (pas seulement les données) :
  // première connexion, démo sans connexion, déconnecté, QR appairage,
  // plugin, stats, auth… `GAL` reste mutable : le run() d'un écran peut
  // basculer un flag (GAL.pairPoll = "paired") puis déclencher l'UI.
  const ENV = window.__GAL_ENV || {};
  const GAL = (window.__GAL = {
    // Surcharges daemon_status (version plus récente → dlg-outdated,
    // self_update, plugin_views, web.url pour l'iframe plugin…).
    daemon: { ...(ENV.daemon ?? {}) },
    // Appels `call` en échec transport (états déconnecté/reconnexion).
    offline: ENV.offline === true,
    // saved_connections → [] = premier lancement / écran connexion.
    noConns: ENV.noConns === true,
    // Version forcée dans le résultat de `connect` (minor bump →
    // showOutdated au boot, sans figer ac-updfreeze).
    connectVersion: ENV.connectVersion ?? null,
    // Version démon pour daemon_status (défaut : mock/CAPS_PATCH).
    daemonVersion: ENV.daemonVersion ?? null,
    nativeSessions: ENV.nativeSessions ?? [
      { sessionId: "nat-abc123", title: "Revue du rate-limit", updatedAt: "2026-12-10T18:22:00Z", cwd: "/home/dev/projets/agentcontrol" },
      { sessionId: "nat-def456", title: "Migration schéma billing", updatedAt: "2026-12-09T09:05:00Z", cwd: "/home/dev/projets/billing" },
      { sessionId: "nat-ghi789", title: "", updatedAt: "2026-12-08T21:40:00Z", cwd: "/home/dev/projets/afférent" },
    ],
    // Épinglés par session (list_pinned) — live + dead comme le mock.
    pinned: ENV.pinned ?? {
      r5: [
        { seq: 5, ts: "10:04", type: "agent_text",
          text: "J'ai refactoré le client API : withRetry encapsule les appels fetch avec backoff exponentiel (3 tentatives, 500ms de base).",
          pinned_at: "2026-12-11T10:20:00Z", live: true },
        { seq: 3, ts: "09:58", type: "user_message",
          text: "Ajoute un coverage du chemin d'erreur réseau.",
          pinned_at: "2026-12-10T18:02:00Z", live: false },
      ],
    },
    // Jours de stats d'usage (null = série synthétique ci-dessous).
    usageDays: ENV.usageDays ?? null,
    // find_files : query → matches (null = réponse générique).
    findFiles: ENV.findFiles ?? null,
    firstPost: ENV.firstPost ?? {
      post: { seq: 1, ts: "2026-12-11T09:12:00Z", steer: false,
        text: "Nouvel item : pour Devin on ne voit plus les coûts des modèles." },
    },
    // Entrées du catalogue composants (component_catalog).
    catalog: ENV.catalog ?? [
      {
        name: "uptime-kuma", description: "Monitoring HTTP synthétique",
        repo: "louislam/uptime-kuma", homepage: "https://uptime.kuma.pet",
        suggested_spec: { name: "uptime-kuma", kind: "process",
          command: ["docker", "run", "--rm", "louislam/uptime-kuma:1"],
          env: {}, cwd: null, autostart: true, restart: "always",
          restart_sec: 5, healthcheck: { kind: "none" }, description: null },
        params: [
          { key: "port", label: "Port HTTP", required: false, kind: "int",
            default: "3001", group: "réseau" },
          { key: "volume", label: "Volume données", required: true,
            kind: "path", default: "~/uptime-kuma", group: "données" },
        ],
        installed: false, version: null, latest_version: "1.23.16",
        latest_notes: "Fix sonde DNS",
      },
      {
        name: "ntfy-sh", description: "Notifications push auto-hébergées",
        repo: "binwiederhier/ntfy", homepage: "https://ntfy.sh",
        suggested_spec: { name: "ntfy-sh", kind: "process",
          command: ["docker", "run", "-p", "2586:80", "binwiederhier/ntfy"],
          env: {}, cwd: null, autostart: false, restart: "on-failure",
          restart_sec: 10, healthcheck: { kind: "none" }, description: null },
        params: [],
        installed: false, version: null, latest_version: "2.11.0",
        latest_notes: null,
      },
    ],
    // Composant « vue plugin » greffé sur list_components — OPT-IN via
    // env.pluginComponent (null par défaut : ne pas polluer toutes les
    // captures avec une cap/iframe supplémentaires).
    pluginComponent: ENV.pluginComponent === undefined ? null : ENV.pluginComponent,
    // Flux auth (dlg-auth) : auth_agent_status/login/get.
    authFlow: ENV.authFlow ?? {
      supported: true, logged_in: false, state: "waiting",
      setup_token: true, risk: "refresh_race",
      url: "https://claude.ai/oauth/authorize?code=demo-gal-497&state=xyz",
      prompt: null,
    },
    // pair_poll : "waiting" | "paired" | "gone" | "expired".
    pairPoll: ENV.pairPoll ?? "gone",
    // État STT/TTS plugin natif (absent en navigateur — maqueté).
    sttState: ENV.sttState ?? {
      model_present: true, recording: false, permission: "granted",
      system_available: true,
    },
    sttDl: ENV.sttDl ?? { platform: "android", models: [
      { id: "moonshine-base", label: "Moonshine Base (FR)", size_bytes: 34000000,
        dir: "models/stt", state: "present", downloaded: 34000000,
        files: [{ name: "encoder.onnx", size: 21000000, have: 21000000 },
                { name: "decoder.onnx", size: 13000000, have: 13000000 }] },
      { id: "whisper-tiny", label: "Whisper Tiny (multi)", size_bytes: 78000000,
        dir: "models/stt", state: "absent", downloaded: 0, files: [] },
      { id: "moonshine-small", label: "Moonshine Small (FR)", size_bytes: 124000000,
        dir: "models/stt", state: "partial", downloaded: 51200000,
        files: [{ name: "encoder.onnx", size: 78000000, have: 51200000 }] },
    ]},
    ttsDl: ENV.ttsDl ?? { platform: "android", models: [
      { id: "piper-fr", label: "Piper — voix française", size_bytes: 92000000,
        dir: "models/tts", state: "present", downloaded: 92000000,
        files: [{ name: "fr_FR-siwis-medium.onnx", size: 92000000, have: 92000000 }] },
      { id: "silero-en", label: "Silero — voix anglaise", size_bytes: 46000000,
        dir: "models/tts", state: "absent", downloaded: 0, files: [] },
    ]},
    // Arbre + contenus fichiers pour l'explorateur/visionneuse du
    // scénario (cwd = /home/dev/projets/agentcontrol).
    fsTree: ENV.fsTree ?? null,   // {dir: entries[]} par path ("" = cwd)
    fsFiles: ENV.fsFiles ?? null, // {path: {content,size}}
    // Callbacks plugin-event enregistrés : GAL.emit("term-data", …).
    listeners: {},
    emit(ev, payload) {
      // Enveloppe Tauri {event, payload, id} — les listeners
      // `listen("x", m => m.payload…)` l'exigent (m.payload.term…).
      const ids = this.listeners[ev] ?? [];
      for (const id of ids)
        ti.runCallback(id, { event: ev, payload, id: 0 });
    },
  });
  // Arbre de fichiers réaliste du cwd du scénario (quand fsTree absent,
  // le mock tauri-mock répond pour /home/agent/api — incohérent avec le
  // cwd affiché). Lu à la demande par les handlers list_dir/read_file.
  GAL.fsTree = GAL.fsTree ?? {
    "": { dir: "/home/dev/projets/agentcontrol", entries: [
      { name: ".git", dir: true, size: 0 },
      { name: "crates", dir: true, size: 0 },
      { name: "client", dir: true, size: 0 },
      { name: "docs", dir: true, size: 0 },
      { name: "skills", dir: true, size: 0 },
      { name: "AGENTS.md", dir: false, size: 4820 },
      { name: "README.md", dir: false, size: 3360 },
      { name: "Cargo.toml", dir: false, size: 1240 },
      { name: "diagramme.png", dir: false, size: 184320 },
      { name: "rapport.pdf", dir: false, size: 51234 },
    ]},
    crates: { dir: "/home/dev/projets/agentcontrol/crates", entries: [
      { name: "daemon", dir: true, size: 0 },
      { name: "acctl", dir: true, size: 0 },
      { name: "proto", dir: true, size: 0 },
      { name: "acp-claude", dir: true, size: 0 },
      { name: "client-core", dir: true, size: 0 },
      { name: "forgesync", dir: true, size: 0 },
    ]},
    "crates/daemon": { dir: "/home/dev/projets/agentcontrol/crates/daemon", entries: [
      { name: "src", dir: true, size: 0 },
      { name: "Cargo.toml", dir: false, size: 3100 },
    ]},
    client: { dir: "/home/dev/projets/agentcontrol/client", entries: [
      { name: "src", dir: true, size: 0 },
      { name: "tests", dir: true, size: 0 },
      { name: "package.json", dir: false, size: 1890 },
      { name: "vite.config.ts", dir: false, size: 640 },
    ]},
    docs: { dir: "/home/dev/projets/agentcontrol/docs", entries: [
      { name: "maintainer.md", dir: false, size: 22400 },
      { name: "internals.md", dir: false, size: 9100 },
    ]},
    skills: { dir: "/home/dev/projets/agentcontrol/skills", entries: [
      { name: "ac-steps", dir: true, size: 0 },
      { name: "ac-wait", dir: true, size: 0 },
      { name: "acctl", dir: true, size: 0 },
    ]},
  };
  GAL.fsFiles = GAL.fsFiles ?? {
    "AGENTS.md": { size: 4820, content:
      "# AgentControl — contributor guide\n\n> Working rules for contributing a PR…\n\n## Project layout\n\n- `crates/daemon` — agentcontrol-daemon\n- `crates/acctl` — CLI client\n\n## Build & test\n\n- `cargo build --release`\n- `cargo test --workspace`\n\n## Pull requests\n\n- Every feature/fix PR targets `next_release`.\n" },
    "README.md": { size: 3360, content:
      "# AgentControl\n\nDesktop & Android client for the agentcontrol-daemon — " +
      "sessions, backlog orchestration, PR registry, embedded web UI.\n\n" +
      "## Quick start\n\n```sh\nnpm install && npm run dev\n```\n\n" +
      "See `AGENTS.md` for contributor rules and `docs/maintainer.md` " +
      "for the maintainer workflow.\n" },
    "docs/maintainer.md": { size: 22400, content:
      "# Maintainer workflow\n\nOrchestrated-agent internals, release mechanics…\n\n## Rebase before review\n\nIf `next_release` moves and the PR turns CONFLICTING…\n" },
    "Cargo.toml": { size: 1240, content:
      "[workspace]\nmembers = [\n  \"crates/daemon\",\n  \"crates/acctl\",\n  \"crates/proto\",\n]\n\n[workspace.package]\nedition = \"2021\"\n" },
    "client/package.json": { size: 1890, content:
      "{\n  \"name\": \"agentcontrol-client\",\n  \"private\": true,\n  \"scripts\": {\n    \"dev\": \"vite\",\n    \"build\": \"tsc && vite build\",\n    \"gallery\": \"node tests/ui-gallery.mjs\"\n  }\n}\n" },
    "crates/daemon/Cargo.toml": { size: 3100, content:
      "[package]\nname = \"agentcontrol-daemon\"\nversion = \"0.3.0\"\nedition = \"2021\"\n\n[dependencies]\nanyhow = \"1\"\nserde = { version = \"1\", features = [\"derive\"] }\n" },
  };

  // Groupe vide (déclaré côté client, aucune session dedans).
  try {
    localStorage.setItem(`ac-groups:${CONN}`, JSON.stringify(["Jeux de rôle"]));
  } catch { /* iframes sandboxées */ }

  const opt = (v, n) => ({ value: v, name: n ?? v });
  const co = (id, name, category, currentValue, options) => ({
    id, name, category, type: "select", currentValue, options,
  });
  const MODELS = (list) => list.map(([v, n]) => opt(v, n));

  // Profils d'agents — un par agent connu du démon (built-in devin /
  // cursor, registre auto claude / codex / gemini / opencode, + mock
  // des tests). `plan` = le agent sait sortir du mode plan (permission
  // ExitPlanMode) ; `advisor` = Profils `advisor_models` non vides.
  const AGENT_DEFS = {
    devin: {
      label: "Devin CLI", via: "builtin",
      commands: [["devin", "acp"]],
      // Vocabulaire DEVIN_PERMISSION_MODE (normal/accept-edits/dangerous/
      // autonomous) + ids de session ACP (plan/smart/ask) — cf.
      // crates/daemon/src/server/cfg.rs::env_mode.
      modes: ["normal", "accept-edits", "dangerous", "autonomous", "plan", "smart", "ask", "bypass"],
      models: [
        ["swe-2-max", "SWE-2 Max"], ["swe-2-high", "SWE-2 High"],
        ["swe-2-medium", "SWE-2 Medium"], ["swe-2-flash-max", "SWE-2 Flash Max"],
        ["adaptive", "Adaptive"],
        ["fusion-swe-2-max-high-sidekick-swe-2-medium-medium", "Fusion SWE-2 Max ↔ SWE-2 Medium"],
      ],
      plan: true, advisor: false,
      opts: (mode, model) => [
        co("mode", "Mode", "mode", mode,
          [opt("normal", "Normal"), opt("accept-edits", "Accept Edits"),
           opt("dangerous", "Dangerous"), opt("autonomous", "Autonomous"),
           opt("plan", "Plan"), opt("smart", "Smart"), opt("ask", "Ask"),
           opt("bypass", "Bypass Permissions")]),
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.devin.models)),
        co("thought_level", "Thinking", "thought_level", "max",
          [opt("low", "Low"), opt("medium", "Medium"), opt("high", "High"), opt("max", "Max")]),
        co("speed", "Speed", undefined, "standard",
          [opt("standard", "Standard"), opt("fast", "Fast")]),
        co("auto_compact", "auto-compact", undefined, "disabled",
          [opt("disabled"), opt("80%"), opt("90%")]),
      ],
      perm: [
        // Capturées sur `devin acp` (#587) : quatre allow_always.
        { option_id: "allow_once", name: "Allow", kind: "allow_once" },
        { option_id: "allow_session", name: "Yes, allow `cargo` commands (this session)", kind: "allow_always" },
        { option_id: "allow_always", name: "Yes, always allow `cargo` commands in `AgentControl`", kind: "allow_always" },
        { option_id: "allow_always_global", name: "Yes, always allow `cargo` commands in all projects", kind: "allow_always" },
        { option_id: "switch_bypass", name: "Yes, switch to bypass mode", kind: "allow_always" },
        { option_id: "reject_once", name: "Reject", kind: "reject_once" },
      ],
    },
    claude: {
      label: "Claude", via: "auto",
      commands: [["acp-claude"]],
      modes: ["default", "acceptEdits", "plan", "dontAsk", "bypassPermissions"],
      models: [
        ["opus", "Opus"], ["sonnet", "Sonnet"], ["haiku", "Haiku"], ["fable", "Fable"],
        ["claude-opus-4-8", "Opus 4.8"], ["claude-sonnet-4-6", "Sonnet 4.6"],
        ["claude-haiku-4-5-20251001", "Haiku 4.5"],
      ],
      plan: true, advisor: true,
      opts: (mode, model) => [
        co("mode", "Mode", "mode", mode,
          [opt("default", "Default"), opt("acceptEdits", "Accept Edits"),
           opt("plan", "Plan Mode"), opt("dontAsk", "Don't Ask"),
           opt("bypassPermissions", "Bypass Permissions")]),
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.claude.models)),
        co("thought_level", "Effort", "thought_level", "high",
          [opt("low", "Low"), opt("medium", "Medium"), opt("high", "High"), opt("max", "Max")]),
      ],
      perm: [
        { option_id: "yes", name: "Yes", kind: "allow_once" },
        { option_id: "always", name: "Yes, and don't ask again for Bash(npm test) in this project",
          kind: "allow_always" },
        { option_id: "no", name: "No", kind: "reject_once" },
      ],
    },
    codex: {
      label: "Codex CLI", via: "auto",
      commands: [["codex-acp"]],
      // codex-acp : modes ACP read-only/auto/full-access ; les variantes
      // d'effort sont des [params] dans l'id modèle, pas un contrôle
      // d'effort dédié (cf. splitModel côté client).
      modes: ["read-only", "auto", "full-access"],
      models: [
        ["gpt-5.1-codex[reasoning=high]", "GPT-5.1-Codex · reasoning=high"],
        ["gpt-5.1-codex[reasoning=medium]", "GPT-5.1-Codex · reasoning=medium"],
        ["gpt-5.1-codex-mini", "GPT-5.1-Codex mini"],
        ["gpt-5.1", "GPT-5.1"],
      ],
      plan: false, advisor: false,
      opts: (mode, model) => [
        co("mode", "Mode", "mode", mode,
          [opt("read-only", "Read-only"), opt("auto", "Auto"), opt("full-access", "Full access")]),
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.codex.models)),
      ],
      perm: [
        { option_id: "accept", name: "Accept", kind: "allow_once" },
        { option_id: "accept_session", name: "Accept for session", kind: "allow_always" },
        { option_id: "decline", name: "Decline", kind: "reject_once" },
      ],
    },
    cursor: {
      label: "Cursor CLI", via: "builtin",
      commands: [["cursor-agent", "acp"]],
      // cursor-agent acp : mode/model appliqués via set_config_option
      // post-spawn (sous-commande ACP cachée, pas de placeholder argv).
      modes: ["agent", "ask", "plan"],
      models: [
        ["auto", "Auto"], ["composer-1", "Composer 1"],
        ["gpt-5.2[effort=high]", "GPT-5.2 · effort=high"], ["gpt-5.2", "GPT-5.2"],
        ["claude-sonnet-4.5", "Claude Sonnet 4.5"],
      ],
      plan: true, advisor: false,
      opts: (mode, model) => [
        co("mode", "Mode", "mode", mode,
          [opt("agent", "Agent"), opt("ask", "Ask"), opt("plan", "Plan")]),
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.cursor.models)),
      ],
      perm: [
        { option_id: "allow", name: "Allow once", kind: "allow_once" },
        { option_id: "always", name: "Always allow (this session)", kind: "allow_always" },
        { option_id: "reject", name: "Reject", kind: "reject_once" },
      ],
    },
    gemini: {
      label: "Gemini CLI", via: "auto",
      commands: [["gemini", "--experimental-acp"]],
      // Gemini n'annonce que peu de config : modèle seul, pas de mode.
      modes: [],
      models: [["gemini-2.5-pro", "Gemini 2.5 Pro"], ["gemini-2.5-flash", "Gemini 2.5 Flash"]],
      plan: false, advisor: false,
      opts: (mode, model) => [
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.gemini.models)),
      ],
      perm: [
        { option_id: "allow", name: "Allow once", kind: "allow_once" },
        { option_id: "always", name: "Always allow", kind: "allow_always" },
        { option_id: "deny", name: "Deny", kind: "reject_once" },
      ],
    },
    opencode: {
      label: "OpenCode", via: "auto",
      commands: [["opencode", "acp"]],
      modes: [],
      models: [
        ["anthropic/claude-sonnet-4-5", "Claude Sonnet 4.5"],
        ["openai/gpt-5.1-codex", "GPT-5.1-Codex"],
        ["google/gemini-2.5-pro", "Gemini 2.5 Pro"],
      ],
      plan: false, advisor: false,
      opts: (mode, model) => [
        co("model", "Model", "model", model, MODELS(AGENT_DEFS.opencode.models)),
      ],
      perm: [
        { option_id: "allow", name: "Allow", kind: "allow_once" },
        { option_id: "always", name: "Always", kind: "allow_always" },
        { option_id: "reject", name: "Reject", kind: "reject_once" },
      ],
    },
    mock: {
      label: "Mock agent", via: "config",
      commands: [["acp-mock"]],
      // Le mock des tests n'annonce rien : selects masqués, modèle en
      // saisie libre — le rendu « caps vides » de référence.
      modes: [], models: [], plan: false, advisor: false,
      opts: () => undefined,
      perm: [
        { option_id: "ok", name: "Approve", kind: "allow_once" },
        { option_id: "no", name: "Deny", kind: "reject_once" },
      ],
    },
  };

  /** Champs SessionMeta propres à un agent : mode/model courants
   *  (champs persistés du proto), config_options annoncées,
   *  modes/modèles déclarés, advisor (claude). `cur` = mode/modèle
   *  courants souhaités (défaut : premiers de la liste). Tout champ
   *  absent de la réponse est volontairement omis — l'appelant doit
   *  l'effacer avant de fusionner (un agent sans advisor ne doit pas
   *  hériter advisor_models de l'agent d'origine). */
  function agentCaps(id, cur) {
    const d = AGENT_DEFS[id];
    if (!d) return {};
    const mode = cur?.mode ?? d.modes[0];
    const model = cur?.model ?? d.models.find(([v]) => !v.startsWith("fusion-"))?.[0] ?? d.models[0]?.[0];
    const out = {
      agent: id,
      available_modes: [...d.modes],
      available_models: d.models.map(([v]) => v),
    };
    if (mode) out.mode = mode;
    if (model) out.model = model;
    const opts = d.opts(mode, model);
    if (opts) out.config_options = opts;
    if (d.advisor) {
      // Profil claude « configuré » : le registre auto laisse
      // advisor_models vide par défaut — on couvre ici la variante
      // où l'utilisateur a déclaré des choix advisor.
      out.advisor_models = ["fable", "opus", "sonnet"];
      out.advisor = cur?.advisor ?? "opus";
    }
    return out;
  }
  // Pas de cache : les config_options sont sérialisées en JSON à
  // chaque RPC, mais un objet partagé entre sessions pourrait être
  // muté en place par le client — une copie fraîche par session.
  const capsOf = (id, cur) => agentCaps(id, cur);

  // Sessions que les écrans de la galerie ouvrent — sous --agents
  // elles prennent les caps de l'agent demandé ; les autres sessions
  // de la flotte gardent leur agent attitré (variété des badges).
  const OPEN_IDS = new Set(["r3", "r4", "r5", "r6", "r7", "r8", "r12", "r15", "r16"]);

  const base = (o) => ({
    conn: CONN, cwd: "/home/dev/projets/agentcontrol", created_at: "2026-11-30T09:00:00Z",
    available_modes: [], available_models: [], available_commands: [
      { name: "compact", description: "Compacter le contexte" },
      { name: "model", description: "Changer le modèle de la session" },
      { name: "resume", description: "Reprendre la session (respawn + session/load)" },
    ],
    native_session_id: "nat-" + o.id, supports_load: true,
    ...o,
  });
  const SESSIONS = [
    base({ id: "r1", ...capsOf("claude"), title: "Afférent - road map", group: "Afferent",
      state: "asleep", state_since: now - 17 * H - 53 * 60,
      context_used: 41000, context_size: 200000 }),
    base({ id: "r2", ...capsOf("claude"), title: "workspace", group: "Afferent",
      state: "idle", state_since: now - 2 * H }),
    base({ id: "r3", ...capsOf("devin"), title: "Orchestrator", group: "AgentBacklog",
      state: "working", state_since: now - 120,
      context_used: 98000, context_size: 262000 }),
    base({ id: "r4", ...capsOf("cursor", { mode: "agent" }), title: "Admin", group: "AgentControl",
      state: "asleep", state_since: now - 6 * H }),
    base({ id: "r5", ...capsOf("devin", { mode: "bypass", model: "swe-2-max" }), title: "Manager", group: "AgentControl",
      state: "idle", state_since: now - 300,
      context_used: 156000, context_size: 262000 }),
    base({ id: "r6", ...capsOf("claude", { model: "opus" }), title: "Worker #429 — coûts des modèles", group: "AgentControl",
      spawned_by: "r5", origin: "component:backlog-orchestrator",
      state: "waiting_input", state_since: now - 540,
      context_used: 212000, context_size: 262000 }),
    base({ id: "r7", ...capsOf("codex"), title: "General", group: "AgentReviewer",
      state: "compacting", state_since: now - 40 }),
    base({ id: "r8", ...capsOf("cursor", { mode: "agent" }), title: "Timer", group: "WoW_Ext",
      state: "dead", state_since: now - 26 * H,
      last_error: { message: "agent process exited (code 137)", kind: "crash", at: "2026-12-05T08:00:00Z", count: 1 } }),
    base({ id: "r9", ...capsOf("gemini"), title: "ac430-bypass-test",
      state: "asleep", state_since: now - 17 * H - 53 * 60 }),
    base({ id: "r10", ...capsOf("opencode"), title: "ac430-plan-model",
      state: "asleep", state_since: now - 17 * H - 34 * 60 }),
    base({ id: "r11", ...capsOf("mock"), title: "ac430-plan-test", state: "interrupted", state_since: now - 3 * H }),
    base({ id: "r12", ...capsOf("devin"), title: "session", state: "starting", state_since: now - 75 }),
    base({ id: "r13", ...capsOf("codex"), title: "session", state: "idle", state_since: now - 50 * 60 }),
    base({ id: "r14", ...capsOf("claude"), title: "session", state: "idle", state_since: now - 49 * 60 }),
    base({ id: "r15", ...capsOf("claude", { mode: "plan", model: "sonnet" }), title: "Revue du plan de migration", group: "AgentControl",
      state: "waiting_input", state_since: now - 95,
      context_used: 88000, context_size: 200000 }),
    base({ id: "r16", ...capsOf("devin"), title: "Import du historique Forgejo", group: "AgentControl",
      state: "error", state_since: now - 320,
      last_error: { message: "rate limit reached — retry in 4m", kind: "rate_limit",
        at: new Date((now - 320) * 1000).toISOString(), count: 2, retry_at: now + 240 },
      context_used: 143000, context_size: 262000 }),
    // Session morte sur échec d'authentification → bouton « Se
    // reconnecter » (btn-auth) + vie error lifecycle (dlg-auth, #497).
    base({ id: "r17", ...capsOf("claude"), title: "Sync calendrier — token expiré",
      state: "dead", state_since: now - 30 * H,
      last_error: { message: "authentication required — run /login", kind: "auth",
        at: new Date((now - 30 * H) * 1000).toISOString(), count: 1 } }),
  ];
  // Dimension agent : les sessions ouvertes par les écrans prennent
  // les caps de l'agent demandé (WANT vide = affectations ci-dessus).
  if (WANT && AGENT_DEFS[WANT]) {
    const d = AGENT_DEFS[WANT];
    // Mode/modèle « signature » de certaines sessions, conservés quand
    // l'agent les connaît (r5 bypass → pastille d'alerte, r15 plan →
    // sortie de plan, r6 opus → advisor claude).
    const WANT_CUR = {
      r5: { devin: "bypass", claude: "bypassPermissions" },
      r15: { devin: "plan", claude: "plan", cursor: "plan" },
      r6: { claude: "opus" },
    };
    // Tout champ de capacité est effacé avant réassignation : les
    // sessions de la flotte naissent avec les caps de leur agent
    // d'origine (r6/r15 claude → advisor_models, config_options…) —
    // un Object.assign seul laisserait les champs absents du profil
    // cible (mock sans config_options, non-claude sans advisor) et
    // la cellule afficherait des sélecteurs impossibles pour l'agent
    // demandé. Liste alignée sur les champs SessionMeta du proto.
    const CAP_FIELDS = [
      "mode", "model", "model_source", "model_override_sid",
      "available_modes", "available_models", "advisor", "advisor_models",
      "config_options", "pending_config",
    ];
    for (const s of SESSIONS) {
      if (!OPEN_IDS.has(s.id)) continue;
      const w = WANT_CUR[s.id]?.[WANT];
      const cur = {};
      if (w && d.modes.includes(w)) cur.mode = w;
      else if (w && d.models.some(([v]) => v === w)) cur.model = w;
      for (const k of CAP_FIELDS) delete s[k];
      Object.assign(s, capsOf(WANT, Object.keys(cur).length ? cur : undefined));
    }
  }
  const meta = (id) => SESSIONS.find((s) => s.id === id) ?? SESSIONS[4];
  const agentOf = (id) => meta(id).agent;
  // Consommation cumulée par session (#520) — unité native du provider,
  // dérivée de l'agent de la session (claude = USD équivalent-API via
  // usage_update, devin = ACU via sonde sessions.db). Les agents sans
  // source (codex, cursor…) n'en rapportent pas → champ absent.
  const CONS = {
    claude: { amount: 13.61, unit: "USD" },
    devin: { amount: 2.35, unit: "ACU" },
  };

  let seq = 0;
  const E = (o) => ({ seq: ++seq, ts: "14:" + String(10 + (seq % 50)).padStart(2, "0"), ...o });
  const st = (s) => E({ type: "status_changed", state: s });
  // Sysline : le démon émet `code` + `params` + `text` (repli vieux
  // client) — le client traduit via sys_<code>. On reproduit ce
  // contrat (avant : texte brut anglais, jamais traduit).
  const sys = (o) =>
    E({ type: "system", ...(typeof o === "string" ? { text: o } : o) });
  // Séquence de spawn réelle : agent_launch → load_resume →
  // agent_respawned {n, load}. Identique pour tous les agents — le
  // code est générique, pas de argv dans la sysline.
  const SPAWN_SEQ = [
    { code: "agent_launch", params: {},
      text: "agent launched — ACP handshake…" },
    { code: "load_resume", params: {},
      text: "resuming the native session — loading context…" },
    { code: "agent_respawned",
      params: { n: 11734, load: true },
      text: "agent respawned (session/load=true, resumed — 11734 events replayed)" },
    { code: "agent_started", params: {}, text: "agent started" },
  ];
  const spawnLines = (_id, n = 3) => SPAWN_SEQ.slice(0, n);
  // Journal bavard type « session longue reprise » — reproduit le flux
  // réel : états, pensées en anglais, outils, réponses, redémarrage.
  function manager() {
    seq = 0;
    return [
      E({ type: "user_message", text: "Nouvel item : pour Devin on ne voit plus les coûts des modèles." }),
      st("working"),
      E({ type: "agent_thought", text: "I'm seeing that model costs aren't visible for Devin, which seems to be because the `model_costs` frame is over the RPC line budget and gets dropped." }),
      E({ type: "agent_text", text: "Suspicion forte : c'est peut-être le symptôme visible du #429 — `model_costs` tape 203 Ko dans tes propres logs. Je classe en croisant les deux." }),
      E({ type: "tool_call", call_id: "a1", title: "Ran agentbacklog", status: "done", excerpt: "item #433 created" }),
      E({ type: "agent_thought", text: "I've filed item #433. Now I need to give the user the brief and ask a question that helps me figure out if the cap is the cause." }),
      E({ type: "agent_text", text: "Item **#433** classé. Mon analyse dedans :\n\n**Suspect n°1 : c'est le cap de frames qui te cache les coûts**, pas un bug métier — `model_costs` fait **203 Ko** (3× le budget) et est rejeté en boucle.\n\n**Mais** j'ai mis une discrimination simple dans l'item : **est-ce que les coûts des autres agents (claude, codex) s'affichent, eux ?**\n\n- si **oui** (seul devin manque) → la piste métier prime ;\n- si **non** (plus aucun coût nulle part) → c'est le cap, et #429 le couvrira." }),
      st("idle"),
      E({ type: "user_message", text: "Non je n'ai aucun coût partout" }),
      st("working"),
      E({ type: "agent_thought", text: "The user's confirmation that no agents are showing costs resolves the frame-cap hypothesis: the `model_costs` frame is the culprit." }),
      E({ type: "agent_text", text: "Confirmé — c'est le cap. J'amende #433 avec le verdict." }),
      E({ type: "tool_call", call_id: "a2", title: "Ran agentbacklog, echo", status: "done", excerpt: "" }),
      E({ type: "agent_thought", text: "I've completed both amendments. Interestingly, the second output shows `agent: s-6c765a63`, indicating that a worker already holds the item." }),
      E({ type: "tool_call", call_id: "a3", title: "Ran acctl, echo", status: "done", excerpt: "" }),
      E({ type: "agent_thought", text: "I've finished the task." }),
      E({ type: "agent_text", text: "C'est bouclé :\n\n- **#433 amendé** avec le verdict — c'est le cap. L'item est rattaché à #429 comme test d'acceptance.\n- **#429 amendé** aussi — il est déjà **wip** chez le worker `s-6c765a63`.\n\nDonc le correctif est déjà en fabrication — tu devrais retrouver les coûts avec la prochaine RC qui embarque #429." }),
      st("idle"),
      sys({ code: "agent_respawned", params: { load: true },
        text: "agent respawned (session/load=true, resumed)" }),
      st("interrupted"),
      ...spawnLines("r5").map(sys),
      st("idle"),
      sys({ code: "compact_policy",
        params: { key: "compact_enabled", value: "off", enabled: false,
          at_tokens: 0, at_pct: 0, timeout_secs: 0 },
        text: "ac.compact_enabled=off — effective compact threshold: disabled" }),
      // Sortie `/session-stats` (#556) : le client y annote l'estimation
      // de coût API-équivalent depuis le catalogue model_costs.
      E({ type: "user_message", text: "/session-stats" }),
      E({ type: "agent_text", text:
        "**Response statistics**\n\n" +
        "- Model: `SWE-2 Max`\n" +
        "- Request ID: `req-gal556`\n\n" +
        "**Response Statistics**\n\n" +
        "- Agent messages: 231 messages\n\n" +
        "**Token Usage**\n\n" +
        "- Input tokens: 1250000 tokens\n" +
        "- Output tokens: 84000 tokens\n" +
        "- Cached input tokens: 15600000 tokens\n" }),
      E({ type: "usage_update", used: 156000, size: 262000 }),
    ];
  }
  // Permission de commande : options/kinds propres à l'agent de la
  // session (allow_once/allow_always/reject_once partout, libellés
  // et portées variables — tri et libellés normalisés côté client).
  function worker() {
    seq = 0;
    const perm = AGENT_DEFS[agentOf("r6")]?.perm ?? AGENT_DEFS.devin.perm;
    return [
      E({ type: "user_message", text: "Item #429 : les frames model_costs dépassent le budget RPC. Corrige et ajoute un test." }),
      st("working"),
      E({ type: "tool_call", call_id: "w1", title: "Read crates/daemon/src/server/rpc.rs", status: "done", excerpt: "" }),
      E({ type: "tool_call", call_id: "w2", title: "Edit crates/daemon/src/server/rpc.rs", status: "done", excerpt: "" }),
      E({ type: "tool_call", call_id: "w2b", title: "Edit crates/daemon/src/server/rpc.rs", status: "done", excerpt: "" }),
      E({ type: "tool_call", call_id: "w2c", title: "Grep MAX_FRAME_BYTES", status: "done", excerpt: "" }),
      E({ type: "agent_text", text: "J'ai découpé la frame `model_costs` en pages de 32 Ko. Je lance les tests du démon." }),
      E({ type: "tool_call", call_id: "w3", title: "Run cargo test -p agentcontrol-daemon", status: "running", excerpt: "" }),
      st("waiting_input"),
      E({ type: "permission_request", request_id: "p1", call_id: "w3",
        title: "Autoriser l'exécution de cargo test -p agentcontrol-daemon ?",
        options: perm }),
      E({ type: "usage_update", used: 212000, size: 262000 }),
    ];
  }
  // Sortie de plan (ExitPlanMode) : kind switch_mode + option_id
  // stables de l'adaptateur — le client rend le plan en markdown et
  // localise les choix (features/perm.ts). Sans mode plan, repli sur
  // une permission de commande générique pour garder l'écran peuplé.
  function plan() {
    seq = 0;
    const hasPlan = AGENT_DEFS[agentOf("r15")]?.plan;
    const ev = [
      E({ type: "user_message", text: "Prépare le plan de migration des coûts par agent." }),
      st("working"),
      E({ type: "agent_thought", text: "I'll draft the migration plan and ask before touching anything." }),
      E({ type: "agent_text", text: "Voici le plan proposé — je n'ai encore rien modifié.\n\n1. Paginer `model_costs` côté démon\n2. Ajouter le test de non-régression\n3. Mettre à jour les docs" }),
      st("waiting_input"),
    ];
    if (hasPlan) {
      ev.push(E({
        type: "permission_request", request_id: "p9", kind: "switch_mode",
        title: "Exit plan mode?",
        detail: "## Plan de migration\n\n- Paginer la frame `model_costs` en pages de 32 Ko\n- Test de non-régression dans `server/tests.rs`\n- Note dans `docs/maintainer.md`",
        options: [
          { option_id: "acceptEdits", name: "Yes, and auto-accept edits", kind: "allow_always" },
          { option_id: "default", name: "Yes", kind: "allow_once" },
          { option_id: "plan", name: "No, keep planning", kind: "reject_once" },
          { option_id: "request_changes", name: "Request changes", kind: "reject_once" },
        ],
      }));
    } else {
      const perm = AGENT_DEFS[agentOf("r15")]?.perm ?? AGENT_DEFS.devin.perm;
      ev.push(E({ type: "permission_request", request_id: "p9",
        title: "Autoriser l'écriture de docs/maintainer.md ?", options: perm }));
    }
    ev.push(E({ type: "usage_update", used: 88000, size: 200000 }));
    return ev;
  }
  // Tour mort sur rate limit : le client affiche l'état error +
  // compte à rebours de retry (last_error.retry_at).
  function errorSess() {
    seq = 0;
    return [
      E({ type: "user_message", text: "Migre les 400 issues du Forgejo vers le backlog." }),
      st("working"),
      E({ type: "tool_call", call_id: "e1", title: "Read crates/forgesync/src/lib.rs", status: "done", excerpt: "" }),
      E({ type: "agent_text", text: "Je pagine l'API Forgejo par lots de 50." }),
      E({ type: "error", message: "429 Too Many Requests — rate limit reached" }),
      st("error"),
    ];
  }
  function dead() {
    seq = 0;
    return [
      E({ type: "user_message", text: "Lance le timer de raid toutes les 30 minutes." }),
      st("working"),
      E({ type: "agent_text", text: "Timer configuré." }),
      st("idle"),
      st("asleep"),
      ...spawnLines("r8", 1).map(sys),
      E({ type: "error", message: "agent process exited (code 137) — killed by OOM?" }),
      st("dead"),
    ];
  }
  function starting() {
    seq = 0;
    return [
      ...spawnLines("r12").map(sys),
      st("starting"),
    ];
  }
  function generic(title) {
    seq = 0;
    return [
      E({ type: "user_message", text: `Reprends « ${title} » là où on s'était arrêté.` }),
      st("working"),
      E({ type: "tool_call", call_id: "g1", title: "Read README.md", status: "done", excerpt: "" }),
      E({ type: "agent_text", text: "C'est fait. Je reste disponible." }),
      st("idle"),
    ];
  }
  const EVENTS = (id) => {
    if (id === "r5" || id === "r9") return manager();
    if (id === "r6") return worker();
    if (id === "r15") return plan();
    if (id === "r16") return errorSess();
    if (id === "r8") return dead();
    if (id === "r12") return starting();
    if (id === "r7") {
      // Compactage en cours : le fil se termine sur l'état compacting
      // (la meta l'annonce déjà — cohérence journal/état).
      const ev = generic(meta(id).title);
      ev[ev.length - 1] = st("compacting");
      return ev;
    }
    return generic(meta(id).title);
  };
  const STEPS = [
    { name: "Reproduire le symptôme (coûts absents)", status: "done" },
    { name: "Classer l'item #433", status: "done" },
    { name: "Confirmer l'hypothèse du cap", status: "in_progress" },
    { name: "Rattacher #433 à #429", status: "todo" },
  ];

  // PR et file backlog rattachées aux sessions de ce scénario (le mock
  // les relie à ses propres s1..s4, absentes ici).
  const PRS = [
    { conn: CONN, repo: "acme/agentcontrol", pr: 431, session: "r6", branch: "fix/model-costs-frames",
      title: "fix(daemon): pagine la frame model_costs", status: "open", via: "detected" },
    { conn: CONN, repo: "acme/agentcontrol", pr: 433, session: "r5", branch: "docs/costs-cap",
      title: "docs: cap de frames et coûts", status: "draft", via: "manual" },
    { conn: CONN, repo: "acme/agentcontrol", pr: 427, session: "r3", branch: "feat/orch-rules",
      title: "feat(orch): règles déléguées au repo", status: "conflict", via: "detected" },
    { conn: CONN, repo: "acme/afferent", pr: 12, session: "r1", branch: "roadmap",
      title: "docs: road map T1", status: "open", via: "manual" },
    { conn: CONN, repo: "acme/wow-ext", pr: 3, session: "r8", branch: "feat/timer",
      title: "feat: timer de raid", status: "merged", via: "detected" },
  ];
  if (Array.isArray(window.__BACKLOG)) {
    for (const it of window.__BACKLOG) if (it.agent_id === "s2") it.agent_id = "r6";
  }

  // Patch daemon_status/connect : steps/caps sessions + toutes les
  // surcharges GAL.daemon (plugin_views, web.url, methods…).
  const patchStatus = (c) => {
    if (!c || typeof c !== "object") return c;
    c.steps = true;
    c.sessions = SESSIONS.length;
    c.host = { cpu: 35.0, mem_used_mb: 6861, mem_total_mb: 15974,
      load1: 1.74, rss_mb: 23, daemon_cpu: 0.0 };
    Object.assign(c, GAL.daemon);
    if (GAL.daemonVersion) c.version = GAL.daemonVersion;
    if (GAL.pluginComponent) {
      c.plugin_views = true;
      c.web = { ...(c.web ?? {}), url: location.origin };
      // rpcCapable privilégie methods[] quand il est annoncé —
      // plugin_view_token doit y figurer pour la cap vue.
      if (Array.isArray(c.methods) &&
          !c.methods.includes("plugin_view_token"))
        c.methods.push("plugin_view_token");
    }
    return c;
  };
  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    // Transport mort ( GAL.offline ) : tout RPC `call` échoue — la
    // connexion passe down/reconnecting côté client (états déconnecté).
    if (cmd === "call" && GAL.offline)
      return Promise.reject(new Error("ssh: connect to host pi5.local port 22: Connection refused"));
    // Aucune connexion : les RPC fusionnées rendent du vide (session.rs),
    // les autres n'ont pas de cible. Sans quoi le parc apparaissait dans
    // la sidebar du « premier lancement » au premier tour du watchdog.
    if (cmd === "call" && GAL.noConns) {
      if (args?.method === "list_sessions" || args?.method === "pr_list")
        return Promise.resolve([]);
      if (args?.method === "daemon_status")
        return Promise.resolve({ servers: 0, sessions: 0 });
      return Promise.reject(new Error("not connected"));
    }
    if (cmd === "call") {
      const m = args?.method;
      const a = args?.params ?? args ?? {};
      switch (m) {
        case "list_sessions": return Promise.resolve(SESSIONS);
        case "list_agents": return Promise.resolve(
          Object.entries(AGENT_DEFS).map(([id, d]) => ({
            id, name: d.label, via: d.via, available: true,
            commands: d.commands,
            caps: {
              updated_at: new Date(now * 1000 - H * 5).toISOString(),
              modes: d.modes.map((v) => opt(v)),
              models: d.models.map(([v, n]) => opt(v, n)),
              config_options: d.opts(d.modes[0], d.models[0]?.[0]),
              current_mode: d.modes[0],
              current_model: d.models[0]?.[0],
            },
          })));
        case "model_costs": {
          // Catalogue tarifé minimal (#556) — un payant + un Free ;
          // sert l'estimation sous la sortie /session-stats du fil.
          const models = a.agent === "devin" ? {
            "swe-2-max": { label: "$5/$25", name: "SWE-2 Max",
              detail: "262K context, $5 / 1M Input · $0.5 / 1M Cached input · $25 / 1M Output",
              input_per_mtok: 5, cached_input_per_mtok: 0.5,
              output_per_mtok: 25, free: false },
            "swe-2-high": { label: "Free", name: "SWE-2 High",
              detail: "262K context, Free", free: true },
          } : {};
          return Promise.resolve({ models, next_offset: null,
            total: Object.keys(models).length });
        }
        case "session_info": {
          const s = meta(a.session);
          const ev = EVENTS(s.id);
          const pending = s.state === "waiting_input"
            ? (s.id === "r15" ? ["p9"] : ["p1"]) : [];
          const cons = CONS[s.agent];
          return Promise.resolve({
            meta: cons ? { ...s, consumption: cons } : s,
            alive: !["dead", "asleep", "interrupted"].includes(s.state),
            pending,
            last_seq: ev.length, steps: s.id === "r5" ? STEPS : undefined,
          });
        }
        case "events": {
          const ev = EVENTS(a.session);
          return Promise.resolve({ events: ev, last_seq: ev.length });
        }
        case "queue_list": return Promise.resolve({
          queue: a.session === "r3" ? ["Quand tu as fini, relance la review de #431", "Puis ferme les items obsolètes"] : [] });
        case "list_pinned": return Promise.resolve({
          pinned: GAL.pinned[a.session] ?? GAL.pinned["*"] ?? [] });
        case "first_post": return Promise.resolve(GAL.firstPost);
        case "list_native_sessions": return Promise.resolve({
          sessions: GAL.nativeSessions });
        case "find_files": {
          const q = String(a.query ?? "").toLowerCase();
          const all = [];
          for (const [p, d] of Object.entries(GAL.fsTree))
            for (const e of d.entries)
              all.push({ path: p ? `${p}/${e.name}` : e.name,
                dir: e.dir, size: e.size });
          const matches = (GAL.findFiles ?? all)
            .filter((f) => f.path.toLowerCase().includes(q));
          return Promise.resolve({ matches: matches.slice(0, a.limit ?? 20),
            truncated: false });
        }
        case "usage_stats": {
          // Série synthétique 14 jours si GAL.usageDays absent — jours,
          // agents et modèles avec coûts par devise (jamais additionnés).
          const days = GAL.usageDays ?? (() => {
            const out = [];
            // i=0 → aujourd'hui : la RPC rend les jours en DESCENDANT
            // (aujourd'hui d'abord) — l'ordre compte pour le client.
            for (let i = 0; i <= 13; i++) {
              const d = new Date(now * 1000 - i * 86400e3);
              const date = d.toISOString().slice(0, 10);
              const wk = d.getUTCDay() === 0 || d.getUTCDay() === 6;
              const base = { date, sessions: 2 + (i % 4),
                active_secs: (wk ? 1800 : 5400) + (i * 137) % 3000,
                user_messages: 14 + (i * 7) % 22,
                agent_messages: 40 + (i * 11) % 60,
                costs: { USD: +(0.4 + (i % 5) * 0.35).toFixed(2),
                         ACU: +(i % 3) * 1.5 },
                by_agent: [
                  { agent: "devin", sessions: 1 + (i % 2),
                    active_secs: 2400 + (i * 97) % 2000,
                    user_messages: 8 + (i % 9), agent_messages: 22 + (i % 17),
                    costs: { USD: +(0.3 + (i % 4) * 0.2).toFixed(2) },
                    models: [
                      { model: "swe-2-max", active_secs: 1500,
                        user_messages: 5, agent_messages: 14,
                        costs: { USD: 0.22 } },
                      { model: "adaptive", active_secs: 900,
                        user_messages: 3, agent_messages: 8,
                        costs: { USD: 0.08 } },
                    ]},
                  { agent: "claude", sessions: i % 3 === 0 ? 1 : 0,
                    active_secs: i % 3 === 0 ? 1800 : 0,
                    user_messages: i % 3 === 0 ? 6 : 0,
                    agent_messages: i % 3 === 0 ? 18 : 0,
                    costs: i % 3 === 0 ? { USD: 0.41, ACU: 1.5 } : {},
                    models: [
                      { model: "opus", active_secs: i % 3 === 0 ? 1800 : 0,
                        user_messages: i % 3 === 0 ? 6 : 0,
                        agent_messages: i % 3 === 0 ? 18 : 0,
                        costs: i % 3 === 0 ? { USD: 0.41, ACU: 1.5 } : {} },
                    ]},
                ]};
              out.push(base);
            }
            return out;
          })();
          // Jours demandés = nombres (1, 7, 15, 30, 365) — cf.
          // usage-stats.ts ; fenêtre en secondes.
          const win = Math.max(1, Number(a.days) || 7) * 86400;
          const filtered = days.filter((d) =>
            new Date(d.date + "T00:00:00Z").getTime() / 1000 >=
            now - win);
          return Promise.resolve({ days: filtered, next_before: null,
            window_days: Math.round(win / 86400) });
        }
        case "list_dir": {
          // Ne sert QUE le cwd du scénario — tout autre chemin retombe
          // sur tauri-mock (arbre /home/agent/api de la galerie
          // historique : ne pas le casser).
          const p = String(a.path ?? "");
          const norm = p.replace(/^\/+|\/+$/g, "");
          const CWDN = "home/dev/projets/agentcontrol";
          // Chemins relatifs (« docs », « crates/daemon ») = relatifs
          // au cwd ; les absolus hors cwd retombent sur tauri-mock.
          const rel = norm === ""
            ? ""
            : norm === CWDN ? ""
            : norm.startsWith(CWDN + "/") ? norm.slice(CWDN.length + 1)
            : norm.startsWith("home/") ? null
            : norm;
          if (rel === null) return inv(cmd, args, opts);
          const hit = GAL.fsTree[rel];
          if (hit) return Promise.resolve(hit);
          const parent = Object.entries(GAL.fsTree)
            .find(([k]) => k !== "" && rel.startsWith(k + "/"));
          return Promise.resolve(parent?.[1] ??
            { dir: `/home/dev/projets/agentcontrol/${rel}`, entries: [] });
        }
        case "read_file": {
          // Protocole réel (files.ts / daemon files.rs) : lecture par
          // tranches {offset, limit} → {path, offset, size,
          // data(base64), mtime_ms} — offset de la réponse doit égaler
          // celui demandé, sinon la tranche est jetée côté client.
          // Les chemins arrivent RELATIFS au cwd (« AGENTS.md »,
          // « docs/x ») ou absolus — on normalise vers le cwd.
          const p = String(a.path ?? "");
          const CWD = "/home/dev/projets/agentcontrol";
          const abs = p.startsWith("/") ? p : `${CWD}/${p}`;
          if (!abs.includes("agentcontrol")) return inv(cmd, args, opts);
          const base = abs.split("/").pop();
          const f = GAL.fsFiles[abs] ?? GAL.fsFiles[p] ?? GAL.fsFiles[base] ?? {
            size: 0, content: `// ${base}\n// (contenu fixture galerie)\n` };
          // Octets bruts : texte UTF-8 ou base64 déjà fourni (binaires).
          let bytes;
          if (a.binary && (base === "rapport.pdf" || base === "diagramme.png")) {
            const bin = base === "rapport.pdf"
              ? "JVBERi0xLjQKMSAwIG9iago8PC9UeXBlL0NhdGFsb2cvUGFnZXMgMiAwIFI+PgplbmRvYmoKMiAwIG9iago8PC9UeXBlL1BhZ2VzL0tpZHNbMyAwIFIgNCAwIFJdL0NvdW50IDI+PgplbmRvYmoKMyAwIG9iago8PC9UeXBlL1BhZ2UvUGFyZW50IDIgMCBSL01lZGlhQm94WzAgMCA2MTIgNzkyXS9SZXNvdXJjZXM8PC9Gb250PDwvRjEgNSAwIFI+Pj4+L0NvbnRlbnRzIDYgMCBSPj4KZW5kb2JqCjQgMCBvYmoKPDwvVHlwZS9QYWdlL1BhcmVudCAyIDAgUi9NZWRpYUJveFswIDAgNjEyIDc5Ml0vUmVzb3VyY2VzPDwvRm9udDw8L0YxIDUgMCBSPj4+Pi9Db250ZW50cyA3IDAgUj4+CmVuZG9iago1IDAgb2JqCjw8L1R5cGUvRm9udC9TdWJ0eXBlL1R5cGUxL0Jhc2VGb250L0hlbHZldGljYT4+CmVuZG9iago2IDAgb2JqCjw8L0xlbmd0aCA0Mz4+CnN0cmVhbQpCVCAvRjEgMjQgVGYgNzIgNzIwIFRkIChIZWxsbyBwYWdlIDEpIFRqIEVUCmVuZHN0cmVhbQplbmRvYmoKNyAwIG9iago8PC9MZW5ndGggNDA+PgpzdHJlYW0KQlQgL0YxIDI0IFRmIDcyIDYyMCBUZCAoUGFnZSAyKSBUaiBFVAplbmRzdHJlYW0KZW5kb2JqCnhyZWYKMCA4CjAwMDAwMDAwMDAgNjU1MzUgZiAKMDAwMDAwMDAwOSAwMDAwMCBuIAowMDAwMDAwMDU0IDAwMDAwIG4gCjAwMDAwMDAxMTEgMDAwMDAgbiAKMDAwMDAwMDIyMyAwMDAwMCBuIAowMDAwMDAwMzM1IDAwMDAwIG4gCjAwMDAwMDAzOTggMDAwMDAgbiAKMDAwMDAwMDQ4OSAwMDAwMCBuIAp0cmFpbGVyCjw8L1NpemUgOC9Sb290IDEgMCBSPj4Kc3RhcnR4cmVmCjU3NwolJUVPRgo="
              : "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
            bytes = Uint8Array.from(atob(bin), (ch) => ch.charCodeAt(0));
          } else {
            bytes = new TextEncoder().encode(f.content ?? "");
          }
          const total = bytes.length;
          const off = Math.max(0, a.offset ?? 0);
          const lim = a.limit != null ? Math.max(0, a.limit) : total;
          const slice = bytes.slice(off, Math.min(off + lim, total));
          let bin = "";
          for (const b of slice) bin += String.fromCharCode(b);
          return Promise.resolve({ path: abs, offset: off, size: total,
            data: btoa(bin), mtime_ms: 1765000000000 });
        }
        case "component_catalog": return Promise.resolve(GAL.catalog);
        case "plugin_view_token": return Promise.resolve({ token: "gal-demo-token" });
        case "term_open": return Promise.resolve({ term: "t-gal1",
          cwd: "/home/dev/projets/agentcontrol" });
        case "auth_agent_status": {
          const f = GAL.authFlow;
          return Promise.resolve({ supported: f.supported,
            logged_in: f.logged_in, state: f.state,
            manual: f.manual ?? "", setup_token: f.setup_token === true,
            risk: f.risk ?? null });
        }
        case "auth_agent_login": {
          const f = GAL.authFlow;
          return Promise.resolve({ auth: "auth-gal1", supported: f.supported,
            state: f.state, url: f.url ?? null, prompt: f.prompt ?? null,
            manual: f.manual ?? "", already_running: false });
        }
        case "auth_agent_get": {
          const f = GAL.authFlow;
          return Promise.resolve({ auth: "auth-gal1", state: f.state,
            url: f.url ?? null, prompt: f.prompt ?? null });
        }
        case "auth_agent_input": case "auth_agent_cancel":
          return Promise.resolve({ ok: true });
        case "pr_list": return Promise.resolve(PRS);
        case "daemon_status": return inv(cmd, args, opts).then((r) => {
          patchStatus(r);
          patchStatus(r?.local);
          return r;
        });
        case "list_components": return inv(cmd, args, opts).then((l) => {
          l = l ?? [];
          if (GAL.pluginComponent &&
              !l.some((c) => c.name === GAL.pluginComponent.name))
            l.push(JSON.parse(JSON.stringify(GAL.pluginComponent)));
          return l;
        });
      }
    }
    // Plugin natif ac-stt/tts : absent en navigateur — états maquetés
    // pour les sections Réglages → STT/TTS et le micro du compositeur.
    if (cmd.startsWith("plugin:ac-stt|")) {
      const c = cmd.slice("plugin:ac-stt|".length);
      const p = Promise.resolve();
      if (c === "stt_state") return p.then(() => ({ ...GAL.sttState }));
      if (c === "stt_start") return p.then(() => ({ started: true }));
      if (c === "stt_stop") return p.then(() => ({ stopped: true }));
      if (c === "stt_dl_state") return p.then(() => ({ ...GAL.sttDl }));
      if (c === "tts_dl_state") return p.then(() => ({ ...GAL.ttsDl }));
      if (c === "tts_state") return p.then(() => ({ voices: [
        { id: "fr-default", label: "Voix française" }] }));
      return p.then(() => null);
    }
    // Events plugin (term-data…) : mémoriser le handler pour que
    // GAL.emit() puisse pousser des trames (terminal PTY simulé).
    if (cmd === "plugin:event|listen") {
      const ev = args?.event ?? args?.payload?.event;
      const h = args?.handler ?? args?.payload?.handler;
      if (ev && h != null) (GAL.listeners[ev] ??= []).push(h);
      return inv(cmd, args, opts);
    }
    // Fenêtre initiale par replay subscribe (#619) : le client ne lit
    // plus le RPC `events` à l'ouverture. Sans cette surcharge, le mock
    // partagé rejoue SON fil démo dans toutes les sessions du scénario
    // (permissions, erreurs, plan… remplacés en silence).
    if (cmd === "subscribe") {
      const after = Number(args?.afterSeq ?? args?.after_seq ?? 0);
      const all = EVENTS(args?.session);
      const evs = all.filter((e) => e.seq > after);
      const id = window.__acListeners?.["session-event"];
      if (id != null)
        for (const event of evs)
          ti.runCallback(id, { event: "session-event",
            payload: { session: args.session, event } });
      return Promise.resolve({
        replay_capable: true, replay_events: evs.length, replay_bytes: 0,
        skipped: 0, last_seq: all.length, replay_after: after,
      });
    }
    if (cmd === "saved_connections")
      return inv(cmd, args, opts).then((l) => GAL.noConns ? [] : l);
    if (cmd === "pair_poll") return Promise.resolve(GAL.pairPoll);
    if (cmd === "update_last_status") return Promise.resolve(null);
    if (cmd === "check_update")
      return Promise.resolve(ENV.remoteVersion ?? "0.0.0");
    if (cmd === "connect") return inv(cmd, args, opts).then((r) => {
      const out = { ...r, steps: true };
      if (out && typeof out === "object") {
        // Le statut embarqué dans connect alimente caps() en premier —
        // mêmes surcharges que daemon_status.
        if (out.status && typeof out.status === "object")
          patchStatus(out.status);
        patchStatus(out);
      }
      if (GAL.connectVersion && out && typeof out === "object")
        out.version = GAL.connectVersion;
      return out;
    });
    if (cmd === "sys_stats") return Promise.resolve({ rss_mb: 58, cpu: 0, rx_bps: 0, tx_bps: 0 });
    // Sonde versions (updates-panel) : fetch api.github.com intercepté
    // pour des captures déterministes (release plus récente visible).
    if (ENV.remoteVersion) {
      const of = window.fetch.bind(window);
      window.fetch = (u, o) => String(u).includes("api.github.com")
        ? Promise.resolve(new Response(JSON.stringify(
            String(u).includes("releases?")
              ? [{ tag_name: `v${ENV.remoteVersion}`, draft: false },
                 { tag_name: "v0.3.0", draft: false }]
              : { tag_name: `v${ENV.remoteVersion}` }),
            { status: 200, headers: { "content-type": "application/json" } }))
        : of(u, o);
    }
    return inv(cmd, args, opts);
  };
})();
