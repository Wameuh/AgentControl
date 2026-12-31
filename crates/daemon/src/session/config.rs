//! Configuration de la session : mode, modèle (avec application des
//! options de spawn en attente), groupe, titre, id natif, options de
//! config dynamiques de l'agent, reset de contexte (/clear).

use super::*;
use anyhow::{Context, Result};
use proto::EventKind;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::acp;

impl Session {
    /// Vrai si une demande de config ne peut pas être adressée à
    /// l'agent MAINTENANT : process mort, spawn en vol (le stdin est
    /// posé avant la fin du handshake — `native_session_id` absent ou
    /// encore celui de l'ancien cycle, un RPC partirait sur une
    /// session pas liée) ou session jamais liée. La valeur est alors
    /// parquée dans `pending_config` et rejouée par le drain
    /// post-handshake — même chemin que la branche « agent mort », qui
    /// sinon faisait échouer l'appel en dur (« no native session id »)
    /// et perdait la valeur (ex. thought_level à la création).
    /// Réservé aux appels EXTERNES : les rejeux internes
    /// (drain pending_config, apply_spawn_config,
    /// replay_model_scoped_config) passent par les variantes `_live` /
    /// `set_config_option_quiet`, qui tournent précisément pendant que
    /// `spawning` est vrai avec un native_session_id frais.
    fn config_parked(&self) -> bool {
        !self.is_alive() || self.is_spawning() || self.meta_snapshot().native_session_id.is_none()
    }

    /// Une demande externe de mode/modèle parquée pendant le spawn en
    /// cours prime sur la config de création (spawn_cfg) —
    /// apply_spawn_config ne doit pas la ré-imposer. No-op hors
    /// fenêtre de spawn (agent mort : le staging pending suffit, la
    /// valeur de spawn_cfg reste la référence au prochain spawn).
    pub(super) fn note_spawn_user_config(&self, key: &str) {
        if self.is_spawning() {
            self.spawn_user_cfg.lock().unwrap().insert(key.to_string());
        }
    }

    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        if self.config_parked() {
            // Agent mort/en spawn : mémoriser, rejoué au prochain
            // drain comme "mode".
            // Demande explicite → purge la marque de refus définitif :
            // le replay la retentera et l'event de drop sera réémis
            // (le geste utilisateur ne doit pas disparaître en silence).
            self.config_rejected.lock().unwrap().remove("mode");
            self.note_spawn_user_config("mode");
            let mut m = self.meta.lock().unwrap();
            m.pending_config.insert("mode".into(), mode.into());
            m.mode = Some(mode.into());
            drop(m);
            self.save_meta();
            self.emit(EventKind::sys(
                "opt_stored",
                serde_json::json!({ "id": "mode", "value": mode }),
                format!("mode={mode} stored — applied on resume"),
            ));
            return Ok(());
        }
        self.set_mode_live(mode).await
    }

    /// Corps live de `set_mode` : appelé par les rejeux internes
    /// (drain pending_config, apply_spawn_config) pendant que
    /// `spawning` est encore vrai — le handshake a déjà livré un
    /// native_session_id frais, les RPC sont adressables. La barrière
    /// « park » (config_parked) est réservée aux appels externes.
    pub(super) async fn set_mode_live(&self, mode: &str) -> Result<()> {
        // Même ordre de canaux que les chemins de spawn
        // (settle_pending_entry, apply_spawn_config) et le sélecteur
        // client : set_config_option « mode » d'abord, session/set_mode
        // en repli. Sans le repli, un agent n'exposant le mode QUE par
        // l'un des deux canaux acceptait la valeur à la création mais
        // la refusait (ou l'appliquait par l'autre canal) en live —
        // divergence entre chemins pour la même demande.
        if let Err(e1) = self.set_config_option_quiet("mode", mode).await {
            let sid = self
                .meta_snapshot()
                .native_session_id
                .context("no native session id")?;
            self.acp_request("session/set_mode", acp::session_set_mode_params(&sid, mode))
                .await
                .map_err(|e2| {
                    anyhow::anyhow!("set_config_option mode: {e1:#} ; session/set_mode: {e2:#}")
                })?;
            // Sync la méta au succès comme set_config_option : un agent
            // qui applique sans renvoyer de mode_changed laisserait
            // meta.mode stale — le reconcile post-handshake
            // re-pousserait alors l'ancienne valeur à chaque réveil.
            self.meta.lock().unwrap().mode = Some(mode.into());
            self.save_meta();
            self.note_config_timeline();
        }
        self.config_rejected.lock().unwrap().remove("mode");
        Ok(())
    }

    /// Valeurs connues d'un config_id : options ACP (`config_options`,
    /// value + name affiché) complétées par `available_models` /
    /// `available_modes`. Vide = l'agent n'a rien annoncé → les appelants
    /// restent permissifs (pas de garde sur information absente).
    pub(super) fn known_config_values(&self, config_id: &str) -> Vec<(String, String)> {
        let m = self.meta.lock().unwrap();
        crate::server::orch_cfg::meta_config_values(&m, config_id)
    }

    /// Options annoncées pour `config_id` (`config_options` uniquement —
    /// `id` ou `category` matchant). Vide = l'agent n'a pas déclaré ce
    /// configId : `session/set_config_option` est alors interdit par la
    /// spec (le champ ACP `models` implique `session/set_model`, pas un
    /// configId « model » inventé).
    fn option_values(&self, config_id: &str) -> Vec<(String, String)> {
        let m = self.meta.lock().unwrap();
        option_values_of(&m, config_id)
    }

    /// Vrai si `config_id` désigne l'option modèle : id/catégorie
    /// « model » littéral, ou alias d'une configOption model (id ou
    /// catégorie « model ») — même règle que le comptage meta.model.
    fn is_model_config_id(&self, config_id: &str) -> bool {
        let m = self.meta.lock().unwrap();
        config_is_model(&m, config_id)
    }

    /// Accusé de changement de modèle — mentionne la résolution quand la
    /// valeur appliquée diffère de la demande.
    fn emit_model_applied(&self, applied: &str, wanted: &str) {
        let resolved = applied != wanted;
        let text = if resolved {
            format!("model → {applied} (resolved from « {wanted} »)")
        } else {
            format!("model → {applied}")
        };
        self.emit(EventKind::sys(
            "model_applied",
            serde_json::json!({
                "applied": applied,
                "wanted": if resolved { Some(wanted) } else { None },
            }),
            text,
        ));
    }

    /// Change de modèle. Route ACP selon ce que l'agent expose :
    /// config_option "model" annoncée → `session/set_config_option`
    /// pour ses options (Devin) ; valeurs `available_models` hors
    /// options (extras du profil, ids résolus) et agents sans
    /// config_option → `session/set_model` (champ ACP `models`), avec
    /// fallback sur la slash command "/model <m>" si la méthode est
    /// absente.
    /// La valeur est résolue contre la liste annoncée AVANT envoi :
    /// préfixe/nom univoque accepté ("swe-2" → "swe-2-high"), ambigu →
    /// candidats listés, inconnu → erreur avec les valeurs valides —
    /// jamais de valeur hors liste ni de Invalid params ACP brut.
    /// Agent mort → mémorisé brut dans pending_config["model"], rejoué
    /// au resume (le replay repasse par ce même chemin gardé ; la
    /// mémorisation reste permissive, la liste pouvant être périmée
    /// tant que l'agent n'a pas re-annoncé ses options).
    pub async fn set_model(self: &Arc<Self>, model: &str) -> Result<()> {
        if self.config_parked() {
            // Agent mort/en spawn : même mémorisation que avant —
            // rejouée par le drain pending_config du spawn en vol.
            self.config_rejected.lock().unwrap().remove("model");
            self.note_spawn_user_config("model");
            let mut m = self.meta.lock().unwrap();
            m.pending_config.insert("model".into(), model.into());
            m.model = Some(model.into());
            m.model_source = Some("announced".into());
            drop(m);
            self.save_meta();
            self.emit(EventKind::sys(
                "opt_stored",
                serde_json::json!({ "id": "model", "value": model }),
                format!("model={model} stored — applied on resume"),
            ));
            return Ok(());
        }
        self.set_model_live(model).await
    }

    /// Corps live de `set_model` (résolution + routage) — voir
    /// `set_mode_live` : les rejeux internes l'appellent pendant que
    /// `spawning` est vrai, la barrière « park » est externe.
    pub(super) async fn set_model_live(self: &Arc<Self>, model: &str) -> Result<()> {
        // Garde-fou + routage. Une config_option "model" annoncée impose
        // set_config_option pour SES options ; mais la liste applicable
        // est l'union options ACP ∪ available_models — exactement ce que
        // l'UI propose (meta_config_values) : les extras du profil et
        // les ids résolus n'ont pas vocation à être refusés côté démon,
        // le backend (session/set_model) fait foi. Sans config_option
        // "model" → chaîne legacy (un configId non annoncé est interdit
        // par la spec). Liste vide (agent sans annonce) → passthrough,
        // l'agent fait foi.
        let wanted = model;
        let opts = self.option_values("model");
        let model = if opts.is_empty() {
            let known = self.known_config_values("model");
            if known.is_empty() {
                model.to_string()
            } else {
                match resolve_config_value(&known, model) {
                    Resolve::Hit(v) => v,
                    Resolve::Ambiguous(c) => {
                        let msg =
                            format!("ambiguous model « {model} » — candidates: {}", c.join(", "));
                        self.emit(EventKind::Error {
                            message: msg.clone(),
                        });
                        anyhow::bail!("{msg}")
                    }
                    Resolve::Unknown => {
                        let msg =
                            format!("unknown model « {model} » — values: {}", join_known(&known));
                        self.emit(EventKind::Error {
                            message: msg.clone(),
                        });
                        anyhow::bail!("{msg}")
                    }
                }
            }
        } else {
            let known = self.known_config_values("model");
            match resolve_config_value(&known, model) {
                Resolve::Hit(v) => {
                    if opts.iter().any(|(x, _)| x == &v) {
                        // Option officielle → canal config_option.
                        // _live : ce chemin peut tourner pendant le spawn
                        // (rejeu drain/apply) — la barrière « park » est
                        // déjà passée en amont.
                        match self.set_config_option_live("model", &v, true).await {
                            Ok(rep) => {
                                // #471 — la configOptions de la réponse
                                // fait foi : clamp/fallback rapporté →
                                // le compte-rendu porte le rapporté,
                                // pas la demande.
                                let applied = rep.unwrap_or_else(|| v.clone());
                                self.emit_model_applied(&applied, wanted);
                                return Ok(());
                            }
                            Err(e) => {
                                self.emit(EventKind::Error {
                                    message: format!("{e:#}"),
                                });
                                return Err(e);
                            }
                        }
                    }
                    // Hors options ACP mais dans available_models →
                    // session/set_model (canal des availableModels).
                    v
                }
                Resolve::Ambiguous(c) => {
                    let msg = format!("ambiguous model « {model} » — candidates: {}", c.join(", "));
                    self.emit(EventKind::Error {
                        message: msg.clone(),
                    });
                    anyhow::bail!("{msg}")
                }
                Resolve::Unknown => {
                    let msg = format!("unknown model « {model} » — values: {}", join_known(&known));
                    self.emit(EventKind::Error {
                        message: msg.clone(),
                    });
                    anyhow::bail!("{msg}")
                }
            }
        };
        self.send_set_model(&model, wanted).await.map(|_| ())
    }

    /// Envoi `session/set_model` d'une valeur déjà résolue, avec repli
    /// « /model » quand l'agent ne connaît pas la méthode. Partagé par
    /// `set_model` et le chemin `set_config_option` « model » (valeurs
    /// `available_models` hors options ACP — extras du profil, ids
    /// résolus). Une erreur backend (modèle refusé, auth expirée,
    /// validation impossible) est propagée avec sa cause : le repli
    /// /model n'est tenté que sur method-not-found.
    /// `session/set_model` n'a pas de read-back : la valeur retenue
    /// sera vérifiée par la prochaine annonce configOptions
    /// (`arm_config_verify`, #471) ou signalée incertaine à
    /// l'échéance. Retourne la valeur rapportée quand le canal la
    /// fournit (None ici — session/set_model ne renvoie rien).
    async fn send_set_model(&self, model: &str, wanted: &str) -> Result<Option<String>> {
        let sid = self
            .meta_snapshot()
            .native_session_id
            .context("no native session id")?;
        // #471 — une config_option_update ingérée PENDANT le RPC peut
        // déjà porter le compte-rendu post-application : config_gen
        // borne la fenêtre, son current_value « model » fait foi sur
        // la demande (même règle que la configOptions de réponse de
        // session/set_config_option) — y compris quand il vaut la
        // valeur d'avant : un clamp vers l'ancien état est un rapport
        // comme un autre, pas une ambiguïté.
        let gen0 = self.config_gen.load(Ordering::SeqCst);
        match self
            .acp_request(
                "session/set_model",
                acp::session_set_model_params(&sid, model),
            )
            .await
        {
            Ok(_) => {
                let reported = if self.config_gen.load(Ordering::SeqCst) != gen0 {
                    self.meta
                        .lock()
                        .unwrap()
                        .config_options
                        .iter()
                        .find(|o| o.id == "model" || o.category == "model")
                        .map(|o| o.current_value.clone())
                } else {
                    None
                };
                let effective = reported.clone().unwrap_or_else(|| model.to_string());
                let mut m = self.meta.lock().unwrap();
                m.model = Some(effective.clone());
                m.model_source = Some("announced".into());
                drop(m);
                self.save_meta();
                self.note_config_timeline();
                match &reported {
                    // Annonce fraîche pendant le RPC : vérification
                    // soldée sur-le-champ, meta alignée sur le rapporté.
                    Some(r) if r != model => {
                        self.note_config_divergence("model", model, r);
                    }
                    Some(_) => {}
                    // Pas de compte-rendu : la prochaine annonce
                    // configOptions (ou son absence) tranche.
                    None => self.arm_config_verify("model", model),
                }
                self.emit_model_applied(&effective, wanted);
                // Action explicite de réparation : un changement de
                // modèle lève la retenue d'erreur (kind model/auth —
                // c'est précisément le geste attendu pour débloquer).
                // Hold levé → drain : busy conservé vrai sans runner
                // figerait la file (garnie du prompt fautif re-enfilé).
                if self.clear_error() && self.has_queued() {
                    self.spawn_drain();
                }
                self.config_rejected.lock().unwrap().remove("model");
                Ok(reported)
            }
            Err(e) => {
                let msg = format!("{e:#}").to_lowercase();
                if !msg.contains("method not found") && !msg.contains("unknown method") {
                    let m = format!("session/set_model « {model} »: {e:#}");
                    self.emit(EventKind::Error { message: m.clone() });
                    return Err(e).with_context(|| m);
                }
                // Fallback : beaucoup d'agents exposent /model en slash command.
                // meta.model écrit AVANT l'envoi : la valeur relue par
                // h_set_model reflète la demande même si le prompt part en file.
                self.meta.lock().unwrap().model = Some(model.into());
                self.meta.lock().unwrap().model_source = Some("announced".into());
                self.save_meta();
                self.note_config_timeline();
                // #471 — pas de read-back non plus ici : la valeur
                // reste à vérifier (annonce configOptions ou
                // config_unverified à l'échéance).
                self.arm_config_verify("model", model);
                self.send_prompt(&format!("/model {model}"), false, false)
                    .await
                    .map(|_| {
                        self.config_rejected.lock().unwrap().remove("model");
                        None
                    })
            }
        }
    }

    /// Applique le mode/modèle demandés à la création via ACP. Nécessaire
    /// pour les agents sans placeholder {mode}/{model} dans leur commande/env
    /// (cursor-agent acp, codex-acp n'acceptent aucun argument) — chez Devin
    /// le mode arrive via DEVIN_PERMISSION_MODE et vaut déjà la demande.
    /// La valeur n'est envoyée que si elle figure dans les options annoncées
    /// par l'agent : une valeur du domaine env (ex. "normal") qui n'est pas
    /// un id ACP est ignorée plutôt que d'échouer.
    /// La valeur résolue est TOUJOURS poussée, même quand elle semble déjà
    /// courante : `meta.mode`/`meta.model` sont pré-seedés avec la valeur
    /// demandée (h_new_session) et le `currentValue` rapporté peut n'être
    /// qu'un écho de l'env de spawn (DEVIN_MODEL) — ni l'un ni l'autre ne
    /// prouve que l'inférence applique le modèle (le store natif peut en
    /// montrer un autre). `set_config_option` est idempotent : le push
    /// inconditionnel est ce qui garantit l'application, et il écrit le
    /// modèle persisté côté agent pour les prochains resume.
    /// Appelée au premier spawn (session/new) ET aux respawns qui portent
    /// un spawn_cfg (resume/clear : le modèle persisté côté agent peut
    /// différer de la demande). `quiet` = ré-affirmation de respawn,
    /// best-effort et silencieuse : le push n'est tenté que si le
    /// configId est annoncé ET la valeur résoluble (une valeur hors
    /// config_options — catalogue env DEVIN_MODEL, défaut du compte —
    /// est skippée sans warning : rien à signaler, elle ne peut pas être
    /// posée), sans fallback set_mode/set_model ni events Error ; à la
    /// création (quiet=false) la demande explicite non résoluble garde
    /// son warning et le fallback reste câblé.
    pub async fn apply_spawn_config(
        self: &Arc<Self>,
        mode: Option<&str>,
        model: Option<&str>,
        quiet: bool,
    ) {
        for (id, want) in [("mode", mode), ("model", model)] {
            let Some(want) = want else { continue };
            if want.is_empty() {
                continue;
            }
            // Une demande externe plus récente, parquée pendant ce
            // spawn, prime sur la config de création : ne pas
            // ré-imposer la valeur du spawn_cfg (le drain final de
            // spawn_agent rejouera la valeur utilisateur).
            if self.spawn_user_cfg.lock().unwrap().contains(id) {
                continue;
            }
            if quiet {
                // Ré-affirmation catalogue : la valeur vit dans le store
                // provider (model_override_cmd), pas dans les options
                // annoncées — la re-pousser via set_config_option serait
                // un refus ACP ou une réécriture de l'override.
                if id == "model"
                    && self.meta.lock().unwrap().model_source.as_deref() == Some("catalogue")
                {
                    continue;
                }
                // Ré-affirmation de respawn, best-effort et silencieuse :
                // seul un configId annoncé ET une valeur résoluble
                // autorisent le push (une valeur hors config_options —
                // catalogue env, défaut du compte — ne peut de toute
                // façon pas être posée). Pas de fallback set_mode/
                // set_model : un "/model <m>" en filé pendant spawning
                // partirait comme un vrai tour utilisateur au drain.
                let opts = self.option_values(id);
                let v = match resolve_config_value(&opts, want) {
                    Resolve::Hit(v) => v,
                    _ => continue,
                };
                if let Err(e) = self.push_config_option(id, &v).await {
                    self.emit(EventKind::sys(
                        "opt_not_reasserted",
                        serde_json::json!({
                            "id": id, "value": v, "err": format!("{e:#}"),
                        }),
                        format!("{id}={v} not re-asserted on resume: {e:#}"),
                    ));
                }
                continue;
            }
            let known = self.known_config_values(id);
            // Résolution tolérante : la valeur demandée à la création
            // ("swe-2", "SWE-2"…) est acceptée si elle désigne une seule
            // option annoncée. Liste vide (agent sans annonce) → pas de
            // tentative ni de bruit. Non résolu : warning explicite pour
            // `model` seulement — `mode` reste un skip silencieux (la
            // valeur arrive souvent du domaine env, ex. "normal" via
            // DEVIN_PERMISSION_MODE, qui n'est pas un id ACP : avertir à
            // chaque spawn serait du bruit régressif).
            let want2 = if known.is_empty() {
                continue;
            } else {
                match resolve_config_value(&known, want) {
                    Resolve::Hit(v) => v,
                    Resolve::Ambiguous(c) => {
                        if id == "model" {
                            self.emit(EventKind::sys(
                                "model_ambiguous",
                                serde_json::json!({
                                    "want": want, "candidates": c.join(", "),
                                }),
                                format!(
                                    "model={want} (requested at creation) ambiguous — candidates: {}",
                                    c.join(", ")
                                ),
                            ));
                        }
                        continue;
                    }
                    Resolve::Unknown => {
                        if id == "model" {
                            self.emit(EventKind::sys(
                                "model_absent",
                                serde_json::json!({
                                    "want": want, "values": join_known(&known),
                                }),
                                format!(
                                    "model={want} (requested at creation) absent from announced options — values: {}",
                                    join_known(&known)
                                ),
                            ));
                        }
                        continue;
                    }
                }
            };
            let want = want2.as_str();
            // Premier essai silencieux : l'échec est enchaîné par le
            // fallback set_mode/set_model ci-dessous — l'event Error de
            // set_config_option serait un faux positif quand le repli
            // réussit (agent sans session/set_config_option).
            let r = match self.set_config_option_quiet(id, want).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    let r2 = match id {
                        "mode" => self.set_mode_live(want).await,
                        _ => self.set_model_live(want).await.map(|_| ()),
                    };
                    r2.map_err(|e2| anyhow::anyhow!("{e:#} ; fallback: {e2:#}"))
                }
            };
            if let Err(e) = r {
                self.emit(EventKind::sys(
                    "opt_not_applied",
                    serde_json::json!({
                        "id": id, "want": want, "err": format!("{e:#}"),
                    }),
                    format!("{id}={want} (requested at creation) not applied: {e:#}"),
                ));
            }
        }
    }

    /// Pose meta.model + sa provenance ("announced" | "catalogue") —
    /// utilisé par la voie side-channel catalogue (server::sessions) qui
    /// ne passe JAMAIS par set_config_option/set_model : l'agent ACP
    /// refuse les valeurs hors annonce.
    pub fn set_model_meta(&self, model: Option<String>, source: Option<String>) {
        let mut m = self.meta.lock().unwrap();
        m.model = model;
        m.model_source = source;
        // Une valeur catalogue ne doit jamais traîner dans pending_config
        // (stagée avant que la source ne soit posée, ou par un chemin
        // interne) — rejouée au spawn elle repartait en set_config_option
        // → refus ACP → boucle d'erreurs à chaque réveil.
        if m.model_source.as_deref() == Some("catalogue") {
            m.pending_config.remove("model");
        }
        drop(m);
        self.save_meta();
        self.note_config_timeline();
    }

    /// Timeline des changements de config (#447) : compare l'état
    /// effectif courant à la dernière valeur journalisée par clé et
    /// émet un sysline `config_changed` daté pour chaque écart —
    /// première occurrence incluse (`old` absent : valeur initiale
    /// effective, sans elle un switch ultérieur n'aurait pas de base).
    /// Tous les chemins convergent ici (set_config_option, set_model,
    /// set_mode, catalogue via set_model_meta, annonces agent) : seuls
    /// les changements EFFECTIFS de valeur sont tracés, pas les
    /// allers-retours internes du mécanisme (catalogue vs announced,
    /// re-affirmations idempotentes). Une clé disparue des options
    /// annoncées n'émet rien — la valeur repart de la dernière
    /// connue si elle réapparaît.
    pub(super) fn note_config_timeline(&self) {
        // Instantané effectif : meta.model/meta.mode font foi pour les
        // clés canoniques « model »/« mode » (uid catalogue, agents sans
        // config_options, valeurs hors options ACP). Model canonicalise
        // sur id OU catégorie — meta.model est synchronisé pour tout
        // config_id modelish (config_is_model, chemin push). Mode se
        // limite à l'id littéral : meta.mode n'a pas d'équivalent
        // modelish, une option category=mode/id autre garderait une
        // valeur que la clé canonique ne refléterait jamais — elle est
        // suivie sous son propre id. Leur nom affiché est conservé
        // comme label de la clé canonique.
        let (cur, labels) = {
            let m = self.meta.lock().unwrap();
            let mut cur = std::collections::BTreeMap::new();
            let mut labels = std::collections::BTreeMap::new();
            for o in &m.config_options {
                let canon = if o.id == "model" || o.category == "model" {
                    Some("model")
                } else if o.id == "mode" {
                    Some("mode")
                } else {
                    None
                };
                match canon {
                    Some(k) => {
                        if !o.name.is_empty() {
                            labels.insert(k.to_string(), o.name.clone());
                        }
                    }
                    None => {
                        cur.insert(o.id.clone(), o.current_value.clone());
                        if !o.name.is_empty() {
                            labels.insert(o.id.clone(), o.name.clone());
                        }
                    }
                }
            }
            if let Some(v) = &m.model {
                cur.insert("model".into(), v.clone());
            }
            if let Some(v) = &m.mode {
                cur.insert("mode".into(), v.clone());
            }
            (cur, labels)
        };
        // Diff hors du lock meta : l'emit journalise (I/O) — ne pas le
        // tenir sous meta. Le tracker enregistre ce qu'on ÉMET (et non
        // l'état relu après) : une mutation concurrente sera rattrapée
        // par l'appel suivant.
        let mut diffs = Vec::new();
        {
            let mut last = self.config_timeline.lock().unwrap();
            for (k, v) in cur {
                if last.get(&k) == Some(&v) {
                    continue;
                }
                let old = last.insert(k.clone(), v.clone());
                diffs.push((k, old, v));
            }
        }
        for (k, old, new) in diffs {
            let label = labels.get(&k).cloned().unwrap_or_else(|| k.clone());
            let mut params = serde_json::json!({ "id": k, "new": new });
            if let Some(o) = &old {
                params["old"] = serde_json::json!(o);
            }
            if label != k {
                params["label"] = serde_json::json!(label);
            }
            let text = match &old {
                Some(o) => format!("{label}: {o} → {new}"),
                None => format!("{label} → {new}"),
            };
            self.emit(EventKind::sys("config_changed", params, text));
        }
    }

    /// Pose meta.advisor — choix du modèle advisor de la session
    /// (profils `advisor_models`). Appliqué au prochain spawn via le
    /// `_meta` ACP (advisor_acp_meta côté serveur) ; "off" =
    /// désactivation explicite.
    pub fn set_advisor_meta(&self, advisor: Option<String>) {
        self.meta.lock().unwrap().advisor = advisor;
        self.save_meta();
    }

    /// Borne du rejeu catalogue automatique : au-delà, le sid natif
    /// churn à chaque spawn (load→new permanent) — la chaîne
    /// kill→override→respawn ne peut pas converger, on coupe avec un
    /// event Error plutôt que boucler indéfiniment.
    pub const CATALOGUE_REAPPLY_MAX: u64 = 2;

    pub fn catalogue_reapply_streak(&self) -> u64 {
        self.catalogue_reapply_streak
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn bump_catalogue_reapply(&self) {
        self.catalogue_reapply_streak
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn catalogue_reapply_halted(&self) -> bool {
        self.catalogue_reapply_halted
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn halt_catalogue_reapply(&self) {
        self.catalogue_reapply_halted
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Remise à zéro par les actions explicites (sélection modèle,
    /// stage sur endormie, /clear, création) : chaque intention
    /// utilisateur redémarre une chaîne bornée.
    pub fn reset_catalogue_reapply(&self) {
        self.catalogue_reapply_streak
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.catalogue_reapply_halted
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Vrai pendant la fenêtre sleep→`model_override_cmd` de
    /// l'override catalogue : aucun spawn (réveil, resume, clear,
    /// fork) ne doit créer un `devin acp` pendant que le `devin -r`
    /// tourne — le store provider serait lu/écrit à la fois par les
    /// deux canaux.
    pub fn catalogue_override_active(&self) -> bool {
        self.catalogue_override_active
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_catalogue_override_active(&self, v: bool) {
        self.catalogue_override_active
            .store(v, std::sync::atomic::Ordering::SeqCst);
    }

    /// Mutex sérialisant les apply catalogue concurrents sur cette
    /// session (deux `model_override_cmd` sur le même sid).
    pub fn catalogue_apply_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.catalogue_apply_lock
    }

    /// Purge `pending_config["model"]` — ceinture+bretelles après un
    /// échec d'override catalogue : une valeur catalogue restaurée
    /// « announced » ne doit jamais être rejouée en
    /// set_config_option au prochain spawn (refus ACP → boucle
    /// d'Error à chaque réveil).
    pub fn clear_pending_model(&self) {
        let mut m = self.meta.lock().unwrap();
        if m.pending_config.remove("model").is_some() {
            drop(m);
            self.save_meta();
        }
    }

    /// Sid natif contre lequel le dernier `model_override_cmd` a tourné
    /// — comparé au native_session_id courant pour détecter qu'un spawn
    /// a atterri sur un NOUVEAU sid (clear, fallback load→new, fork) et
    /// que l'override catalogue doit être rejoué.
    pub fn set_model_override_sid(&self, sid: Option<String>) {
        self.meta.lock().unwrap().model_override_sid = sid;
        self.save_meta();
    }

    /// Rebind l'ID natif (pour reprendre une autre session de l'agent).
    pub fn set_native_id(&self, id: &str) {
        self.meta.lock().unwrap().native_session_id = Some(id.into());
        self.save_meta();
    }

    /// Détache la session native (abandon du contexte côté agent —
    /// « resume --fresh ») : le prochain spawn partira en session/new.
    /// Le journal local est CONSERVÉ — l'historique affiché reste,
    /// seule la mémoire de l'agent repart à zéro ; la consommation
    /// suit le contexte natif et repart donc à zéro aussi (#520).
    pub fn clear_native_id(&self) {
        let cleared = {
            let mut m = self.meta.lock().unwrap();
            m.native_session_id.take().is_some()
        };
        if cleared {
            self.save_meta();
        }
        self.reset_consumption();
    }

    /// Renomme : meta local + tentative session/rename chez l'agent (optionnel).
    pub async fn set_group(&self, group: Option<String>) {
        self.meta.lock().unwrap().group = group.filter(|g| !g.trim().is_empty());
        self.save_meta();
    }

    /// Surcharge d'organisation `display_parent` (arbre sidebar) —
    /// voir le champ proto : null = suivi spawned_by, "" = détachée,
    /// id = enfant. Trimée ; une valeur blanche devient "" (détachée).
    /// Cosmétique : `spawned_by` n'est jamais touché.
    pub fn set_display_parent(&self, parent: Option<String>) {
        self.meta.lock().unwrap().display_parent = parent.map(|p| p.trim().to_string());
        self.save_meta();
    }

    /// Renomme : meta local posée immédiatement + tentative
    /// session/rename chez l'agent (optionnelle). L'appel ACP est
    /// DIFFÉRÉ quand un tour vole (busy / active_prompts / compact) —
    /// un RPC pendant session/prompt peut avorter le tour en silence
    /// (#183) ; `flush_pending_rename` le pose entre deux tours ou à
    /// la fin du drain. Premier « method not found » → l'agent ne le
    /// supporte pas : plus de retentatives pour la session.
    pub async fn rename(&self, title: &str) {
        self.meta.lock().unwrap().title = title.into();
        self.save_meta();
        if self.turn_in_flight() {
            *self.pending_rename.lock().unwrap() = Some(title.into());
            return;
        }
        self.send_rename(title).await;
    }

    /// Tour ou activité agent en vol : ne pas émettre de RPC ACP
    /// annexe (rename, rejeu config par-modèle) pendant ce créneau
    /// (#183).
    pub(super) fn turn_in_flight(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
            || self.active_prompts.load(Ordering::SeqCst) > 0
            || self.compacting.lock().unwrap().is_some()
    }

    /// session/rename ACP — best-effort : l'échec est toléré (meta
    /// déjà à jour), un refus de méthode marque l'agent non supporté.
    /// Attente bornée : acp_request n'a pas de timeout — un agent qui
    /// accepte sans jamais répondre wedgerait le drain sur le flush
    /// (#183) ; 10 s puis abandon, l'échec est toléré de toute façon.
    pub(super) async fn send_rename(&self, title: &str) {
        if !self.rename_supported.load(Ordering::SeqCst) {
            return;
        }
        if let Some(sid) = self.meta_snapshot().native_session_id {
            let req = self.acp_request("session/rename", json!({"sessionId": sid, "title": title}));
            let err = match tokio::time::timeout(std::time::Duration::from_secs(10), req).await {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(format!("{e:#}").to_lowercase()),
                Err(_) => Some("timeout".into()),
            };
            if let Some(msg) = err {
                // « method not found »/« unknown method » (-32601) ou
                // refus explicite — pas « not found » seul : « Session
                // not found » (binding perdu) est transitoire, la
                // méthode peut remarcher après rebind/réveil.
                if msg.contains("method not found")
                    || msg.contains("unknown method")
                    || msg.contains("not supported")
                {
                    self.rename_supported.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    /// Pose le rename ACP différé (fin de tour / fin de drain) —
    /// seul le dernier titre compte, les renommages en rafale
    /// s'écrasent. Agent mort → le RPC échoue en silence (toléré).
    /// Re-test de la fenêtre : un prompt steer concurrent
    /// (`active_prompts`) ou un compact en vol reste un session/prompt
    /// actif — le pending attend le prochain flush plutôt que
    /// reproduire le stall #183 sur le tour steer/compact.
    pub(super) async fn flush_pending_rename(&self) {
        if self.active_prompts.load(Ordering::SeqCst) > 0
            || self.compacting.lock().unwrap().is_some()
        {
            return;
        }
        let title = self.pending_rename.lock().unwrap().take();
        if let Some(t) = title {
            self.send_rename(&t).await;
        }
    }

    /// Annonce configOptions dont le modèle courant a changé hors
    /// fenêtre de spawn : les options par-modèle (thought_level…) ont
    /// pu retomber à leur défaut — desired_config est rejoué au
    /// prochain point sûr (#496). Session idle → rejeu immédiat dans
    /// une tâche dédiée (le handler session/update ne peut pas await
    /// un acp_request : sa réponse arriverait sur la même boucle de
    /// lecture) ; tour/drain en vol → armé pour le flush en fin de
    /// tour, comme pending_rename.
    pub(super) fn note_model_scoped_drift(&self) {
        self.pending_model_scoped_replay
            .store(true, Ordering::SeqCst);
        if !self.is_spawning() && !self.turn_in_flight() {
            self.spawn_config_replay_flush();
        }
    }

    /// Solde le rejeu d'options par-modèle armé par
    /// `note_model_scoped_drift` — mêmes gardes que flush_pending_rename
    /// (jamais de RPC pendant un tour/compact, #183).
    pub(super) async fn flush_pending_config_replay(&self) {
        if self.active_prompts.load(Ordering::SeqCst) > 0
            || self.compacting.lock().unwrap().is_some()
        {
            return;
        }
        if self
            .pending_model_scoped_replay
            .swap(false, Ordering::SeqCst)
        {
            self.replay_model_scoped_config().await;
        }
    }

    /// Déclenche `flush_pending_config_replay` en tâche détachée depuis
    /// un point sûr entre deux tours (fin de prompt_rpc / drain). Le
    /// rejeu ne peut PAS être awaité ici : son arbre de futures atteint
    /// send_prompt (repli « /model » de send_set_model via
    /// set_config_option_live), dont le steer interne repasse par
    /// prompt_rpc/drain_queue — l'await fermerait un cycle que le
    /// check Send ne peut pas prouver. Les gardes sont revérifiées dans
    /// la tâche : un prompt reparti entre-temps ré-armera au prochain
    /// point sûr (le flag n'est soldé qu'après les gardes).
    pub(super) fn spawn_config_replay_flush(&self) {
        if !self.pending_model_scoped_replay.load(Ordering::SeqCst) {
            return;
        }
        if let Some(s) = self.me.upgrade() {
            tokio::spawn(async move {
                s.flush_pending_config_replay().await;
            });
        }
    }

    /// ACP session/list — sessions natives de l'agent (reprendre ailleurs).
    pub async fn list_native_sessions(&self) -> Result<Value> {
        self.acp_request("session/list", json!({})).await
    }

    /// ACP session/set_config_option — le mécanisme de config de Devin
    /// (mode, model, …). Agent mort → la valeur est mémorisée dans
    /// `pending_config` et rejouée au prochain spawn (resume).
    /// Les clés `ac.*` sont interceptées côté démon (compact auto…) —
    /// elles ne partent JAMAIS vers l'agent.
    pub async fn set_config_option(&self, config_id: &str, value: &str) -> Result<()> {
        self.set_config_option_report(config_id, value, true).await
    }

    /// Variante silencieuse pour les rejeux internes (pending_config au
    /// spawn, apply_spawn_config, replay_model_scoped_config) : mêmes
    /// effets de bord méta au succès, mais AUCUN event Error —
    /// l'appelant chaîne un repli (set_model/set_mode) et choisit son
    /// compte-rendu. Sans ça un agent sans `session/set_config_option`
    /// (claude-code-acp — modes/models ACP standard, pas de
    /// configOptions) affichait une erreur rouge à chaque spawn alors
    /// que le repli réussissait juste après.
    pub(super) async fn set_config_option_quiet(&self, config_id: &str, value: &str) -> Result<()> {
        self.set_config_option_report(config_id, value, false).await
    }

    async fn set_config_option_report(
        &self,
        config_id: &str,
        value: &str,
        report: bool,
    ) -> Result<()> {
        if let Some(key) = config_id.strip_prefix("ac.") {
            return self.set_daemon_option(key, value);
        }
        // Appels externes (report=true) : park aussi pendant le spawn —
        // le process est vivant mais la session native n'est pas encore
        // liée, un RPC échouerait en dur et la valeur serait perdue.
        // Rejeux internes (report=false) : seule la mort de l'agent
        // gare — ils tournent justement pendant `spawning`.
        let parked = if report {
            self.config_parked()
        } else {
            !self.is_alive()
        };
        if parked {
            // Demande explicite → purge la marque de refus définitif
            // (le replay retentera et le drop réémettra son event).
            self.config_rejected.lock().unwrap().remove(config_id);
            let (opts, modelish) = {
                let mut m = self.meta.lock().unwrap();
                m.pending_config.insert(config_id.into(), value.into());
                if let Some(opt) = m.config_options.iter_mut().find(|o| o.id == config_id) {
                    opt.current_value = value.into();
                }
                // L'option modèle peut être adressée par id ACP ou
                // catégorie « model » — même règle que le chemin live.
                let modelish = config_is_model(&m, config_id);
                match config_id {
                    "mode" => m.mode = Some(value.into()),
                    "model" => {
                        m.model = Some(value.into());
                        m.model_source = Some("announced".into());
                    }
                    _ if modelish => {
                        m.model = Some(value.into());
                        m.model_source = Some("announced".into());
                    }
                    _ => {
                        // Condition voulue persistante : rejouée à chaque
                        // spawn (reconcile post-handshake), pas seulement
                        // au prochain — sinon perdue au second réveil.
                        m.desired_config.insert(config_id.into(), value.into());
                    }
                }
                (m.config_options.clone(), modelish)
            };
            // Mode/modèle demandés pendant le spawn : apply_spawn_config
            // ne doit pas ré-imposer la valeur de création par-dessus.
            if config_id == "mode" {
                self.note_spawn_user_config("mode");
            } else if modelish {
                self.note_spawn_user_config("model");
            }
            self.save_meta();
            self.emit(EventKind::sys(
                "opt_stored",
                serde_json::json!({ "id": config_id, "value": value }),
                format!("{config_id}={value} stored — applied on resume"),
            ));
            self.emit(EventKind::ConfigOptions { options: opts });
            return Ok(());
        }
        self.set_config_option_live(config_id, value, report)
            .await
            .map(|_| ())
    }

    /// Corps live de `set_config_option` (garde-fou de résolution +
    /// push) — voir `set_mode_live` : les rejeux internes et
    /// `set_model_live` l'appellent pendant que `spawning` est vrai,
    /// la barrière « park » est passée en amont.
    /// Retourne la `current_value` rapportée par l'agent pour cette
    /// clé quand sa réponse joint les configOptions (None sinon —
    /// #471 : la valeur demandée n'est pas nécessairement celle
    /// retenue).
    pub(super) async fn set_config_option_live(
        &self,
        config_id: &str,
        value: &str,
        report: bool,
    ) -> Result<Option<String>> {
        // Garde-fou : si le configId est annoncé dans config_options avec
        // une liste, la valeur est résolue contre elle (exact, casse,
        // préfixe univoque) — jamais de valeur absente de la liste envoyée
        // à l'agent. ConfigId non annoncé/liste vide → passthrough : la
        // spec interdit un configId inventé, la liste persistée peut être
        // périmée après une maj de l'agent — l'agent fait foi (les
        // valeurs connues enrichissent alors un éventuel refus).
        // Exception « model » (action explicite, report=true) : la liste
        // applicable est l'union options ACP ∪ available_models — la
        // même que l'UI propose ; une valeur hors options mais dans
        // available_models (extras du profil, ids résolus) est routée
        // vers session/set_model, son canal naturel. Les rejeux internes
        // (report=false) gardent la liste stricte des options : leurs
        // chaînes de repli (set_model…) gèrent déjà l'union.
        let opts = self.option_values(config_id);
        let modelish = report && self.is_model_config_id(config_id);
        let known = if modelish {
            self.known_config_values("model")
        } else {
            opts.clone()
        };
        let wanted = value;
        let value = if known.is_empty() {
            value.to_string()
        } else {
            match resolve_config_value(&known, value) {
                Resolve::Hit(v) => v,
                Resolve::Ambiguous(c) => {
                    let msg = format!(
                        "set_config_option {config_id} ambiguous « {value} » — candidates: {}",
                        c.join(", ")
                    );
                    if report {
                        self.emit(EventKind::Error {
                            message: msg.clone(),
                        });
                    }
                    anyhow::bail!("{msg}")
                }
                Resolve::Unknown => {
                    let msg = format!(
                        "set_config_option {config_id} unknown « {value} » — values: {}",
                        join_known(&known)
                    );
                    if report {
                        self.emit(EventKind::Error {
                            message: msg.clone(),
                        });
                    }
                    anyhow::bail!("{msg}")
                }
            }
        };
        // Modèle résolu via available_models mais absent des options ACP
        // → session/set_model (send_set_model gère meta + repli /model).
        if modelish && !opts.iter().any(|(x, _)| x == &value) {
            return self.send_set_model(&value, wanted).await;
        }
        let value = value.as_str();
        let known: Vec<String> = known.into_iter().map(|(v, _)| v).collect();
        match self.push_config_option(config_id, value).await {
            Ok(r) => Ok(r),
            Err(e) => {
                let hint = if known.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (known values: {}{})",
                        known.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
                        if known.len() > 8 { ", …" } else { "" }
                    )
                };
                let msg = format!("set_config_option {config_id}={value}: {e:#}{hint}");
                if report {
                    self.emit(EventKind::Error {
                        message: msg.clone(),
                    });
                }
                Err(e).with_context(|| msg)
            }
        }
    }

    /// Corps de `set_config_option` une fois la valeur arrêtée : envoie
    /// `session/set_config_option`, puis sync meta + event ConfigOptions
    /// au succès (et lève la retenue d'erreur pour `model`). Aucun event
    /// Error émis — l'appelant choisit sa forme de compte-rendu (Error
    /// détaillé pour l'action utilisateur, warn discret pour la
    /// ré-affirmation de respawn).
    /// Retourne la `current_value` rapportée par l'agent pour cette
    /// clé quand la réponse joint les configOptions (#471) : la
    /// valeur demandée n'est pas nécessairement celle retenue —
    /// clamp/fallback provider → meta et compte-rendu suivent le
    /// rapporté, et la divergence est signalée (`config_mismatch`).
    async fn push_config_option(&self, config_id: &str, value: &str) -> Result<Option<String>> {
        // L'agent a déjà répondu « method not found » à cette méthode
        // (claude-code-acp n'implémente pas session/set_config_option) :
        // soldé localement — les appelants rejouent par les setters
        // dédiés (set_model/set_mode) au lieu de payer un RPC voué à
        // l'échec à chaque spawn.
        if !self.config_option_supported.load(Ordering::SeqCst) {
            anyhow::bail!("session/set_config_option not supported by this agent");
        }
        let sid = self
            .meta_snapshot()
            .native_session_id
            .context("no native session id")?;
        // #471 — même borne que send_set_model : une config_option_update
        // ingérée PENDANT le RPC porte déjà le compte-rendu dans
        // meta.config_options (le handler remplace la liste). Sans
        // configOptions dans la réponse, lire cette valeur évite que
        // l'écriture optimiste ci-dessous n'écrase le rapporté —
        // y compris quand il vaut la valeur d'avant (clamp vers
        // l'ancien état = rapport, pas ambiguïté).
        let gen0 = self.config_gen.load(Ordering::SeqCst);
        let resp = match self
            .acp_request(
                "session/set_config_option",
                json!({"sessionId": sid, "configId": config_id, "value": value}),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // « method not found »/« unknown method » (-32601) →
                // l'adaptateur ne connaît pas la méthode : la capacité
                // est mémorisée pour la session (comme rename_supported
                // — un upgrade de l'agent en cours de session n'est pas
                // un cas visé).
                let msg = format!("{e:#}").to_lowercase();
                if msg.contains("method not found") || msg.contains("unknown method") {
                    self.config_option_supported.store(false, Ordering::SeqCst);
                }
                return Err(e);
            }
        };
        // L'agent joint parfois la liste configOptions COMPLÈTE dans la
        // réponse (Devin — aucun config_option_update séparé) : l'ingérer
        // évite à l'UI de garder les options de l'ANCIEN modèle — les
        // options par-modèle (thought_level, speed) changent à chaque
        // set model.
        let fresh: Vec<proto::ConfigOption> = resp
            .get("configOptions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|o| serde_json::from_value::<proto::ConfigOption>(o.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        // Fenêtre borée AVANT le fetch_add des configOptions de la
        // réponse : `notified` ne voit que les annonces ingérées pendant
        // le RPC (même règle que la configOptions de réponse).
        let notified = self.config_gen.load(Ordering::SeqCst) != gen0;
        let has_fresh = !fresh.is_empty();
        if has_fresh {
            self.config_gen.fetch_add(1, Ordering::SeqCst);
        }
        // #471 — vérité rapportée : quand la réponse joint les
        // configOptions, le `current_value` de CETTE clé est la valeur
        // réellement retenue (le RPC peut réussir tout en clamppant ou
        // substituant). Lu avant que `fresh` ne soit déplacé dans meta.
        // Sinon, une config_option_update ingérée pendant le RPC fait
        // foi — annonce autoritaire, même à valeur inchangée (un clamp
        // vers l'ancien état est un rapport comme un autre).
        let reported = fresh
            .iter()
            .find(|o| o.id == config_id || o.category == config_id)
            .map(|o| o.current_value.clone())
            .or_else(|| {
                if !notified {
                    return None;
                }
                self.meta
                    .lock()
                    .unwrap()
                    .config_options
                    .iter()
                    .find(|o| o.id == config_id || o.category == config_id)
                    .map(|o| o.current_value.clone())
            });
        // Valeur effective pour les champs canoniques meta : la
        // rapportée quand elle existe, la demandée sinon (optimiste —
        // `arm_config_verify` tranchera à la prochaine annonce ou
        // signalera l'incertitude). `desired_config` garde `value` :
        // c'est l'intention à rejouer, pas l'état.
        let effective = reported.clone().unwrap_or_else(|| value.to_string());
        // Sync la méta tout de suite — l'agent renverra sans doute un
        // config_option_update, mais l'UI doit rester cohérente même
        // s'il n'en envoie pas.
        let opts = {
            let mut m = self.meta.lock().unwrap();
            if fresh.is_empty() {
                if let Some(opt) = m.config_options.iter_mut().find(|o| o.id == config_id) {
                    // Valeur effective (rapportée si connue) — jamais
                    // la demande quand l'agent a déjà rendu un compte-rendu.
                    opt.current_value = effective.clone();
                }
            } else {
                for o in &fresh {
                    match o.id.as_str() {
                        "mode" => m.mode = Some(o.current_value.clone()),
                        // Source catalogue : current_value rapporté =
                        // valeur clampée — ne pas écraser l'uid demandé
                        // (même règle qu'au handshake).
                        "model" if m.model_source.as_deref() == Some("catalogue") => {}
                        "model" => m.model = Some(o.current_value.clone()),
                        _ => {}
                    }
                }
                m.config_options = fresh.clone();
                // Realignement catalogue (même règle qu'au handshake et
                // dans le handler ConfigOptions) : current_value
                // rapporté = valeur clampée — remettre l'uid catalogue
                // demandé, sinon l'UI et la mémoire d'effort
                // (modèle→effort) se cléent sur le mauvais id.
                if m.model_source.as_deref() == Some("catalogue") {
                    if let Some(want) = m.model.clone() {
                        if let Some(o) = m.config_options.iter_mut().find(|o| o.id == "model") {
                            o.current_value = want;
                        }
                    }
                }
            }
            // L'option peut être adressée par son id ACP ou sa catégorie
            // (« model ») — les deux comptent pour meta.model/source.
            let modelish = config_is_model(&m, config_id);
            match config_id {
                "mode" => m.mode = Some(effective.clone()),
                "model" => {
                    m.model = Some(effective.clone());
                    m.model_source = Some("announced".into());
                }
                // Sticky : rejoué à chaque spawn — un session/load qui
                // restaure la valeur persistée côté agent ne doit pas
                // perdre la condition (thought_level…).
                _ if modelish => {
                    m.model = Some(effective.clone());
                    m.model_source = Some("announced".into());
                }
                _ => {
                    m.desired_config.insert(config_id.into(), value.into());
                }
            }
            m.config_options.clone()
        };
        self.save_meta();
        // Timeline config : la valeur est appliquée côté agent —
        // écart éventuel vs dernière valeur journalisée (#447).
        self.note_config_timeline();
        // Annonce fraîche : une valeur soldée comme refus définitif peut
        // être redevenue résolvable (options par-modèle) — même logique
        // que post-handshake.
        if has_fresh {
            self.revive_rejected_config();
            // #471 — les configOptions de la réponse sont un
            // compte-rendu agent : source « rapporté » de
            // expire_config_verify.
            *self.config_reported.lock().unwrap() = fresh.clone();
            self.config_reported_gen.fetch_add(1, Ordering::SeqCst);
            // Le cache profil suit aussi les annonces portées par les
            // réponses (même mise à jour que le handler ConfigOptions).
            let agent = self.meta_snapshot().agent;
            self.caps.update_options(&agent, &opts);
        }
        self.emit(EventKind::ConfigOptions { options: opts });
        // Symétrie avec set_model : changer de modèle via
        // config_option est la même réparation — lève la
        // retenue d'erreur et relance la file si un hold tombait.
        if config_id == "model" && self.clear_error() && self.has_queued() {
            self.spawn_drain();
        }
        self.config_rejected.lock().unwrap().remove(config_id);
        // #471 — vérification post-application : la valeur rapportée
        // par les configOptions de la réponse fait foi ; à défaut la
        // prochaine annonce tranchera (config_verify) ou l'échéance
        // signalera l'incertitude. L'annonce fraîche résout aussi les
        // autres vérifications armées.
        match &reported {
            Some(r) if r.as_str() == value => {
                self.config_verify.lock().unwrap().remove(config_id);
            }
            Some(r) => {
                self.config_verify.lock().unwrap().remove(config_id);
                self.note_config_divergence(config_id, value, r);
            }
            None => self.arm_config_verify(config_id, value),
        }
        if has_fresh {
            self.check_config_verify(&fresh);
        }
        Ok(reported)
    }

    /// #471 — divergence demandée/rapportée : l'agent a accepté la
    /// valeur mais rapporte une autre `current_value` (clamp, fallback
    /// provider). Sysline honnête, dédupliquée par
    /// (clé, demandée, rapportée) — le même écart rejoué à chaque
    /// spawn via desired_config ne réémet pas. Source catalogue
    /// exclue : ses current_value sont des clamps assumés du
    /// side-channel, pas des substitutions à signaler.
    fn note_config_divergence(&self, config_id: &str, want: &str, got: &str) {
        if self.is_model_config_id(config_id)
            && self.meta.lock().unwrap().model_source.as_deref() == Some("catalogue")
        {
            return;
        }
        let key = format!("{config_id}|{want}|{got}");
        if !self.config_mismatch_seen.lock().unwrap().insert(key) {
            return;
        }
        self.emit(EventKind::sys(
            "config_mismatch",
            serde_json::json!({ "id": config_id, "want": want, "got": got }),
            format!("{config_id} «{want}» requested — agent reports «{got}»"),
        ));
    }

    /// #471 — vérification post-application : le RPC a réussi mais
    /// rien ne prouve la valeur retenue (réponse sans configOptions,
    /// ou session/set_model qui n'a pas de read-back). La prochaine
    /// annonce configOptions tranche via `check_config_verify` ; à
    /// l'échéance `expire_config_verify` signale l'incertitude au
    /// lieu de laisser croire à une confirmation. Réservé aux clés
    /// modèle — seule dont la vérité conditionne l'affichage et le
    /// spawn — et ignoré en source catalogue (current_value y sont
    /// des clamps assumés).
    fn arm_config_verify(&self, config_id: &str, want: &str) {
        if !self.is_model_config_id(config_id) {
            return;
        }
        if self.meta.lock().unwrap().model_source.as_deref() == Some("catalogue") {
            return;
        }
        let seq = self.config_verify_seq.fetch_add(1, Ordering::SeqCst) + 1;
        // Génération des rapports au moment de l'armement : à
        // l'échéance, seul un config_reported postérieur peut juger la
        // demande — un rapport périmé reste une incertitude, pas une
        // divergence.
        let reported_gen = self.config_reported_gen.load(Ordering::SeqCst);
        self.config_verify.lock().unwrap().insert(
            config_id.to_string(),
            ConfigVerify {
                want: want.to_string(),
                reported_gen,
                seq,
            },
        );
        // Fenêtre de vérification : 15 s en production, courte sous
        // test (les tests unitaires exercent l'expiration réelle).
        const VERIFY_TTL: std::time::Duration = if cfg!(test) {
            std::time::Duration::from_millis(300)
        } else {
            std::time::Duration::from_secs(15)
        };
        if let Some(s) = self.me.upgrade() {
            let cid = config_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(VERIFY_TTL).await;
                s.expire_config_verify(&cid, seq);
            });
        }
    }

    /// Échéance d'une vérification post-application (#471) : la
    /// valeur demandée n'a jamais été confirmée ni contredite par une
    /// annonce configOptions. Encore due (pending/desired à la même
    /// valeur) → la tentative à venir ré-armera sa propre vérification,
    /// rien à signaler. L'échéance tranche sur la valeur COURANTE :
    /// une annonce arrivée dans la fenêtre entre la lecture du
    /// rapporté et l'armement a déjà fait foi dans meta sans passer
    /// par `check_config_verify` — `== want` = confirmée tardivement
    /// (silencieux), rapport postérieur à l'armement ≠ `want` =
    /// divergence tardive, rapport inchangé depuis l'armement, vide ou
    /// clé sans canal de rapport = aucune preuve postérieure
    /// (incertitude honnête, config_unverified dédupliqué).
    fn expire_config_verify(&self, config_id: &str, seq: u64) {
        let entry = {
            let mut v = self.config_verify.lock().unwrap();
            match v.get(config_id) {
                Some(e) if e.seq == seq => v.remove(config_id),
                _ => None,
            }
        };
        let Some(entry) = entry else {
            return;
        };
        let want = entry.want.as_str();
        let reported_gen = entry.reported_gen;
        {
            let m = self.meta.lock().unwrap();
            if m.pending_config.contains_key(config_id)
                || m.desired_config.get(config_id).map(String::as_str) == Some(want)
            {
                return;
            }
        }
        // Le « rapporté » vient des annonces AGENT (config_reported) —
        // jamais de meta.config_options : l'écriture optimiste d'un
        // RPC sans read-back y dépose la valeur demandée et ferait
        // croire à une confirmation (`got == want` sans preuve).
        // Option absente = l'agent ne rapporte PAS cette clé (canal
        // structurellement inexistant) — pas un motif pour se taire :
        // la demande reste non vérifiable et doit le dire.
        let got = {
            let r = self.config_reported.lock().unwrap();
            r.iter()
                .find(|o| o.id == config_id || o.category == config_id)
                .map(|o| o.current_value.clone())
        };
        // `== want` = confirmé (silencieux). Divergence = UNIQUEMENT
        // sur un rapport postérieur à l'armement : un rapport périmé
        // (deux changements silencieux consécutifs) ou une clé sans
        // canal ne prouvent rien → incertitude honnête, dédupliquée
        // comme config_mismatch.
        let fresh_divergence = match &got {
            Some(g) if g.as_str() != want && !g.is_empty() => {
                (self.config_reported_gen.load(Ordering::SeqCst) != reported_gen).then(|| g.clone())
            }
            _ => None,
        };
        if let Some(g) = fresh_divergence {
            self.note_config_divergence(config_id, want, &g);
            return;
        }
        if got.as_deref() == Some(want) {
            return;
        }
        let key = format!("unverified|{config_id}|{want}");
        if self.config_mismatch_seen.lock().unwrap().insert(key) {
            self.emit(EventKind::sys(
                "config_unverified",
                serde_json::json!({ "id": config_id, "want": want }),
                format!("{config_id} «{want}» applied — agent reports no current value to verify"),
            ));
        }
    }

    /// #471 — une annonce configOptions fraîche (handshake,
    /// config_option_update, réponse set_config_option) départage la
    /// valeur demandée de la valeur réellement rapportée pour chaque
    /// vérification armée. Clé couverte = soldée : `current_value`
    /// identique à la demande = confirmation silencieuse ; écart =
    /// sysline `config_mismatch` (meta déjà alignée sur le rapporté
    /// par les handlers d'annonce). Clé encore due (pending/desired à
    /// la même valeur) : son application est en file — le compte-rendu
    /// appartiendra à sa propre tentative, pas de verdict prématuré.
    pub(super) fn check_config_verify(&self, options: &[proto::ConfigOption]) {
        let armed: Vec<(String, String, u64)> = {
            let v = self.config_verify.lock().unwrap();
            v.iter()
                .map(|(k, e)| (k.clone(), e.want.clone(), e.seq))
                .collect()
        };
        if armed.is_empty() {
            return;
        }
        let due: std::collections::HashSet<String> = {
            let m = self.meta.lock().unwrap();
            armed
                .iter()
                .filter(|(k, w, _)| {
                    // pending = demande brute encore en file (spawn en
                    // cours) — sa propre tentative ré-armera ; desired =
                    // intention collante à la même valeur résolue.
                    m.pending_config.contains_key(k)
                        || m.desired_config.get(k).map(String::as_str) == Some(w.as_str())
                })
                .map(|(k, _, _)| k.clone())
                .collect()
        };
        for (k, want, seq) in armed {
            if due.contains(&k) {
                continue;
            }
            let Some(o) = options.iter().find(|o| o.id == k || o.category == k) else {
                continue;
            };
            // Soldée — retire seulement si la même génération est
            // encore armée (un ré-armement concurrent garde sa
            // propre échéance).
            {
                let mut v = self.config_verify.lock().unwrap();
                if v.get(&k).map(|e| e.seq) == Some(seq) {
                    v.remove(&k);
                }
            }
            let got = o.current_value.clone();
            if got != want {
                self.note_config_divergence(&k, &want, &got);
            }
        }
    }

    /// Re-pousse les conditions PAR-MODÈLE (`desired_config` + reliquats
    /// `pending_config` hors model/mode) APRÈS `apply_spawn_config` : le
    /// set model final fait retomber les options par-modèle
    /// (thought_level…) à leur défaut chez certains agents — vérifié par
    /// sonde, même à valeur identique — ce qui écraserait le niveau
    /// rejoué par le drain pending_config du handshake. Best-effort :
    /// valeur déjà rapportée → skip ; refus définitif → soldé comme au
    /// drain ; transitoire → re-pend en pending_config (desired_config
    /// de toute façon rejouera au prochain spawn).
    pub async fn replay_model_scoped_config(&self) {
        let entries: Vec<(String, String)> = {
            let m = self.meta.lock().unwrap();
            // BTreeMap = ordre déterministe ; desired_config PRIME sur
            // pending_config (la valeur « collante » prime sur un
            // reliquat de replay).
            let mut map = std::collections::BTreeMap::new();
            for (k, v) in m.pending_config.iter() {
                if k != "model" && k != "mode" {
                    map.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in m.desired_config.iter() {
                map.insert(k.clone(), v.clone());
            }
            map.into_iter().collect()
        };
        if entries.is_empty() {
            return;
        }
        let cfg_gen0 = self.config_gen.load(Ordering::SeqCst);
        for (k, v) in entries {
            // Déjà à la valeur voulue : le drain ou un set live l'a posée
            // et le set model final n'a pas écrasé — rien à refaire.
            let reported = {
                self.meta
                    .lock()
                    .unwrap()
                    .config_options
                    .iter()
                    .find(|o| o.id == k)
                    .map(|o| o.current_value.clone())
            };
            if reported.as_deref() == Some(v.as_str()) || self.config_rejected_has(&k, &v) {
                continue;
            }
            // Rejeu interne : silencieux — l'échec est soldé ici
            // (refus définitif / re-pend) avec son propre event.
            match self.set_config_option_quiet(&k, &v).await {
                Ok(()) => {
                    self.config_rejected.lock().unwrap().remove(&k);
                }
                Err(e) => {
                    let fresh = self.config_gen.load(Ordering::SeqCst) != cfg_gen0;
                    if fresh && is_resolution_error(&format!("{e:#}")) {
                        // Même solde que le drain : valeur hors liste
                        // annoncée — marque le refus pour ne pas
                        // re-boucler à chaque spawn.
                        let mut rej = self.config_rejected.lock().unwrap();
                        if rej.get(&k).map(String::as_str) != Some(v.as_str()) {
                            rej.insert(k.clone(), v.clone());
                            drop(rej);
                            self.emit(EventKind::sys(
                                "config_dropped",
                                serde_json::json!({
                                    "id": k, "value": v, "err": format!("{e:#}"),
                                }),
                                format!(
                                    "config {k}={v} dropped — definitive agent refusal \
                                     (value outside announced list): {e:#}"
                                ),
                            ));
                        }
                    } else {
                        self.emit(EventKind::Error {
                            message: format!("deferred config {k}={v}: {e:#}"),
                        });
                        // Re-pend : la valeur reste due — retentée au
                        // prochain spawn (desired_config la rejouera de
                        // toute façon, pending couvre les valeurs
                        // ré-armées par revive_rejected_config).
                        // entry().or_insert : une intention externe plus
                        // récente a pu parquer pour cette clé pendant le
                        // RPC — ne pas l'écraser avec l'ancienne.
                        self.meta
                            .lock()
                            .unwrap()
                            .pending_config
                            .entry(k)
                            .or_insert(v);
                    }
                }
            }
        }
    }

    /// Option daemon-side `ac.<key>` (préfixe déjà consommé) — override
    /// de session persisté en `compact.json`, effectif immédiatement
    /// (compact_policy relit l'override à chaque usage_update).
    ///   `ac.compact_enabled`      on|off|inherit (défaut|auto|vide = hérité)
    ///   `ac.compact_at_tokens`    N|0 (règle off)|off (hérité)
    ///   `ac.compact_at_pct`       0<p≤1|0 (règle off)|off (hérité)
    ///   `ac.compact_timeout_secs` N (garde-fou de la retenue, #461)|0 (borne par défaut)|off (hérité)
    /// Écriture disque AVANT la mutation mémoire : une erreur est un
    /// no-op réel (pas d'override actif non persisté). Puis reset de la
    /// baseline live : si le seuil franchi était déjà dépassé (compact
    /// réarmé, seuil durci), le prochain usage_update compte comme un
    /// franchissement — sinon `was` resterait vrai pour toujours.
    fn set_daemon_option(&self, key: &str, value: &str) -> Result<()> {
        // Le guard tient toute l'opération : deux setcfg concurrents ne
        // peuvent laisser mémoire et compact.json diverger (dernier
        // swap = dernier rename, dans le même ordre).
        let mut guard = self.compact_override.lock().unwrap();
        let mut o = guard.clone();
        match key {
            "compact_enabled" => o.enabled = parse_on_off_opt(value)?,
            "compact_at_tokens" => o.at_tokens = parse_opt_u64(value)?,
            "compact_at_pct" => o.at_pct = parse_opt_pct(value)?,
            "compact_timeout_secs" => o.timeout_secs = parse_opt_u64(value)?,
            _ => anyhow::bail!("unknown daemon option: ac.{key}"),
        }
        // .tmp + rename : pas de compact.json tronqué si le démon meurt
        // en pleine écriture (même convention que pinned.json).
        let tmp = self.dir.join("compact.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&o)?)
            .context("compact.json unreadable for writing")?;
        std::fs::rename(&tmp, self.dir.join("compact.json"))?;
        *guard = o;
        drop(guard);
        self.usage_seen
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let eff = self.compact_policy();
        self.emit(EventKind::sys(
            "compact_policy",
            serde_json::json!({
                "key": key, "value": value,
                "enabled": eff.enabled,
                "at_tokens": eff.at_tokens,
                "at_pct": eff.at_pct,
                "timeout_secs": eff.timeout_secs,
            }),
            format!(
                "ac.{key}={value} — effective compact threshold: {}",
                describe_policy(&eff)
            ),
        ));
        Ok(())
    }

    /// /clear : journal + blobs vidés, méta recalée pour une session
    /// native neuve (native_id None — si le respawn échoue, un resume
    /// ultérieur ne rechargerait pas l'ancien contexte par surprise).
    /// L'agent doit déjà être arrêté (kill_for_respawn).
    pub fn clear_context(&self) -> Result<()> {
        // Stampe la génération courante : les steers en vol capturés
        // avant ce clear sont abandonnés (contexte disparu) au lieu
        // d'être remis en file — les respawns à contexte préservé
        // (sleep, override) ne passent pas par ici (#469 review).
        self.note_context_reset();
        // Fragments d'un tour interrompu et demandes en attente de
        // l'ancien contexte : ils n'ont plus de sens après le reset.
        self.cur_text.lock().unwrap().take();
        self.tool_calls.lock().unwrap().clear();
        self.tool_context.lock().unwrap().clear();
        self.pending_agent.lock().unwrap().clear();
        self.reset_text_anchor();
        // Prévient les abonnés AVANT le reset : émis dans l'ancienne
        // numérotation (dernier seq +1), il passe leur filtre et leur
        // fait jeter l'état affiché — sinon les events du nouveau
        // cycle (seqs reparties à 1) seraient droppés comme déjà vus.
        self.emit_ephemeral(EventKind::SessionCleared {});
        self.journal.reset(&self.dir)?;
        {
            let mut m = self.meta.lock().unwrap();
            m.native_session_id = None;
            m.context_used = None;
        }
        self.save_meta();
        // Consommation du cycle effacé (#520) — après le reset journal
        // pour que l'event parte dans la nouvelle numérotation.
        self.reset_consumption();
        self.emit(EventKind::sys(
            "context_cleared",
            serde_json::json!({}),
            "context cleared — new agent session",
        ));
        // Les étapes de la tâche appartiennent au cycle effacé — vidé
        // après le reset journal (l'event `steps` repart dans le
        // journal frais pour resynchroniser les clients live).
        self.clear_steps();
        Ok(())
    }

    /// Charge `compact.json` (override session du seuil compact) —
    /// absent/vide/illisible → CompactPartial vide (héritage intégral),
    /// un fichier corrompu n'empêche pas l'ouverture. Les valeurs hors
    /// borne (édit manuel) sont neutralisées à la lecture via apply_to
    /// — un warn ici les signale, pareil que pour le TOML. Appelé par
    /// `Session::open`.
    pub(super) fn open_compact_override(dir: &std::path::Path) -> Mutex<CompactPartial> {
        let o: CompactPartial = std::fs::read_to_string(dir.join("compact.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(v) = o.at_pct {
            if !(0.0..=1.0).contains(&v) {
                tracing::warn!(
                    "{}: compact.json at_pct={v} out of range (0<p≤1) — % rule ignored",
                    dir.display()
                );
            }
        }
        Mutex::new(o)
    }

    /// Ré-applique un instantané de capacités frais (probe
    /// `refresh_agent_caps`) : les LISTES annoncées sont remplacées
    /// (available_modes/models, options de chaque configId) mais la
    /// valeur courante de la session est conservée — `current_value`
    /// et `meta.mode`/`meta.model` sont un état par session que le
    /// spawn jetable ne connaît pas. `extra_models` = compléments
    /// d'annonce du profil (idem au handshake, agent.rs) : fusionnés
    /// à la liste de modèles pour ne pas perdre les valeurs hors
    /// annonce ACP (ex. opus de claude) à chaque re-sonde.
    /// Push ConfigOptions aux abonnés quand les options ont bougé.
    /// Retour : vrai si la méta a changé.
    pub fn apply_caps(&self, caps: &proto::AgentCaps, extra_models: &[String]) -> bool {
        let (changed, opts) = {
            let mut m = self.meta.lock().unwrap();
            let mut changed = false;
            let modes: Vec<String> = caps.modes.iter().map(|o| o.value.clone()).collect();
            if !modes.is_empty() && m.available_modes != modes {
                m.available_modes = modes;
                changed = true;
            }
            // Annonce models non vide → remplacement + extras du
            // profil (même fusion qu'au handshake) ; annonce vide →
            // ignorée, les extras seuls ne reconstituent pas une
            // liste (l'agent n'a simplement rien annoncé ce coup-là).
            if !caps.models.is_empty() {
                let mut models: Vec<String> = caps.models.iter().map(|o| o.value.clone()).collect();
                for v in extra_models {
                    if !models.contains(v) {
                        models.push(v.clone());
                    }
                }
                if m.available_models != models {
                    m.available_models = models;
                    changed = true;
                }
            }
            for co in &caps.config_options {
                match m.config_options.iter_mut().find(|o| o.id == co.id) {
                    // Nouvelle annonce pour un configId inconnu : entrée
                    // complète (son current_value est le meilleur indice).
                    None => {
                        m.config_options.push(co.clone());
                        changed = true;
                    }
                    // ConfigId connu : seule la liste des options est
                    // rafraîchie — la valeur courante reste celle que la
                    // session a rapportée/choisie.
                    Some(o) => {
                        if o.options != co.options || o.name != co.name || o.category != co.category
                        {
                            o.name = co.name.clone();
                            o.category = co.category.clone();
                            o.options = co.options.clone();
                            changed = true;
                        }
                    }
                }
            }
            (changed, m.config_options.clone())
        };
        if !changed {
            return false;
        }
        self.save_meta();
        if !opts.is_empty() {
            self.emit(EventKind::ConfigOptions { options: opts });
        }
        true
    }
}

/// Options `(value, name)` de la configOption matchant `config_id`
/// (`id` ou `category`), sur une méta déjà verrouillée.
fn option_values_of(m: &proto::SessionMeta, config_id: &str) -> Vec<(String, String)> {
    m.config_options
        .iter()
        .find(|o| o.id == config_id || o.category == config_id)
        .map(|o| {
            o.options
                .iter()
                .map(|x| (x.value.clone(), x.name.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Vrai si `config_id` désigne l'option modèle : id/catégorie
/// « model » littéral, ou alias d'une configOption model (id ou
/// catégorie « model ») — même règle que le comptage meta.model.
fn config_is_model(m: &proto::SessionMeta, config_id: &str) -> bool {
    config_id == "model"
        || m.config_options.iter().any(|o| {
            (o.id == config_id || o.category == config_id)
                && (o.id == "model" || o.category == "model")
        })
}

/// Résolution tolérante d'une valeur de config contre la liste annoncée
/// par l'agent (`(value, name affiché)`). Ordre : exact sur `value` →
/// égalité insensible à la casse sur `value`/`name` → préfixe insensible
/// à la casse (Hit si un seul candidat, Ambiguous sinon) → Unknown.
#[derive(Debug, PartialEq)]
pub(super) enum Resolve {
    Hit(String),
    Ambiguous(Vec<String>),
    Unknown,
}

pub(super) fn resolve_config_value(known: &[(String, String)], want: &str) -> Resolve {
    if let Some((v, _)) = known.iter().find(|(v, _)| v == want) {
        return Resolve::Hit(v.clone());
    }
    let w = want.to_ascii_lowercase();
    let eq: Vec<String> = known
        .iter()
        .filter(|(v, n)| v.to_ascii_lowercase() == w || n.to_ascii_lowercase() == w)
        .map(|(v, _)| v.clone())
        .collect();
    if eq.len() == 1 {
        return Resolve::Hit(eq[0].clone());
    }
    if !eq.is_empty() {
        return Resolve::Ambiguous(eq);
    }
    let pre: Vec<String> = known
        .iter()
        .filter(|(v, n)| {
            v.to_ascii_lowercase().starts_with(&w) || n.to_ascii_lowercase().starts_with(&w)
        })
        .map(|(v, _)| v.clone())
        .collect();
    match pre.len() {
        0 => Resolve::Unknown,
        1 => Resolve::Hit(pre[0].clone()),
        _ => Resolve::Ambiguous(pre),
    }
}

/// Vrai si le message est une erreur de RÉSOLUTION du garde-fou
/// (valeur absente ou ambiguë dans la liste annoncée) — refus
/// définitif : retenter à l'identique ne changera rien tant que
/// l'agent n'annonce pas d'autres options. Un Invalid params ACP ou
/// une erreur transport n'a pas ces marqueurs → transitoire.
pub(super) fn is_resolution_error(msg: &str) -> bool {
    (msg.contains("unknown") || msg.contains("ambiguous"))
        && msg.contains('«')
        && (msg.contains("— values:") || msg.contains("— candidates:"))
}

/// « a, b, c, … » — tronqué à 8 entrées pour les messages d'erreur.
fn join_known(known: &[(String, String)]) -> String {
    let mut vals: Vec<&str> = known.iter().map(|(v, _)| v.as_str()).collect();
    vals.dedup();
    let mut s = vals.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
    if vals.len() > 8 {
        s.push_str(", …");
    }
    s
}

/// `on|true|1|yes` → vrai ; `off|false|0|no` → faux.
fn parse_on_off(v: &str) -> Result<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => anyhow::bail!("expected boolean (on|off), got « {v} »"),
    }
}

/// `on|off` → Some(bool) ; `inherit|default|auto|` → None = retour à
/// l'hérité (global/agent). Réservé à `ac.compact_enabled` : pour les
/// seuils, « off » vaut déjà « hérité » via parse_opt_* et « 0 »
/// décoche la règle — ici « off » doit rester « désactivé »
/// (Some(false)), le retrait d'override passe par inherit.
fn parse_on_off_opt(v: &str) -> Result<Option<bool>> {
    let v = v.trim();
    if matches!(
        v.to_ascii_lowercase().as_str(),
        "inherit" | "default" | "auto" | ""
    ) {
        return Ok(None);
    }
    parse_on_off(v).map(Some)
}

/// `off|none|` → None (retour à l'hérité) ; `0` → Some(0) = règle
/// désactivée (« décocher » le seuil hérité) ; sinon entier > 0.
fn parse_opt_u64(v: &str) -> Result<Option<u64>> {
    let v = v.trim();
    if matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "") {
        return Ok(None);
    }
    let n: u64 = v
        .parse()
        .with_context(|| format!("expected integer, got « {v} »"))?;
    Ok(Some(n))
}

/// `off|none|` → None (hérité) ; `0` → règle % désactivée ; sinon ]0,1].
fn parse_opt_pct(v: &str) -> Result<Option<f64>> {
    let v = v.trim();
    if matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "") {
        return Ok(None);
    }
    let p: f64 = v
        .parse()
        .with_context(|| format!("expected fraction (0≤p≤1), got « {v} »"))?;
    if !(0.0..=1.0).contains(&p) {
        anyhow::bail!("percentage out of range (0≤p≤1): {p}");
    }
    Ok(Some(p))
}

/// Libellé lisible du seuil effectif pour les accusés `ac.*`.
fn describe_policy(p: &CompactPolicy) -> String {
    if !p.enabled {
        return "disabled".into();
    }
    match (p.at_tokens, p.at_pct) {
        (None, None) => "active but no threshold set (inert)".into(),
        (t, pct) => [
            t.map(|n| format!("{n} tokens")),
            pct.map(|f| format!("{}%", (f * 100.0).round() as u64)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" or "),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_resolution_error, join_known, resolve_config_value, Resolve};

    fn known(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(v, n)| (v.to_string(), n.to_string()))
            .collect()
    }

    #[test]
    fn resolution_error_is_definitive_only() {
        // Garde-fou de résolution (valeur hors liste / ambiguë) → définitif.
        assert!(is_resolution_error(
            "set_config_option model unknown « swe-2-flash-max » — values: swe-2-medium"
        ));
        assert!(is_resolution_error(
            "ambiguous model « swe » — candidates: swe-2-high, swe-2-low"
        ));
        assert!(is_resolution_error(
            "unknown mode « yolo » — values: normal, plan"
        ));
        // Transitoire : transport, agent pas prêt, Invalid params ACP.
        assert!(!is_resolution_error("no native session id"));
        assert!(!is_resolution_error(
            "session/set_model: Invalid params: unknown model"
        ));
        assert!(!is_resolution_error("agent exited"));
        // « inconnu » sans la signature complète (ex. option daemon) → pas
        // assimilé : trop fragile pour un drop définitif.
        assert!(!is_resolution_error("unknown daemon option: ac.foo"));
        assert!(!is_resolution_error("valeur inconnue"));
    }

    #[test]
    fn resolve_exact() {
        let k = known(&[("swe-2-high", "SWE-2 High"), ("adaptive", "Adaptive")]);
        assert_eq!(
            resolve_config_value(&k, "adaptive"),
            Resolve::Hit("adaptive".into())
        );
        // L'exact prime même si c'est aussi un préfixe d'une autre valeur.
        let k2 = known(&[("swe-2", ""), ("swe-2-high", "")]);
        assert_eq!(
            resolve_config_value(&k2, "swe-2"),
            Resolve::Hit("swe-2".into())
        );
    }

    #[test]
    fn resolve_case_insensitive() {
        let k = known(&[("swe-2-high", "SWE-2 High"), ("adaptive", "")]);
        assert_eq!(
            resolve_config_value(&k, "SWE-2-High"),
            Resolve::Hit("swe-2-high".into())
        );
        // Égalité sur le nom affiché.
        assert_eq!(
            resolve_config_value(&k, "swe-2 high"),
            Resolve::Hit("swe-2-high".into())
        );
    }

    #[test]
    fn resolve_prefix() {
        // Préfixe univoque → résolu ("swe-2" → "swe-2-high" quand la liste
        // ACP n'annonce que cette variante).
        let k = known(&[
            ("swe-2-high", ""),
            ("adaptive", ""),
            ("claude-fable-5-1-medium", ""),
        ]);
        assert_eq!(
            resolve_config_value(&k, "swe-2"),
            Resolve::Hit("swe-2-high".into())
        );
        assert_eq!(
            resolve_config_value(&k, "SWE-2"),
            Resolve::Hit("swe-2-high".into())
        );
        // Préfixe univoque sur le nom affiché.
        let k2 = known(&[
            ("gpt-6[medium]", "GPT 6 medium"),
            ("gpt-6[high]", "GPT 6 high"),
        ]);
        assert_eq!(
            resolve_config_value(&k2, "gpt 6 m"),
            Resolve::Hit("gpt-6[medium]".into())
        );
    }

    #[test]
    fn resolve_ambiguous() {
        let k = known(&[("swe-2-high", ""), ("swe-2-medium", ""), ("adaptive", "")]);
        assert_eq!(
            resolve_config_value(&k, "swe-2"),
            Resolve::Ambiguous(vec!["swe-2-high".into(), "swe-2-medium".into()])
        );
        // Ambiguïté possible aussi via le préfixe sur le nom affiché.
        let k2 = known(&[("m-a", "SWE Max"), ("m-b", "SWE Medium")]);
        assert_eq!(
            resolve_config_value(&k2, "swe"),
            Resolve::Ambiguous(vec!["m-a".into(), "m-b".into()])
        );
    }

    #[test]
    fn resolve_unknown() {
        let k = known(&[("swe-2-high", ""), ("adaptive", "")]);
        assert_eq!(resolve_config_value(&k, "gpt-9"), Resolve::Unknown);
        // Liste vide = pas de résolution possible (passthrough côté appelant).
        assert_eq!(resolve_config_value(&[], "x"), Resolve::Unknown);
    }

    /// Session morte : la mémorisation pending reste permissive — la
    /// valeur demandée est stockée BRUTE même si les options de
    /// l'agent sont annoncées (la liste peut être périmée tant que
    /// l'agent n'a pas re-parlé) ; la résolution contre les options
    /// fraîches intervient au replay, pas au store.
    #[tokio::test]
    async fn dead_session_pending_stays_raw() {
        let (s, _dir) = crate::session::tests::tmp_session("resolve-pending");
        {
            let mut m = s.meta.lock().unwrap();
            m.config_options = vec![proto::ConfigOption {
                id: "model".into(),
                current_value: "adaptive".into(),
                options: vec![
                    proto::ConfigOpt {
                        value: "adaptive".into(),
                        ..Default::default()
                    },
                    proto::ConfigOpt {
                        value: "swe-2-high".into(),
                        name: "SWE-2 High".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }];
        }
        s.set_model("swe-2").await.unwrap();
        let m = s.meta_snapshot();
        assert_eq!(
            m.pending_config.get("model").map(|x| x.as_str()),
            Some("swe-2")
        );
        // Id inconnu de la liste annoncée : même permissivité à mort —
        // c'est le replay (agent vivant, options fraîches) qui fera la
        // garde, pas le store.
        s.set_config_option("model", "gpt-9").await.unwrap();
        let m = s.meta_snapshot();
        assert_eq!(
            m.pending_config.get("model").map(|x| x.as_str()),
            Some("gpt-9")
        );
    }

    #[test]
    fn join_known_truncates() {
        let k = known(&[
            ("a", ""),
            ("b", ""),
            ("c", ""),
            ("d", ""),
            ("e", ""),
            ("f", ""),
            ("g", ""),
            ("h", ""),
            ("i", ""),
        ]);
        assert_eq!(join_known(&k), "a, b, c, d, e, f, g, h, …");
        assert_eq!(join_known(&k[..2]), "a, b");
    }
}
