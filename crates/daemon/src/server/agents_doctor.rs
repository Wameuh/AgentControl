//! Diagnostic « pourquoi cet agent n'est pas disponible » (item #528).
//!
//! `agents doctor` répond à « j'ai installé codex, AC dit non
//! installé » SANS explorer les logs : pour chaque profil (ou `agent`
//! seul), il montre les dossiers PATH réellement fouillés
//! (`command_search_dirs`), chaque binaire cherché — commandes du
//! profil ET binaires `detect` du registre — avec le chemin résolu ou
//! `null`, la raison structurée de l'indisponibilité
//! (`cli_missing` / `adapter_missing` / `command_missing`, même
//! classification que `unavailable` de list_agents), les commandes
//! d'installation connues et le hint.
//!
//! Toutes les résolutions passent par `command_path_live` — SANS le
//! cache TTL de `command_path` : un binaire posé à l'instant est vu
//! immédiatement, et le diagnostic ne peut pas mentir sur un
//! instantané périmé. Coût = un scan PATH par binaire, borné à
//! ~quelques profils — réservé à l'appel explicite, jamais dans
//! list_agents/daemon_status.
//!
//! Le cas « installé ailleurs que les dossiers usuels » (npm prefix
//! exotique, home différent — ex. le serveur ec2 du signalement) se
//! lit dans `dirs` : si le binaire n'y est pas, la commande
//! d'installation atterrit hors du PATH du démon et le remède est un
//! `[agents.<id>]` avec chemin absolu ou un PATH adapté — visible
//! ici au lieu d'être deviné.

use super::agents_auto::KNOWN_ADAPTERS;
use super::misc::{
    command_path_flush, command_path_live, command_search_dirs, searched_commands,
    unavailable_info_if,
};
use super::Daemon;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;

/// Résout `b` en chemin affichable — `null` quand absent (la forme
/// json! d'un Option<String> est exactement ça).
fn resolved(b: &str) -> Value {
    command_path_live(b)
        .map(|p| p.display().to_string())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

/// Entrée doctor d'UN profil : disponible → forme courte ;
/// indisponible → chaque binaire cherché + raison + install.
fn profile_doctor(id: &str, p: &super::AgentProfile) -> Value {
    // Résolutions LIVE (pas le cache TTL) — le doctor dit la vérité
    // de l'instant, pas un état vieux de 10 s.
    let live = |b: &str| command_path_live(b).is_some();
    let commands: Vec<Value> = p
        .commands
        .iter()
        .map(|argv| {
            json!({
                "argv": argv,
                "resolved": argv.first().map(|b| resolved(b)).unwrap_or(Value::Null),
            })
        })
        .collect();
    // available recalculé sur les mêmes résolutions live que le reste
    // de la fiche — `profile_available` lirait le cache TTL.
    let available = p
        .commands
        .iter()
        .any(|c| c.first().map(|b| live(b)).unwrap_or(false));
    // Commande effective = premier candidat dont argv[0] résout
    // (live), sinon le premier — même règle que misc::effective_command.
    let effective = p
        .commands
        .iter()
        .find(|c| c.first().map(|b| live(b)).unwrap_or(false))
        .or_else(|| p.commands.first());
    let mut v = json!({
        "id": id,
        "name": p.name,
        "via": p.via.as_str(),
        "available": available,
        "command": effective,
        "commands": commands,
        "searched": searched_commands(p),
    });
    let spec = KNOWN_ADAPTERS.iter().find(|s| s.id == id);
    if let Some(s) = spec {
        // Binaires « outil » du registre (detect) — le « CLI trouvé »
        // du cas adapter_missing (ex. codex présent, codex-acp absent).
        v["detect"] = json!(s
            .detect
            .iter()
            .map(|b| json!({ "binary": b, "resolved": resolved(b) }))
            .collect::<Vec<_>>());
        // Commandes d'installation déclarées, toutes candidates
        // rendues en ligne — le doctor montre l'exact, pas un résumé.
        v["install"] = json!(s
            .install
            .iter()
            .map(|argv| argv.join(" "))
            .collect::<Vec<_>>());
        v["installable"] = json!(!s.install.is_empty());
        v["hint"] = json!(s.install_hint);
    }
    if !available {
        // Même classification que `unavailable` de list_agents —
        // fusion des champs (reason/detected/hint/installable/
        // install_cmd/searched déjà présents, idempotent).
        if let (Some(o), Some(src)) = (
            v.as_object_mut(),
            unavailable_info_if(id, p, &live).as_object().cloned(),
        ) {
            for (k, val) in src {
                o.insert(k, val);
            }
        }
    }
    v
}

impl Daemon {
    /// `AgentsDoctor` : `{dirs, profiles}` — `dirs` = dossiers PATH
    /// fouillés dans l'ordre (agent_path_dirs + PATH process),
    /// `profiles` = une fiche par profil (filtre `agent` optionnel,
    /// inconnu → erreur franche). additif : les vieux démons
    /// répondent « unknown variant ».
    pub(super) async fn h_agents_doctor(self: &Arc<Self>, agent: Option<String>) -> Result<Value> {
        // Hot-reload d'abord : un profil `[agents.*]` édité à la main
        // ou un adaptateur installé à l'instant est vu tel quel.
        // Flush du cache TTL AVANT : le set de profils (sync auto) et
        // les `available` du reload passent par `command_path` — un
        // miss vieux de <10 s y masquerait un binaire qui vient
        // d'atterrir (install en un clic), et `doctor <id>` répondrait
        // « unknown agent » dans son cas nominal (review #592).
        command_path_flush();
        self.reload_agent_profiles().await;
        let agents = self.agents.read().await;
        let dirs = command_search_dirs();
        let mut profiles: Vec<Value> = agents
            .iter()
            .filter(|(id, _)| agent.as_deref().is_none_or(|w| id.as_str() == w))
            .map(|(id, p)| profile_doctor(id, p))
            .collect();
        profiles.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        if let Some(want) = agent {
            anyhow::ensure!(
                profiles
                    .iter()
                    .any(|p| p["id"].as_str() == Some(want.as_str())),
                "unknown agent: {want}"
            );
        }
        Ok(json!({
            "dirs": dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
            "profiles": profiles,
        }))
    }
}
