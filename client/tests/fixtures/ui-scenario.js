// Scénario « réaliste » pour la galerie UI (tests/ui-gallery.mjs).
// Surcouche posée APRÈS tests/tauri-mock.js : enveloppe invoke() et
// remplace les RPC de session par un parc proche d'un usage réel —
// une quinzaine de sessions en groupes, états variés (working, asleep
// depuis des heures, waiting_input, dead, starting, compacting),
// journaux bavards (status_changed, lignes système du démon, pensées,
// outils), options de config dynamiques (Bypass Permissions, effort,
// vitesse, auto-compact) et jauge de contexte. Le mock partagé par les
// tests reste intact ; les RPC non couvertes ici retombent sur lui.
(function () {
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const CONN = /Android/i.test(navigator.userAgent)
    ? "ssh-native:pi5.local:22" : "ssh:pi5.local:22";
  const now = Date.now() / 1000;
  const H = 3600;

  // Groupe vide (déclaré côté client, aucune session dedans).
  try {
    localStorage.setItem(`ac-groups:${CONN}`, JSON.stringify(["Jeux de rôle"]));
  } catch { /* iframes sandboxées */ }

  const opt = (v, n) => ({ value: v, name: n ?? v });
  const DEVIN_OPTS = (mode, model) => [
    { id: "mode", name: "Mode", category: "mode", type: "select", currentValue: mode,
      options: [opt("normal", "Normal"), opt("plan", "Plan"), opt("bypass", "Bypass Permissions")] },
    { id: "model", name: "Model", category: "model", type: "select", currentValue: model,
      options: [opt("swe-21-free", "SWE-21-Free"), opt("swe-21", "SWE-21"), opt("opus", "opus")] },
    { id: "thought_level", name: "Thinking", category: "thought_level", type: "select", currentValue: "max",
      options: [opt("low", "Low"), opt("medium", "Medium"), opt("high", "High"), opt("max", "Max")] },
    { id: "speed", name: "Speed", type: "select", currentValue: "standard",
      options: [opt("standard", "Standard"), opt("fast", "Fast")] },
    { id: "auto_compact", name: "auto-compact", type: "select", currentValue: "disabled",
      options: [opt("disabled"), opt("80%"), opt("90%")] },
  ];
  const CLAUDE_OPTS = [
    { id: "mode", name: "Mode", category: "mode", type: "select", currentValue: "default",
      options: [opt("default", "Default"), opt("acceptEdits", "Accept edits"), opt("plan", "Plan"), opt("bypassPermissions", "Bypass permissions")] },
    { id: "model", name: "Model", category: "model", type: "select", currentValue: "opus",
      options: [opt("opus", "opus"), opt("sonnet", "sonnet"), opt("haiku", "haiku")] },
  ];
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
    base({ id: "r1", agent: "claude", title: "Afférent - road map", group: "Afferent",
      state: "asleep", state_since: now - 17 * H - 53 * 60, config_options: CLAUDE_OPTS,
      context_used: 41000, context_size: 200000 }),
    base({ id: "r2", agent: "claude", title: "workspace", group: "Afferent",
      state: "idle", state_since: now - 2 * H, config_options: CLAUDE_OPTS }),
    base({ id: "r3", agent: "devin", title: "Orchestrator", group: "AgentBacklog",
      state: "working", state_since: now - 120, config_options: DEVIN_OPTS("normal", "swe-21"),
      context_used: 98000, context_size: 262000 }),
    base({ id: "r4", agent: "devin", title: "Admin", group: "AgentControl",
      state: "asleep", state_since: now - 6 * H, config_options: DEVIN_OPTS("normal", "swe-21") }),
    base({ id: "r5", agent: "devin", title: "Manager", group: "AgentControl",
      state: "idle", state_since: now - 300, config_options: DEVIN_OPTS("bypass", "swe-21-free"),
      context_used: 156000, context_size: 262000 }),
    base({ id: "r6", agent: "claude", title: "Worker #429 — coûts des modèles", group: "AgentControl",
      spawned_by: "r5", origin: "component:backlog-orchestrator",
      state: "waiting_input", state_since: now - 540, config_options: CLAUDE_OPTS,
      context_used: 212000, context_size: 262000 }),
    base({ id: "r7", agent: "devin", title: "General", group: "AgentReviewer",
      state: "compacting", state_since: now - 40, config_options: DEVIN_OPTS("normal", "swe-21") }),
    base({ id: "r8", agent: "devin", title: "Timer", group: "WoW_Ext",
      state: "dead", state_since: now - 26 * H,
      last_error: { message: "agent process exited (code 137)", kind: "crash", at: "2026-12-05T08:00:00Z", count: 1 } }),
    base({ id: "r9", agent: "devin", title: "ac430-bypass-test",
      state: "asleep", state_since: now - 17 * H - 53 * 60, config_options: DEVIN_OPTS("bypass", "swe-21-free") }),
    base({ id: "r10", agent: "devin", title: "ac430-plan-model",
      state: "asleep", state_since: now - 17 * H - 34 * 60 }),
    base({ id: "r11", agent: "devin", title: "ac430-plan-test", state: "interrupted", state_since: now - 3 * H }),
    base({ id: "r12", agent: "devin", title: "session", state: "starting", state_since: now - 75 }),
    base({ id: "r13", agent: "claude", title: "session", state: "idle", state_since: now - 50 * 60 }),
    base({ id: "r14", agent: "claude", title: "session", state: "idle", state_since: now - 49 * 60 }),
  ];
  const meta = (id) => SESSIONS.find((s) => s.id === id) ?? SESSIONS[4];

  let seq = 0;
  const E = (o) => ({ seq: ++seq, ts: "14:" + String(10 + (seq % 50)).padStart(2, "0"), ...o });
  const st = (s) => E({ type: "status_changed", state: s });
  const sys = (t) => E({ type: "system", text: t });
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
      sys("agent resumed"),
      st("interrupted"),
      sys("agent launched — ACP handshake…"),
      sys("resuming the native session — loading context…"),
      sys("very long native session — loading context… 11729 events replayed"),
      sys("agent respawned (session/load=true, resumed — 11734 events replayed)"),
      st("idle"),
      sys("ac.compact_enabled=off — effective compact threshold: disabled"),
      E({ type: "usage_update", used: 156000, size: 262000 }),
    ];
  }
  function worker() {
    seq = 0;
    return [
      E({ type: "user_message", text: "Item #429 : les frames model_costs dépassent le budget RPC. Corrige et ajoute un test." }),
      st("working"),
      E({ type: "tool_call", call_id: "w1", title: "Read crates/daemon/src/server/rpc.rs", status: "done", excerpt: "" }),
      E({ type: "tool_call", call_id: "w2", title: "Edit crates/daemon/src/server/rpc.rs", status: "done", excerpt: "" }),
      E({ type: "agent_text", text: "J'ai découpé la frame `model_costs` en pages de 32 Ko. Je lance les tests du démon." }),
      E({ type: "tool_call", call_id: "w3", title: "Run cargo test -p agentcontrol-daemon", status: "running", excerpt: "" }),
      st("waiting_input"),
      E({ type: "permission_request", request_id: "p1", title: "Autoriser l'exécution de cargo test -p agentcontrol-daemon ?",
        options: [
          { option_id: "always", name: "Always Allow", kind: "allow_always" },
          { option_id: "once", name: "Allow", kind: "allow_once" },
          { option_id: "no", name: "Reject", kind: "reject_once" },
        ] }),
      E({ type: "usage_update", used: 212000, size: 262000 }),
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
      sys("agent launched — ACP handshake…"),
      E({ type: "error", message: "agent process exited (code 137) — killed by OOM?" }),
      st("dead"),
    ];
  }
  function starting() {
    seq = 0;
    return [
      sys("agent launched — ACP handshake…"),
      sys("resuming the native session — loading context…"),
      sys("very long native session — loading context… 4210 events replayed"),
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
    if (id === "r8") return dead();
    if (id === "r12") return starting();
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

  const inv = ti.invoke.bind(ti);
  ti.invoke = (cmd, args, opts) => {
    if (cmd === "call") {
      const m = args?.method;
      const a = args?.params ?? args ?? {};
      switch (m) {
        case "list_sessions": return Promise.resolve(SESSIONS);
        case "list_agents": return Promise.resolve([
          { id: "devin", name: "Devin" }, { id: "claude", name: "Claude" }, { id: "codex", name: "Codex" }]);
        case "session_info": {
          const s = meta(a.session);
          const ev = EVENTS(s.id);
          return Promise.resolve({
            meta: s, alive: !["dead", "asleep", "interrupted"].includes(s.state),
            pending: s.state === "waiting_input" ? ["p1"] : [],
            last_seq: ev.length, steps: s.id === "r5" ? STEPS : undefined,
          });
        }
        case "events": {
          const ev = EVENTS(a.session);
          return Promise.resolve({ events: ev, last_seq: ev.length });
        }
        case "queue_list": return Promise.resolve({
          queue: a.session === "r3" ? ["Quand tu as fini, relance la review de #431", "Puis ferme les items obsolètes"] : [] });
        case "list_pinned": return Promise.resolve({ pinned: [] });
        case "pr_list": return Promise.resolve(PRS);
        case "daemon_status": return inv(cmd, args, opts).then((r) => {
          for (const c of [r, r?.local]) if (c && typeof c === "object") {
            c.steps = true;
            c.sessions = SESSIONS.length;
            c.host = { cpu: 35.0, mem_used_mb: 6861, mem_total_mb: 15974, load1: 1.74, rss_mb: 23, daemon_cpu: 0.0 };
          }
          return r;
        });
      }
    }
    if (cmd === "connect") return inv(cmd, args, opts).then((r) => ({ ...r, steps: true }));
    if (cmd === "sys_stats") return Promise.resolve({ rss_mb: 58, cpu: 0, rx_bps: 0, tx_bps: 0 });
    return inv(cmd, args, opts);
  };
})();
