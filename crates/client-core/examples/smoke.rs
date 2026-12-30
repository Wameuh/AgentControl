//! Smoke test client-core : connexion, daemon_status, session_info, events.
//! Usage: AGENTCONTROL_SOCK=/tmp/ac-test/daemon.sock cargo run --example smoke [session_id]
//!
//! Autres transports, par l'environnement (tools/release-check s'en sert) :
//!   AGENTCONTROL_TCP=host:port [AGENTCONTROL_TOKEN=…]
//!   AGENTCONTROL_SSH=user@host [AGENTCONTROL_SSH_ARGS="-p 2222 -i /k"]
//!   AGENTCONTROL_SSH_NATIVE=user@host:port AGENTCONTROL_SSH_KEY=/k
//! Les deux derniers visent AGENTCONTROL_REMOTE_PORT (défaut 7331).

use anyhow::Context;
use client_core::{Client, Transport};
use proto::ReqKind;
use std::path::PathBuf;

fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn transport() -> anyhow::Result<Transport> {
    let remote_port = match var("AGENTCONTROL_REMOTE_PORT") {
        Some(p) => p.parse().context("AGENTCONTROL_REMOTE_PORT")?,
        None => 7331,
    };
    if let Some(addr) = var("AGENTCONTROL_TCP") {
        return Ok(Transport::Tcp {
            addr,
            token: var("AGENTCONTROL_TOKEN"),
        });
    }
    if let Some(host) = var("AGENTCONTROL_SSH") {
        return Ok(Transport::Ssh {
            host,
            remote_port,
            args: var("AGENTCONTROL_SSH_ARGS")
                .map(|a| a.split_whitespace().map(String::from).collect())
                .unwrap_or_default(),
        });
    }
    if let Some(dest) = var("AGENTCONTROL_SSH_NATIVE") {
        let (user, addr) = dest.split_once('@').context("user@host:port attendu")?;
        let (host, port) = addr.rsplit_once(':').context("user@host:port attendu")?;
        return Ok(Transport::SshNative {
            host: host.into(),
            port: port.parse().context("port ssh")?,
            user: user.into(),
            remote_port,
            password: None,
            key_path: var("AGENTCONTROL_SSH_KEY").map(PathBuf::from),
            expected_hk: None,
            // Outil non interactif — pas de dialogue TOFU.
            accept_unknown_hostkey: true,
            compress: false,
        });
    }
    let p = var("AGENTCONTROL_SOCK").unwrap_or_else(|| {
        format!(
            "{}/.agentcontrol/daemon.sock",
            var("HOME").unwrap_or_default()
        )
    });
    Ok(Transport::Unix(PathBuf::from(p)))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let t = transport()?;
    let c = Client::connect(&t).await?;
    println!("status: {}", c.call(ReqKind::DaemonStatus).await?);
    println!("sessions: {}", c.call(ReqKind::ListSessions).await?);
    if let Some(sid) = std::env::args().nth(1) {
        println!(
            "info: {}",
            c.call(ReqKind::SessionInfo {
                session: sid.clone()
            })
            .await?
        );
        let v = c
            .call(ReqKind::Events {
                session: sid,
                before_seq: None,
                after_seq: None,
                limit: 3,
            })
            .await?;
        println!("last events: {}", serde_json::to_string_pretty(&v)?);
    }
    Ok(())
}
