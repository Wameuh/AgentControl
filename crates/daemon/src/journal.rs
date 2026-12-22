//! Journal append-only par session : events.jsonl + blobs/.
//! Index en mémoire seq -> offset octet (~16 o/evt) : les lectures sont en
//! seek direct, pas de scan complet. Compaction possible en gardant la queue.

use anyhow::{Context, Result};
use proto::{Event, EventKind};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::info;

struct Inner {
    file: File,
    /// (seq, offset de début de ligne) — trié par seq croissant.
    /// Supporte les trous (après compaction) via recherche binaire.
    offsets: Vec<(u64, u64)>,
    /// Position de fin de fichier (prochain offset d'écriture).
    end: u64,
    last_seq: u64,
    /// Génération du journal : incrémentée par `reset()`. Les seqs
    /// seules ne suffisent pas à détecter un vidage (le nouveau
    /// journal peut déjà dépasser l'ancien `last_seq` vu côté
    /// subscriber) — la génération le fait sans ambiguïté. Volatile :
    /// elle n'a de sens que dans la durée de vie du démon.
    gen: u64,
}

pub struct Journal {
    inner: Mutex<Inner>,
}

/// Résultat du scan « premier post » : le journal ne garde que le
/// cycle courant, mais la compaction peut avoir coupé la tête —
/// présenter le premier `user_message` restant comme « premier »
/// serait un faux.
pub enum FirstPost {
    /// Premier `user_message` du cycle (seq/ts/texte intacts).
    Found(Box<Event>),
    /// La tête du journal a été supprimée par la compaction.
    Truncated,
    /// Pas de `user_message` dans la fenêtre scannée.
    Empty,
}

impl Journal {
    /// Ouvre (ou crée) events.jsonl : un seul scan pour bâtir l'index.
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("events.jsonl");
        let mut offsets = Vec::new();
        let mut last_seq = 0u64;
        let mut end = 0u64;
        if path.exists() {
            let f = File::open(&path)?;
            let mut r = BufReader::new(f);
            let mut line = String::new();
            loop {
                let start = end;
                line.clear();
                let n = r.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                if !line.trim().is_empty() {
                    if let Ok(ev) = serde_json::from_str::<Event>(&line) {
                        offsets.push((ev.seq, start));
                        last_seq = ev.seq;
                    }
                }
                end += n as u64;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            inner: Mutex::new(Inner {
                file,
                offsets,
                end,
                last_seq,
                gen: 0,
            }),
        })
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.lock().unwrap().last_seq
    }

    /// Génération courante — voir `Inner::gen`.
    pub fn gen(&self) -> u64 {
        self.inner.lock().unwrap().gen
    }

    /// Ajoute un événement. Doit être suivi d'un broadcast.
    pub fn append(&self, kind: EventKind) -> Result<Event> {
        let mut g = self.inner.lock().unwrap();
        let ev = Event {
            seq: g.last_seq + 1,
            ts: proto::now_iso(),
            externalized: None,
            kind,
        };
        let mut line = serde_json::to_string(&ev)?;
        line.push('\n');
        let off = g.end;
        g.offsets.push((ev.seq, off));
        g.file.write_all(line.as_bytes())?;
        g.file.flush()?;
        g.end += line.len() as u64;
        g.last_seq = ev.seq;
        Ok(ev)
    }

    /// Ouvre un handle de lecture positionné à `offset` et lit les events
    /// jusqu'à `stop_before` (exclu) ou EOF.
    fn read_from(dir: &Path, offset: u64, stop_before: u64, cap: usize) -> Result<Vec<Event>> {
        let path = dir.join("events.jsonl");
        let mut f = File::open(&path)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut out = Vec::new();
        for line in BufReader::new(f).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<Event>(&line) {
                if ev.seq >= stop_before {
                    break;
                }
                out.push(ev);
                if out.len() >= cap {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Les `limit` derniers événements avec seq < before_seq
    /// (before_seq None/0 → depuis la fin).
    pub fn read_page(
        &self,
        dir: &Path,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let before = before_seq.filter(|b| *b > 0).unwrap_or(u64::MAX);
        let (start_off, n) = {
            let g = self.inner.lock().unwrap();
            if g.offsets.is_empty() {
                // Index mémoire vide (session chargée au boot du démon,
                // jamais ré-indexée) → scan complet du journal.
                drop(g);
                let v = Self::read_from(dir, 0, before, usize::MAX)?;
                let keep = v.len().saturating_sub(limit);
                return Ok(v.into_iter().skip(keep).collect());
            }
            // nb d'events avec seq < before
            let n = g.offsets.partition_point(|(s, _)| *s < before);
            let start = n.saturating_sub(limit);
            let off = if start < n {
                g.offsets[start].1
            } else {
                return Ok(vec![]);
            };
            (off, n - start)
        };
        Self::read_from(dir, start_off, before, n)
    }

    /// L'event de seq EXACTE, ou None s'il n'est plus dans le journal
    /// (trou de compaction, journal vidé, seq jamais atteint) — lookup
    /// direct par l'index, utilisé par les épinglés pour vérifier que
    /// leur ancre est encore vivante.
    pub fn get(&self, dir: &Path, seq: u64) -> Result<Option<Event>> {
        let off = {
            let g = self.inner.lock().unwrap();
            if g.offsets.is_empty() {
                // Index vide (défensif — voir read_page) → scan complet.
                drop(g);
                return Ok(Self::read_from(dir, 0, u64::MAX, usize::MAX)?
                    .into_iter()
                    .find(|e| e.seq == seq));
            }
            let i = g.offsets.partition_point(|(s, _)| *s < seq);
            if i < g.offsets.len() && g.offsets[i].0 == seq {
                Some(g.offsets[i].1)
            } else {
                None
            }
        };
        match off {
            Some(o) => Ok(Self::read_from(dir, o, seq + 1, 1)?
                .into_iter()
                .find(|e| e.seq == seq)),
            None => Ok(None),
        }
    }

    /// Page ascendante : les `limit` événements avec seq > `after_seq`,
    /// en ordre croissant — pagination vers le présent depuis une vue
    /// ancrée en plein journal (saut vers un résultat de recherche).
    pub fn read_page_after(&self, dir: &Path, after_seq: u64, limit: usize) -> Result<Vec<Event>> {
        let start_off = {
            let g = self.inner.lock().unwrap();
            if g.offsets.is_empty() {
                // Index mémoire vide → scan complet, même repli que read_page.
                drop(g);
                let v = Self::read_from(dir, 0, u64::MAX, usize::MAX)?;
                return Ok(v
                    .into_iter()
                    .filter(|e| e.seq > after_seq)
                    .take(limit)
                    .collect());
            }
            let idx = g.offsets.partition_point(|(s, _)| *s <= after_seq);
            if idx >= g.offsets.len() {
                return Ok(vec![]);
            }
            g.offsets[idx].1
        };
        Self::read_from(dir, start_off, u64::MAX, limit)
    }

    /// Vide le journal et les blobs — utilisé quand la session se rebinde
    /// vers une AUTRE session native : l'historique local n'est plus valide
    /// et sera re-rempli par le replay de `session/load`.
    pub fn reset(&self, dir: &Path) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        let path = dir.join("events.jsonl");
        File::create(&path)?; // truncate
        g.file = OpenOptions::new().append(true).open(&path)?;
        g.offsets.clear();
        g.end = 0;
        g.last_seq = 0;
        g.gen += 1;
        let bdir = dir.join("blobs");
        if bdir.exists() {
            let _ = std::fs::remove_dir_all(&bdir);
        }
        std::fs::create_dir_all(&bdir)?;
        Ok(())
    }

    /// Premier `user_message` « utile » du journal (cycle courant) —
    /// scan de la tête en flux, borné par FIRST_POST_SCAN_MAX lignes :
    /// le journal peut faire des centaines de Mo, on ne le charge
    /// jamais entier.
    ///
    /// `session_origin` = `SessionMeta.origin` (None → session humaine).
    /// Pour une session SERVICE, le premier `user_message` est le prompt
    /// de spawn journalisé à la création (boilerplate de mission — pas
    /// un post) : on le saute et on rend le `user_message` suivant (ex.
    /// le post « [Backlog] item » de l'orchestrateur). Discriminants :
    /// le flag `spawn_prompt` posé à l'émission ; repli pour les
    /// journaux antérieurs — reconnaissables à l'absence de la clé
    /// `spawn_prompt` dans la ligne sérialisée — où un premier
    /// `user_message` portant `origin == session_origin` est assumé
    /// être ce prompt. Résidu accepté : sur un journal d'avant le flag
    /// vidé puis reposté, un post service sans `user_message` avant lui
    /// serait sauté à tort.
    ///
    /// La compaction supprime la TÊTE du fichier : sans détection, le
    /// premier `user_message` restant serait un prompt de milieu de
    /// cycle présenté comme « premier post » → Truncated dans ce cas.
    pub fn first_post(&self, dir: &Path, session_origin: Option<&str>) -> Result<FirstPost> {
        /// Le prelude d'un cycle (status/system/commands post-spawn) ne
        /// fait que quelques events — la borne est très large au-delà.
        const FIRST_POST_SCAN_MAX: usize = 4096;
        // Tête perdue à la compaction ? L'index connaît le plus petit
        // seq retenu — s'il n'est pas 1, tout le début a été coupé
        // (les seqs ne sont jamais renumérotées).
        let first_seq = self.inner.lock().unwrap().offsets.first().map(|(s, _)| *s);
        match first_seq {
            Some(1) | None => {} // tête intacte, ou index vide → le scan décide
            Some(_) => return Ok(FirstPost::Truncated),
        }
        let path = dir.join("events.jsonl");
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FirstPost::Empty),
            Err(e) => return Err(e.into()),
        };
        let mut first_seen = false;
        let mut saw_user_message = false;
        for (n, line) in BufReader::new(f).lines().enumerate() {
            if n >= FIRST_POST_SCAN_MAX {
                break;
            }
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Event>(&line) else {
                continue;
            };
            // Repli du test d'index (index jamais peuplé) : le premier
            // event du fichier n'est pas seq 1 → la tête a été coupée.
            if !std::mem::replace(&mut first_seen, true) && ev.seq != 1 {
                return Ok(FirstPost::Truncated);
            }
            if let EventKind::UserMessage {
                spawn_prompt,
                ref origin,
                ..
            } = ev.kind
            {
                // Prompt de spawn d'une session service : flag explicite,
                // ou — journaux écrits avant le flag (la clé
                // `spawn_prompt` n'existe alors pas dans la ligne) —
                // premier user_message portant l'origine de la session ;
                // jamais un « post » utile. Un UM flaggé `false` garde
                // le repli inerte → post-/clear, un post service reposté
                // en tête de journal n'est pas sauté à tort.
                let legacy_prompt = !saw_user_message
                    && !line.contains("\"spawn_prompt\"")
                    && session_origin.is_some()
                    && origin.as_deref() == session_origin;
                saw_user_message = true;
                if spawn_prompt || legacy_prompt {
                    continue;
                }
                return Ok(FirstPost::Found(Box::new(ev)));
            }
        }
        Ok(FirstPost::Empty)
    }

    /// Rattrapage borné : les events avec seq > after_seq, mais au plus les
    /// `cap` derniers ET `max_bytes` d'octets journal — les plus vieux sont
    /// comptés dans `skipped` et restent atteignables via `read_page`
    /// (pagination arrière). Un subscribe sur un after_seq très ancien ne
    /// rejoue ainsi jamais un journal entier, qui peut faire des centaines
    /// de Mo — et un journal d'events volumineux (gros diffs, longues
    /// sorties) ne explose plus le budget : le cap « events » seul
    /// laissait passer ~15 Mo pour 500 events (#269). Le 3e élément du
    /// retour = octets journal des events retenus (≈ taille fil : la
    /// trame Push n'ajoute que l'enveloppe ~session+50 o/evt).
    /// Toujours au moins un event (le plus récent) : une frame unique
    /// dépassant le budget reste indivisible sur le fil — l'exclure
    /// gèlerait le curseur pour toujours.
    pub fn read_tail(
        &self,
        dir: &Path,
        after_seq: u64,
        cap: usize,
        max_bytes: u64,
    ) -> Result<(Vec<Event>, u64, u64)> {
        let (start_off, count, skipped, bytes) = {
            let g = self.inner.lock().unwrap();
            if g.offsets.is_empty() {
                // Index mémoire vide → scan complet, même repli que
                // read_page — la sélection byte s'y fait sur la taille
                // sérialisée de chaque event (coût déjà payé par le
                // scan ; ce repli est rare : l'index est bâti à open).
                drop(g);
                let v = Self::read_from(dir, 0, u64::MAX, usize::MAX)?;
                let v: Vec<(Event, u64)> = v
                    .into_iter()
                    .filter(|e| e.seq > after_seq)
                    .map(|e| {
                        let n = serde_json::to_string(&e)
                            .map(|s| s.len() as u64 + 1)
                            .unwrap_or(0);
                        (e, n)
                    })
                    .collect();
                let mut keep_from = v.len();
                let mut b = 0u64;
                for (n, (i, (_, sz))) in v.iter().enumerate().rev().enumerate() {
                    if n >= cap || (n > 0 && b + sz > max_bytes) {
                        break;
                    }
                    b += sz;
                    keep_from = i;
                }
                let skipped = keep_from as u64;
                let events = v.into_iter().skip(keep_from).map(|(e, _)| e).collect();
                return Ok((events, skipped, b));
            }
            let idx = g.offsets.partition_point(|(s, _)| *s <= after_seq);
            if idx >= g.offsets.len() {
                return Ok((vec![], 0, 0));
            }
            // Taille d'un event = span jusqu'à l'offset suivant (le
            // dernier va jusqu'à g.end) — l'index est contigu : la
            // somme des spans du suffixe = end - offset de départ.
            let span = |i: usize| -> u64 {
                let next = if i + 1 < g.offsets.len() {
                    g.offsets[i + 1].1
                } else {
                    g.end
                };
                next.saturating_sub(g.offsets[i].1)
            };
            // Suffixe maximal : count ≤ cap ET bytes ≤ max_bytes,
            // ≥ 1 event. On remonte depuis la fin (les plus récents).
            let mut start = g.offsets.len();
            let mut b = 0u64;
            for (n, i) in (idx..g.offsets.len()).rev().enumerate() {
                let sz = span(i);
                if n >= cap || (n > 0 && b + sz > max_bytes) {
                    break;
                }
                b += sz;
                start = i;
            }
            let skipped = (start - idx) as u64;
            (g.offsets[start].1, g.offsets.len() - start, skipped, b)
        };
        let events = Self::read_from(dir, start_off, u64::MAX, count)?;
        Ok((events, skipped, bytes))
    }

    /// Si le fichier dépasse `max_bytes`, réécrit en gardant seulement les
    /// derniers `keep_bytes` (aligné sur une ligne) et reconstruit l'index.
    /// Retourne true si compacté.
    pub fn compact_if_needed(&self, dir: &Path, max_bytes: u64, keep_bytes: u64) -> Result<bool> {
        let mut g = self.inner.lock().unwrap();
        let len = g.file.metadata()?.len();
        if len <= max_bytes || g.offsets.is_empty() {
            return Ok(false);
        }
        let path = dir.join("events.jsonl");
        // Cherche le premier offset >= len - keep_bytes (aligné sur un event)
        let cutoff_seq_off = {
            let target = len.saturating_sub(keep_bytes);
            let i = g.offsets.partition_point(|(_, o)| *o < target);
            if i >= g.offsets.len() {
                return Ok(false); // un seul event énorme, on le garde
            }
            g.offsets[i].1
        };

        // Copie la queue dans un fichier temporaire puis rename atomique
        let tmp = dir.join("events.jsonl.tmp");
        {
            let mut src = File::open(&path)?;
            src.seek(SeekFrom::Start(cutoff_seq_off))?;
            let mut dst = File::create(&tmp)?;
            std::io::copy(&mut src, &mut dst)?;
            dst.flush()?;
        }
        std::fs::rename(&tmp, &path)?;

        // Rouvre le handle append + reconstruit l'index sans rescanner le JSON
        // (on connaît les seqs via l'ancien index).
        let mut new_offsets = Vec::new();
        let mut pos = 0u64;
        {
            let f = File::open(&path)?;
            let mut r = BufReader::new(f);
            let mut line = String::new();
            // seqs conservés : ceux dont l'offset >= cutoff_seq_off
            let kept: Vec<u64> = g
                .offsets
                .iter()
                .filter(|(_, o)| *o >= cutoff_seq_off)
                .map(|(s, _)| *s)
                .collect();
            let mut ki = kept.iter().peekable();
            loop {
                let start = pos;
                line.clear();
                let n = r.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                if !line.trim().is_empty() {
                    if let Some(&&seq) = ki.peek() {
                        new_offsets.push((seq, start));
                        ki.next();
                    } else if let Ok(ev) = serde_json::from_str::<Event>(&line) {
                        new_offsets.push((ev.seq, start));
                    }
                }
                pos += n as u64;
            }
        }
        let removed = g.offsets.len() - new_offsets.len();
        g.offsets = new_offsets;
        g.end = pos;
        g.file = OpenOptions::new().append(true).open(&path)?;
        info!("journal compacted: -{removed} events, {len} -> {pos} bytes");
        Ok(true)
    }
}

/// Coalescence sémantique des `tool_call_update` pour le replay
/// (subscribe) — #552 / perf-analysis C2 : ces events sont des
/// snapshots CUMULATIFS de la sortie (79 % du volume journal sur les
/// longues sessions). Le renderer n'affiche que l'état final par
/// `call_id` (event-renderers.ts : excerpt cumulatif à delta préfixe,
/// badge = dernier statut) — rejouer chaque snapshot intermédiaire
/// coûte des Ko sur le fil sans rien changer au rendu.
///
/// Par `call_id`, on ne garde que :
/// - le DERNIER update porteur de contenu (excerpt/blob/diff/diff_blob
///   ou leurs tailles — sans lui le texte accumulé final serait perdu),
/// - le DERNIER update tout court s'il est distinct (transition de
///   statut terminale, souvent SANS excerpt — le piège classique :
///   garder seulement « le dernier update » ou « le dernier porteur »
///   seuls casserait soit le statut, soit la sortie).
/// Les updates de statut transitoires et les snapshots intermédiaires
/// sont omis. Les autres kinds passent intacts, l'ordre est préservé.
///
/// Ne s'applique QU'au rattrapage subscribe (`Server::replay_tail`) :
/// la pagination `events` et `search_events` gardent le journal
/// intégral — les seqs omis ici restent des trous tolérés (un update
/// n'a pas de nœud propre, dédup par `updSeq` côté client), jamais
/// une perte d'event rendable.
pub fn coalesce_tool_updates(events: Vec<Event>) -> Vec<Event> {
    use std::collections::HashMap;
    // call_id → (index du dernier update, index du dernier porteur)
    let mut last: HashMap<&str, usize> = HashMap::new();
    let mut last_content: HashMap<&str, usize> = HashMap::new();
    for (i, ev) in events.iter().enumerate() {
        if let EventKind::ToolCallUpdate {
            call_id,
            excerpt,
            blob,
            size,
            diff,
            diff_blob,
            diff_size,
            ..
        } = &ev.kind
        {
            last.insert(call_id.as_str(), i);
            if excerpt.is_some()
                || blob.is_some()
                || size.is_some()
                || diff.is_some()
                || diff_blob.is_some()
                || diff_size.is_some()
            {
                last_content.insert(call_id.as_str(), i);
            }
        }
    }
    if last.is_empty() {
        return events;
    }
    // Les maps empruntent `events` — on fige la décision en indices
    // avant de consommer le Vec.
    let mut drop_idx = Vec::new();
    for (i, ev) in events.iter().enumerate() {
        if let EventKind::ToolCallUpdate { call_id, .. } = &ev.kind {
            let l = last[call_id.as_str()];
            let c = last_content.get(call_id.as_str()).copied();
            if i != l && Some(i) != c {
                drop_idx.push(i);
            }
        }
    }
    if drop_idx.is_empty() {
        return events;
    }
    let mut it = drop_idx.into_iter().peekable();
    events
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            if it.peek() == Some(i) {
                it.next();
                false
            } else {
                true
            }
        })
        .map(|(_, ev)| ev)
        .collect()
}

/// Écrit (append) un blob de sortie volumineux. Retourne le nom relatif.
pub fn write_blob(dir: &Path, name: &str, data: &[u8]) -> Result<String> {
    let (path, rel) = blob_path(dir, name);
    std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    f.write_all(data)?;
    Ok(rel)
}

/// `write_blob` idempotent ET sûr en concurrence (#465 revue) : les
/// requêtes sont dispatchées en tâches parallèles — deux lectures
/// `events` simultanées ne doivent ni dupliquer le blob (append) ni
/// servir un fichier partiel. Écriture dans un fichier temporaire
/// voisin puis `rename` atomique : le lecteur voit l'ancien fichier
/// complet ou le nouveau complet ; si la cible existe déjà (course),
/// le rename l'écrase avec le MÊME contenu (le nom du blob est dérivé
/// de l'event, la donnée est déterministe).
pub fn write_blob_once(dir: &Path, name: &str, data: &[u8]) -> Result<String> {
    let (path, rel) = blob_path(dir, name);
    if path.exists() {
        return Ok(rel);
    }
    std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = format!(
        "{}.tmp-{}-{}-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("blob"),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    let tmp = path.with_file_name(uniq);
    std::fs::write(&tmp, data)?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        // Windows refuse rename sur cible existante — si le blob a
        // été écrit entre-temps le contenu est identique, on s'en
        // sort quand même ; sinon c'est une vraie erreur.
        if !(e.kind() == std::io::ErrorKind::AlreadyExists && path.exists()) {
            return Err(e.into());
        }
    }
    Ok(rel)
}

/// Chemin absolu + nom relatif sanitizé d'un blob (pas de traversal :
/// alphanum + `-_.`, le reste → '_').
fn blob_path(dir: &Path, name: &str) -> (PathBuf, String) {
    let bdir = dir.join("blobs");
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    (bdir.join(&safe), format!("blobs/{safe}"))
}

/// Lit une tranche de blob [offset, offset+limit). Retourne (data, total_size).
pub fn read_blob(dir: &Path, rel: &str, offset: u64, limit: u64) -> Result<(Vec<u8>, u64)> {
    let path = dir.join(rel);
    let meta =
        std::fs::metadata(&path).with_context(|| format!("missing or purged blob: {rel}"))?;
    let total = meta.len();
    let mut f = File::open(&path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; limit.min(4 * 1024 * 1024) as usize];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok((buf, total))
}

/// Purge les plus vieux blobs tant que le total dépasse `max_bytes`.
/// Retourne le nombre de fichiers supprimés.
pub fn purge_blobs(dir: &Path, max_bytes: u64) -> Result<usize> {
    let bdir = dir.join("blobs");
    if !bdir.exists() {
        return Ok(0);
    }
    let mut files: Vec<(u64, std::time::SystemTime, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for e in std::fs::read_dir(&bdir)? {
        let e = e?;
        if let Ok(m) = e.metadata() {
            if m.is_file() {
                total += m.len();
                files.push((
                    m.len(),
                    m.modified().unwrap_or(std::time::UNIX_EPOCH),
                    e.path(),
                ));
            }
        }
    }
    if total <= max_bytes {
        return Ok(0);
    }
    files.sort_by_key(|(_, t, _)| *t); // plus vieux d'abord
    let mut removed = 0;
    for (len, _, path) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn session_dir(root: &Path, id: &str) -> PathBuf {
    root.join("sessions").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ac-journal-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fill(dir: &Path, texts: &[&str]) -> Journal {
        let j = Journal::open(dir).unwrap();
        for t in texts {
            j.append(EventKind::AgentText {
                text: t.to_string(),
            })
            .unwrap();
        }
        j
    }

    fn um(text: &str, origin: Option<&str>, spawn: bool) -> EventKind {
        EventKind::UserMessage {
            text: text.into(),
            steer: false,
            origin: origin.map(str::to_string),
            spawn_prompt: spawn,
        }
    }

    fn found_text(fp: FirstPost) -> String {
        match fp {
            FirstPost::Found(ev) => match ev.kind {
                EventKind::UserMessage { text, .. } => text,
                _ => panic!("Found ne porte qu'un user_message"),
            },
            FirstPost::Truncated => panic!("Truncated inattendu"),
            FirstPost::Empty => panic!("Empty inattendu"),
        }
    }

    /// first_post — session humaine : premier user_message servi ;
    /// session service : le prompt de spawn est sauté (flag explicite,
    /// ou premier UM portant l'origin — journaux antérieurs).
    #[test]
    fn first_post() {
        let svc = "component:backlog-orchestrator";

        // Session humaine : le premier user_message est le post.
        let dir = tmpdir("fp-human");
        let j = Journal::open(&dir).unwrap();
        j.append(um("salut", None, false)).unwrap();
        j.append(um("re-salut", None, false)).unwrap();
        assert_eq!(found_text(j.first_post(&dir, None).unwrap()), "salut");

        // Session service, journal actuel : system + prompt flaggé +
        // post [Backlog] → le post est le premier utile.
        let dir = tmpdir("fp-svc");
        let j = Journal::open(&dir).unwrap();
        j.append(EventKind::System {
            text: "créée par svc".into(),
            code: None,
            params: None,
        })
        .unwrap();
        j.append(um("MISSION boilerplate", Some(svc), true))
            .unwrap();
        j.append(EventKind::AgentText { text: "…".into() }).unwrap();
        j.append(um("[Backlog] item #105 — bug", Some(svc), false))
            .unwrap();
        let t = found_text(j.first_post(&dir, Some(svc)).unwrap());
        assert!(t.contains("#105"), "{t}");

        // Le même journal lu sans origin (cas impossible — une session
        // service a toujours meta.origin) servirait le prompt : la
        // discrimination repose entièrement sur session_origin.
        // Session service avec SEUL le prompt → Empty, pas le boilerplate.
        let dir = tmpdir("fp-svc-empty");
        let j = Journal::open(&dir).unwrap();
        j.append(EventKind::System {
            text: "créée".into(),
            code: None,
            params: None,
        })
        .unwrap();
        j.append(um("MISSION boilerplate", Some(svc), true))
            .unwrap();
        j.append(EventKind::AgentText { text: "…".into() }).unwrap();
        assert!(matches!(
            j.first_post(&dir, Some(svc)).unwrap(),
            FirstPost::Empty
        ));

        // Journal LEGACY (écrit avant le flag — les lignes n'ont PAS la
        // clé spawn_prompt) : le premier UM portant l'origin de la
        // session est sauté ; le post qui suit (même origin) est servi.
        let dir = tmpdir("fp-legacy");
        let lines = [
            r#"{"seq":1,"ts":"t","type":"system","text":"créée"}"#,
            r#"{"seq":2,"ts":"t","type":"user_message","text":"MISSION boilerplate","steer":false,"origin":"component:backlog-orchestrator"}"#,
            r#"{"seq":3,"ts":"t","type":"user_message","text":"[Backlog] item #105 — bug","steer":false,"origin":"component:backlog-orchestrator"}"#,
        ];
        std::fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
        let j = Journal::open(&dir).unwrap();
        let t = found_text(j.first_post(&dir, Some(svc)).unwrap());
        assert!(t.contains("#105"), "{t}");

        // Journal ACTUEL post-/clear : un post service reposté en tête
        // (flaggé `false` explicitement) est servi tel quel — le repli
        // origin ne joue que sur les lignes d'avant le flag.
        let dir = tmpdir("fp-repost");
        let j = Journal::open(&dir).unwrap();
        j.append(um("[Backlog] item #9 — repost", Some(svc), false))
            .unwrap();
        let t = found_text(j.first_post(&dir, Some(svc)).unwrap());
        assert!(t.contains("#9"), "{t}");

        // Premier UM sans origin concordant → servi tel quel (pas un
        // prompt de spawn : une session créée par un autre service ne
        // porte pas l'origin de CELLE-CI).
        let dir = tmpdir("fp-foreign");
        let j = Journal::open(&dir).unwrap();
        j.append(um("nudge", Some("component:autre"), false))
            .unwrap();
        j.append(um("[Backlog] item #9 — x", Some(svc), false))
            .unwrap();
        assert_eq!(found_text(j.first_post(&dir, Some(svc)).unwrap()), "nudge");

        // Tête coupée par la compaction (premier seq != 1) → Truncated,
        // même pour une session service.
        let dir = tmpdir("fp-trunc");
        let line = serde_json::to_string(&Event {
            seq: 7,
            ts: "t".into(),
            externalized: None,
            kind: um("queue", None, false),
        })
        .unwrap();
        std::fs::write(dir.join("events.jsonl"), format!("{line}\n")).unwrap();
        let j = Journal::open(&dir).unwrap();
        assert!(matches!(
            j.first_post(&dir, Some(svc)).unwrap(),
            FirstPost::Truncated
        ));

        let _ = std::fs::remove_dir_all(tmpdir("fp-human"));
    }

    #[test]
    fn page_after() {
        let dir = tmpdir("after");
        let j = fill(&dir, &["a", "b", "c", "d", "e", "f"]);
        let page = j.read_page_after(&dir, 2, 3).unwrap();
        let seqs: Vec<u64> = page.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
        // après la fin → vide
        assert!(j.read_page_after(&dir, 6, 3).unwrap().is_empty());
        // après 0 = tout depuis le début, borné
        assert_eq!(j.read_page_after(&dir, 0, 2).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_budget_octets() {
        // #269 : le cap « events » seul laissait passer ~15 Mo pour
        // 500 events volumineux — la borne octet doit tailler le
        // suffixe au plus gros qui tienne, `skipped` comptant le reste.
        let dir = tmpdir("tail-bytes");
        let j = fill(&dir, &["a", "b", "c", "d", "e"]);
        let total = std::fs::metadata(dir.join("events.jsonl")).unwrap().len();
        // Budget = pile la place de ~2 events → les 3 plus vieux sautés.
        let per = total / 5 + 1;
        let budget = per * 2 + 4;
        let (evs, skipped, bytes) = j.read_tail(&dir, 0, 500, budget).unwrap();
        assert_eq!(skipped, 3);
        assert_eq!(evs.len(), 2);
        assert!(bytes <= budget + per, "bytes={bytes} budget={budget}");
        // after_seq au milieu : la fenêtre reprend là, pas à zéro.
        let (evs2, skipped2, _) = j.read_tail(&dir, 3, 500, budget).unwrap();
        assert_eq!(skipped2, 0);
        assert_eq!(evs2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4, 5]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_budget_un_event_geant() {
        // Un event unique > budget reste servi (frame indivisible) —
        // l'exclure gèlerait le curseur : au moins le plus récent part.
        let dir = tmpdir("tail-giant");
        let j = fill(&dir, &["x"]);
        j.append(EventKind::AgentText {
            text: "gros".repeat(10_000),
        })
        .unwrap();
        let (evs, skipped, _) = j.read_tail(&dir, 0, 500, 128).unwrap();
        // L'event ancien est compté skipped (omission budgétée) ; le
        // géant — plus récent — est servi même au-delà du budget.
        assert_eq!(skipped, 1);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].seq, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_after_index_vide() {
        // Journal écrit, fermé, réouvert avec index reconstruit — même
        // comportement que le chemin indexé.
        let dir = tmpdir("reopen");
        let j = fill(&dir, &["x", "y", "z"]);
        drop(j);
        let j = Journal::open(&dir).unwrap();
        let page = j.read_page_after(&dir, 1, 10).unwrap();
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_after_trous() {
        // Journal compacté = trou de seqs en tête : la pagination avant
        // doit sauter le trou et ne jamais rendre un seq <= borne.
        let dir = tmpdir("holes");
        let j = fill(&dir, &["a", "b", "c", "d", "e", "f", "g", "h"]);
        // max_bytes minuscule + keep_bytes ~2 events (~90 o/ligne) → la
        // tête du journal saute, les seqs 1..n-2 deviennent un trou.
        assert!(j.compact_if_needed(&dir, 1, 250).unwrap());
        j.append(EventKind::AgentText { text: "i".into() }).unwrap();
        j.append(EventKind::AgentText { text: "j".into() }).unwrap();
        // La borne peut tomber dans le trou : seuls des seqs > borne
        // doivent ressortir, dans l'ordre.
        let kept = j.read_page(&dir, None, 100).unwrap();
        let first_kept = kept[0].seq;
        assert!(first_kept > 1); // le trou existe bien
        let page = j.read_page_after(&dir, first_kept - 1, 100).unwrap();
        assert_eq!(
            page.iter().map(|e| e.seq).collect::<Vec<_>>(),
            kept.iter().map(|e| e.seq).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #552 — coalescence sémantique du replay : par call_id, dernier
    /// update porteur de contenu + transition terminale ; le pli
    /// « état final » (dernier excerpt, dernier statut) est identique
    /// avant/après, comme le rendu client.
    #[test]
    fn coalesce_tool_updates_final_state() {
        use proto::ToolStatus;
        fn ev(seq: u64, kind: EventKind) -> Event {
            Event {
                seq,
                ts: "t".into(),
                externalized: None,
                kind,
            }
        }
        fn upd(seq: u64, cid: &str, status: ToolStatus, excerpt: Option<&str>) -> Event {
            ev(
                seq,
                EventKind::ToolCallUpdate {
                    call_id: cid.into(),
                    status,
                    excerpt: excerpt.map(str::to_string),
                    blob: None,
                    size: None,
                    diff: None,
                    diff_blob: None,
                    diff_size: None,
                },
            )
        }
        /// Pli « rendu » : par call_id, dernier excerpt vu + dernier
        /// statut — ce que updateToolBlock laisse à l'écran.
        fn fold(evs: &[Event]) -> std::collections::HashMap<String, (Option<String>, ToolStatus)> {
            let mut m = std::collections::HashMap::new();
            for e in evs {
                if let EventKind::ToolCallUpdate {
                    call_id,
                    status,
                    excerpt,
                    ..
                } = &e.kind
                {
                    let en = m
                        .entry(call_id.clone())
                        .or_insert((None, ToolStatus::Pending));
                    if excerpt.is_some() {
                        en.0 = excerpt.clone();
                    }
                    en.1 = status.clone();
                }
            }
            m
        }

        let journal_evs = vec![
            // call a : 3 snapshots cumulés puis done SANS excerpt
            // (le piège : le dernier update n'a pas de contenu).
            upd(1, "a", ToolStatus::Running, Some("l1")),
            ev(
                2,
                EventKind::AgentText {
                    text: "entre".into(),
                },
            ),
            upd(3, "a", ToolStatus::Running, Some("l1\nl2")),
            upd(4, "a", ToolStatus::Done, None),
            // call b : statuts seuls, jamais de contenu.
            upd(5, "b", ToolStatus::Pending, None),
            upd(6, "b", ToolStatus::Running, None),
            upd(7, "b", ToolStatus::Failed, None),
            // call c : un seul update porteur, déjà terminal.
            upd(8, "c", ToolStatus::Done, Some("out-c")),
            // call d : contenu puis transition terminale sans contenu,
            // entrelacé avec a.
            upd(9, "a", ToolStatus::Running, Some("l1\nl2\nl3")),
            upd(10, "d", ToolStatus::Running, Some("d1")),
            upd(11, "d", ToolStatus::Done, None),
        ];
        // a seq9 (dernier porteur ET dernier update) ; b seq7 ; c seq8 ;
        // d seq10 (porteur) + seq11 (terminal sans contenu).
        let full = fold(&journal_evs);
        let coalesced = coalesce_tool_updates(journal_evs.clone());
        let kept: Vec<u64> = coalesced.iter().map(|e| e.seq).collect();
        // Attendus : AgentText(2), a seq9 (dernier porteur) — seq4 Done
        // n'est plus le dernier (seq9 Running après) donc seq9 est à
        // la fois dernier ET porteur ; b seq7 ; c seq8 ; d seq10+seq11.
        assert_eq!(kept, vec![2, 7, 8, 9, 10, 11], "kept={kept:?}");
        assert_eq!(fold(&coalesced), full);
        assert_eq!(full["a"], (Some("l1\nl2\nl3".into()), ToolStatus::Running));
        assert_eq!(full["b"].1, ToolStatus::Failed);
        assert_eq!(full["d"], (Some("d1".into()), ToolStatus::Done));

        // Sans update : vecteur rendu tel quel.
        let plain = vec![ev(1, EventKind::AgentText { text: "x".into() })];
        assert_eq!(coalesce_tool_updates(plain.clone()).len(), 1);

        // Piège done-sans-excerpt isolé : porteur + terminal tous deux
        // conservés, dans l'ordre.
        let solo = vec![
            upd(1, "a", ToolStatus::Running, Some("o")),
            upd(2, "a", ToolStatus::Done, None),
        ];
        let out = coalesce_tool_updates(solo);
        assert_eq!(out.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn write_blob_once_concurrent_idempotent() {
        // Revue #465 : deux lectures `events` simultanées ne doivent ni
        // dupliquer le blob ni servir un fichier partiel — écriture
        // tmp+rename atomique, contenu identique déterministe.
        let dir = tmpdir("blob-once");
        let data = vec![b'x'; 200_000];
        let mut hs = Vec::new();
        for _ in 0..8 {
            let (d, data) = (dir.clone(), data.clone());
            hs.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    write_blob_once(&d, "ev1-c1.diff", &data).unwrap();
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let (blob, total) = read_blob(&dir, "blobs/ev1-c1.diff", 0, u64::MAX).unwrap();
        assert_eq!(total, data.len() as u64);
        assert_eq!(blob.len(), data.len());
        assert!(blob.iter().all(|&b| b == b'x'));
        // Pas de fichier temporaire résiduel.
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("blobs"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
