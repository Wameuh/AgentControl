//! Contexte des tool calls annoncés, pour compléter les demandes de
//! permission (#587).
//!
//! ACP : le `toolCall` d'un `session/request_permission` est un
//! *update* — un champ absent vaut « inchangé ». devin n'y met que le
//! `toolCallId` : titre, kind, commande et plan n'existent que dans le
//! `tool_call` qui précède. Sans cette fusion, la demande s'affiche
//! « permission request » sans détail et la sortie de plan n'est pas
//! reconnue.

use std::collections::HashMap;

use serde_json::Value;

const FIELDS: [&str; 5] = ["title", "kind", "rawInput", "locations", "content"];

/// Champs connus des tool calls non terminés, par `toolCallId` — un
/// call soldé est oublié (les contenus peuvent être volumineux).
#[derive(Default)]
pub(super) struct ToolContext(HashMap<String, serde_json::Map<String, Value>>);

impl ToolContext {
    /// Mémorise un `session/update` ; les autres types sont ignorés.
    pub(super) fn observe(&mut self, update: &Value) {
        if !matches!(
            update.get("sessionUpdate").and_then(Value::as_str),
            Some("tool_call" | "tool_call_update")
        ) {
            return;
        }
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        if matches!(
            update.get("status").and_then(Value::as_str),
            Some("completed" | "failed")
        ) {
            self.0.remove(id);
            return;
        }
        let seen = self.0.entry(id.to_string()).or_default();
        for f in FIELDS {
            if let Some(v) = update.get(f).filter(|v| !v.is_null()) {
                seen.insert(f.to_string(), v.clone());
            }
        }
    }

    /// Complète les champs absents du `toolCall` de la demande ; ce
    /// que l'agent y a mis prime toujours.
    pub(super) fn complete(&self, params: &mut Value) {
        let Some(call) = params.get_mut("toolCall").and_then(Value::as_object_mut) else {
            return;
        };
        let Some(seen) = call
            .get("toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| self.0.get(id))
        else {
            return;
        };
        for (k, v) in seen {
            if call.get(k).is_none_or(Value::is_null) {
                call.insert(k.clone(), v.clone());
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}
