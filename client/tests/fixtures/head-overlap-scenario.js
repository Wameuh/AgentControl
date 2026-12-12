// Scénario minimal pour tests/head-overlap-test.mjs — deux sessions
// construites pour éprouver la dégradation responsive de l'en-tête
// (#455) :
//   hx-bypass  : Bypass Permissions + modèle/effort longs + jauge
//                contexte — la combinaison la plus chargée de la
//                grappe identité (pastille « Sans confirmation ») ;
//   hx-working : état occupé → « Interrompre » libellé dans la grappe
//                actions, titre long, sans bypass.
// Surcouche posée APRÈS tests/tauri-mock.js : seul list_sessions /
// session_info / events sont remplacés, le reste retombe sur le mock.
(function () {
  const ti = window.__TAURI_INTERNALS__;
  if (!ti) return;
  const inv = ti.invoke.bind(ti);
  const CONN = /Android/i.test(navigator.userAgent)
    ? "ssh-native:pi5.local:22" : "ssh:pi5.local:22";
  const now = Date.now() / 1000;
  const opt = (v, n) => ({ value: v, name: n ?? v });
  const mk = (o) => ({
    conn: CONN, cwd: "/home/dev/projets/agentcontrol",
    created_at: "2026-12-01T09:00:00Z",
    available_modes: [], available_models: [], available_commands: [],
    native_session_id: "nat-" + o.id, supports_load: true,
    ...o,
  });
  const SESSIONS = [
    mk({
      id: "hx-bypass", agent: "devin",
      title: "Revue complète du pipeline de publication avec un titre volontairement très long",
      state: "idle", state_since: now - 300,
      config_options: [
        { id: "mode", name: "Mode", category: "mode", type: "select",
          currentValue: "bypass",
          options: [opt("normal", "Normal"), opt("bypass", "Bypass Permissions")] },
        { id: "model", name: "Model", category: "model", type: "select",
          currentValue: "swe-2-1-max-thinking-xhigh",
          options: [opt("swe-2-1-max-thinking-xhigh", "SWE-2.1 Max Thinking XHigh"),
                    opt("swe-21-free", "SWE-21-Free")] },
        { id: "thought_level", name: "Thinking", category: "thought_level", type: "select",
          currentValue: "max", options: [opt("low", "Low"), opt("max", "Max")] },
      ],
      context_used: 156000, context_size: 262000,
      // Jauge rate-limit warn (#460) : pastille visible dans l'en-tête —
      // les paliers de sacrifice ne doivent jamais la laisser vide.
      rate_limit: {
        status: "allowed_warning",
        windows: [{ name: "five_hour", status: "allowed_warning",
                    utilization: 0.87, resets_at: now + 3600 }],
      },
    }),
    mk({
      id: "hx-working", agent: "claude",
      title: "Worker — correctif des débordements de l'en-tête de session",
      state: "working", state_since: now - 60,
      config_options: [
        { id: "mode", name: "Mode", category: "mode", type: "select",
          currentValue: "default",
          options: [opt("default", "Default"), opt("acceptEdits", "Accept edits")] },
        { id: "model", name: "Model", category: "model", type: "select",
          currentValue: "opus", options: [opt("opus", "opus"), opt("sonnet", "sonnet")] },
      ],
      context_used: 40000, context_size: 200000,
      // Jauge rate-limit severe : l'alerte doit rester parlante
      // (barre colorée) tant que la pastille est affichée.
      rate_limit: {
        status: "limited",
        windows: [{ name: "five_hour", status: "limited",
                    utilization: 1, resets_at: now + 1800 }],
      },
    }),
  ];
  const meta = (id) => SESSIONS.find((s) => s.id === id) ?? SESSIONS[0];

  let seq = 0;
  const E = (o) => ({ seq: ++seq, ts: "14:10", ...o });
  const EVENTS = (id) => [
    E({ type: "user_message", text: "Vérifie que l'en-tête ne déborde plus en largeur contrainte." }),
    E({ type: "status_changed", state: meta(id).state }),
    E({ type: "agent_text", text: "Je mesure les boîtes du header à plusieurs largeurs." }),
    E({ type: "usage_update", used: 156000, size: 262000 }),
  ];

  ti.invoke = (cmd, args, opts) => {
    if (cmd === "call") {
      const m = args?.method;
      const a = args?.params ?? args ?? {};
      switch (m) {
        case "list_sessions": return Promise.resolve(SESSIONS);
        case "session_info": {
          const s = meta(a.session);
          const ev = EVENTS(s.id);
          return Promise.resolve({
            meta: s, alive: true, pending: [], last_seq: ev.length,
          });
        }
        case "events": {
          const ev = EVENTS(a.session);
          return Promise.resolve({ events: ev, last_seq: ev.length });
        }
      }
    }
    return inv(cmd, args, opts);
  };
})();
