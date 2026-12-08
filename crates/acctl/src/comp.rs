//! `acctl comp` (alias `components`) — composants managés du démon
//! (docs/components-integration.md §2.4) : ls / info / start / stop /
//! restart / logs / catalog / install / set / add / edit / rm. Miroir
//! terminal des RPC `Component*` pour agents, scripts et
//! l'orchestrateur lui-même.

use crate::Conn;
use anyhow::{bail, Context, Result};
use serde_json::Value;

/// Valeur d'un flag `--xxx` (None si absent) — même helper que pr.rs.
fn flag_val<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).map(String::as_str))
}

/// Toutes les occurrences d'un flag à paramètre (`--env K=V` répété).
fn flag_vals<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == name)
        .filter_map(|(i, _)| args.get(i + 1).map(String::as_str))
        .collect()
}

/// Réinjecte `choice_sets` de `component_info` (proto ≥ COMPONENTS)
/// dans la spec relue : un param `choice_set: "csN"` pioche
/// choices/choice_labels dans `choice_sets.csN` — sans ça l'upsert
/// renverrait des enums vides (le démon strippe `choice_set`, il ne
/// connaît pas les sets : purement RPC, #429).
/// Proto ≥ COMPONENTS_LITE : un set `{external, key, total}` est
/// résolu à la demande via `component_choices` (pages offset/limit,
/// #465) — sans ça l'upsert effacerait les enums externalisés.
async fn reinject_choice_sets(
    c: &mut Conn,
    name: &str,
    spec: &mut proto::ComponentSpec,
    info: &Value,
) -> Result<()> {
    let Some(sets) = info.get("choice_sets").and_then(Value::as_object) else {
        return Ok(());
    };
    let strs = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    for p in &mut spec.params_schema {
        let Some(id) = p.choice_set.take() else {
            continue;
        };
        let Some(set) = sets.get(&id) else {
            continue;
        };
        if set
            .get("external")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let key = set.get("key").and_then(Value::as_str).unwrap_or("");
            let (choices, labels) = fetch_choices(c, name, key).await?;
            p.choices = choices;
            p.choice_labels = labels;
        } else {
            p.choices = strs(&set["choices"]);
            p.choice_labels = strs(&set["choice_labels"]);
        }
    }
    Ok(())
}

/// Toutes les pages `component_choices` d'un param enum — accumulate
/// choices/choice_labels jusqu'à `next_offset: null`. Erreurs bornées
/// explicites : `truncated` (une entrée indivisible a été coupée —
/// réinjecter persisterait une valeur amputée) et dépassement du
/// plafond 100 pages (préfixe silencieux = spec tronquée, #465 revue).
async fn fetch_choices(c: &mut Conn, name: &str, key: &str) -> Result<(Vec<String>, Vec<String>)> {
    let mut choices = Vec::new();
    let mut labels = Vec::new();
    let mut offset = None;
    for _ in 0..100 {
        let v = c
            .call(proto::ReqKind::ComponentChoices {
                name: name.into(),
                key: key.into(),
                offset,
                limit: None,
            })
            .await?;
        anyhow::ensure!(
            v["truncated"].as_bool() != Some(true),
            "component_choices {name}/{key}: an entry exceeds the page \
             budget and was truncated — refusing to reinject a partial \
             choice set"
        );
        choices.extend(strs_of(&v["choices"]));
        labels.extend(strs_of(&v["choice_labels"]));
        offset = v["next_offset"].as_u64();
        if offset.is_none() {
            return Ok((choices, labels));
        }
    }
    anyhow::bail!(
        "component_choices {name}/{key}: more than 100 pages — refusing partial choice set"
    )
}

fn strs_of(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Uptime compacte : `-` sans process, sinon `42s`/`3m05s`/`2h10m`/`1d03h`.
fn fmt_uptime(secs: u64) -> String {
    match secs {
        0 => "-".into(),
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

/// Découpe `"<argv>"` en argv : espaces séparateurs, quotes
/// simples/doubles pour grouper (mini-shell — pas d'expansion $ ni
/// glob). `flag` = le nom du flag pour le message d'erreur.
fn split_argv(s: &str, flag: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    // `touched` : un arg a commencé (char ou quote ouverte) — permet
    // l'argument vide `''` et ignore les espaces de tête.
    let mut touched = false;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
                touched = true;
            }
            (None, c) if c.is_whitespace() => {
                if touched {
                    out.push(std::mem::take(&mut cur));
                    touched = false;
                }
            }
            (None, c) => {
                cur.push(c);
                touched = true;
            }
        }
    }
    anyhow::ensure!(quote.is_none(), "{flag}: unclosed quote");
    if touched {
        out.push(cur);
    }
    Ok(out)
}

/// `comp ls` — une ligne par composant : nom, kind, état, version
/// sondée, pid, uptime, restarts (+ `exit=N` sur échec), description
/// en queue — style `acctl list`. `source` distingue file
/// (components.toml) d'internal.
fn ls(items: &[Value]) {
    for it in items {
        let st = &it["status"];
        let state = st["state"].as_str().unwrap_or("?");
        let state = match st["last_exit"].as_i64().filter(|c| *c != 0) {
            Some(code) => format!("{state}(exit {code})"),
            None => state.to_string(),
        };
        // Version sondée de l'outil (process/external via version_argv,
        // tool via sa commande) — colonne dédiée tronquée à 20 c pour
        // préserver l'alignement (la valeur brute monte à 200 c).
        let ver = st["version"].as_str().unwrap_or("");
        let ver = if ver.chars().count() > 20 {
            format!("{}…", ver.chars().take(19).collect::<String>())
        } else {
            ver.to_string()
        };
        let pid = st["pid"]
            .as_u64()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into());
        let up = fmt_uptime(st["uptime_s"].as_u64().unwrap_or(0));
        let restarts = st["restarts"].as_u64().unwrap_or(0);
        let src = match it["source"].as_str() {
            Some("internal") => " [internal]",
            _ => "",
        };
        // Params requis manquants : la raison du blocage doit être
        // visible dans la ligne (« configuration requise : repo, … »).
        let missing = st["config_required"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        // Outil sous `min_version` : badge « mise à jour requise » —
        // actionnable (upgrade l'outil), pas une panne du composant.
        let outdated = if st["version_outdated"].as_bool().unwrap_or(false) {
            match st["version_min"].as_str() {
                Some(min) => format!(" — obsolete tool (≥ {min} required)"),
                None => " — obsolete tool".to_string(),
            }
        } else {
            String::new()
        };
        println!(
            "{:<22} {:<8} {:<16} {:<20} {:>7} {:>8} {:>4}  {}{}{}{}",
            it["name"].as_str().unwrap_or(""),
            it["kind"].as_str().unwrap_or("?"),
            state,
            ver,
            pid,
            up,
            restarts,
            it["description"].as_str().unwrap_or(""),
            src,
            if missing.is_empty() {
                String::new()
            } else {
                format!(" — required configuration: {missing}")
            },
            outdated,
        );
    }
}

/// `comp catalog` — nom, installed (version sondée), latest_version
/// upstream, description ; `repo` entre parenthèses quand présent.
fn catalog(entries: &[Value]) {
    for e in entries {
        let installed = if e["installed"].as_bool().unwrap_or(false) {
            e["version"]
                .as_str()
                .map(|v| format!("installed {v}"))
                .unwrap_or_else(|| "installed".into())
        } else {
            "—".into()
        };
        let latest = e["latest_version"].as_str().unwrap_or("—");
        println!(
            "{:<22} {:<28} {:<12} {}",
            e["name"].as_str().unwrap_or(""),
            installed,
            latest,
            e["description"].as_str().unwrap_or(""),
        );
        if let Some(repo) = e["repo"].as_str() {
            println!("{:>26} {}", "", repo);
        }
    }
}

/// Sonde `--hc` : `none` | `process` | `tcp:ADDR` | `http:URL` |
/// `cmd:"<argv>"` (argv quoté comme --cmd).
fn parse_healthcheck(s: &str) -> Result<proto::Healthcheck> {
    Ok(match s {
        "none" => proto::Healthcheck::None,
        "process" => proto::Healthcheck::Process,
        _ if s.starts_with("tcp:") => proto::Healthcheck::Tcp {
            addr: s["tcp:".len()..].to_string(),
        },
        _ if s.starts_with("http:") || s.starts_with("https:") => {
            proto::Healthcheck::Http { url: s.to_string() }
        }
        _ if s.starts_with("cmd:") => proto::Healthcheck::Command {
            argv: split_argv(&s["cmd:".len()..], "--hc cmd:")?,
        },
        _ => bail!("--hc none|process|tcp:ADDR|http:URL|cmd:\"<argv>\" (got: {s})"),
    })
}

/// `comp add` — construit la `ComponentSpec` depuis les flags.
fn spec_from_args(name: &str, args: &[String]) -> Result<proto::ComponentSpec> {
    let kind = match flag_val(args, "--kind").unwrap_or("process") {
        "process" => proto::ComponentKind::Process,
        "external" => proto::ComponentKind::External,
        "tool" => proto::ComponentKind::Tool,
        "internal" => bail!("--kind internal: reserved for code-declared components"),
        other => bail!("--kind process|external|tool (got: {other})"),
    };
    let command = match flag_val(args, "--cmd") {
        Some(s) => split_argv(s, "--cmd")?,
        None => Vec::new(),
    };
    if matches!(
        kind,
        proto::ComponentKind::Process | proto::ComponentKind::Tool
    ) && command.is_empty()
    {
        bail!(
            "--cmd \"<argv>\" required for kind={}",
            match kind {
                proto::ComponentKind::Process => "process",
                _ => "tool",
            }
        );
    }
    let healthcheck = match flag_val(args, "--hc") {
        Some(s) => parse_healthcheck(s)?,
        None => proto::Healthcheck::None,
    };
    // Mêmes gardes que check_usable/check_editable côté démon : une
    // sonde `process` exige un pid managé, et un `external` sans sonde
    // ne serait jamais sondé — inerte à vie.
    if matches!(healthcheck, proto::Healthcheck::Process) && kind != proto::ComponentKind::Process {
        bail!("--hc process requires kind=process (managed pid)");
    }
    if kind == proto::ComponentKind::External && matches!(healthcheck, proto::Healthcheck::None) {
        bail!(
            "kind=external without a probe would stay inert — pass \
               --hc tcp:ADDR|http:URL|cmd:\"<argv>\""
        );
    }
    let mut env = std::collections::HashMap::new();
    for kv in flag_vals(args, "--env") {
        let (k, v) = kv.split_once('=').context("--env K=V expected")?;
        anyhow::ensure!(!k.is_empty(), "--env K=V expected (empty key)");
        env.insert(k.to_string(), v.to_string());
    }
    let version_argv = match flag_val(args, "--vargv") {
        Some(s) if !s.trim().is_empty() => Some(split_argv(s, "--vargv")?),
        _ => None,
    };
    Ok(proto::ComponentSpec {
        name: name.to_string(),
        kind,
        command,
        version_argv,
        min_version: flag_val(args, "--vmin")
            .map(String::from)
            .filter(|s| !s.trim().is_empty()),
        env,
        cwd: flag_val(args, "--cwd").map(String::from),
        autostart: args.iter().any(|a| a == "--autostart"),
        restart: proto::RestartPolicy::OnFailure,
        restart_sec: 5,
        healthcheck,
        description: flag_val(args, "--desc").map(String::from),
        queries: std::collections::HashMap::new(),
        catalog: None,
        params_schema: Vec::new(),
        params: std::collections::HashMap::new(),
        render: None,
        view_dir: flag_val(args, "--view-dir").map(String::from),
    })
}

/// Argument positionnel `<name>` — un flag `--x` à cette place est une
/// erreur d'usage, pas un nom.
fn name_arg<'a>(args: &'a [String], usage: &'static str) -> Result<&'a str> {
    let n = args.get(2).context(usage)?;
    anyhow::ensure!(!n.starts_with("--"), "invalid component name: {n}");
    Ok(n)
}

/// `acctl comp [ls] [--json] | info <n> | start|stop|restart <n> |
/// logs <n> [--tail N] | catalog [--json] [--refresh] |
/// install <n> [--set K=V …] | set <n> <clé> <val> |
/// add <n> [--kind K] [--cmd "<argv>"] [--hc S] [--env K=V …]
/// [--cwd C] [--desc D] [--vargv "<argv>"] [--vmin V] [--view-dir D]
/// [--autostart] |
/// edit <n> [flags add + --no-autostart --restart P --rsec N] | rm <n>`.
///
/// Édition bornée : un composant adossé au catalogue (`catalog` dans
/// ComponentInfo) n'accepte que --desc/--autostart — la spec interne
/// est scellée côté démon (upsert_edit) ; ses params déclarés se
/// règlent via `comp set`. Un composant custom édite tous les champs.
pub(crate) async fn run(args: &[String], c: &mut Conn) -> Result<()> {
    // Un flag à valeur en dernière position est une erreur d'usage —
    // mieux qu'une absorption silencieuse.
    const VAL_FLAGS: [&str; 11] = [
        "--kind",
        "--cmd",
        "--hc",
        "--env",
        "--cwd",
        "--desc",
        "--tail",
        "--set",
        "--vargv",
        "--vmin",
        "--view-dir",
    ];
    if let Some(f) = args.last().filter(|a| VAL_FLAGS.contains(&a.as_str())) {
        bail!("{f} missing value");
    }
    let sub = args.get(1).map(String::as_str).unwrap_or("ls");
    match sub {
        "ls" | "--json" => {
            let v = c.call(proto::ReqKind::ListComponents).await?;
            if args.iter().any(|a| a == "--json") {
                println!("{v}");
            } else {
                ls(v.as_array().map(|a| a.as_slice()).unwrap_or(&[]));
            }
        }
        "info" => {
            let name = name_arg(args, "comp info <name>")?;
            let v = c
                .call(proto::ReqKind::ComponentInfo { name: name.into() })
                .await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        "start" | "stop" | "restart" => {
            let name = name_arg(args, "comp start|stop|restart <name>")?;
            let req = match sub {
                "start" => proto::ReqKind::ComponentStart { name: name.into() },
                "stop" => proto::ReqKind::ComponentStop { name: name.into() },
                _ => proto::ReqKind::ComponentRestart { name: name.into() },
            };
            let v = c.call(req).await?;
            println!(
                "{} → {}",
                v["name"].as_str().unwrap_or(name),
                v["state"].as_str().unwrap_or("?"),
            );
        }
        "logs" => {
            let name = name_arg(args, "comp logs <name> [--tail N]")?;
            let tail: Option<usize> = flag_val(args, "--tail")
                .map(|s| s.parse().context("--tail N invalid"))
                .transpose()?;
            let v = c
                .call(proto::ReqKind::ComponentLogs {
                    name: name.into(),
                    offset: None,
                    // --tail N borne par la page serveur : le cap max
                    // (256 Kio) couvre bien plus de lignes que le défaut.
                    limit: tail.map(|_| 256 * 1024),
                })
                .await?;
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD
                .decode(v["data"].as_str().unwrap_or(""))?;
            let text = String::from_utf8_lossy(&data);
            match tail {
                Some(n) => {
                    let lines: Vec<&str> = text.lines().collect();
                    let start = lines.len().saturating_sub(n);
                    for l in &lines[start..] {
                        println!("{l}");
                    }
                }
                None => print!("{text}"),
            }
            eprintln!(
                "(size={} offset={}{})",
                v["size"].as_u64().unwrap_or(0),
                v["offset"].as_u64().unwrap_or(0),
                if v["truncated"].as_bool().unwrap_or(false) {
                    " — truncated upstream"
                } else {
                    ""
                },
            );
        }
        "catalog" => {
            let refresh = args.iter().any(|a| a == "--refresh");
            let v = c
                .call(proto::ReqKind::ComponentCatalog {
                    refresh: refresh.then_some(true),
                })
                .await?;
            if args.iter().any(|a| a == "--json") {
                println!("{v}");
            } else {
                catalog(v.as_array().map(|a| a.as_slice()).unwrap_or(&[]));
            }
        }
        "install" => {
            let name = name_arg(args, "comp install <name> [--set K=V …]")?;
            let mut params = std::collections::HashMap::new();
            for kv in flag_vals(&args[3..], "--set") {
                let (k, v) = kv.split_once('=').context("--set K=V expected")?;
                anyhow::ensure!(!k.is_empty(), "--set K=V expected (empty key)");
                params.insert(k.to_string(), v.to_string());
            }
            let v = c
                .call(proto::ReqKind::ComponentInstall {
                    name: name.into(),
                    params: (!params.is_empty()).then_some(params),
                })
                .await?;
            println!(
                "{} — installed={} state={}",
                v["name"].as_str().unwrap_or(name),
                v["installed"].as_bool().unwrap_or(false),
                v["state"].as_str().unwrap_or("-"),
            );
            let missing = v["config_required"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if !missing.is_empty() {
                println!("required configuration: {missing}");
            }
            for n in v["notes"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                if let Some(t) = n.as_str() {
                    println!("note: {t}");
                }
            }
        }
        "set" => {
            let name = name_arg(args, "comp set <name> <key> <value>")?;
            let key = args.get(3).context("comp set <name> <key> <value>")?;
            anyhow::ensure!(!key.starts_with("--"), "invalid key: {key}");
            let value = args.get(4).context("comp set <name> <key> <value>")?;
            let v = c
                .call(proto::ReqKind::ComponentSetParams {
                    name: name.into(),
                    params: std::collections::HashMap::from([(key.clone(), value.clone())]),
                })
                .await?;
            let missing = v["config_required"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            println!(
                "{} — {}{}{}",
                v["name"].as_str().unwrap_or(name),
                if missing.is_empty() {
                    format!("state={}", v["state"].as_str().unwrap_or("?"))
                } else {
                    format!("required configuration: {missing}")
                },
                if v["rendered"].as_bool().unwrap_or(false) {
                    " — config rendue"
                } else {
                    ""
                },
                if v["restarted"].as_bool().unwrap_or(false) {
                    ", restarted"
                } else {
                    ""
                },
            );
        }
        "add" => {
            let name = name_arg(
                args,
                "comp add <name> [--kind K] [--cmd \"<argv>\"] [--hc S] \
                 [--env K=V …] [--cwd C] [--desc D] [--view-dir D] \
                 [--vargv \"<argv>\"] [--vmin V] [--autostart]",
            )?;
            let spec = spec_from_args(name, &args[3..])?;
            let v = c
                .call(proto::ReqKind::ComponentUpsert {
                    name: name.into(),
                    spec,
                })
                .await?;
            println!(
                "{} → {}",
                v["name"].as_str().unwrap_or(name),
                v["state"].as_str().unwrap_or("?"),
            );
        }
        "edit" => {
            let name = name_arg(
                args,
                "comp edit <name> [--desc D] [--autostart|--no-autostart] \
                 [--kind K] [--cmd \"<argv>\"] [--hc S] [--env K=V …] \
                 [--cwd C] [--restart always|on-failure|never] [--rsec N] \
                 [--vargv \"<argv>\"] [--vmin V] [--view-dir D]",
            )?;
            let f = &args[3..];
            const VAL: [&str; 11] = [
                "--desc",
                "--kind",
                "--cmd",
                "--hc",
                "--env",
                "--cwd",
                "--restart",
                "--rsec",
                "--vargv",
                "--vmin",
                "--view-dir",
            ];
            if let Some(x) = f.last().filter(|a| VAL.contains(&a.as_str())) {
                bail!("{x} missing value");
            }
            let info = c
                .call(proto::ReqKind::ComponentInfo { name: name.into() })
                .await?;
            // Fiche dégradée par la borne de frame (#465) : la spec
            // peut être tronquée — un round-trip upsert écrirait des
            // valeurs amputées dans components.toml. Refus explicite.
            anyhow::ensure!(
                info["bounded_degraded"].as_bool() != Some(true),
                "{name}: component_info was bounded by the frame cap — \
                 refusing edit on a degraded spec (use `comp set` for params)"
            );
            let mut spec: proto::ComponentSpec = serde_json::from_value(info["spec"].clone())
                .context("comp edit: unreadable spec in component_info")?;
            reinject_choice_sets(c, name, &mut spec, &info).await?;
            if info["catalog"].as_bool().unwrap_or(false) {
                // Composant catalogue : la spec interne est scellée —
                // même borne que le formulaire client (params via
                // `comp set`, internals = propriété de l'entrée). Le
                // démon refuserait aussi l'upsert ; erreur claire ici.
                const SEALED: [&str; 10] = [
                    "--kind",
                    "--cmd",
                    "--hc",
                    "--env",
                    "--cwd",
                    "--restart",
                    "--rsec",
                    "--vargv",
                    "--vmin",
                    "--view-dir",
                ];
                // Scan pairwise — un flag à valeur consomme le token
                // suivant : un `--env` *dans une valeur* (--desc
                // "--env") n'est pas un refus scellé.
                let mut i = 0;
                let mut bad: Vec<&str> = Vec::new();
                while i < f.len() {
                    if SEALED.contains(&f[i].as_str()) {
                        bad.push(&f[i]);
                    }
                    i += if VAL.contains(&f[i].as_str()) { 2 } else { 1 };
                }
                anyhow::ensure!(
                    bad.is_empty(),
                    "{name} is catalog-managed — sealed internal spec \
                     ({bad:?} refused); params via `comp set`"
                );
            } else {
                if let Some(k) = flag_val(f, "--kind") {
                    spec.kind = match k {
                        "process" => proto::ComponentKind::Process,
                        "external" => proto::ComponentKind::External,
                        "tool" => proto::ComponentKind::Tool,
                        other => bail!("--kind process|external|tool (got: {other})"),
                    };
                }
                if let Some(s) = flag_val(f, "--cmd") {
                    spec.command = split_argv(s, "--cmd")?;
                }
                if let Some(s) = flag_val(f, "--hc") {
                    spec.healthcheck = parse_healthcheck(s)?;
                }
                // --env présent = remplacement complet (même sémantique
                // que le champ env du formulaire).
                let envs = flag_vals(f, "--env");
                if !envs.is_empty() {
                    let mut env = std::collections::HashMap::new();
                    for kv in envs {
                        let (k, v) = kv.split_once('=').context("--env K=V expected")?;
                        anyhow::ensure!(!k.is_empty(), "--env K=V expected (empty key)");
                        env.insert(k.to_string(), v.to_string());
                    }
                    spec.env = env;
                }
                if let Some(v) = flag_val(f, "--cwd") {
                    spec.cwd = (!v.is_empty()).then(|| v.to_string());
                }
                if let Some(v) = flag_val(f, "--restart") {
                    spec.restart = match v {
                        "always" => proto::RestartPolicy::Always,
                        "on-failure" => proto::RestartPolicy::OnFailure,
                        "never" => proto::RestartPolicy::Never,
                        other => {
                            bail!("--restart always|on-failure|never (got: {other})")
                        }
                    };
                }
                if let Some(v) = flag_val(f, "--rsec") {
                    spec.restart_sec = v.parse().context("--rsec N invalid")?;
                }
                // Vide = retrait de la déclaration (même convention
                // que --cwd).
                if let Some(v) = flag_val(f, "--vargv") {
                    spec.version_argv = (!v.trim().is_empty())
                        .then(|| split_argv(v, "--vargv"))
                        .transpose()?;
                }
                if let Some(v) = flag_val(f, "--vmin") {
                    spec.min_version = (!v.trim().is_empty()).then(|| v.to_string());
                }
                // Vide = retrait de la déclaration (retombe sur la
                // convention components/<name>/web/ côté démon).
                if let Some(v) = flag_val(f, "--view-dir") {
                    spec.view_dir = (!v.trim().is_empty()).then(|| v.to_string());
                }
            }
            if let Some(v) = flag_val(f, "--desc") {
                spec.description = (!v.is_empty()).then(|| v.to_string());
            }
            let on = f.iter().any(|a| a == "--autostart");
            let off = f.iter().any(|a| a == "--no-autostart");
            anyhow::ensure!(!(on && off), "--autostart et --no-autostart sont exclusifs");
            if on {
                spec.autostart = true;
            }
            if off {
                spec.autostart = false;
            }
            let v = c
                .call(proto::ReqKind::ComponentUpsert {
                    name: name.into(),
                    spec,
                })
                .await?;
            println!(
                "{} → {}",
                v["name"].as_str().unwrap_or(name),
                v["state"].as_str().unwrap_or("?"),
            );
        }
        "rm" => {
            let name = name_arg(args, "comp rm <name>")?;
            c.call(proto::ReqKind::ComponentRemove { name: name.into() })
                .await?;
            println!("{name} removed");
        }
        other => bail!(
            "comp: unknown sub-command: {other} \
             (ls|info|start|stop|restart|logs|catalog|install|set|add|edit|rm)"
        ),
    }
    Ok(())
}
