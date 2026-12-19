//! Commandes Tauri regroupées par domaine — `generate_handler!` reçoit
//! leurs chemins qualifiés (les macros `__cmd__*` générées sont scopées
//! au module de chaque commande).

pub mod connect;
pub mod ensure_daemon;
pub mod files;
pub mod open_url;
pub mod pair;
pub mod pinfix;
pub mod saved;
pub mod session;
pub mod system;
pub mod update;
