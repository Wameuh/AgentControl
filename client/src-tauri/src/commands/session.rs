//! Passerelle générique : `call` traduit la méthode frontend en
//! ReqKind et l'envoie sur la connexion choisie — fusion multi-serveurs
//! pour list_sessions / daemon_status / pr_list.

use anyhow::Result;
use client_core::{Client, Level};
use proto::{pagination, ReqKind};
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{get_conn, resolve_conn_key, AppState};

/// Sessions par page `list_sessions_page` — borne le poids d'une
/// ligne NDJSON : une liste complète dépassait 150 ko sur les démons à
/// beaucoup de sessions et faisait expirer la sonde (item #245). Les
/// pages laissent les petits RPC s'intercaler entre les réponses.
const LIST_PAGE_SIZE: u32 = 25;
/// Garde-fou ~1000 sessions : au-delà on échoue (le prochain refresh
/// repagine) plutôt que rendre une liste tronquée pour complète.
const LIST_PAGE_MAX: u64 = 40;
/// Au-delà de ~1000 sessions connues, la map `known` du delta
/// approcherait le cap de frame en REQUÊTE — le delta est sauté et la
/// pagination (sans `known`) reste le chemin (#564).
const SESSIONS_DELTA_MAX_KNOWN: usize = 1000;

/// `list_sessions` paginé quand le démon connaît `list_sessions_page`,
/// sinon la réponse unique historique — la capacité est mémorisée par
/// clé de connexion (`AppState::list_page`) : un vieux démon répond
/// `parse: unknown variant` une seule fois puis on reste sur
/// ListSessions. Retourne le tableau JSON, comme `ListSessions`.
///
/// Avec un cache `sessions_cache` non vide et la capacité
/// `list_sessions_delta` (#564), le refresh passe par le delta : le
/// client n'envoie que les `rev` connues et le démon ne sert que les
/// entrées ajoutées/modifiées/supprimées — ~50 octets à état inchangé
/// au lieu de re-télécharger la liste à chaque tick sidebar. Repli
/// transparent sur la pagination (capacité mémorisée, inconnu → essai
/// unique puis `false`).
async fn list_sessions_all(app: &AppHandle, k: &str, c: &Arc<Client>) -> Result<Value> {
    let st = app.state::<AppState>();
    let supported = st
        .list_page
        .lock()
        .await
        .get(k)
        .copied()
        .unwrap_or(true);
    if !supported {
        return legacy_list(c, ReqKind::ListSessions).await;
    }
    // Delta : seulement avec un cache peuplé (le 1er fetch reste la
    // pagination) et sous le plafond `known` — la map de révisions
    // voyage dans la REQUÊTE, elle aussi bornée par le cap de frame.
    let delta_ok = st
        .sessions_delta
        .lock()
        .await
        .get(k)
        .copied()
        .unwrap_or(true);
    let cached = st.sessions_cache.lock().await.get(k).cloned();
    if delta_ok
        && cached.as_ref().is_some_and(|v| {
            !v.is_empty() && v.len() <= SESSIONS_DELTA_MAX_KNOWN
        })
    {
        match sessions_delta_all(app, k, c, cached.unwrap()).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let msg = format!("{e:#}");
                // « variante inconnue » exacte → vieux démon : le
                // `false` mémorisé évite de repayer l'aller-retour à
                // chaque refresh, la pagination prend le relais.
                if pagination::unsupported(&msg, "list_sessions_delta") {
                    st.sessions_delta
                        .lock()
                        .await
                        .insert(k.to_string(), false);
                } else if !msg.contains("round limit") {
                    return Err(e);
                }
                // « round limit » : diff pathologique qui ne converge
                // pas — la pagination remplit le cache et le prochain
                // refresh retentera un delta avec des rev fraîches
                // (#564 revue). Le cache n'a pas été touché (merge sur
                // copie de travail), la pagination le remplace.
            }
        }
    }
    let mut all: Vec<Value> = Vec::new();
    let mut offset = 0u64;
    for i in 0..LIST_PAGE_MAX {
        match c
            .call(ReqKind::ListSessionsPage {
                limit: Some(LIST_PAGE_SIZE),
                offset: Some(offset),
            })
            .await
        {
            Ok(v) => {
                app.state::<AppState>()
                    .list_page
                    .lock()
                    .await
                    .insert(k.to_string(), true);
                let (items, next) =
                    pagination::page(&v, "sessions", "list_sessions_page", offset)
                        .map_err(anyhow::Error::msg)?;
                all.extend_from_slice(items);
                match next {
                    Some(n) => offset = n,
                    // Liste complète validée : elle devient le cache du
                    // delta (#564) — les entrées portent leur `rev`.
                    None => {
                        st.sessions_cache
                            .lock()
                            .await
                            .insert(k.to_string(), all.clone());
                        return Ok(json!(all));
                    }
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                // Repli uniquement sur « variante inconnue » de la
                // page demandée, en 1re page seulement (#421 : un
                // « response too large » ou une citation du nom dans
                // les variantes attendues ne doit PAS replier).
                if i == 0 && pagination::unsupported(&msg, "list_sessions_page") {
                    app.state::<AppState>()
                        .list_page
                        .lock()
                        .await
                        .insert(k.to_string(), false);
                    return legacy_list(c, ReqKind::ListSessions).await;
                }
                return Err(e);
            }
        }
    }
    anyhow::bail!("list_sessions_page: page limit exceeded")
}

/// `list_sessions` via `list_sessions_delta` (#564) : `cached` =
/// dernière liste complète (lignes avec `rev`) ; chaque round envoie
/// `known` = id → rev du cache de travail et applique le diff
/// (`apply_sessions_delta`). `more: true` → le démon a tronqué
/// le diff à sa borne octets : les `rev` fraîchement reçues font
/// sortir les entrées servies du diff suivant — convergence garantie
/// (le démon sert au moins une entrée par round). Le cache n'est
/// remplacé qu'au `more: false` validé : un delta interrompu ne doit
/// jamais éroder la dernière liste connue bonne. Tri final identique
/// au démon (created_at décroissant, id croissant).
async fn sessions_delta_all(
    app: &AppHandle,
    k: &str,
    c: &Arc<Client>,
    cached: Vec<Value>,
) -> Result<Value> {
    let mut by_id = sessions_by_id(cached);
    for _ in 0..LIST_PAGE_MAX {
        let known: std::collections::HashMap<String, String> = by_id
            .iter()
            .filter_map(|(id, v)| {
                v.get("rev")
                    .and_then(Value::as_str)
                    .map(|r| (id.clone(), r.to_string()))
            })
            .collect();
        let v = c.call(ReqKind::ListSessionsDelta { known }).await?;
        if !apply_sessions_delta(&mut by_id, &v)? {
            let rows = sorted_session_rows(by_id, v.get("total"))?;
            app.state::<AppState>()
                .sessions_cache
                .lock()
                .await
                .insert(k.to_string(), rows.clone());
            return Ok(json!(rows));
        }
    }
    anyhow::bail!("list_sessions_delta: round limit exceeded")
}

/// Cache de travail du delta : id → ligne (les lignes sans `id`
/// exploitable sont ignorées — elles ne peuvent pas être suivies).
fn sessions_by_id(rows: Vec<Value>) -> std::collections::HashMap<String, Value> {
    let mut by_id = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), row);
        }
    }
    by_id
}

/// Applique une réponse `list_sessions_delta` au cache de travail —
/// formes validées avant application (`sessions` = lignes objets,
/// `removed` = ids, `more` booléen) : une réponse malformée est une
/// erreur, jamais un merge partiel. Retourne `more` (faut-il un
/// round suivant). Même contrat que `applySessionsDelta` du client
/// web (src/core/sessions-delta.ts).
fn apply_sessions_delta(
    by_id: &mut std::collections::HashMap<String, Value>,
    v: &Value,
) -> Result<bool> {
    let items = v
        .get("sessions")
        .and_then(Value::as_array)
        .filter(|a| a.iter().all(Value::is_object))
        .ok_or_else(|| anyhow::anyhow!("list_sessions_delta: malformed sessions"))?;
    let removed = v
        .get("removed")
        .and_then(Value::as_array)
        .filter(|a| a.iter().all(Value::is_string))
        .ok_or_else(|| anyhow::anyhow!("list_sessions_delta: malformed removed"))?;
    let more = v
        .get("more")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("list_sessions_delta: missing more"))?;
    for id in removed {
        if let Some(id) = id.as_str() {
            by_id.remove(id);
        }
    }
    for s in items {
        if let Some(id) = s.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), s.clone());
        }
    }
    Ok(more)
}

/// Liste triée (created_at décroissant, id croissant — même ordre que
/// le démon) prête à servir ; `total` du démon vérifié quand présent :
/// un écart signale un protocole incohérent, jamais une liste
/// tronquée rendue pour complète.
fn sorted_session_rows(
    by_id: std::collections::HashMap<String, Value>,
    total: Option<&Value>,
) -> Result<Vec<Value>> {
    let mut rows: Vec<Value> = by_id.into_values().collect();
    rows.sort_by(|a, b| {
        let ca = a.get("created_at").and_then(Value::as_str).unwrap_or("");
        let cb = b.get("created_at").and_then(Value::as_str).unwrap_or("");
        cb.cmp(ca).then_with(|| {
            let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
            ia.cmp(ib)
        })
    });
    if let Some(t) = total.and_then(Value::as_u64) {
        if rows.len() as u64 != t {
            anyhow::bail!("list_sessions_delta: total mismatch");
        }
    }
    Ok(rows)
}

/// PRs par page `pr_list_page` — borne le poids d'une ligne NDJSON :
/// le registre complet dépassait 1,9 Mo sur les grosses instances et
/// chaque timeout 8 s relançait une réponse géante (retry storm →
/// mort silencieuse du client, item #367). `if_version` + cache
/// `pr_cache` : tant que le registre et les reviews natives n'ont pas
/// bougé, le poll badge 60 s ne transfère que ~100 octets.
const PR_PAGE_SIZE: u32 = 50;
/// Garde-fou ~2000 entrées (les pages sont aussi bornées en octets
/// côté démon) : au-delà on échoue plutôt que rendre une liste
/// tronquée pour complète.
const PR_PAGE_MAX: u64 = 40;

/// `pr_list` paginé via `pr_list_page` quand le démon la connaît,
/// sinon la réponse unique historique — même contrat de repli que
/// `list_sessions_all` (capacité mémorisée par clé de connexion).
/// Retourne le tableau JSON, comme `PrList`.
async fn pr_list_all(
    app: &AppHandle,
    k: &str,
    c: &Arc<Client>,
    session: Option<&str>,
) -> Result<Value> {
    let cache_key = format!("{k}\u{0}{}", session.unwrap_or(""));
    let supported = app
        .state::<AppState>()
        .pr_page
        .lock()
        .await
        .get(k)
        .copied()
        .unwrap_or(true);
    if !supported {
        return legacy_list(
            c,
            ReqKind::PrList {
                session: session.map(String::from),
            },
        )
        .await;
    }
    // Cache versionné : la première page porte `if_version` —
    // `unchanged` rend le tableau mémorisé sans transfert.
    let cached = app
        .state::<AppState>()
        .pr_cache
        .lock()
        .await
        .get(&cache_key)
        .cloned();
    let mut all: Vec<Value> = Vec::new();
    let mut offset = 0u64;
    // Version de la 1re page — le registre peut muter en cours de
    // pagination : une page suivante avec une version différente
    // signale un tableau incohérent → on repagine une fois, une
    // seconde divergence est une erreur (jamais de résultat mêlé).
    let mut version: Option<String> = None;
    let mut restarted = false;
    for i in 0..PR_PAGE_MAX {
        match c
            .call(ReqKind::PrListPage {
                session: session.map(String::from),
                limit: Some(PR_PAGE_SIZE),
                offset: Some(offset),
                if_version: (offset == 0)
                    .then(|| cached.as_ref().map(|(v, _)| v.clone()))
                    .flatten(),
            })
            .await
        {
            Ok(v) => {
                app.state::<AppState>()
                    .pr_page
                    .lock()
                    .await
                    .insert(k.to_string(), true);
                if v.get("unchanged").and_then(Value::as_bool) == Some(true) {
                    // `unchanged` n'a de sens qu'en 1re page avec
                    // `if_version` : le tableau mémorisé le remplace
                    // si la version déclarée correspond au cache.
                    if let Some((ver, arr)) = &cached {
                        if offset == 0
                            && v.get("version").and_then(Value::as_str) == Some(ver.as_str())
                        {
                            return Ok(arr.clone());
                        }
                    }
                    anyhow::bail!("pr_list_page: unexpected unchanged");
                }
                // Page validée AVANT le test de version : une page
                // malformée est une erreur, pas un motif de
                // re-pagination.
                let (items, next) =
                    pagination::page(&v, "prs", "pr_list_page", offset)
                        .map_err(anyhow::Error::msg)?;
                let pv = v.get("version").and_then(Value::as_str).map(String::from);
                if let (Some(f), Some(p)) = (&version, &pv) {
                    if f != p {
                        if restarted {
                            anyhow::bail!(
                                "pr_list_page: registry version changed during pagination"
                            );
                        }
                        restarted = true;
                        offset = 0;
                        all.clear();
                        version = None;
                        continue;
                    }
                }
                if version.is_none() {
                    version = pv;
                }
                all.extend_from_slice(items);
                match next {
                    Some(n) => offset = n,
                    None => {
                        if let Some(ver) = version {
                            app.state::<AppState>()
                                .pr_cache
                                .lock()
                                .await
                                .insert(cache_key, (ver, json!(all.clone())));
                        }
                        return Ok(json!(all));
                    }
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                // Même contrat de repli que list_sessions_all : variante
                // inconnue exacte, 1re page seulement.
                if i == 0 && pagination::unsupported(&msg, "pr_list_page") {
                    app.state::<AppState>()
                        .pr_page
                        .lock()
                        .await
                        .insert(k.to_string(), false);
                    return legacy_list(
                        c,
                        ReqKind::PrList {
                            session: session.map(String::from),
                        },
                    )
                    .await;
                }
                return Err(e);
            }
        }
    }
    anyhow::bail!("pr_list_page: page limit exceeded")
}

/// Variante unitaire `list_sessions`/`pr_list` (vieux démon sans la
/// page) : la réponse doit être un tableau de lignes objets — validé
/// par le contrat partagé avant retour.
async fn legacy_list(c: &Client, req: ReqKind) -> Result<Value> {
    let method = req.kind_name();
    let v = c.call(req).await?;
    pagination::rows(&v, method).map_err(anyhow::Error::msg)?;
    Ok(v)
}

/// Compteurs transport exposés sous `_ac_transport` dans les sondes et
/// les marqueurs `conn_error` — le frontend les recopie dans client.log
/// pour reconstruire la chronologie sans deviner depuis les timeouts.
pub(crate) fn ac_transport_json(st: &client_core::ClientStats) -> Value {
    json!({
        "age_ms": st.age_ms,
        "rx_lines": st.rx_lines,
        "tx_lines": st.tx_lines,
        "rx_bytes": st.rx_bytes,
        "tx_bytes": st.tx_bytes,
        "pending": st.pending,
        "abandoned": st.abandoned,
        "dead": st.dead,
        "silent_ms": st.silent_ms,
        "tx_age_ms": st.tx_age_ms,
        "rx_partial": st.rx_partial,
        "late": st.late,
        "responses": st.responses,
        "replay_pending": st.replay_pending,
    })
}

#[tauri::command]
pub(crate) async fn call(app: AppHandle, state: State<'_, AppState>, method: String, params: Value) -> Result<Value, String> {
    // Connexion cible : params.conn explicite, sinon connexion par défaut.
    let conn = params.get("conn").and_then(Value::as_str).map(String::from);
    // list_sessions / daemon_status / pr_list / pr_sync : fusion
    // multi-serveurs — en parallèle avec timeout par conn (une conn morte
    // en blackhole ne doit pas bloquer la réponse des autres).
    if method == "list_sessions" || method == "daemon_status" || method == "pr_list" || method == "pr_sync" {
        // daemon_status / pr_sync : objet par conn ; list_* : tableaux
        // concaténés avec `conn` injectée par entrée.
        let merged = method == "daemon_status" || method == "pr_sync";
        if merged {
            if let Some(k) = conn {
                let c = get_conn(&state, Some(&k)).await?;
                let req = req_from(&method, params)?;
                return c.call(req).await.map_err(|e| format!("{e:#}"));
            }
        }
        let pairs: Vec<(String, Arc<Client>)> = {
            let map = state.conns.lock().await;
            map.iter().map(|(k, c)| (k.clone(), c.client.clone())).collect()
        };
        let n_conns = pairs.len();
        let req = if method == "pr_list" {
            ReqKind::PrList { session: None }
        } else if method == "pr_sync" {
            ReqKind::PrSync {}
        } else if merged {
            ReqKind::DaemonStatus
        } else {
            ReqKind::ListSessions
        };
        // pr_sync fait une collecte forge potentiellement longue (REST
        // séquentiel à 8 s par entrée injoignable + appels gh) : timeout
        // large comme le chemin web (CALL_TIMEOUT 60 s). Au-delà, le run
        // démon se termine quand même en tâche de fond et le registre
        // mis à jour est relu au refresh suivant.
        // Timeout par conn : 8 s pour les sondes (SILENT_KILL_MS côté
        // frontend = la fenêtre de « trafic récent » qui excuse un
        // timeout — pas le même réglage, à ne pas aligner aveuglément).
        // list_sessions / pr_list paginés = N allers-retours séquentiels :
        // 20 s — ce n'est pas une sonde de vie (daemon_status la joue),
        // un timeout allongé n'aggrave pas la détection des vraies morts.
        let secs = if method == "pr_sync" {
            60
        } else if method == "list_sessions" || method == "pr_list" {
            20
        } else {
            8
        };
        let is_list_sessions = method == "list_sessions";
        let is_pr_list = method == "pr_list";
        let mut set = tokio::task::JoinSet::new();
        for (k, c) in pairs {
            let req = req.clone();
            let app = app.clone();
            set.spawn(async move {
                let t0 = std::time::Instant::now();
                // list_sessions / pr_list passent par les variantes
                // paginées (filtrent les grosses lignes NDJSON) —
                // même timeout global.
                let callfut = async {
                    if is_list_sessions {
                        list_sessions_all(&app, &k, &c).await
                    } else if is_pr_list {
                        pr_list_all(&app, &k, &c, None).await
                    } else {
                        c.call(req).await
                    }
                };
                let r = tokio::time::timeout(std::time::Duration::from_secs(secs), callfut).await;
                // silent_ms lu au retour : du trafic entrant récent prouve
                // le transport vivant même quand la requête a expiré.
                let silent = c.silent_ms();
                // Stats transport au moment de la réponse/échec : le
                // watchdog distingue socket morte, socket vivante sans
                // réponse et RPC fantômes sans relire client.log.
                let st = c.stats().await;
                // kind discrimine l'expiration (lenteur/blackhole, excusable
                // si le transport vit) de l'erreur de transport (mort
                // proche, strike direct) — consommé par le watchdog.
                let kind = if r.is_err() { "timeout" } else { "error" };
                (k, c, r.map_err(|_| anyhow::anyhow!("timeout")).and_then(|x| x),
                    t0.elapsed().as_millis() as u64, silent, kind, st)
            });
        }
        let mut all = Vec::new();
        let mut out = json!({});
        let mut n_ok = 0u64;
        while let Some(res) = set.join_next().await {
            let Ok((k, c, r, rtt, silent, kind, st)) = res else { continue };
            // Client remplacé pendant l'appel (reconnect) : le résultat
            // appartient à l'ancienne gen — le publier marquait la
            // nouvelle conn down (sonde ko / conn_error → markDead) alors
            // que le tunnel frais venait de réussir.
            let gen = {
                let map = state.conns.lock().await;
                match map.get(&k) {
                    Some(x) if Arc::ptr_eq(&x.client, &c) => x.gen,
                    _ => {
                        client_core::log(Level::Info,
                            format!("{method} {k}: résultat périmé (client remplacé) — ignoré"));
                        continue;
                    }
                }
            };
            match r {
                Ok(mut v) if merged => {
                    n_ok += 1;
                    // Réponse lente mais arrivée — mesure de la latence
                    // sous charge : warn au-delà de la moitié du timeout
                    // de la méthode (4 s sonde / 30 s pr_sync).
                    if rtt > secs * 500 {
                        client_core::log(Level::Warn,
                            format!("{method} {k}: réponse lente {rtt} ms"));
                    }
                    // `_ac_gen` sur les succès daemon_status : le watchdog
                    // resynchronise `gens` UI si un noteGen concurrent
                    // avait régressé (connect dialogue vs retry).
                    if method == "daemon_status" {
                        if let Some(o) = v.as_object_mut() {
                            o.insert("_ac_gen".into(), json!(gen));
                        }
                    }
                    out[k] = v;
                }
                Ok(mut v) => {
                    if let Some(arr) = v.as_array_mut() {
                        for m in arr.iter_mut() {
                            m["conn"] = json!(k);
                        }
                        all.append(arr);
                    }
                }
                Err(e) if merged => {
                    // Télémétrie par échec — sinon les strikes client sont
                    // déclenchés à l'aveugle (timeout lenteur vs mort réelle
                    // indistinguables sans silent_ms).
                    client_core::log(Level::Warn,
                        format!("{method} {k}: {e:#} (rtt {rtt} ms, silent {silent} ms)"));
                    out[k] = json!({"error": format!("{e:#}"), "kind": kind,
                        "rtt_ms": rtt, "silent_ms": silent, "gen": gen,
                        "_ac_transport": ac_transport_json(&st)});
                }
                // Le frontend filtre ce marqueur → conn marquée down et
                // sessions servies depuis le cache au lieu de disparaître.
                // `gen` : l'UI ignore un conn_error d'une gen antérieure
                // (filet si un chemin contourne le filtre ptr_eq).
                Err(e) => {
                    client_core::log(Level::Warn, format!("{method} {k}: {e:#}"));
                    all.push(json!({"conn": k, "conn_error": true, "gen": gen,
                        "_ac_transport": ac_transport_json(&st)}));
                }
            }
        }
        if !merged {
            return Ok(json!(all));
        }
        // Compteurs propres à daemon_status — pr_sync renvoie juste la
        // map {conn: réponse|{error}}.
        if method == "daemon_status" {
            out["servers"] = json!(n_conns);
            out["sessions"] = json!(n_ok);
        }
        return Ok(out);
    }
    let c = get_conn(&state, conn.as_deref()).await?;
    // term_open : la pompe de flux PTY s'abonne aux pushes AVANT l'appel —
    // le démon peut émettre les premiers octets du shell immédiatement.
    let term_rx = (method == "term_open").then(|| c.pushes.subscribe());
    // session_info : le `session` demandé sert à la fusion
    // session_catalogs après réponse (#421) — params est consommé
    // par req_from, on le relève avant.
    let sess_param =
        params.get("session").and_then(Value::as_str).map(String::from);
    let req = req_from(&method, params)?;
    let v = c.call(req).await.map_err(|e| format!("{e:#}"))?;
    if let (Some(mut rx), Some(tid)) = (
        term_rx,
        v.get("term").and_then(Value::as_str).map(String::from),
    ) {
        // Relais term_id → events Tauri `term-data` / `term-exit`. Vit
        // indépendamment du pump subscribe (rechargements de session).
        // dead → sortie : sans lui la tâche retenait un Arc<Client> à
        // vie — conn fermée/remplacée fuyait le transport ssh.
        // Clone avant le spawn : `c` reste empruntable pour la fusion
        // session_catalogs plus bas (#421) — `app` aussi, la fusion
        // catalogues versionnée en a besoin (#551).
        let dead_tx = c.dead.clone();
        let app_emit = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut dead = dead_tx;
            loop {
                let v = match tokio::select! {
                    v = rx.recv() => v,
                    _ = dead.wait_for(|d| *d) => break,
                } {
                    Ok(v) => v,
                    // Trou de broadcast (bursts) : le flux PTY a sauté —
                    // tracer le gap dans le terminal plutôt que rien.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        use base64::Engine;
                        json!({"push":"term_data","term":tid,
                               "data": base64::engine::general_purpose::STANDARD
                                   .encode("\r\n\x1b[31m[data lost]\x1b[0m\r\n")})
                    }
                    Err(_) => break,
                };
                if v.get("term").and_then(Value::as_str) != Some(tid.as_str()) {
                    continue;
                }
                let ev = match v.get("push").and_then(Value::as_str) {
                    Some("term_data") => "term-data",
                    Some("term_exit") => "term-exit",
                    _ => continue,
                };
                if app_emit.emit(ev, &v).is_err() || ev == "term-exit" {
                    break;
                }
            }
        });
    }
    // session_info proto≥2 : meta élidé de ses catalogues (#421) —
    // session_catalogs les fusionne avant retour, transparent pour
    // tous les appelants (sélecteurs modèle/mode, slash-commands).
    // Sans marqueur (vieux démon) ou en échec : meta inchangée.
    if method == "session_info" {
        // Clé de conn résolue pour le cache catalogues (#551) —
        // get_conn a déjà réussi, la résolution ne peut qu'aboutir.
        let ck = resolve_conn_key(state.inner(), conn.as_deref())
            .await
            .unwrap_or_default();
        return merge_session_catalogs(&app, &c, &ck, sess_param, v).await;
    }
    Ok(v)
}

/// Clés catalogue fusionnées dans `meta` — miroir de `CATALOG_KEYS`
/// côté démon.
const CATALOG_KEYS: [&str; 4] = [
    "available_commands",
    "config_options",
    "available_models",
    "advisor_models",
];

/// Fusionne la réponse `session_catalogs` dans `meta` d'une réponse
/// `session_info` marquée `catalogs_split` (#421). `sess_param` = le
/// `session` demandé (la réponse ne le répète pas de façon fiable).
/// Cache versionné `catalogs_cache` (#551) : `if_version` → `unchanged`
/// réutilise les catalogues mémorisés sans transfert (~39 Ko
/// évités/réouverture) ; purgé au (re)connect comme `pr_cache`.
async fn merge_session_catalogs(
    app: &AppHandle,
    c: &Arc<Client>,
    conn_key: &str,
    session: Option<String>,
    mut v: Value,
) -> Result<Value, String> {
    if v.get("catalogs_split").and_then(Value::as_bool) != Some(true) {
        return Ok(v);
    }
    let Some(session) = session else { return Ok(v) };
    let cache_key = format!("{conn_key}\u{0}{session}");
    let cached = app
        .state::<AppState>()
        .catalogs_cache
        .lock()
        .await
        .get(&cache_key)
        .cloned();
    let cat = c
        .call(ReqKind::SessionCatalogs {
            session,
            if_version: cached.as_ref().map(|(ver, _)| ver.clone()),
        })
        .await
        .unwrap_or(Value::Null);
    // `unchanged` : réutiliser le catalogue mémorisé. Corps complet :
    // mettre le cache à jour quand le démon sert une `version` (vieux
    // démons : pas de version → pas de cache, corps simplement fusionné).
    let unchanged = cat.get("unchanged").and_then(Value::as_bool) == Some(true);
    // #554 : hit seulement si le catalogue mémorisé est réellement
    // réutilisé — `unchanged` sans entrée cache = miss (miroir wsclient).
    let cache_hit = unchanged && cached.is_some();
    let cat = if unchanged {
        cached.map(|(_, cat)| cat)
    } else {
        match cat.get("version").and_then(Value::as_str).map(String::from) {
            Some(ver) => {
                let stored = cat.clone();
                app.state::<AppState>()
                    .catalogs_cache
                    .lock()
                    .await
                    .insert(cache_key, (ver, stored.clone()));
                Some(stored)
            }
            // Vieux démon sans `version` : oublier l'entrée — inutile
            // de renvoyer `if_version` à chaque ouverture.
            None => {
                app.state::<AppState>()
                    .catalogs_cache
                    .lock()
                    .await
                    .remove(&cache_key);
                Some(cat)
            }
        }
    };
    // Verdict du cache pour la télémétrie client (#554) — même champ
    // `catalogs_cache` que la fusion wsclient, métrique seule.
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "catalogs_cache".into(),
            serde_json::json!(if cache_hit { "hit" } else { "miss" }),
        );
    }
    if let (Some(meta), Some(cat)) = (
        v.get_mut("meta").and_then(Value::as_object_mut),
        cat.as_ref().and_then(Value::as_object),
    ) {
        for k in CATALOG_KEYS {
            if let Some(val) = cat.get(k) {
                meta.insert(k.into(), val.clone());
            }
        }
    }
    Ok(v)
}

fn req_from(method: &str, p: Value) -> Result<ReqKind, String> {
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let so = |k: &str| p.get(k).and_then(Value::as_str).map(String::from);
    Ok(match method {
        "daemon_status" => ReqKind::DaemonStatus,
        "daemon_log_tail" => ReqKind::DaemonLogTail {
            file: so("file"),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
            limit: p.get("limit").and_then(Value::as_u64),
        },
        "update_daemon" => ReqKind::UpdateDaemon { version: s("version") },
        // Rollback vers un binaire mis en cache par les updates du
        // démon (#422) — `version` absent = la plus récente version
        // cachée inférieure à la courante.
        "rollback_daemon" => ReqKind::RollbackDaemon { version: so("version") },
        // Restart à la demande (#432) — débloque l'état
        // pending_restart sans nouvelle update ; un vieux démon
        // répond « unknown variant » → l'UI affiche la marche manuelle.
        "restart_daemon" => ReqKind::RestartDaemon,
        "list_agents" => ReqKind::ListAgents,
        // Capacités détaillées d'un profil (#505) — complète la liste
        // allégée proto ≥ AGENT_CAPS (caps hors list_agents).
        "agent_caps" => ReqKind::AgentCaps { agent: s("agent") },
        "model_costs" => ReqKind::ModelCosts {
            agent: s("agent"),
            offset: p.get("offset").and_then(Value::as_u64),
            limit: p
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok()),
        },
        "refresh_agent_caps" => ReqKind::RefreshAgentCaps { agent: s("agent") },
        // Provisioning adaptateur ACP côté démon (agents_auto registry,
        // #277) — bouton « installer » du dialogue nouvelle session.
        "install_agent_adapter" => ReqKind::InstallAgentAdapter { agent: s("agent") },
        "model_catalog" => ReqKind::ModelCatalog {
            agent: s("agent"),
            offset: p.get("offset").and_then(Value::as_u64),
            limit: p
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok()),
        },
        // Auth guidée des agents (item #402) : flux de login piloté
        // par le démon — la saisie (code/clé) part en params.input,
        // jamais journalisée côté client non plus (le champ password
        // n'est pas tracé : seul method+agent le sont via TRACE_METHODS
        // — auth_agent_input n'y figure pas volontairement).
        "auth_agent_status" => ReqKind::AuthAgentStatus { agent: s("agent") },
        "auth_agent_login" => ReqKind::AuthAgentLogin {
            agent: s("agent"),
            method: so("method"),
        },
        "auth_agent_input" => ReqKind::AuthAgentInput {
            auth: s("auth"),
            input: s("input"),
        },
        "auth_agent_get" => ReqKind::AuthAgentGet { auth: s("auth") },
        "auth_agent_cancel" => ReqKind::AuthAgentCancel { auth: s("auth") },
        "list_sessions" => ReqKind::ListSessions,
        "session_info" => ReqKind::SessionInfo { session: s("session") },
        "session_catalogs" => ReqKind::SessionCatalogs {
            session: s("session"),
            if_version: so("if_version"),
        },
        "new_session" => ReqKind::NewSession {
            agent: s("agent"),
            cwd: s("cwd"),
            title: so("title"),
            model: so("model"),
            mode: so("mode"),
            prompt: so("prompt"),
            origin: so("origin"),
            group: so("group"),
        },
        "resume_session" => ReqKind::ResumeSession {
            session: s("session"),
            native_id: so("native_id"),
            fresh: p.get("fresh").and_then(Value::as_bool).unwrap_or(false),
        },
        "list_native_sessions" => ReqKind::ListNativeSessions { session: s("session") },
        "attach_session" => ReqKind::AttachSession {
            agent: s("agent"),
            cwd: s("cwd"),
            native_id: s("native_id"),
            title: so("title"),
        },
        "send" => ReqKind::Send {
            session: s("session"),
            text: s("text"),
            force: p.get("force").and_then(Value::as_bool).unwrap_or(false),
            steer: p.get("steer").and_then(Value::as_bool).unwrap_or(false),
        },
        "delete_session" => ReqKind::DeleteSession { session: s("session") },
        "rename_session" => ReqKind::RenameSession { session: s("session"), title: s("title") },
        "set_session_group" => ReqKind::SetSessionGroup { session: s("session"), group: so("group") },
        "set_session_parent" => ReqKind::SetSessionParent { session: s("session"), parent: so("parent") },
        "events" => ReqKind::Events {
            session: s("session"),
            before_seq: p.get("before_seq").and_then(Value::as_u64),
            after_seq: p.get("after_seq").and_then(Value::as_u64),
            limit: p.get("limit").and_then(Value::as_u64).unwrap_or(200) as u32,
        },
        "search_events" => ReqKind::SearchEvents {
            session: s("session"),
            query: s("query"),
            before_seq: p.get("before_seq").and_then(Value::as_u64),
            limit: p.get("limit").and_then(Value::as_u64).unwrap_or(30) as u32,
        },
        "first_post" => ReqKind::FirstPost { session: s("session") },
        // Épinglés — gate capability daemon_status.pinned côté frontend.
        "pin_message" => ReqKind::PinMessage {
            session: s("session"),
            seq: p.get("seq").and_then(Value::as_u64).unwrap_or(0),
        },
        "unpin_message" => ReqKind::UnpinMessage {
            session: s("session"),
            seq: p.get("seq").and_then(Value::as_u64).unwrap_or(0),
        },
        "list_pinned" => ReqKind::ListPinned { session: s("session") },
        "cancel" => ReqKind::Cancel { session: s("session") },
        "set_mode" => ReqKind::SetMode { session: s("session"), mode: s("mode") },
        "set_model" => ReqKind::SetModel { session: s("session"), model: s("model") },
        "set_advisor" => ReqKind::SetAdvisor { session: s("session"), advisor: s("advisor") },
        "set_config_option" => ReqKind::SetConfigOption {
            session: s("session"),
            config_id: s("config_id"),
            value: s("value"),
        },
        "respond" => ReqKind::Respond {
            session: s("session"),
            request_id: s("request_id"),
            option_id: so("option_id"),
            answer: p.get("answer").cloned(),
        },
        "get_blob" => ReqKind::GetBlob {
            session: s("session"),
            blob: s("blob"),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
            limit: p.get("limit").and_then(Value::as_u64).unwrap_or(262144),
        },
        "read_file" => ReqKind::ReadFile {
            session: s("session"),
            path: s("path"),
            binary: p.get("binary").and_then(Value::as_bool).unwrap_or(false),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
            limit: p.get("limit").and_then(Value::as_u64),
        },
        "write_file" => ReqKind::WriteFile {
            session: s("session"),
            path: s("path"),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
            delete_len: p.get("delete_len").and_then(Value::as_u64).unwrap_or(0),
            data: s("data"),
            if_mtime_ms: p.get("if_mtime_ms").and_then(Value::as_u64),
        },
        "list_dir" => ReqKind::ListDir { session: s("session"), path: s("path") },
        "find_files" => ReqKind::FindFiles {
            session: s("session"),
            path: s("path"),
            query: s("query"),
            limit: p.get("limit").and_then(Value::as_u64).map(|v| v as u32),
        },
        "delete_path" => ReqKind::DeletePath { session: s("session"), path: s("path") },
        "create_path" => ReqKind::CreatePath {
            session: s("session"),
            path: s("path"),
            dir: p.get("dir").and_then(Value::as_bool).unwrap_or(false),
        },
        "download_path" => ReqKind::DownloadPath {
            session: s("session"),
            path: s("path"),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
            limit: p.get("limit").and_then(Value::as_u64).unwrap_or(0),
            archive: so("archive"),
        },
        "watch_dir" => ReqKind::WatchDir { session: s("session"), path: s("path") },
        "unwatch_dir" => ReqKind::UnwatchDir {
            session: s("session"),
            path: so("path"),
        },
        "queue_list" => ReqKind::QueueList { session: s("session") },
        "queue_edit" => ReqKind::QueueEdit {
            session: s("session"),
            index: p.get("index").and_then(Value::as_u64).unwrap_or(0),
            text: s("text"),
        },
        "queue_drop" => ReqKind::QueueDrop {
            session: s("session"),
            index: p.get("index").and_then(Value::as_u64).unwrap_or(0),
        },
        "queue_promote" => ReqKind::QueuePromote {
            session: s("session"),
            index: p.get("index").and_then(Value::as_u64).unwrap_or(0),
        },
        "queue_steer" => ReqKind::QueueSteer {
            session: s("session"),
            index: p.get("index").and_then(Value::as_u64).unwrap_or(0),
        },
        "queue_clear" => ReqKind::QueueClear { session: s("session") },
        // Page d'une entrée de file (#429) — queue_list ne sert que
        // des aperçus bornés ; l'édition exige le texte intégral.
        "queue_get" => ReqKind::QueueGet {
            session: s("session"),
            index: p.get("index").and_then(Value::as_u64).unwrap_or(0),
            offset: p.get("offset").and_then(Value::as_u64).unwrap_or(0),
        },
        "pr_list" => ReqKind::PrList { session: so("session") },
        "pr_track" => ReqKind::PrTrack {
            session: so("session"),
            repo: s("repo"),
            pr: p.get("pr").and_then(Value::as_u64).unwrap_or(0),
            forge: so("forge"),
            host: so("host"),
            change_id: so("change_id"),
            url: so("url"),
            branch: so("branch"),
            title: so("title"),
            status: so("status"),
            note: so("note"),
            sync_fails: p
                .get("sync_fails")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            review: so("review"),
            ci: so("ci"),
        },
        "pr_untrack" => ReqKind::PrUntrack {
            repo: s("repo"),
            pr: p.get("pr").and_then(Value::as_u64).unwrap_or(0),
            forge: so("forge"),
            host: so("host"),
            change_id: so("change_id"),
        },
        "forge_list" => ReqKind::ForgeList {},
        "pr_sync" => ReqKind::PrSync {},
        // Composants managés (docs/components-integration.md §2.3) —
        // gate capability daemon_status.components côté frontend.
        "list_components" => ReqKind::ListComponents,
        "component_info" => ReqKind::ComponentInfo { name: s("name") },
        "component_choices" => ReqKind::ComponentChoices {
            name: s("name"),
            key: s("key"),
            offset: p.get("offset").and_then(Value::as_u64),
            limit: p
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok()),
        },
        "component_query" => ReqKind::ComponentQuery {
            name: s("name"),
            query: s("query"),
            // Pagination stdout (#415) — tranches bornées sous le cap
            // de frame protocole ; absent = 1re tranche.
            offset: p.get("offset").and_then(Value::as_u64),
            limit: p.get("limit").and_then(Value::as_u64),
        },
        // Token de vue plugin éphémère (iframe sandboxée + bridge
        // postMessage) — gate capability daemon_status.plugin_views.
        "plugin_view_token" => ReqKind::PluginViewToken { name: s("name") },
        // Protection quota Devin par session (#544) — toggle
        // off/fallback/stop ; `mode` absent = lecture d'état.
        "quota_protection" => ReqKind::QuotaProtection {
            session: s("session"),
            mode: so("mode"),
        },
        "manager_spawn" => ReqKind::ManagerSpawn { repo: s("repo") },
        // Métriques backlog (vue « Activité ») — fenêtre "24h"|"7d"|
        // "30d"|"all", absent = défaut démon.
        "backlog_metrics" => ReqKind::BacklogMetrics { window: so("window") },
        // Stats d'usage par jour (#448) — pagination `before`
        // (« AAAA-MM-JJ » exclusif) + `limit` de jours par page.
        "usage_stats" => ReqKind::UsageStats {
            days: p
                .get("days")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            before: so("before"),
            limit: p
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
        },
        "component_start" => ReqKind::ComponentStart { name: s("name") },
        "component_stop" => ReqKind::ComponentStop { name: s("name") },
        "component_restart" => ReqKind::ComponentRestart { name: s("name") },
        "component_logs" => ReqKind::ComponentLogs {
            name: s("name"),
            offset: p.get("offset").and_then(Value::as_u64),
            limit: p.get("limit").and_then(Value::as_u64),
        },
        "component_upsert" => ReqKind::ComponentUpsert {
            name: s("name"),
            spec: p
                .get("spec")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or("component_upsert: missing or invalid spec")?,
        },
        "component_remove" => ReqKind::ComponentRemove { name: s("name") },
        "component_catalog" => ReqKind::ComponentCatalog {
            refresh: p.get("refresh").and_then(Value::as_bool),
        },
        "component_install" => ReqKind::ComponentInstall {
            name: s("name"),
            params: match p.get("params") {
                None => None,
                Some(v) => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|e| format!("component_install: invalid params: {e}"))?,
                ),
            },
        },
        "component_set_params" => ReqKind::ComponentSetParams {
            name: s("name"),
            params: p
                .get("params")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or("component_set_params: missing or invalid params")?,
        },
        "term_open" => ReqKind::TermOpen {
            session: s("session"),
            // Id choisi côté client : un term_open abandonné (timeout,
            // conn coupée après spawn démon) reste fermable via term_close.
            // Optionnel — un vieux démon l'ignore et rend son propre id.
            term: so("term"),
            cols: p.get("cols").and_then(Value::as_u64).unwrap_or(0) as u16,
            rows: p.get("rows").and_then(Value::as_u64).unwrap_or(0) as u16,
        },
        "term_input" => ReqKind::TermInput { term: s("term"), data: s("data") },
        "term_resize" => ReqKind::TermResize {
            term: s("term"),
            cols: p.get("cols").and_then(Value::as_u64).unwrap_or(0) as u16,
            rows: p.get("rows").and_then(Value::as_u64).unwrap_or(0) as u16,
        },
        "term_close" => ReqKind::TermClose { term: s("term") },
        "kill_session" => ReqKind::KillSession { session: s("session") },
        "clear_session" => ReqKind::ClearSession { session: s("session") },
        "sleep_session" => ReqKind::SleepSession {
            session: s("session"),
            cancel_waiters: None,
        },
        "fork_session" => ReqKind::ForkSession { session: s("session") },
        "peer_send" => ReqKind::PeerSend {
            from: s("from"),
            session: s("session"),
            text: s("text"),
            delivery: s("delivery"),
        },
        "peer_spawn" => ReqKind::PeerSpawn {
            from: s("from"),
            agent: so("agent"),
            cwd: so("cwd"),
            title: so("title"),
            model: so("model"),
            mode: so("mode"),
            prompt: so("prompt"),
            group: so("group"),
        },
        // Erreur de dispatch LOCALE — jamais émise sur le fil : le
        // préfixe « client dispatch: » distingue un trou du bridge
        // (bug client, req_from sans bras) d'un « parse: unknown
        // variant » du démon (#478) — isUnknownMethod côté frontend
        // l'exclut pour ne pas déclarer le serveur trop vieux.
        m => return Err(format!("client dispatch: unknown method: {m}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `req_from` doit produire le ReqKind attendu ET sa forme fil —
    /// c'est elle que client_core envoie au démon (#478 : un bras
    /// manquant renvoyait « unknown method » en local, pris pour un
    /// refus du démon par la vue Stats).
    #[test]
    fn req_from_usage_stats() {
        let req = req_from(
            "usage_stats",
            json!({"days": 90, "before": "2026-01-01", "limit": 31}),
        )
        .unwrap();
        let ReqKind::UsageStats { days, before, limit } = &req else {
            panic!("usage_stats doit produire ReqKind::UsageStats");
        };
        assert_eq!(*days, Some(90));
        assert_eq!(before.as_deref(), Some("2026-01-01"));
        assert_eq!(*limit, Some(31));

        // Défauts : params absents → champs None (sérialisés null —
        // même convention que NewSession ; le démon lit Option).
        let req = req_from("usage_stats", json!({})).unwrap();
        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["req"], "usage_stats");
        assert!(wire["days"].is_null() && wire["before"].is_null() && wire["limit"].is_null());
    }

    #[test]
    fn req_from_queue_get() {
        let req = req_from(
            "queue_get",
            json!({"session": "s1", "index": 2, "offset": 4096}),
        )
        .unwrap();
        assert!(matches!(
            req,
            ReqKind::QueueGet { ref session, index: 2, offset: 4096 }
                if session.as_str() == "s1"
        ));
        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["req"], "queue_get");
    }

    #[test]
    fn req_from_backlog_metrics() {
        let req = req_from("backlog_metrics", json!({"window": "7d"})).unwrap();
        assert!(matches!(req, ReqKind::BacklogMetrics { ref window }
            if window.as_deref() == Some("7d")));
        let req = req_from("backlog_metrics", json!({})).unwrap();
        assert!(matches!(req, ReqKind::BacklogMetrics { window: None }));
    }

    /// `set_session_parent` : parent Option — absent/null → None
    /// (repli spawned_by), "" → Some("") (détachée), id → Some(id).
    /// La distinction ""/absent est portée par le fil, pas par le
    /// typage Rust (Option ne distingue pas "" de valeur absente —
    /// c'est bien le sérialisé qui compte).
    #[test]
    fn req_from_set_session_parent() {
        let req = req_from(
            "set_session_parent",
            json!({"session": "s1", "parent": "s2"}),
        )
        .unwrap();
        assert!(matches!(req, ReqKind::SetSessionParent { ref session, ref parent }
            if session.as_str() == "s1" && parent.as_deref() == Some("s2")));
        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["req"], "set_session_parent");
        assert_eq!(wire["parent"], "s2");

        // "" = détachée explicite : MUST rester Some("") sur le fil —
        // l'aplatissement en None suivrait spawned_by à la place.
        let req = req_from(
            "set_session_parent",
            json!({"session": "s1", "parent": ""}),
        )
        .unwrap();
        assert!(matches!(req, ReqKind::SetSessionParent { ref parent, .. }
            if parent.as_deref() == Some("")));
        assert_eq!(serde_json::to_value(&req).unwrap()["parent"], "");

        // null/absent → None (repli spawned_by).
        let req = req_from(
            "set_session_parent",
            json!({"session": "s1", "parent": null}),
        )
        .unwrap();
        assert!(matches!(req, ReqKind::SetSessionParent { parent: None, .. }));
    }

    /// `quota_protection` (#544) : bras dédié — sans lui le toggle
    /// mourait en « client dispatch: unknown method » local, la section
    /// restait masquée et la pastille off (jamais d'erreur visible).
    #[test]
    fn req_from_quota_protection() {
        let req = req_from(
            "quota_protection",
            json!({"session": "s-1", "mode": "stop"}),
        )
        .unwrap();
        let ReqKind::QuotaProtection { session, mode } = &req else {
            panic!("quota_protection doit produire ReqKind::QuotaProtection");
        };
        assert_eq!(session, "s-1");
        assert_eq!(mode.as_deref(), Some("stop"));

        // Get : `mode` absent → None (lecture d'état).
        let req = req_from("quota_protection", json!({"session": "s-2"})).unwrap();
        let ReqKind::QuotaProtection { session, mode } = &req else {
            panic!("quota_protection doit produire ReqKind::QuotaProtection");
        };
        assert_eq!(session, "s-2");
        assert_eq!(mode, &None);
    }

    /// Le bras final doit rester identifiable comme erreur LOCALE :
    /// le préfixe « client dispatch: » est ce qui permet au frontend
    /// de ne pas la confondre avec un « parse: unknown variant » du
    /// démon (#478).
    #[test]
    fn req_from_unknown_method_is_local_dispatch() {
        let e = req_from("no_such_method", json!({})).unwrap_err();
        assert!(e.starts_with("client dispatch:"), "{e}");
        assert!(e.contains("no_such_method"), "{e}");
    }

    /// #564 : merge du delta `list_sessions_delta` — inchangé,
    /// mutation unitaire, suppression, tri identique au démon et
    /// garde `total`.
    #[test]
    fn sessions_delta_merge() {
        let row = |id: &str, ts: &str, rev: &str| {
            json!({"id": id, "created_at": ts, "rev": rev, "state": "idle"})
        };
        // Cache de départ : deux sessions.
        let mut by_id = sessions_by_id(vec![
            row("s-a", "2026-01-01T00:00:02Z", "ra"),
            row("s-b", "2026-01-01T00:00:01Z", "rb"),
        ]);
        // Inchangé : diff vide → more=false, rien ne bouge.
        let v = json!({"sessions": [], "removed": [], "more": false, "total": 2});
        assert!(!apply_sessions_delta(&mut by_id, &v).unwrap());
        let rows = sorted_session_rows(by_id.clone(), v.get("total")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "s-a"); // created_at décroissant
        assert_eq!(rows[1]["id"], "s-b");
        // Mutation unitaire : seul s-a est servie, upsertée.
        let mut by_id = sessions_by_id(vec![
            row("s-a", "2026-01-01T00:00:02Z", "ra"),
            row("s-b", "2026-01-01T00:00:01Z", "rb"),
        ]);
        let v = json!({
            "sessions": [row("s-a", "2026-01-01T00:00:02Z", "ra2")],
            "removed": ["s-b"],
            "more": true,
            "total": 1,
        });
        assert!(apply_sessions_delta(&mut by_id, &v).unwrap());
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id["s-a"]["rev"], "ra2");
        // Round suivant : diff vide → tri + total OK.
        let v = json!({"sessions": [], "removed": [], "more": false, "total": 1});
        assert!(!apply_sessions_delta(&mut by_id, &v).unwrap());
        let rows = sorted_session_rows(by_id, v.get("total")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "s-a");
        // `total` incohérent → erreur (jamais de liste tronquée pour
        // complète).
        let mut by_id = sessions_by_id(vec![row("s-a", "t", "r")]);
        let v = json!({"sessions": [], "removed": [], "more": false, "total": 5});
        apply_sessions_delta(&mut by_id, &v).unwrap();
        assert!(sorted_session_rows(by_id, v.get("total")).is_err());
        // Formes malformées → erreur avant toute mutation.
        let mut by_id = sessions_by_id(vec![row("s-a", "t", "r")]);
        for bad in [
            json!({"sessions": "x", "removed": [], "more": false}),
            json!({"sessions": [], "removed": [1], "more": false}),
            json!({"sessions": [], "removed": []}),
        ] {
            assert!(apply_sessions_delta(&mut by_id, &bad).is_err(), "{bad}");
            assert_eq!(by_id.len(), 1);
        }
    }
}
