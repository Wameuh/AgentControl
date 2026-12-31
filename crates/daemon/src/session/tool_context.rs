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

/// Arguments de l'appel seulement. Jamais `content` : ce sont les
/// sorties de l'outil, des snapshots cumulatifs sans borne que le
/// journal externalise en blob (MAX_INLINE) — les garder ici les
/// retiendrait en mémoire toute la vie de l'outil.
const FIELDS: [&str; 4] = ["title", "kind", "rawInput", "locations"];

/// Champs connus des tool calls non terminés, par `toolCallId` — un
/// call soldé est oublié. Non alimenté pendant un rejeu ignoré
/// (`loading_replay`) ; un load « refill » l'alimente comme le reste.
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `content` porte les sorties d'outil (snapshots cumulatifs, sans
    /// borne) : jamais retenu, ni à l'annonce ni aux updates.
    #[test]
    fn les_sorties_ne_sont_pas_retenues() {
        let mut ctx = ToolContext::default();
        let out = json!([{"type": "content", "content": {"type": "text", "text": "sortie"}}]);
        for su in ["tool_call", "tool_call_update"] {
            ctx.observe(&json!({"sessionUpdate": su, "toolCallId": "c",
                "rawInput": {"command": "npm run dev"}, "content": out}));
        }
        let mut params = json!({"toolCall": {"toolCallId": "c"}});
        ctx.complete(&mut params);
        assert_eq!(params["toolCall"]["rawInput"]["command"], "npm run dev");
        assert!(params["toolCall"].get("content").is_none(), "{params}");
    }
}
