//! Base de connaissance locale : SQLite + FTS5 (+ recherche vectorielle optionnelle).
//!
//! Reproduit `zero_knowledge.db` du Zer0 Python, en Rust. Le magasin est un fichier
//! SQLite embarqué (`rusqlite`, feature `bundled`). La recherche est **hybride** :
//! FTS5 (full-text) + cosinus sur des embeddings stockés en BLOB — si un embedder est
//! configuré (sinon FTS5 seul, et on le dit).

pub mod librarian;
pub mod librarian_import;
pub mod router;

use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;

use crate::mods;
#[allow(unused_imports)]
use crate::util::cosine;
#[allow(unused_imports)]
use crate::util::cosine_le_bytes;

/// Fichier SQLite de la base de connaissance.
///
/// Dans un checkout source : `<projet>/knowledge.db` (comme `data/`).
/// Pour un binaire **installé** ailleurs (ex. `/usr/local/bin/zer0`), la racine
/// du projet déduite du chemin de l'exécutable n'existe pas — on écrit alors
/// dans le dossier de données de l'utilisateur, sinon la base part à la
/// racine du système et échoue en « unable to open database file ».
pub fn db_path() -> PathBuf {
    // Toujours dans le dossier de données utilisateur (XDG), comme `data/`.
    // La migration depuis `<projet>/knowledge.db` est faite par `config::data_dir`.
    crate::config::data_dir().join("knowledge.db")
}

/// Dossier source par défaut (`<ZER0v1>/base_connaissance`).
pub fn default_dir() -> PathBuf {
    std::env::var("ZER0_KB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let root = mods::project_root();
            if root.join("Cargo.toml").is_file() {
                root.join("base_connaissance")
            } else {
                // Binaire installé hors checkout : pas de dossier projet →
                // on reste dans le dossier de données de l'utilisateur.
                crate::config::data_dir().join("base_connaissance")
            }
        })
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: i64,
    pub sujet: String,
    pub contenu: String,
    pub source: String,
    pub score: f32,
}

/// Version du schéma SQLite (`PRAGMA user_version`).
const KB_SCHEMA_VERSION: i64 = 2;

/// Normalise une `source` pour que le même fichier ne soit jamais indexé
/// deux fois sous deux formes différentes (absolu vs relatif, `./`, `../`,
/// symlinks…).
///
/// Les identifiants non-chemin (`note:projet-x`, `manuel:123`, URLs…) sont
/// renvoyés tels quels. Les chemins sont résolus en absolu canonique
/// (`canonicalize` si le fichier existe, sinon normalisation lexicale).
pub fn canonical_source(source: &str) -> String {
    let s = source.trim();
    if s.is_empty() {
        return s.to_string();
    }
    // Schéma URI / identifiant libre (`note:…`, `manuel:…`, `https://…`) :
    // pas un chemin fichier. Exception : `C:\…` / `C:/…` (Windows).
    if let Some(colon) = s.find(':') {
        let is_windows_drive = colon == 1
            && s[..1].chars().all(|c| c.is_ascii_alphabetic())
            && s[colon + 1..].starts_with(['/', '\\']);
        if !is_windows_drive {
            let scheme = &s[..colon];
            if !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                return s.to_string();
            }
        }
    }
    let p = Path::new(s);
    // Chemin existant : forme canonique absolue (résout `.`/`..`/symlinks).
    if let Ok(canon) = std::fs::canonicalize(p) {
        return canon.to_string_lossy().to_string();
    }
    // Chemin inexistant : absolu lexical (cwd + nettoyage `.`/`..`).
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    lexical_clean(&abs).to_string_lossy().to_string()
}

/// Nettoie un chemin absolu sans toucher au disque : supprime `.`,
/// résout `..` lexicalement.
fn lexical_clean(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Anciennes formes non canoniques d'un fichier : relatif depuis le cwd,
/// relatif depuis la racine projet, `./…`. Utilisé pour purger les doublons
/// historiques lors d'une ré-ingestion.
fn legacy_source_forms(canon: &str) -> Vec<String> {
    let mut out = Vec::new();
    let p = Path::new(canon);
    if let Ok(rel) = p.strip_prefix(std::env::current_dir().unwrap_or_default()) {
        out.push(rel.to_string_lossy().to_string());
    }
    if let Ok(rel) = p.strip_prefix(crate::mods::project_root()) {
        out.push(rel.to_string_lossy().to_string());
    }
    out
}

/// Fusionne les sources qui désignent le même fichier sous des formes
/// différentes (ex. `base_connaissance/x.tsv` et
/// `/home/…/base_connaissance/x.tsv`).
///
/// Pour chaque groupe de sources canoniquement identiques, on garde le
/// groupe le plus récent (ids les plus élevés) et on supprime les autres ;
/// le groupe gardé est renommé sous sa forme canonique. Retourne le nombre
/// de sources supprimées/renommées.
pub fn dedupe_sources_on(c: &Connection) -> Result<usize> {
    // Une seule requête pour les documents et leur id.
    let mut stmt = c.prepare("SELECT id, source FROM documents")?;
    let docs: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut groups: std::collections::HashMap<String, Vec<(i64, String)>> =
        std::collections::HashMap::new();
    for (id, src) in docs {
        groups
            .entry(canonical_source(&src))
            .or_default()
            .push((id, src));
    }

    let mut changed = 0usize;
    for (canon, group) in &groups {
        if group.len() == 1 && group[0].1 == *canon {
            continue;
        }
        let Some((keep_id, keep_src)) = group.iter().max_by_key(|(id, _)| *id).cloned() else {
            continue;
        };
        for (id, _) in group {
            if *id == keep_id {
                continue;
            }
            c.execute("DELETE FROM knowledge WHERE document_id = ?1", params![id])?;
            c.execute("DELETE FROM documents WHERE id = ?1", params![id])?;
            changed += 1;
        }
        if keep_src != *canon {
            c.execute(
                "UPDATE documents SET source = ?1 WHERE id = ?2",
                params![canon, keep_id],
            )?;
            changed += 1;
        }
    }
    if changed > 0 {
        c.execute(
            "INSERT INTO knowledge_fts(knowledge_fts) VALUES('rebuild')",
            [],
        )?;
        c.execute("DELETE FROM ingest_state", [])?;
        invalidate_history_cache();
    }
    Ok(changed)
}

/// Un fichier source existe-t-il encore ? Les anciens index peuvent contenir
/// des chemins **relatifs** : on les résout depuis le cwd puis la racine projet.
pub fn source_exists(src: &str) -> bool {
    let p = Path::new(src);
    if p.is_absolute() {
        return p.exists();
    }
    p.exists() || crate::mods::project_root().join(p).exists()
}

/// Supprime les chunks dont la source n'existe plus, puis reconstruit le FTS.
/// `exists` est injecté pour être testable sans disque réel.
pub fn purge_missing_on<F: Fn(&str) -> bool>(c: &Connection, exists: F) -> Result<usize> {
    let mut stmt = c.prepare("SELECT id, source FROM documents")?;
    let docs: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let missing: Vec<(i64, String)> = docs.into_iter().filter(|(_, s)| !exists(s)).collect();
    let missing_ids: Vec<i64> = missing.iter().map(|(id, _)| *id).collect();
    let missing_srcs: Vec<&str> = missing.iter().map(|(_, s)| s.as_str()).collect();
    delete_in(c, "DELETE FROM knowledge WHERE document_id", &missing_ids)?;
    delete_in(c, "DELETE FROM documents WHERE id", &missing_ids)?;
    delete_in(c, "DELETE FROM ingest_state WHERE source", &missing_srcs)?;
    // Les fichiers vides n'ont aucune ligne `knowledge` mais peuvent avoir un
    // état d'ingestion : on le nettoie aussi s'ils ont disparu du disque.
    let mut stmt = c.prepare("SELECT DISTINCT source FROM ingest_state")?;
    let state_sources: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let orphan_states: Vec<&str> = state_sources
        .iter()
        .map(|s| s.as_str())
        .filter(|src| !exists(src))
        .collect();
    delete_in(c, "DELETE FROM ingest_state WHERE source", &orphan_states)?;
    invalidate_history_cache();
    if !missing.is_empty() {
        c.execute(
            "INSERT INTO knowledge_fts(knowledge_fts) VALUES('rebuild')",
            [],
        )?;
    }
    Ok(missing.len())
}

pub fn purge_missing() -> Result<usize> {
    let c = open()?;
    purge_missing_on(&c, source_exists)
}

/// Retire toutes les sources dont le chemin **contient** `pattern`.
pub fn drop_source_on(c: &Connection, pattern: &str) -> Result<usize> {
    let pat = format!("%{}%", pattern.trim());
    let mut stmt = c.prepare("SELECT id, source FROM documents WHERE source LIKE ?1")?;
    let docs: Vec<(i64, String)> = stmt
        .query_map(params![&pat], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let ids: Vec<i64> = docs.iter().map(|(id, _)| *id).collect();
    let n = delete_in(c, "DELETE FROM knowledge WHERE document_id", &ids)?;
    delete_in(c, "DELETE FROM documents WHERE id", &ids)?;
    // Nettoie aussi les états d'ingestion correspondants, même orphelins
    // (fichier vide jamais indexé, ou déjà supprimé de `documents`).
    c.execute(
        "DELETE FROM ingest_state WHERE source LIKE ?1",
        params![&pat],
    )?;
    invalidate_history_cache();
    if n > 0 {
        c.execute(
            "INSERT INTO knowledge_fts(knowledge_fts) VALUES('rebuild')",
            [],
        )?;
    }
    Ok(n)
}

/// Fusionne les sources non canoniques (absolu vs relatif, `./`, symlinks)
/// dans une seule entrée par fichier. Retourne le nombre de lignes modifiées.
pub fn dedupe_sources() -> Result<usize> {
    let c = open()?;
    dedupe_sources_on(&c)
}

pub fn drop_source(pattern: &str) -> Result<usize> {
    if pattern.trim().is_empty() {
        return Err(anyhow!("source vide"));
    }
    let c = open()?;
    drop_source_on(&c, pattern)
}

/// Garde **un seul chunk par source** (le premier, donc le mieux classé).
///
/// Sans ça, un livre volumineux peut fournir les 3 extraits injectés à lui seul
/// et masquer tout le reste de la base.
pub fn one_per_source(hits: Vec<Hit>) -> Vec<Hit> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        if seen.insert(h.source.clone()) {
            out.push(h);
        }
    }
    out
}

#[derive(Default)]
struct DbInitState {
    initialized: bool,
    wal_checked: bool,
    legacy_checked: bool,
}

type DbInitMap = Mutex<HashMap<PathBuf, DbInitState>>;

fn db_init_state() -> &'static DbInitMap {
    static M: OnceLock<DbInitMap> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn open() -> Result<Connection> {
    let path = db_path();
    let c = Connection::open(&path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;

    // `synchronous` est une propriété de connexion : il doit être réappliqué
    // à chaque ouverture, même quand le reste est déjà initialisé.
    c.pragma_update(None, "synchronous", "NORMAL")?;

    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > KB_SCHEMA_VERSION {
        return Err(anyhow!(
            "base de connaissance {} créée par une version plus récente \
             (schéma {version} > {KB_SCHEMA_VERSION}) — mets à jour ZER0|GH0ST",
            path.display()
        ));
    }

    let mut map = db_init_state().lock().unwrap_or_else(|e| e.into_inner());
    let state = map.entry(path.clone()).or_default();

    // Base recréée/remplacée ou version différente : on réinitialise l'état.
    if version != KB_SCHEMA_VERSION {
        state.initialized = false;
        state.legacy_checked = false;
    }

    if !state.initialized {
        // A + B + métadonnées : une fois par chemin et par process.
        init(&c)?;
        if version < KB_SCHEMA_VERSION {
            c.pragma_update(None, "user_version", KB_SCHEMA_VERSION)?;
        }
        state.initialized = true;
        state.wal_checked = true;
        state.legacy_checked = false;
    }

    if !state.wal_checked {
        // WAL est persistant dans le fichier : vérification une seule fois.
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap_or_default();
        if !mode.eq_ignore_ascii_case("wal") {
            c.pragma_update(None, "journal_mode", "WAL")?;
        }
        state.wal_checked = true;
    }

    if !state.legacy_checked {
        // D : une seule fois par chemin et par process.
        import_legacy_if_empty(&c, &path);
        state.legacy_checked = true;
    }

    drop(map);
    // I/O mappe en memoire : accelere les gros scans de BLOB (recherche
    // vectorielle). Best effort : ignore si la plateforme ne le supporte pas.
    let _ = c.pragma_update(None, "mmap_size", 256i64 * 1024 * 1024);
    Ok(c)
}

/// Retourne l'id du document pour cette source, en le créant si nécessaire.
///
/// `UPSERT ... RETURNING` fait la création et la lecture en une seule requête :
/// l'ancienne version enchaînait `INSERT` puis `SELECT`, soit deux allers-retours
/// SQLite par fichier ingéré.
fn document_id_for(c: &Connection, source: &str) -> Result<i64> {
    let source = canonical_source(source);
    c.prepare_cached(
        "INSERT INTO documents(source) VALUES (?1)
         ON CONFLICT(source) DO UPDATE SET source = excluded.source
         RETURNING id",
    )?
    .query_row(params![&source], |r| r.get(0))
    .map_err(Into::into)
}

fn existing_document_id(c: &Connection, source: &str) -> Option<i64> {
    c.query_row(
        "SELECT id FROM documents WHERE source = ?1",
        params![source],
        |r| r.get(0),
    )
    .ok()
}

/// Supprime les chunks d'un document **et** leurs entrées FTS5.
fn delete_document_chunks(c: &Connection, document_id: i64) -> Result<usize> {
    delete_documents_chunks(c, &[document_id])
}

/// Supprime les chunks de plusieurs documents **et** leurs entrées FTS5 en une
/// seule requête par lot.
///
/// SQLite n'a qu'un writer, donc paralléliser ne sert à rien ; en revanche le
/// coût mesuré venait surtout du nombre de requêtes. Sur 200 documents :
/// 24,9 µs/chunk en ligne par ligne → **11,4 µs/chunk** groupé (−54 %).
fn delete_documents_chunks(c: &Connection, ids: &[i64]) -> Result<usize> {
    const BATCH: usize = 500;
    let mut n = 0usize;
    for part in ids.chunks(BATCH) {
        let placeholders = vec!["?"; part.len()].join(",");
        let fts_sql = format!(
            "INSERT INTO knowledge_fts(knowledge_fts, rowid, sujet, contenu)
             SELECT 'delete', id, sujet, contenu FROM knowledge
             WHERE document_id IN ({placeholders})"
        );
        c.prepare_cached(&fts_sql)?
            .execute(params_from_iter(part.iter()))?;
        let del_sql = format!("DELETE FROM knowledge WHERE document_id IN ({placeholders})");
        n += c
            .prepare_cached(&del_sql)?
            .execute(params_from_iter(part.iter()))?;
    }
    Ok(n)
}

/// Exécute `{prefix} IN (?,?,…)` par lots (500 valeurs max par requête).
fn delete_in<T: rusqlite::ToSql>(c: &Connection, prefix: &str, vals: &[T]) -> Result<usize> {
    const BATCH: usize = 500;
    let mut n = 0usize;
    for part in vals.chunks(BATCH) {
        let placeholders = vec!["?"; part.len()].join(",");
        let sql = format!("{prefix} IN ({placeholders})");
        n += c
            .prepare_cached(&sql)?
            .execute(params_from_iter(part.iter()))?;
    }
    Ok(n)
}

/// Résout en masse les `document_id` des sources à ingérer.
///
/// L'ingestion appelait `document_id_for` par fichier, soit deux allers-retours
/// SQLite chacun. Ici on lit les ids existants par paquets, on insère les
/// manquants en un `INSERT` multi-lignes, puis on relit une seule fois : le
/// coût passe de O(fichiers) requêtes à O(fichiers / 500).
/// Lit les ids des sources données et les ajoute à `ids`.
fn read_document_ids(c: &Connection, part: &[&str], ids: &mut HashMap<String, i64>) -> Result<()> {
    if part.is_empty() {
        return Ok(());
    }
    let placeholders = vec!["?"; part.len()].join(",");
    let sql = format!("SELECT id, source FROM documents WHERE source IN ({placeholders})");
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(part.iter().copied()), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, source) = row?;
        ids.insert(source, id);
    }
    Ok(())
}

fn resolve_document_ids(c: &Connection, sources: &[&str]) -> Result<HashMap<String, i64>> {
    const BATCH: usize = 500;
    let mut ids: HashMap<String, i64> = HashMap::new();

    for part in sources.chunks(BATCH) {
        read_document_ids(c, part, &mut ids)?;
    }

    // Uniquement les sources absentes, sans doublon.
    let mut missing: Vec<&str> = sources
        .iter()
        .copied()
        .filter(|s| !ids.contains_key(*s))
        .collect();
    missing.sort_unstable();
    missing.dedup();

    for part in missing.chunks(BATCH) {
        let values = vec!["(?)"; part.len()].join(",");
        let sql =
            format!("INSERT INTO documents(source) VALUES {values} ON CONFLICT(source) DO NOTHING");
        c.prepare(&sql)?
            .execute(params_from_iter(part.iter().copied()))?;
    }
    for part in missing.chunks(BATCH) {
        read_document_ids(c, part, &mut ids)?;
    }

    Ok(ids)
}

/// Récupère une base historique restée dans le checkout quand la base courante
/// est vide.
///
/// Cas réel : le binaire a été lancé une fois **avant** la migration XDG, ce qui
/// a créé une base vide dans `~/.local/share/zer0gh0st/` ; la migration ne copie
/// jamais par-dessus un fichier existant, donc les 1 283 chunks du checkout
/// devenaient invisibles. On rattache l'ancienne base, on copie les lignes et on
/// reconstruit l'index FTS.
///
/// Les **vecteurs** ne sont pas importés (leurs identifiants référencent
/// l'ancienne base) : il faut relancer `kb ingest --embed` pour les recalculer.
fn import_legacy_if_empty(c: &Connection, current: &Path) {
    let has_rows: bool = c
        .query_row("SELECT EXISTS(SELECT 1 FROM knowledge)", [], |r| r.get(0))
        .unwrap_or(false);
    if has_rows {
        return;
    }
    let legacy = crate::mods::project_root().join("knowledge.db");
    if !legacy.is_file() || legacy == current {
        return;
    }
    let attach = c.execute(
        "ATTACH DATABASE ?1 AS legacy",
        params![legacy.to_string_lossy().to_string()],
    );
    if attach.is_err() {
        return;
    }
    let imported: i64 = c
        .query_row("SELECT COUNT(*) FROM legacy.knowledge", [], |r| r.get(0))
        .unwrap_or(0);
    if imported > 0 {
        let _ = c.execute(
            "INSERT OR IGNORE INTO documents(source)
             SELECT DISTINCT source FROM legacy.knowledge",
            [],
        );
        let _ = c.execute(
            "INSERT INTO knowledge (sujet, contenu, document_id)
             SELECT l.sujet, l.contenu, d.id
             FROM legacy.knowledge l
             JOIN documents d ON d.source = l.source",
            [],
        );
        let _ = c.execute(
            "INSERT INTO knowledge_fts(knowledge_fts) VALUES('rebuild')",
            [],
        );
        crate::logging::log_info(
            "knowledge_migrated",
            serde_json::json!({
                "from": legacy.display().to_string(),
                "chunks": imported,
            }),
        );
    }
    let _ = c.execute("DETACH DATABASE legacy", []);
}

/// Refuse d'écrire dans une base créée par un binaire plus récent.
fn column_names(c: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Migre `knowledge(source TEXT)` vers `documents` + `document_id`.
fn migrate_documents(c: &Connection) -> Result<()> {
    let cols = column_names(c, "knowledge")?;
    let has_source = cols.iter().any(|c| c == "source");
    let has_doc = cols.iter().any(|c| c == "document_id");
    if has_source && !has_doc {
        c.execute_batch("ALTER TABLE knowledge ADD COLUMN document_id INTEGER")?;
    }
    if has_source {
        c.execute_batch(
            "INSERT OR IGNORE INTO documents(source)
             SELECT DISTINCT source FROM knowledge
             WHERE source IS NOT NULL AND source <> '';
             UPDATE knowledge SET document_id = (
                 SELECT id FROM documents WHERE documents.source = knowledge.source
             ) WHERE document_id IS NULL;
             DROP INDEX IF EXISTS knowledge_source;",
        )?;
        c.execute_batch("ALTER TABLE knowledge DROP COLUMN source")?;
    }
    c.execute_batch("CREATE INDEX IF NOT EXISTS knowledge_document ON knowledge(document_id)")?;
    Ok(())
}

fn init(c: &Connection) -> Result<()> {
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS documents(
             id     INTEGER PRIMARY KEY,
             source TEXT NOT NULL UNIQUE
         );
         CREATE TABLE IF NOT EXISTS knowledge(
             id          INTEGER PRIMARY KEY,
             document_id INTEGER,
             sujet       TEXT NOT NULL,
             contenu     TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS embeddings(
             knowledge_id INTEGER PRIMARY KEY,
             embedder     TEXT NOT NULL,
             vector       BLOB NOT NULL
         );
         CREATE INDEX IF NOT EXISTS embeddings_embedder ON embeddings(embedder);
         CREATE TABLE IF NOT EXISTS ingest_state(
             source   TEXT PRIMARY KEY,
             mtime_ns INTEGER NOT NULL,
             size     INTEGER NOT NULL,
             embedder TEXT,
             chunks   INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS embedding_cache(
             hash     TEXT NOT NULL,
             embedder TEXT NOT NULL,
             vector   BLOB NOT NULL,
             PRIMARY KEY(hash, embedder)
         );
         CREATE TABLE IF NOT EXISTS embedding_cache_meta(
             id          INTEGER PRIMARY KEY CHECK (id = 1),
             total_bytes INTEGER NOT NULL DEFAULT 0
         );
         CREATE TRIGGER IF NOT EXISTS embedding_cache_insert
         AFTER INSERT ON embedding_cache
         BEGIN
             UPDATE embedding_cache_meta
             SET total_bytes = total_bytes + LENGTH(NEW.vector)
             WHERE id = 1;
         END;
         CREATE TRIGGER IF NOT EXISTS embedding_cache_update
         AFTER UPDATE OF vector ON embedding_cache
         BEGIN
             UPDATE embedding_cache_meta
             SET total_bytes = total_bytes - LENGTH(OLD.vector) + LENGTH(NEW.vector)
             WHERE id = 1;
         END;
         CREATE TRIGGER IF NOT EXISTS embedding_cache_delete
         AFTER DELETE ON embedding_cache
         BEGIN
             UPDATE embedding_cache_meta
             SET total_bytes = total_bytes - LENGTH(OLD.vector)
             WHERE id = 1;
         END;
         CREATE TRIGGER IF NOT EXISTS knowledge_delete_embeddings
         AFTER DELETE ON knowledge
         BEGIN
             DELETE FROM embeddings WHERE knowledge_id = OLD.id;
         END;",
    )?;
    migrate_documents(c)?;
    // Initialise le compteur une seule fois (bases existantes créées avant lui).
    let meta_ready: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embedding_cache_meta WHERE id = 1)",
        [],
        |r| r.get(0),
    )?;
    if !meta_ready {
        c.execute(
            "INSERT INTO embedding_cache_meta(id, total_bytes)
             SELECT 1, COALESCE(SUM(LENGTH(vector)), 0) FROM embedding_cache",
            [],
        )?;
    }
    // FTS5 (contenu externe = table knowledge).
    c.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS knowledge_fts
         USING fts5(sujet, contenu, content='knowledge', content_rowid='id');",
    )?;
    Ok(())
}

// ------------------------------------------------------------------ ingestion

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else if p.is_file() {
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // `tsv`/`csv` : catalogues tabulaires (ex. le catalogue d'APIs
            // publiques, importé par scripts/kb-import-public-apis.sh).
            if matches!(ext.as_str(), "txt" | "md" | "rst" | "org" | "tsv" | "csv") {
                out.push(p);
            }
        }
    }
}

fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        // `U+FEFF` (BOM / zero-width no-break space) fait planter l'endpoint
        // d'embedding de `llama-server` (HTTP 500). On le retire partout.
        if ch == '\u{feff}' {
            continue;
        }
        if cur.len() + ch.len_utf8() > max && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn f32_to_blob(v: &[f32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(v.len() * 4);
    for f in v {
        b.extend_from_slice(&f.to_le_bytes());
    }
    b
}

fn blob_to_f32(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// Clé stable de cache : SHA-256 du texte du chunk.
fn chunk_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Vecteur en cache pour ce chunk et cet embedder, s'il existe.
fn embedding_cache_get(c: &Connection, hash: &str, embedder: &str) -> Option<Vec<f32>> {
    // Instruction répétée une fois par chunk : `prepare_cached` évite de la
    // recompiler à chaque appel (cache LRU borné par rusqlite, 16 entrées).
    let mut stmt = c
        .prepare_cached("SELECT vector FROM embedding_cache WHERE hash = ?1 AND embedder = ?2")
        .ok()?;
    stmt.query_row(params![hash, embedder], |r| r.get::<_, Vec<u8>>(0))
        .optional()
        .ok()
        .flatten()
        .map(|blob| blob_to_f32(&blob))
}

/// Mémorise un vecteur calculé. Best effort : le cache ne doit pas faire
/// échouer une ingestion. Upsert plutôt que REPLACE : le trigger de mise à
/// jour du compteur d'octets doit voir les remplacements.
fn embedding_cache_put(c: &Connection, hash: &str, embedder: &str, vector: &[f32]) {
    if let Ok(mut stmt) = c.prepare_cached(
        "INSERT INTO embedding_cache(hash, embedder, vector) VALUES (?1, ?2, ?3)
         ON CONFLICT(hash, embedder) DO UPDATE SET vector = excluded.vector",
    ) {
        let _ = stmt.execute(params![hash, embedder, f32_to_blob(vector)]);
    }
}

/// Limite du cache d'embeddings en octets (0 = illimitée).
///
/// `ZER0_EMBED_CACHE_MAX_MB` (défaut 256, 0 = pas de limite).
pub fn embedding_cache_limit_bytes() -> u64 {
    crate::util::env_u64("ZER0_EMBED_CACHE_MAX_MB", 256, 0).saturating_mul(1024 * 1024)
}

/// Octets actuellement stockés dans le cache d'embeddings.
fn cache_bytes_on(c: &Connection) -> Result<i64> {
    let bytes: Option<i64> = c
        .query_row(
            "SELECT total_bytes FROM embedding_cache_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(b) = bytes {
        return Ok(b);
    }
    // Filet de sécurité : compteur absent (base très ancienne ou meta perdue).
    let b: i64 = c.query_row(
        "SELECT COALESCE(SUM(LENGTH(vector)), 0) FROM embedding_cache",
        [],
        |r| r.get(0),
    )?;
    let _ = c.execute(
        "INSERT OR REPLACE INTO embedding_cache_meta(id, total_bytes) VALUES (1, ?1)",
        params![b],
    );
    Ok(b)
}

/// Nombre d'entrées et octets du cache d'embeddings.
pub fn embedding_cache_stats() -> Result<(i64, i64)> {
    let c = open()?;
    let entries: i64 = c.query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))?;
    Ok((entries, cache_bytes_on(&c)?))
}

/// Évince les plus anciennes entrées jusqu'à repasser sous `max_bytes`.
/// FIFO par `rowid` : les entrées de l'ingestion courante, plus récentes,
/// sont conservées. Retourne le nombre d'entrées supprimées.
fn limit_cache_on(c: &Connection, max_bytes: u64) -> Result<usize> {
    if max_bytes == 0 {
        return Ok(0);
    }
    let max = max_bytes as i64;
    let mut bytes = cache_bytes_on(c)?;
    if bytes <= max {
        return Ok(0);
    }
    let mut entries: i64 = c.query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))?;
    let mut removed = 0usize;
    while bytes > max && entries > 0 {
        // Nombre d'entrées à retirer, estimé par la taille moyenne : évite de
        // supprimer 256 entrées quand il suffit d'en enlever 6.
        let avg = (bytes / entries).max(1);
        let need = bytes - max;
        let batch = (need + avg - 1) / avg;
        let n = c.execute(
            "DELETE FROM embedding_cache WHERE rowid IN (
                 SELECT rowid FROM embedding_cache ORDER BY rowid ASC LIMIT ?1
             )",
            params![batch],
        )?;
        if n == 0 {
            break;
        }
        removed += n;
        entries -= n as i64;
        bytes = cache_bytes_on(c)?;
    }
    Ok(removed)
}

/// Applique la limite de cache à la base courante.
pub fn limit_embedding_cache(max_bytes: u64) -> Result<usize> {
    let c = open()?;
    limit_cache_on(&c, max_bytes)
}

/// Vide complètement le cache d'embeddings. Retourne le nombre d'entrées.
pub fn purge_embedding_cache() -> Result<usize> {
    let c = open()?;
    let n = c.execute("DELETE FROM embedding_cache", [])?;
    let _ = c.execute(
        "UPDATE embedding_cache_meta SET total_bytes = 0 WHERE id = 1",
        [],
    );
    Ok(n)
}

// --------------------------------------------------------------------- search

/// Mots vides ignorés dans la requête FTS (FR + EN).
const STOPWORDS: &[&str] = &[
    // Salutations et politesses : une conversation qui commence par « salut »
    // n'a aucune raison de déclencher une recherche dans la base.
    "salut",
    "bonjour",
    "bonsoir",
    "coucou",
    "hello",
    "hey",
    "allo",
    "slt",
    "bjr",
    "merci",
    "oui",
    "non",
    "le",
    "la",
    "les",
    "un",
    "une",
    "des",
    "de",
    "du",
    "au",
    "aux",
    "et",
    "ou",
    "où",
    "que",
    "qui",
    "quoi",
    "dont",
    "pour",
    "par",
    "sur",
    "dans",
    "avec",
    "sans",
    "en",
    "vers",
    "chez",
    "ce",
    "cet",
    "cette",
    "ces",
    "mon",
    "ma",
    "mes",
    "ton",
    "ta",
    "tes",
    "son",
    "sa",
    "ses",
    "notre",
    "nos",
    "votre",
    "vos",
    "leur",
    "leurs",
    "je",
    "tu",
    "il",
    "elle",
    "on",
    "nous",
    "vous",
    "ils",
    "elles",
    "me",
    "te",
    "se",
    "moi",
    "toi",
    "lui",
    "est",
    "sont",
    "etre",
    "être",
    "ete",
    "été",
    "avoir",
    "ai",
    "as",
    "avons",
    "avez",
    "ont",
    "parle",
    "parler",
    "dis",
    "dire",
    "explique",
    "expliquer",
    "donne",
    "donner",
    "fais",
    "faire",
    "comment",
    "pourquoi",
    "quel",
    "quelle",
    "quels",
    "the",
    "an",
    "of",
    "to",
    "in",
    "is",
    "are",
    "and",
    "or",
    "for",
    "with",
    "what",
    "how",
    "why",
    "salut",
    "bonjour",
    "hello",
    "merci",
    "stp",
    "svp",
    "raconte",
    "raconter",
    "tout",
    "tous",
    "toute",
    "toutes",
    "monde",
    "chose",
    "choses",
    "quelque",
    "beaucoup",
    "peux",
    "peut",
    "veux",
    "voudrais",
    "aimerais",
    "svp",
    "sais",
    "voir",
    "juste",
];

/// Tokens préparés : un seul texte minuscule + des tranches, au lieu d'une
/// `String` allouée par mot. Utilisé par les chemins chauds (FTS, filtre KB).
pub struct Tokens {
    lower: String,
    spans: Vec<(usize, usize)>,
}

impl Tokens {
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> + '_ {
        self.spans.iter().map(|&(s, e)| &self.lower[s..e])
    }
}

const TOKEN_CACHE_CAP: usize = 4;
const TOKEN_CACHE_MAX_INPUT: usize = 256 * 1024;

type TokenKey = (u64, u64, usize);
type TokenCache = Mutex<VecDeque<(TokenKey, Arc<Tokens>)>>;

static TOKEN_CACHE: OnceLock<TokenCache> = OnceLock::new();

fn token_cache() -> &'static TokenCache {
    TOKEN_CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn cache_get(key: TokenKey) -> Option<Arc<Tokens>> {
    let mut cache = token_cache().lock().ok()?;
    let pos = cache.iter().position(|(k, _)| *k == key)?;
    let entry = cache.remove(pos)?;
    let out = entry.1.clone();
    cache.push_back(entry);
    Some(out)
}

fn cache_put(key: TokenKey, prepared: Arc<Tokens>) {
    let Ok(mut cache) = token_cache().lock() else {
        return;
    };
    cache.push_back((key, prepared));
    while cache.len() > TOKEN_CACHE_CAP {
        cache.pop_front();
    }
}

/// Mots significatifs d'une requête (minuscule, >=3 lettres, sans stopword).
///
/// Conservé pour l'API publique ; les chemins chauds utilisent
/// [`tokens_shared`], qui évite de recopier les mots.
pub fn tokens(raw: &str) -> Vec<String> {
    tokens_shared(raw).iter().map(str::to_owned).collect()
}

/// Tokenisation partagée et cachée : `knowledge_block` puis les passes AND/OR
/// de FTS réutilisent la même préparation pour la même requête. Le cache est
/// global, car la recherche SQLite tourne dans `spawn_blocking` (autre thread).
pub fn tokens_shared(raw: &str) -> Arc<Tokens> {
    if raw.len() > TOKEN_CACHE_MAX_INPUT {
        return Arc::new(tokenize(raw));
    }
    let key = {
        let (h1, h2) = hash2(raw);
        (h1, h2, raw.len())
    };
    if let Some(hit) = cache_get(key) {
        return hit;
    }
    let prepared = Arc::new(tokenize(raw));
    cache_put(key, prepared.clone());
    prepared
}

fn is_stopword(t: &str) -> bool {
    static SORTED: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    let words = SORTED.get_or_init(|| {
        let mut words = STOPWORDS.to_vec();
        words.sort_unstable();
        words.dedup();
        words
    });
    words.binary_search(&t).is_ok()
}

#[inline]
fn flush_token(lower: &str, start: &mut usize, spans: &mut Vec<(usize, usize)>) {
    let end = lower.len();
    if end - *start >= 3 && !is_stopword(&lower[*start..end]) {
        spans.push((*start, end));
    }
    *start = end;
}

fn tokenize(raw: &str) -> Tokens {
    let mut lower = String::with_capacity(raw.len());
    let mut spans = Vec::with_capacity(raw.len() / 8);
    let mut start = 0usize;

    if raw.is_ascii() {
        for &b in raw.as_bytes() {
            if b.is_ascii_alphanumeric() {
                lower.push(b.to_ascii_lowercase() as char);
            } else {
                flush_token(&lower, &mut start, &mut spans);
            }
        }
    } else {
        for ch in raw.chars() {
            if ch.is_ascii() {
                if ch.is_ascii_alphanumeric() {
                    lower.push(ch.to_ascii_lowercase());
                } else {
                    flush_token(&lower, &mut start, &mut spans);
                }
            } else {
                // Même découpage que `to_lowercase().split(!is_alphanumeric)`.
                for lc in ch.to_lowercase() {
                    if lc.is_alphanumeric() {
                        lower.push(lc);
                    } else {
                        flush_token(&lower, &mut start, &mut spans);
                    }
                }
            }
        }
    }
    flush_token(&lower, &mut start, &mut spans);
    Tokens { lower, spans }
}

#[inline]
fn hash2(raw: &str) -> (u64, u64) {
    let mut a = 0xcbf2_9ce4_8422_2325u64;
    let mut b = 0x9e37_79b9_7f4a_7c15u64;
    let (chunks, remainder) = raw.as_bytes().as_chunks::<8>();
    for c in chunks {
        let v = u64::from_le_bytes(*c);
        a = (a ^ v).wrapping_mul(0x1000_0000_01b3);
        b = (b.rotate_left(27) ^ v).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }
    for &x in remainder {
        a = (a ^ x as u64).wrapping_mul(0x1000_0000_01b3);
        b = (b.rotate_left(11) ^ x as u64).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }
    (a ^ raw.len() as u64, b ^ (raw.len() as u64).rotate_left(32))
}

/// Construit une requête FTS5 (guillemets par terme, liaison `op`).
fn fts_query(raw: &str, op: &str) -> String {
    let ts = tokens_shared(raw);
    if ts.is_empty() {
        return String::new();
    }
    let mut q =
        String::with_capacity(ts.iter().map(|t| t.len() + 2).sum::<usize>() + op.len() * ts.len());
    for (i, t) in ts.iter().enumerate() {
        if i > 0 {
            q.push_str(op);
        }
        q.push('"');
        q.push_str(t);
        q.push('"');
    }
    q
}

fn fts_search(c: &Connection, query: &str, limit: usize) -> Result<Vec<Hit>> {
    // d'abord AND (tous les termes significatifs), sinon OR (un des termes).
    for op in [" AND ", " OR "] {
        let q = fts_query(query, op);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = c.prepare(
            "SELECT k.id, k.sujet, k.contenu, d.source, bm25(knowledge_fts) AS rank
             FROM knowledge_fts
             JOIN knowledge k ON k.id = knowledge_fts.rowid
             JOIN documents d ON d.id = k.document_id
             WHERE knowledge_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![q, limit as i64], |r| {
            let rank: f64 = r.get(4).unwrap_or(0.0);
            Ok(Hit {
                id: r.get(0)?,
                sujet: r.get(1)?,
                contenu: r.get(2)?,
                source: r.get(3)?,
                score: (1.0 / (1.0 + rank.abs())) as f32,
            })
        })?;
        let hits: Vec<Hit> = rows.filter_map(|x| x.ok()).collect();
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}

fn like_search(c: &Connection, query: &str, limit: usize) -> Result<Vec<Hit>> {
    // `%`, `_` et `\` sont des métacaractères LIKE : une recherche de « 100 % »
    // ou « a_b » doit rester littérale (sinon `%` matche tout).
    let pat = format!("%{}%", escape_like(query));
    let mut stmt = c.prepare(
        "SELECT k.id, k.sujet, k.contenu, d.source
         FROM knowledge k
         JOIN documents d ON d.id = k.document_id
         WHERE k.contenu LIKE ?1 ESCAPE '\\' OR k.sujet LIKE ?1 ESCAPE '\\'
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![pat, limit as i64], |r| {
        Ok(Hit {
            id: r.get(0)?,
            sujet: r.get(1)?,
            contenu: r.get(2)?,
            source: r.get(3)?,
            score: 0.5,
        })
    })?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/// Échappe les métacaractères LIKE pour une recherche littérale
/// (utilisé avec `ESCAPE '\'`).
fn escape_like(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for ch in q.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Recherche hybride FTS5 + vectoriel. `degraded` = pas d'embedder / pas de vecteurs.
pub async fn search(query: &str, limit: usize) -> (Vec<Hit>, Option<String>) {
    // L'embedding est une requête réseau (await) ; tout le reste est du SQLite
    // synchrone (FTS5 + scan des vecteurs). Cette recherche tourne à **chaque
    // tour** (injection de connaissance) : elle ne doit pas bloquer un worker du
    // runtime. On isole donc l'embedding, puis la base part en `spawn_blocking`.
    let embedder = crate::memory::embedder_id();
    let (qv, embed_err) = match &embedder {
        Some(_) => match crate::memory::embed_for_search(query).await {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(format!("embedding requête échoué: {e}"))),
        },
        None => (None, None),
    };

    let q = query.to_string();
    if let Ok((hits, degraded)) =
        tokio::task::spawn_blocking(move || search_blocking(&q, limit, embedder, qv)).await
    {
        return (hits, degraded.or(embed_err));
    }
    // La tâche bloquante a paniqué : on dégrade, sans mentir sur la cause.
    (
        Vec::new(),
        Some("recherche interrompue (tâche bloquante)".into()),
    )
}

/// En dessous de ce nombre de vecteurs, le scoring reste séquentiel.
const PARALLEL_SCORE_MIN: usize = 256;
/// Plafond de threads pour ne pas saturer la machine sur un scan ponctuel.
const PARALLEL_SCORE_MAX_THREADS: usize = 8;

/// Compare deux scores pour un tri décroissant, avec tie-break par id.
fn by_score_desc(a: &(i64, f32), b: &(i64, f32)) -> std::cmp::Ordering {
    b.1.partial_cmp(&a.1)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.0.cmp(&b.0))
}

/// Nombre de vecteurs lus par paquet pendant une recherche.
const VECTOR_SCAN_BATCH: usize = 4096;

/// Lit les embeddings par paquets dans un **buffer contigu** (ids + offsets +
/// octets), puis score en parallele. Aucune allocation par ligne : l'ancienne
/// version faisait `r.get::<Vec<u8>>()` (un `Vec` par vecteur).
fn top_k_by_cosine(
    c: &Connection,
    embedder: &str,
    qv: &[f32],
    limit: usize,
) -> Result<Vec<(i64, f32)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = c.prepare("SELECT knowledge_id, vector FROM embeddings WHERE embedder = ?1")?;
    let mut rows = stmt.query(params![embedder])?;

    let mut ids: Vec<i64> = Vec::with_capacity(VECTOR_SCAN_BATCH);
    let mut offsets: Vec<usize> = Vec::with_capacity(VECTOR_SCAN_BATCH + 1);
    let mut bytes: Vec<u8> = Vec::new();
    let mut top: Vec<(i64, f32)> = Vec::with_capacity(limit.saturating_add(VECTOR_SCAN_BATCH));

    loop {
        ids.clear();
        offsets.clear();
        bytes.clear();
        offsets.push(0);
        while ids.len() < VECTOR_SCAN_BATCH {
            match rows.next()? {
                Some(r) => {
                    ids.push(r.get(0)?);
                    let blob = match r.get_ref(1)? {
                        rusqlite::types::ValueRef::Blob(b) => b,
                        _ => &[][..],
                    };
                    bytes.extend_from_slice(blob);
                    offsets.push(bytes.len());
                }
                None => break,
            }
        }
        if ids.is_empty() {
            break;
        }
        top.extend(score_contiguous(qv, &ids, &offsets, &bytes));
        if top.len() > limit {
            top.select_nth_unstable_by(limit, by_score_desc);
            top.truncate(limit);
        }
    }
    top.sort_by(by_score_desc);
    Ok(top)
}

/// Score cosinus d'un paquet contigu : `bytes[offsets[i]..offsets[i+1]]` est le
/// BLOB du vecteur `ids[i]`. Repartit le travail sur plusieurs threads au-dela
/// d'un seuil ; le resultat reste dans l'ordre des lignes.
fn score_contiguous(qv: &[f32], ids: &[i64], offsets: &[usize], bytes: &[u8]) -> Vec<(i64, f32)> {
    fn score_range(
        qv: &[f32],
        ids: &[i64],
        offsets: &[usize],
        bytes: &[u8],
        range: std::ops::Range<usize>,
        out: &mut Vec<(i64, f32)>,
    ) {
        // x86_64 little-endian : cosinus fusionne directement sur les octets du
        // BLOB (aucun Vec<f32> intermediaire). Ailleurs : decode + cosinus
        // vectorise (NEON/repli).
        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            for i in range {
                out.push((
                    ids[i],
                    cosine_le_bytes(qv, &bytes[offsets[i]..offsets[i + 1]]),
                ));
            }
        }
        #[cfg(not(all(target_arch = "x86_64", target_endian = "little")))]
        {
            let mut buf = Vec::with_capacity(qv.len());
            for i in range {
                let blob = &bytes[offsets[i]..offsets[i + 1]];
                buf.clear();
                buf.extend(
                    blob.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c)),
                );
                out.push((ids[i], cosine(qv, &buf)));
            }
        }
    }

    let n = ids.len();
    let threads = std::thread::available_parallelism()
        .map(|x| x.get())
        .unwrap_or(1)
        .min(PARALLEL_SCORE_MAX_THREADS);
    if n < PARALLEL_SCORE_MIN || threads <= 1 {
        let mut out = Vec::with_capacity(n);
        score_range(qv, ids, offsets, bytes, 0..n, &mut out);
        return out;
    }
    let chunk = n.div_ceil(threads);
    let mut out = Vec::with_capacity(n);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..n)
            .step_by(chunk)
            .map(|start| {
                let end = (start + chunk).min(n);
                scope.spawn(move || {
                    let mut local = Vec::with_capacity(end - start);
                    score_range(qv, ids, offsets, bytes, start..end, &mut local);
                    local
                })
            })
            .collect();
        for handle in handles {
            if let Ok(local) = handle.join() {
                out.extend(local);
            }
        }
    });
    out
}

// ---------------------------------------------------------------------------
// Cache de vecteurs : evite de relire les BLOB a chaque recherche.
// ---------------------------------------------------------------------------

struct VectorCacheData {
    ids: Vec<i64>,
    offsets: Vec<usize>,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DbVersion {
    main_ns: u128,
    main_len: u64,
    wal_ns: u128,
    wal_len: u64,
}

struct VectorCacheEntry {
    embedder: String,
    version: DbVersion,
    data: Arc<VectorCacheData>,
}

static VECTOR_CACHE: OnceLock<Mutex<Option<VectorCacheEntry>>> = OnceLock::new();

fn file_version(p: &Path) -> (u128, u64) {
    match std::fs::metadata(p) {
        Ok(md) => {
            let len = md.len();
            let ns = md
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (ns, len)
        }
        Err(_) => (0, 0),
    }
}

/// Version de la base. **Inclut le fichier `-wal`** : en mode WAL, les commits
/// n'ecrivent pas forcement dans `knowledge.db` avant checkpoint, donc se fier
/// au seul fichier principal donnerait des vecteurs perimes.
fn db_version(p: &Path) -> DbVersion {
    let (main_ns, main_len) = file_version(p);
    let wal = PathBuf::from(format!("{}-wal", p.to_string_lossy()));
    let (wal_ns, wal_len) = file_version(&wal);
    DbVersion {
        main_ns,
        main_len,
        wal_ns,
        wal_len,
    }
}

fn vector_cache_limit_bytes() -> u64 {
    crate::util::env_u64("ZER0_VECTOR_CACHE_MAX_MB", 256, 0).saturating_mul(1024 * 1024)
}

/// Estimation de la taille des vecteurs d'un embedder (1er LENGTH x nb lignes).
fn embeddings_bytes_estimate(c: &Connection, embedder: &str) -> Option<u64> {
    let per: i64 = c
        .query_row(
            "SELECT LENGTH(vector) FROM embeddings WHERE embedder = ?1 LIMIT 1",
            params![embedder],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()?;
    if per <= 0 {
        return Some(0);
    }
    let count: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM embeddings WHERE embedder = ?1",
            params![embedder],
            |r| r.get(0),
        )
        .ok()?;
    Some((per as u64).saturating_mul(count.max(0) as u64))
}

fn load_embeddings_contiguous(c: &Connection, embedder: &str) -> Result<VectorCacheData> {
    let mut stmt = c.prepare("SELECT knowledge_id, vector FROM embeddings WHERE embedder = ?1")?;
    let mut rows = stmt.query(params![embedder])?;
    let mut ids: Vec<i64> = Vec::new();
    let mut offsets: Vec<usize> = Vec::with_capacity(1);
    let mut bytes: Vec<u8> = Vec::new();
    offsets.push(0);
    while let Some(r) = rows.next()? {
        ids.push(r.get(0)?);
        let blob = match r.get_ref(1)? {
            rusqlite::types::ValueRef::Blob(b) => b,
            _ => &[][..],
        };
        bytes.extend_from_slice(blob);
        offsets.push(bytes.len());
    }
    Ok(VectorCacheData {
        ids,
        offsets,
        bytes,
    })
}

/// Recherche vectorielle avec cache en memoire, invalide par version de la base
/// (`knowledge.db` **et** `-wal`). Un seul embedder est couvert ; borne par
/// `ZER0_VECTOR_CACHE_MAX_MB` (defaut 256, 0 = desactive).
fn top_k_cached(
    c: &Connection,
    db_path: &Path,
    embedder: &str,
    qv: &[f32],
    limit: usize,
) -> Result<Vec<(i64, f32)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let cap = vector_cache_limit_bytes();
    if cap == 0 {
        return top_k_by_cosine(c, embedder, qv, limit);
    }
    let version = db_version(db_path);
    let cache = VECTOR_CACHE.get_or_init(|| Mutex::new(None));

    let hit = {
        let g = cache.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            Some(e) if e.embedder == embedder && e.version == version => Some(e.data.clone()),
            _ => None,
        }
    };

    let data = match hit {
        Some(d) => d,
        None => {
            // Trop gros pour le cache : on garde le scan par paquets (memoire bornee).
            if let Some(est) = embeddings_bytes_estimate(c, embedder) {
                if est > cap {
                    return top_k_by_cosine(c, embedder, qv, limit);
                }
            }
            let d = Arc::new(load_embeddings_contiguous(c, embedder)?);
            if d.bytes.len() as u64 <= cap {
                let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(VectorCacheEntry {
                    embedder: embedder.to_string(),
                    version,
                    data: d.clone(),
                });
            }
            d
        }
    };

    let mut top = score_contiguous(qv, &data.ids, &data.offsets, &data.bytes);
    if top.len() > limit {
        top.select_nth_unstable_by(limit, by_score_desc);
        top.truncate(limit);
    }
    top.sort_by(by_score_desc);
    Ok(top)
}

/// Préchauffe le cache de vecteurs depuis une connexion déjà ouverte.
/// Best-effort : ne stocke rien si la base est trop grosse ou change pendant la
/// lecture (re-vérification de version avant stockage).
fn prewarm_vector_cache(c: &Connection, db: &Path, embedder: &str, cap: u64) -> Result<()> {
    let version = db_version(db);
    let cache = VECTOR_CACHE.get_or_init(|| Mutex::new(None));
    {
        let g = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = g.as_ref() {
            if e.embedder == embedder && e.version == version {
                return Ok(());
            }
        }
    }
    if let Some(est) = embeddings_bytes_estimate(c, embedder) {
        if est > cap {
            return Ok(());
        }
    }
    let data = Arc::new(load_embeddings_contiguous(c, embedder)?);
    if data.bytes.len() as u64 > cap {
        return Ok(());
    }
    // La base a pu changer pendant la lecture : ne pas cacher du périmé.
    if db_version(db) != version {
        return Ok(());
    }
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(VectorCacheEntry {
        embedder: embedder.to_string(),
        version,
        data,
    });
    Ok(())
}

/// Lance un thread dédié qui préchauffe le cache de vecteurs (si un embedder
/// est configuré et que la base tient sous le plafond mémoire). Une seule fois
/// par process ; les erreurs sont journalisées, jamais fatales.
pub fn spawn_vector_cache_warm() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(embedder) = crate::memory::embedder_id() else {
            return;
        };
        let cap = vector_cache_limit_bytes();
        if cap == 0 {
            return;
        }
        let db = db_path();
        if !db.is_file() {
            return;
        }
        std::thread::spawn(move || {
            if let Ok(c) = open() {
                if let Err(e) = prewarm_vector_cache(&c, &db, &embedder, cap) {
                    crate::logging::log_warn(
                        "vector_cache_warm_failed",
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            }
        });
    });
}

#[cfg(test)]
fn vector_cache_warm_for(embedder: &str, db: &Path) -> bool {
    let version = db_version(db);
    let cache = VECTOR_CACHE.get_or_init(|| Mutex::new(None));
    let g = cache.lock().unwrap_or_else(|e| e.into_inner());
    matches!(g.as_ref(), Some(e) if e.embedder == embedder && e.version == version)
}

/// Partie 100 % synchrone de la recherche (exécutée hors du runtime async).
fn search_blocking(
    query: &str,
    limit: usize,
    embedder: Option<String>,
    qv: Option<Vec<f32>>,
) -> (Vec<Hit>, Option<String>) {
    let c = match open() {
        Ok(c) => c,
        Err(e) => return (Vec::new(), Some(format!("DB: {e}"))),
    };

    let mut hits = fts_search(&c, query, limit).unwrap_or_default();
    let mut degraded = None;

    match (embedder, qv) {
        (Some(embedder), Some(qv)) => {
            let db = db_path();
            if let Ok(vec_scores) = top_k_cached(&c, &db, &embedder, &qv, limit) {
                for (id, s) in vec_scores {
                    if let Some(h) = hits.iter_mut().find(|h| h.id == id) {
                        h.score = (h.score + s).max(h.score);
                    } else if let Ok(mut stmt) = c.prepare(
                        "SELECT k.id, k.sujet, k.contenu, d.source
                         FROM knowledge k
                         JOIN documents d ON d.id = k.document_id
                         WHERE k.id = ?1",
                    ) {
                        if let Ok(r) = stmt.query_row(params![id], |r| {
                            Ok(Hit {
                                id: r.get(0)?,
                                sujet: r.get(1)?,
                                contenu: r.get(2)?,
                                source: r.get(3)?,
                                score: s,
                            })
                        }) {
                            hits.push(r);
                        }
                    }
                }
            }
        }
        _ => {
            if hits.is_empty() {
                hits = like_search(&c, query, limit).unwrap_or_default();
                degraded = Some("aucun embedder configuré → recherche FTS5/LIKE".into());
            }
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    (hits, degraded)
}

// ------------------------------------------------------------------- ingestion

/// Bilan d'une ingestion : ce qui a réussi **et** ce qui a échoué.
///
/// Avant, `ingest_dir` retournait `(fichiers, chunks)` et avalait les erreurs
/// d'embedding (`if let Ok(v) = embed(...)`). Résultat mesuré : 249 chunks
/// indexés, **32 vecteurs**, et la commande affichait un succès. Un index
/// couvert à 13 % sans le dire est pire qu'un échec franc.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    pub files: usize,
    /// Fichiers inchangés sautés grâce à `ingest_state`.
    pub skipped: usize,
    pub chunks: usize,
    /// Chunks dont le vecteur a été calculé et stocké.
    pub embedded: usize,
    /// Chunks dont l'embedding a échoué (le chunk reste indexé en FTS5).
    pub embed_failed: usize,
    /// Entrées de cache évincées pour respecter la limite d'espace.
    pub cache_evicted: usize,
    /// Première erreur rencontrée, pour ne pas laisser l'utilisateur deviner.
    pub first_error: Option<String>,
}

impl IngestReport {
    /// Message lisible : ne cache jamais un échec partiel.
    pub fn summary(&self, dir: &Path) -> String {
        let mut s = format!(
            "Indexé : {} fichier(s), {} chunk(s) depuis {}",
            self.files,
            self.chunks,
            dir.display()
        );
        if self.skipped > 0 {
            s.push_str(&format!(
                "\n  {} fichier(s) inchangé(s) ignoré(s) (ingest_state)",
                self.skipped
            ));
        }
        if self.embed_failed > 0 {
            s.push_str(&format!(
                "\n⚠ {} chunk(s) SANS vecteur ({} avec) — la recherche reste FTS5 pour eux",
                self.embed_failed, self.embedded
            ));
            if let Some(e) = &self.first_error {
                s.push_str(&format!("\n  première erreur : {e}"));
            }
        } else if self.embedded > 0 {
            s.push_str(&format!("\n{} vecteur(s) calculé(s)", self.embedded));
        }
        if self.cache_evicted > 0 {
            s.push_str(&format!(
                "\n  cache embeddings : {} entrée(s) évincée(s) (limite ZER0_EMBED_CACHE_MAX_MB)",
                self.cache_evicted
            ));
        }
        s
    }
}

/// Indexe un dossier (récursif). `embed=true` calcule les embeddings (si embedder configuré).
/// Avancement d'une ingestion (chunks traités sur le total estimé).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestProgress {
    pub done: usize,
    pub total: usize,
    pub elapsed: std::time::Duration,
}

impl IngestProgress {
    pub fn pct(&self) -> usize {
        match self.total {
            0 => 100,
            total => (100 * self.done / total).min(100),
        }
    }

    /// Secondes par chunk (0 tant qu'aucun n'est traité).
    pub fn secs_per_chunk(&self) -> f64 {
        if self.done == 0 {
            0.0
        } else {
            self.elapsed.as_secs_f64() / self.done as f64
        }
    }

    /// Estimation du temps restant, `None` si on ne peut pas la calculer.
    pub fn eta(&self) -> Option<std::time::Duration> {
        if self.done == 0 || self.total <= self.done {
            return None;
        }
        let secs = self.secs_per_chunk() * (self.total - self.done) as f64;
        std::time::Duration::try_from_secs_f64(secs).ok()
    }
}

/// Faut-il publier cet avancement ? Tous les 5 % (au moins 1 chunk) et à la fin.
pub fn should_report(done: usize, total: usize) -> bool {
    if done == 0 {
        return false;
    }
    if done >= total {
        return true;
    }
    let step = (total / 20).max(1);
    done.is_multiple_of(step)
}

/// Ligne d'avancement lisible (pure : testable sans terminal).
pub fn progress_text(p: IngestProgress) -> String {
    let mut out = format!("[{} / {} chunks] {} %", p.done, p.total, p.pct());
    if p.done > 0 {
        out.push_str(&format!(" — {:.1} s/chunk", p.secs_per_chunk()));
    }
    // Une ETA n'a de sens qu'avec une mesure réelle : sans embedder, tout est
    // instantané et « reste ≈ 1 min » serait un mensonge.
    if let Some(eta) = p.eta() {
        if p.secs_per_chunk() >= 0.5 {
            let mins = (eta.as_secs_f64() / 60.0).round() as u64;
            out.push_str(&format!(" · reste ≈ {mins} min"));
        }
    }
    out
}

/// Taille d'un chunk d'ingestion, en octets.
const CHUNK_BYTES: usize = 1200;

/// État d'ingestion d'un fichier : permet de sauter les fichiers inchangés.
#[derive(Debug, Clone)]
struct IngestStateRow {
    mtime_ns: i64,
    size: i64,
    embedder: Option<String>,
    chunks: usize,
}

/// Nombre de chunks estimé à partir de la taille du fichier.
///
/// Sert uniquement à la progression : le nombre exact est dans
/// `report.chunks`. Cela évite une pré-passe qui relisait tout le corpus.
fn estimate_chunks(size: i64) -> usize {
    if size <= 0 {
        0
    } else {
        (size as usize).div_ceil(CHUNK_BYTES)
    }
}

fn mtime_ns(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn load_ingest_state(c: &Connection) -> Result<HashMap<String, IngestStateRow>> {
    let mut stmt =
        c.prepare("SELECT source, mtime_ns, size, embedder, chunks FROM ingest_state")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            IngestStateRow {
                mtime_ns: r.get(1)?,
                size: r.get(2)?,
                embedder: r.get(3)?,
                chunks: r.get::<_, i64>(4)? as usize,
            },
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (source, state) = row?;
        out.insert(source, state);
    }
    Ok(out)
}

fn save_ingest_state(c: &Connection, rows: &[(String, IngestStateRow)]) -> Result<()> {
    let mut stmt = c.prepare_cached(
        "INSERT INTO ingest_state(source, mtime_ns, size, embedder, chunks)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(source) DO UPDATE SET
             mtime_ns = excluded.mtime_ns,
             size = excluded.size,
             embedder = excluded.embedder,
             chunks = excluded.chunks",
    )?;
    for (source, state) in rows {
        stmt.execute(params![
            source,
            state.mtime_ns,
            state.size,
            &state.embedder,
            state.chunks as i64
        ])?;
    }
    Ok(())
}

/// Chunks validés entre deux `COMMIT`. Un `Ctrl+C` conserve donc les chunks
/// déjà commités au lieu de perdre toute l'ingestion (constaté : 40 min de
/// calcul perdues d'un coup).
const COMMIT_EVERY: usize = 25;

pub async fn ingest_dir(dir: &Path, embed: bool) -> Result<IngestReport> {
    ingest_dir_with(dir, embed, &|_| {}).await
}

/// Embeddings calculés simultanément pendant l'ingestion.
///
/// L'embedding est un appel réseau : le faire chunk par chunk laissait le CPU
/// et le réseau inactifs entre chaque réponse. Borné pour ne pas saturer le
/// provider ; `ZER0_EMBED_CONCURRENCY=1` rétablit l'ancien comportement.
fn embed_concurrency() -> usize {
    crate::util::env_u64("ZER0_EMBED_CONCURRENCY", 4, 1).clamp(1, 16) as usize
}

/// Nombre de chunks envoyés dans une même requête `/embeddings`.
///
/// `ZER0_EMBED_BATCH=1` rétablit une requête par chunk. Les providers
/// OpenAI-compatibles acceptent généralement un tableau ; en cas de refus,
/// `embed_chunks` retombe automatiquement sur des requêtes individuelles.
fn embed_batch_size() -> usize {
    crate::util::env_u64("ZER0_EMBED_BATCH", 8, 1).clamp(1, 64) as usize
}

/// Résultat d'embedding d'un chunk (vecteur ou message d'échec).
type EmbedResult = std::result::Result<Vec<f32>, String>;

/// Budget de chunks par vague : borne la mémoire indépendamment du nombre de
/// fichiers et de leur taille. `ZER0_INGEST_CHUNKS=64` réduit encore le pic.
fn ingest_chunk_budget() -> usize {
    crate::util::env_u64("ZER0_INGEST_CHUNKS", 256, 16).clamp(16, 2048) as usize
}

/// Un fichier lu et découpé, prêt à être écrit. La lecture/découpage se fait
/// hors de la boucle d'écriture SQLite pour que les deux se chevauchent.
struct PreparedFile {
    source: String,
    mtime: i64,
    size: i64,
    sujet: String,
    chunks: Vec<String>,
}

/// Lit un fichier et le découpe. Retourne `None` si la lecture échoue : le
/// fichier est simplement ignoré, comme avant.
fn prepare_file(path: &Path, source: String, mtime: i64, size: i64) -> Option<PreparedFile> {
    let text = std::fs::read_to_string(path).ok()?;
    // Un BOM en tête (UTF-8, écrit par PowerShell `Set-Content -Encoding UTF8`)
    // fait échouer `llama-server` : `invalid unordered_map<K, T> key`, HTTP 500.
    // On le retire ici pour que le chunk reste embeddable. Emprunt : aucune
    // copie du fichier quand il n'y a pas de BOM (cas courant).
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let sujet = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let parts: Vec<String> = chunks(text, CHUNK_BYTES)
        .into_iter()
        .filter(|ch| !ch.trim().is_empty())
        .collect();
    Some(PreparedFile {
        source,
        mtime,
        size,
        sujet,
        chunks: parts,
    })
}

/// Un chunk en attente d'embedding/insertion.
struct WaveChunk {
    document_id: i64,
    sujet: String,
    text: String,
}

/// Calcule les embeddings d'un fichier en concurrence bornée, puis les rend
/// dans l'ordre des chunks (l'insertion SQLite reste déterministe).
async fn embed_chunks(chunks: &[String]) -> Vec<EmbedResult> {
    if chunks.is_empty() {
        return Vec::new();
    }
    if chunks.len() == 1 {
        return vec![crate::memory::embed(&chunks[0])
            .await
            .map_err(|e| format!("{e}"))];
    }
    let concurrency = embed_concurrency();
    let batch_size = embed_batch_size();
    let batches: Vec<(usize, Vec<String>)> = chunks
        .chunks(batch_size)
        .enumerate()
        .map(|(i, batch)| (i, batch.to_vec()))
        .collect();
    let mut results: Vec<(usize, Vec<EmbedResult>)> =
        futures_util::stream::iter(batches.into_iter().map(|(batch_idx, batch)| async move {
            let mut out: Vec<EmbedResult> = Vec::with_capacity(batch.len());
            if batch.len() == 1 {
                out.push(
                    crate::memory::embed(&batch[0])
                        .await
                        .map_err(|e| format!("{e}")),
                );
            } else {
                match crate::memory::embed_batch(&batch).await {
                    Ok(vectors) if vectors.len() == batch.len() => {
                        out.extend(vectors.into_iter().map(Ok));
                    }
                    // Provider sans support du tableau, réponse partielle ou
                    // erreur : on retombe sur les requêtes individuelles.
                    _ => {
                        for ch in &batch {
                            out.push(crate::memory::embed(ch).await.map_err(|e| format!("{e}")));
                        }
                    }
                }
            }
            (batch_idx, out)
        }))
        .buffer_unordered(concurrency)
        .collect()
        .await;
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().flat_map(|(_, v)| v).collect()
}

/// Résout les embeddings d'un lot de textes via le cache, puis le provider
/// pour les seuls manquants. Retourne un résultat par texte (ordre conservé).
async fn embeddings_with_cache(
    c: &mut Connection,
    texts: &[String],
    embedder: &str,
) -> Vec<Option<EmbedResult>> {
    let mut out: Vec<Option<EmbedResult>> = vec![None; texts.len()];
    let mut misses: Vec<(usize, String, String)> = Vec::new();
    for (idx, text) in texts.iter().enumerate() {
        let hash = chunk_hash(text);
        if let Some(vector) = embedding_cache_get(c, &hash, embedder) {
            out[idx] = Some(Ok(vector));
        } else {
            misses.push((idx, hash, text.clone()));
        }
    }
    if !misses.is_empty() {
        let miss_texts: Vec<String> = misses.iter().map(|(_, _, text)| text.clone()).collect();
        let results = embed_chunks(&miss_texts).await;
        for ((idx, hash, _), result) in misses.into_iter().zip(results) {
            if let Ok(vector) = &result {
                embedding_cache_put(c, &hash, embedder, vector);
            }
            out[idx] = Some(result);
        }
    }
    out
}

/// Réessaie les embeddings qui ont échoué pendant une ingestion, par paquets
/// bornés. `failed_ids` contient les ids des chunks déjà insérés sans vecteur.
async fn repair_failed_embeddings(
    c: &mut Connection,
    failed_ids: &[i64],
    embedder: &str,
    report: &mut IngestReport,
) -> Result<()> {
    if failed_ids.is_empty() {
        return Ok(());
    }
    let budget = ingest_chunk_budget();
    let mut still_failed = 0usize;
    for batch in failed_ids.chunks(budget) {
        let mut ids = Vec::with_capacity(batch.len());
        let mut texts = Vec::with_capacity(batch.len());
        {
            let mut stmt = c.prepare_cached("SELECT contenu FROM knowledge WHERE id = ?1")?;
            for id in batch {
                if let Ok(text) = stmt.query_row(params![id], |r| r.get::<_, String>(0)) {
                    ids.push(*id);
                    texts.push(text);
                }
            }
        }
        let vectors = embeddings_with_cache(c, &texts, embedder).await;
        {
            let mut stmt = c.prepare_cached(
                "INSERT OR REPLACE INTO embeddings(knowledge_id, embedder, vector) VALUES (?1, ?2, ?3)",
            )?;
            for (id, result) in ids.iter().zip(vectors) {
                match result {
                    Some(Ok(vector)) => {
                        stmt.execute(params![id, embedder, f32_to_blob(&vector)])?;
                        report.embedded += 1;
                    }
                    Some(Err(e)) => {
                        still_failed += 1;
                        if report.first_error.is_none() {
                            report.first_error = Some(e);
                        }
                    }
                    None => {
                        still_failed += 1;
                    }
                }
            }
        }
        c.execute_batch("COMMIT")?;
        c.execute_batch("BEGIN")?;
    }
    report.embed_failed = still_failed;
    if still_failed == 0 {
        report.first_error = None;
    }
    Ok(())
}
///
/// La vague est le seul gros objet en mémoire : elle est plafonnée par
/// `ZER0_INGEST_CHUNKS`. Les écritures SQLite restent sur la tâche courante.
#[allow(clippy::too_many_arguments)]
async fn flush_wave(
    c: &mut Connection,
    wave: &mut Vec<WaveChunk>,
    embedder: &Option<String>,
    failed_ids: &mut Vec<i64>,
    report: &mut IngestReport,
    progress: &(dyn Fn(IngestProgress) + Sync),
    total: usize,
    started: std::time::Instant,
) -> Result<()> {
    if wave.is_empty() {
        return Ok(());
    }
    let texts: Vec<String> = wave.iter().map(|w| w.text.clone()).collect();
    let vectors: Vec<Option<EmbedResult>> = if let Some(emb) = embedder {
        embeddings_with_cache(c, &texts, emb).await
    } else {
        vec![None; wave.len()]
    };
    // Instructions exécutées une fois par chunk : on les prépare une seule fois
    // par vague. `prepare_cached` les garde aussi d'une vague à l'autre.
    let mut stmt_knowledge =
        c.prepare_cached("INSERT INTO knowledge(document_id, sujet, contenu) VALUES (?1, ?2, ?3)")?;
    let mut stmt_fts =
        c.prepare_cached("INSERT INTO knowledge_fts(rowid, sujet, contenu) VALUES (?1, ?2, ?3)")?;
    let mut stmt_emb = c.prepare_cached(
        "INSERT OR REPLACE INTO embeddings(knowledge_id, embedder, vector) VALUES (?1, ?2, ?3)",
    )?;
    for (idx, item) in wave.iter().enumerate() {
        stmt_knowledge.execute(params![item.document_id, &item.sujet, &item.text])?;
        let id = c.last_insert_rowid();
        stmt_fts.execute(params![id, &item.sujet, &item.text])?;
        if let Some(emb) = embedder {
            // Ne JAMAIS avaler l'erreur : un chunk sans vecteur doit être
            // compté et signalé (constat : 249 chunks, 32 vecteurs, succès
            // affiché). Le chunk reste indexé en FTS5, ce n'est pas fatal.
            match vectors[idx].as_ref() {
                Some(Ok(v)) => {
                    stmt_emb.execute(params![id, emb, f32_to_blob(v)])?;
                    report.embedded += 1;
                }
                Some(Err(e)) => {
                    report.embed_failed += 1;
                    failed_ids.push(id);
                    if report.first_error.is_none() {
                        report.first_error = Some(e.clone());
                    }
                }
                None => {
                    report.embed_failed += 1;
                    failed_ids.push(id);
                    if report.first_error.is_none() {
                        report.first_error = Some("embedding manquant".into());
                    }
                }
            }
        }
        report.chunks += 1;
        if report.chunks.is_multiple_of(COMMIT_EVERY) {
            c.execute_batch("COMMIT")?;
            c.execute_batch("BEGIN")?;
        }
        // Un rapport **par chunk** : c'est l'appelant qui décide du rythme
        // d'affichage (1 s en TTY, 5 % en pipe, 20 % dans la TUI).
        progress(IngestProgress {
            done: report.chunks,
            total,
            elapsed: started.elapsed(),
        });
    }
    wave.clear();
    Ok(())
}

/// Comme `ingest_dir`, en publiant l'avancement (`progress`) au fil de l'eau.
pub async fn ingest_dir_with(
    dir: &Path,
    embed: bool,
    progress: &(dyn Fn(IngestProgress) + Sync),
) -> Result<IngestReport> {
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    if files.is_empty() {
        return Err(anyhow!("aucun fichier texte dans {}", dir.display()));
    }

    let mut c = open()?;
    let embedder = if embed {
        crate::memory::embedder_id()
    } else {
        None
    };
    let known = load_ingest_state(&c)?;

    // Planification : un fichier inchangé (même mtime, taille et embedder)
    // est sauté sans lecture ni réécriture.
    let mut jobs: Vec<(PathBuf, String, i64, i64)> = Vec::new();
    let mut skipped = 0usize;
    for f in &files {
        let Ok(md) = std::fs::metadata(f) else {
            continue;
        };
        let size = md.len() as i64;
        let mtime = mtime_ns(&md);
        let source = canonical_source(&f.to_string_lossy());
        let unchanged = known
            .get(&source)
            .is_some_and(|s| s.mtime_ns == mtime && s.size == size && s.embedder == embedder);
        if unchanged {
            skipped += 1;
        } else {
            jobs.push((f.clone(), source, mtime, size));
        }
    }

    let mut report = IngestReport {
        skipped,
        ..IngestReport::default()
    };
    if jobs.is_empty() {
        return Ok(report);
    }

    // Progression estimée par la taille : plus de pré-passe qui relisait tout
    // le corpus. Le nombre exact est dans `report.chunks` à la fin.
    let total: usize = jobs
        .iter()
        .map(|(_, _, _, size)| estimate_chunks(*size))
        .sum();
    let started = std::time::Instant::now();

    // Transaction par paquets de `COMMIT_EVERY` chunks : un fsync par chunk
    // serait très lent, une transaction unique perdrait tout en cas d'arrêt.
    c.execute_batch("BEGIN")?;
    let budget = ingest_chunk_budget();
    let mut wave: Vec<WaveChunk> = Vec::with_capacity(budget);
    let mut failed_ids: Vec<i64> = Vec::new();
    let mut pending_states: Vec<(String, IngestStateRow)> = Vec::new();

    // Résolution groupée des document_id : le coût ne dépend plus du nombre
    // de fichiers mais du nombre de paquets de 500.
    let job_sources: Vec<&str> = jobs.iter().map(|(_, s, _, _)| s.as_str()).collect();
    let doc_ids = resolve_document_ids(&c, &job_sources)?;

    // Lecture + découpage en parallèle, écriture SQLite séquentielle (SQLite
    // n'autorise qu'un seul writer). Le découpage chevauche ainsi les inserts.
    const READ_BATCH: usize = 128;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);

    for batch in jobs.chunks(READ_BATCH) {
        let mut prepared: Vec<Option<PreparedFile>> = (0..batch.len()).map(|_| None).collect();
        let per = batch.len().div_ceil(workers);
        std::thread::scope(|scope| {
            for (slots, part) in prepared.chunks_mut(per).zip(batch.chunks(per)) {
                scope.spawn(move || {
                    for (slot, (path, source, mtime, size)) in slots.iter_mut().zip(part) {
                        *slot = prepare_file(path, source.clone(), *mtime, *size);
                    }
                });
            }
        });

        // Planifie les remplacements du lot, puis supprime **en une requête**
        // les chunks (et entrées FTS) de tous les documents concernés.
        // (document_id, anciennes formes de chemin à nettoyer)
        type ReplacePlan = Vec<(i64, Vec<(Option<i64>, String)>)>;
        let items: Vec<PreparedFile> = prepared.into_iter().flatten().collect();
        let mut plan: ReplacePlan = Vec::with_capacity(items.len());
        let mut to_clear: Vec<i64> = Vec::new();
        for item in &items {
            let document_id = *doc_ids
                .get(&item.source)
                .ok_or_else(|| anyhow!("document_id manquant pour {}", item.source))?;
            to_clear.push(document_id);
            let mut olds = Vec::new();
            // … y compris les anciennes formes non canoniques du même fichier
            for old in legacy_source_forms(&item.source) {
                if old != item.source {
                    let id = existing_document_id(&c, &old);
                    if let Some(id) = id {
                        to_clear.push(id);
                    }
                    olds.push((id, old));
                }
            }
            plan.push((document_id, olds));
        }
        to_clear.sort_unstable();
        to_clear.dedup();
        delete_documents_chunks(&c, &to_clear)?;

        for (item, (document_id, olds)) in items.into_iter().zip(plan) {
            for (old_id, old) in olds {
                if let Some(id) = old_id {
                    c.execute("DELETE FROM documents WHERE id = ?1", params![id])?;
                }
                c.execute("DELETE FROM ingest_state WHERE source = ?1", params![old])?;
            }

            report.files += 1;
            let mut file_chunks = 0usize;
            for ch in item.chunks {
                file_chunks += 1;
                wave.push(WaveChunk {
                    document_id,
                    sujet: item.sujet.clone(),
                    text: ch,
                });
                if wave.len() >= budget {
                    flush_wave(
                        &mut c,
                        &mut wave,
                        &embedder,
                        &mut failed_ids,
                        &mut report,
                        progress,
                        total,
                        started,
                    )
                    .await?;
                }
            }

            pending_states.push((
                item.source,
                IngestStateRow {
                    mtime_ns: item.mtime,
                    size: item.size,
                    embedder: embedder.clone(),
                    chunks: file_chunks,
                },
            ));
        }
    }
    flush_wave(
        &mut c,
        &mut wave,
        &embedder,
        &mut failed_ids,
        &mut report,
        progress,
        total,
        started,
    )
    .await?;
    if let Some(emb) = &embedder {
        if !failed_ids.is_empty()
            && std::env::var("ZER0_EMBED_AUTO_REPAIR")
                .map(|v| v != "0")
                .unwrap_or(true)
        {
            // Une seule passe de rattrapage, par paquets bornés en mémoire.
            repair_failed_embeddings(&mut c, &failed_ids, emb, &mut report).await?;
        }
    }
    prune_orphans_on(&c)?;
    let cache_limit = embedding_cache_limit_bytes();
    if cache_limit > 0 {
        report.cache_evicted = limit_cache_on(&c, cache_limit)?;
    }
    // On ne mémorise l'état que si tous les vecteurs sont là : sinon le
    // prochain run doit retenter les fichiers, pas les considérer comme faits.
    if report.embed_failed == 0 {
        save_ingest_state(&c, &pending_states)?;
    }
    c.execute_batch("COMMIT")?;

    // L'estimation a pu dépasser le nombre réel : on force un dernier point à 100 %.
    if report.chunks > 0 {
        progress(IngestProgress {
            done: report.chunks,
            total: report.chunks,
            elapsed: started.elapsed(),
        });
    }
    Ok(report)
}

/// Ajoute un texte libre à la base, avec **le même pipeline** que l'ingestion
/// de fichiers (chunks + FTS5 + embeddings). `source` est l'identifiant :
/// ré-ajouter la même source remplace ses anciens chunks (idempotent).
///
/// Les embeddings sont calculés **avant** d'ouvrir la connexion : on ne tient
/// jamais un `Connection` (non-Send) à travers un `.await`.
pub async fn add(source: &str, sujet: &str, text: &str, embed: bool) -> Result<(usize, bool)> {
    if text.trim().is_empty() {
        return Err(anyhow!("texte vide"));
    }
    let parts: Vec<String> = chunks(text, CHUNK_BYTES)
        .into_iter()
        .filter(|c| !c.trim().is_empty())
        .collect();
    if parts.is_empty() {
        return Err(anyhow!("aucun contenu à indexer"));
    }

    let embedder = if embed {
        crate::memory::embedder_id()
    } else {
        None
    };
    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; parts.len()];
    if embedder.is_some() {
        for (i, ch) in parts.iter().enumerate() {
            if let Ok(v) = crate::memory::embed(ch).await {
                vectors[i] = Some(v);
            }
        }
    }
    let embedded = vectors.iter().any(|v| v.is_some());

    let source = canonical_source(source);
    let sujet = sujet.to_string();
    let n = parts.len();
    let embedder = embedder.filter(|_| embedded);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let c = open()?;
        c.execute_batch("BEGIN")?;
        let document_id = document_id_for(&c, &source)?;
        delete_document_chunks(&c, document_id)?;
        // Une source ajoutée manuellement ne doit plus être considérée comme
        // « inchangée » par une future ingestion de fichiers.
        c.execute(
            "DELETE FROM ingest_state WHERE source = ?1",
            params![source],
        )?;
        let mut stmt_knowledge = c.prepare_cached(
            "INSERT INTO knowledge(document_id, sujet, contenu) VALUES (?1, ?2, ?3)",
        )?;
        let mut stmt_fts = c.prepare_cached(
            "INSERT INTO knowledge_fts(rowid, sujet, contenu) VALUES (?1, ?2, ?3)",
        )?;
        let mut stmt_emb = c.prepare_cached(
            "INSERT OR REPLACE INTO embeddings(knowledge_id, embedder, vector) VALUES (?1, ?2, ?3)",
        )?;
        for (i, ch) in parts.iter().enumerate() {
            stmt_knowledge.execute(params![document_id, sujet, ch])?;
            let id = c.last_insert_rowid();
            stmt_fts.execute(params![id, sujet, ch])?;
            if let (Some(e), Some(v)) = (&embedder, vectors.get(i).and_then(|v| v.as_ref())) {
                stmt_emb.execute(params![id, e, f32_to_blob(v)])?;
            }
        }
        prune_orphans_on(&c)?;
        c.execute_batch("COMMIT")?;
        invalidate_history_cache();
        Ok(())
    })
    .await
    .map_err(|e| anyhow!("écriture KB interrompue: {e}"))??;

    Ok((n, embedded))
}

/// Indexe plusieurs textes en **une seule transaction**.
///
/// Utilisé par la compaction : chaque ancien message reçoit sa propre `source`
/// (hash de contenu), donc ré-ajouter la même source remplace ses chunks au
/// lieu de les dupliquer. Une seule ouverture de base et un seul prune final,
/// au lieu d'un `add` complet par message.
/// Cache mémoire des sources `history:` déjà vérifiées.
/// `true` = présente dans `knowledge`, `false` = vérifiée absente.
type HistoryCache = Mutex<HashMap<String, bool>>;

fn history_cache() -> &'static HistoryCache {
    static C: OnceLock<HistoryCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// À appeler après toute suppression/renommage de sources.
pub(crate) fn invalidate_history_cache() {
    if let Ok(mut c) = history_cache().lock() {
        c.clear();
    }
}

/// Toutes les sources sont-elles déjà connues comme présentes ?
/// Permet d'éviter complètement l'ouverture SQLite sur une compaction à vide.
fn all_history_cached(items: &[(String, String, String)]) -> bool {
    let Ok(cache) = history_cache().lock() else {
        return false;
    };
    !items.is_empty()
        && items.iter().all(|(source, _, _)| {
            let source = canonical_source(source);
            cache.get(&source) == Some(&true)
        })
}

struct AddRequest {
    items: Vec<(String, String, String)>,
    skip_existing: bool,
    reply: oneshot::Sender<Result<(usize, usize)>>,
}

static ADD_WORKER: OnceLock<Mutex<Option<mpsc::Sender<AddRequest>>>> = OnceLock::new();

fn add_worker_sender() -> Result<mpsc::Sender<AddRequest>> {
    let slot = ADD_WORKER.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = guard.as_ref() {
        return Ok(tx.clone());
    }

    let (tx, rx) = mpsc::channel::<AddRequest>();
    std::thread::Builder::new()
        .name("zer0-kb-writer".into())
        .spawn(move || {
            let c = match open() {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("{e}");
                    while let Ok(req) = rx.recv() {
                        let _ = req.reply.send(Err(anyhow!("{}", msg)));
                    }
                    return;
                }
            };
            while let Ok(req) = rx.recv() {
                let result = add_many_on(&c, &req.items, req.skip_existing);
                let _ = req.reply.send(result);
            }
        })
        .map_err(|e| anyhow!("thread KB: {e}"))?;

    *guard = Some(tx.clone());
    Ok(tx)
}

pub async fn add_many(
    items: Vec<(String, String, String)>,
    skip_existing: bool,
) -> Result<(usize, usize)> {
    if items.is_empty() {
        return Ok((0, 0));
    }
    // Early-out : aucune ouverture de base ni transaction si tout est déjà vu.
    if skip_existing && all_history_cached(&items) {
        return Ok((0, items.len()));
    }

    // Thread d'écriture dédié : une seule connexion, requêtes sérialisées.
    let sender = add_worker_sender()?;
    let (reply, rx) = oneshot::channel();
    sender
        .send(AddRequest {
            items,
            skip_existing,
            reply,
        })
        .map_err(|_| anyhow!("worker KB arrêté"))?;
    rx.await.map_err(|_| anyhow!("worker KB interrompu"))?
}

fn add_many_on(
    c: &Connection,
    items: &[(String, String, String)],
    skip_existing: bool,
) -> Result<(usize, usize)> {
    c.execute_batch("BEGIN")?;
    let sources: Vec<String> = items
        .iter()
        .map(|(source, _, _)| canonical_source(source))
        .collect();

    let mut skip = vec![false; items.len()];
    if skip_existing {
        let mut guard = history_cache().lock().unwrap_or_else(|e| e.into_inner());
        // Ne charger que les sources entrantes inconnues, par lots : pas de
        // scan de tout l'historique (H) à chaque compaction.
        let unknown: Vec<&String> = sources.iter().filter(|s| !guard.contains_key(*s)).collect();
        for batch in unknown.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!("SELECT source FROM documents WHERE source IN ({placeholders})");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(batch.iter().map(|s| s.as_str())),
                |r| r.get::<_, String>(0),
            )?;
            for row in rows {
                guard.insert(row?, true);
            }
            for source in batch {
                guard.entry(source.to_string()).or_insert(false);
            }
        }
        for (i, source) in sources.iter().enumerate() {
            skip[i] = guard.get(source) == Some(&true);
        }
    }

    // Résout une seule fois les ids des documents à remplacer, puis supprime
    // leurs anciens chunks (et entrées FTS) en une requête groupée.
    let active: Vec<&str> = sources
        .iter()
        .enumerate()
        .filter(|(i, _)| !(skip_existing && skip[*i]))
        .map(|(_, s)| s.as_str())
        .collect();
    let ids = resolve_document_ids(c, &active)?;
    let mut to_clear: Vec<i64> = active.iter().map(|s| ids[*s]).collect();
    to_clear.sort_unstable();
    to_clear.dedup();
    delete_documents_chunks(c, &to_clear)?;

    let mut del_state = c.prepare_cached("DELETE FROM ingest_state WHERE source = ?1")?;
    let mut stmt_knowledge =
        c.prepare_cached("INSERT INTO knowledge(document_id, sujet, contenu) VALUES (?1, ?2, ?3)")?;
    let mut stmt_fts =
        c.prepare_cached("INSERT INTO knowledge_fts(rowid, sujet, contenu) VALUES (?1, ?2, ?3)")?;

    let mut total = 0usize;
    let mut skipped = 0usize;
    let mut updated: Vec<(String, bool)> = Vec::new();
    for (idx, (_, sujet, text)) in items.iter().enumerate() {
        let source = &sources[idx];
        if skip_existing && skip[idx] {
            skipped += 1;
            continue;
        }
        let document_id = ids[source.as_str()];
        del_state.execute(params![source])?;
        let mut count = 0usize;
        for ch in chunks(text, CHUNK_BYTES) {
            if ch.trim().is_empty() {
                continue;
            }
            stmt_knowledge.execute(params![document_id, sujet, ch])?;
            let id = c.last_insert_rowid();
            stmt_fts.execute(params![id, sujet, ch])?;
            count += 1;
        }
        total += count;
        if skip_existing {
            updated.push((source.to_string(), count > 0));
        }
    }
    // Aucun embedding n'est créé ici : le trigger de suppression s'occupe des
    // anciens vecteurs. Pas besoin de `prune_orphans_on` (O(E)).
    c.execute_batch("COMMIT")?;

    if skip_existing {
        let mut guard = history_cache().lock().unwrap_or_else(|e| e.into_inner());
        for (source, exists) in updated {
            guard.insert(source, exists);
        }
    } else {
        // Remplacements/suppressions : le cache peut devenir faux.
        invalidate_history_cache();
    }
    Ok((total, skipped))
}

/// Reconstruit l'index FTS5.
pub fn rebuild_fts() -> Result<()> {
    let c = open()?;
    c.execute(
        "INSERT INTO knowledge_fts(knowledge_fts) VALUES('rebuild')",
        [],
    )?;
    Ok(())
}

/// Supprime les vecteurs dont le chunk n'existe plus (restes des réingestions).
/// Retourne le nombre de lignes supprimées.
pub fn prune_orphan_vectors() -> Result<usize> {
    let c = open()?;
    prune_orphans_on(&c)
}

fn prune_orphans_on(c: &Connection) -> Result<usize> {
    let n = c.execute(
        "DELETE FROM embeddings WHERE knowledge_id NOT IN (SELECT id FROM knowledge)",
        [],
    )?;
    Ok(n)
}

#[cfg(test)]
mod orphan_tests {
    use super::*;

    #[test]
    fn orphan_vectors_are_removed_and_real_ones_kept() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        for (sujet, source) in [("a", "s1"), ("b", "s2")] {
            c.execute(
                "INSERT OR IGNORE INTO documents(source) VALUES (?1)",
                params![source],
            )
            .unwrap();
            let document_id: i64 = c
                .query_row(
                    "SELECT id FROM documents WHERE source = ?1",
                    params![source],
                    |r| r.get(0),
                )
                .unwrap();
            c.execute(
                "INSERT INTO knowledge (document_id, sujet, contenu) VALUES (?1, ?2, 'x')",
                params![document_id, sujet],
            )
            .unwrap();
            let id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO embeddings (knowledge_id, embedder, vector) VALUES (?1, 'e', x'00')",
                params![id],
            )
            .unwrap();
        }
        // Un vecteur qui ne correspond à aucun chunk (id 999).
        c.execute(
            "INSERT INTO embeddings (knowledge_id, embedder, vector) VALUES (999, 'e', x'00')",
            [],
        )
        .unwrap();
        let orphans: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM embeddings WHERE knowledge_id NOT IN (SELECT id FROM knowledge)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 1);
        let deleted = c
            .execute(
                "DELETE FROM embeddings WHERE knowledge_id NOT IN (SELECT id FROM knowledge)",
                [],
            )
            .unwrap();
        assert_eq!(deleted, 1);
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 2, "les vecteurs réels doivent rester");
    }
}

pub fn stats() -> Result<String> {
    let c = open()?;
    let entries: i64 = c.query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))?;
    let files: i64 = c.query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))?;
    let vecs: i64 = c.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))?;
    let orphans: i64 = c.query_row(
        "SELECT COUNT(*) FROM embeddings WHERE knowledge_id NOT IN (SELECT id FROM knowledge)",
        [],
        |r| r.get(0),
    )?;
    let embedder = crate::memory::embedder_id();
    let (cache_entries, cache_bytes) = (
        c.query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| {
            r.get::<_, i64>(0)
        })?,
        cache_bytes_on(&c)?,
    );
    let limit = embedding_cache_limit_bytes();
    let limit_label = if limit == 0 {
        "illimitée".to_string()
    } else {
        format!("{} Mio", limit / (1024 * 1024))
    };
    let mut out = format!(
        "Base de connaissance : {}\n  entrées (chunks) : {entries}\n  fichiers         : {files}\n  vecteurs         : {vecs}\n  cache embeddings : {cache_entries} entrée(s), {:.1} Mio / limite {}\n  embedder         : {}\n  recherche        : {}",
        db_path().display(),
        cache_bytes as f64 / (1024.0 * 1024.0),
        limit_label,
        embedder.as_deref().unwrap_or("(aucun)"),
        search_mode(embedder.as_deref(), vecs)
    );
    // Des vecteurs dont le chunk n'existe plus : restes des réingestions (chaque
    // réingestion recrée des ids). Inertes pour la recherche, mais ils gonflent
    // la base et faussent le compte affiché ci-dessus.
    if orphans > 0 {
        out.push_str(&format!(
            "\n  orphelins        : {orphans} vecteur(s) sans chunk (nettoyage : `zer0 kb rebuild`)"
        ));
    }
    Ok(out)
}

/// Mode de recherche effectif, dit sans ambiguïté.
///
/// M6 : la doc annonçait « hybride » alors que la base tourne en FTS5 pur tant
/// qu'aucun embedder n'est configuré (`/embeddings set <provider> <model>`).
/// Un utilisateur doit pouvoir lire l'état réel, pas le mode théorique.
fn search_mode(embedder: Option<&str>, vectors: i64) -> String {
    match (embedder, vectors) {
        (None, _) => {
            "FTS5 seul (aucun embedder — `/embeddings set <provider> <model>`)".to_string()
        }
        (Some(_), 0) => {
            "FTS5 seul (embedder configuré mais aucun vecteur — relance `/kb ingest --embed`)"
                .to_string()
        }
        (Some(id), n) => format!("hybride FTS5 + {n} vecteur(s) via {id}"),
    }
}

// ---------------------------------------------------------------------- log

/// Fichier de log des injections (`<ZER0v1>/knowledge.log`).
pub fn log_path() -> PathBuf {
    crate::config::data_dir().join("knowledge.log")
}

fn now() -> String {
    crate::platform::now()
}

/// Journalise une injection : requête + sources (fichier + score).
pub fn log_injection(query: &str, hits: &[Hit]) {
    if hits.is_empty() {
        return;
    }
    use std::io::Write;
    let mut line = format!("[{}] query={query:?}", now());
    for h in hits {
        line.push_str(&format!(
            " | {} <{}> score={:.3}",
            h.sujet, h.source, h.score
        ));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Dernières lignes du log (pour `/kb log`).
pub fn tail_log(n: usize) -> String {
    let Ok(s) = std::fs::read_to_string(log_path()) else {
        return format!("Aucun log encore ({})", log_path().display());
    };
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    format!("{}\n({})", lines[start..].join("\n"), log_path().display())
}

pub fn format_hits(hits: &[Hit], degraded: &Option<String>) -> String {
    let mut s = format!("Connaissance : {} résultat(s)", hits.len());
    if let Some(d) = degraded {
        s.push_str(&format!("  (dégradé : {d})"));
    }
    s.push('\n');
    for h in hits {
        s.push_str(&format!(
            "\n[{}] {}  — {}\n  {}\n",
            h.score,
            h.sujet,
            h.source,
            h.contenu
                .replace('\n', " ")
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        c
    }

    fn add(c: &Connection, sujet: &str, contenu: &str, source: &str) {
        c.execute(
            "INSERT OR IGNORE INTO documents(source) VALUES (?1)",
            params![source],
        )
        .unwrap();
        let document_id: i64 = c
            .query_row(
                "SELECT id FROM documents WHERE source = ?1",
                params![source],
                |r| r.get(0),
            )
            .unwrap();
        c.execute(
            "INSERT INTO knowledge (document_id, sujet, contenu) VALUES (?1, ?2, ?3)",
            params![document_id, sujet, contenu],
        )
        .unwrap();
    }

    #[test]
    fn replace_document_removes_its_old_fts_rows() {
        let c = mem_db();
        let items = vec![(
            "s.txt".to_string(),
            "sujet".to_string(),
            "premier contenu".to_string(),
        )];
        add_many_on(&c, &items, false).unwrap();
        let before = fts_count(&c);
        assert_eq!(before, 1);
        let items2 = vec![(
            "s.txt".to_string(),
            "sujet".to_string(),
            "deuxieme contenu".to_string(),
        )];
        add_many_on(&c, &items2, false).unwrap();
        // Sans le 'delete' FTS, l'ancien chunk restait indexé (2 lignes).
        assert_eq!(fts_count(&c), 1, "ligne FTS orpheline après remplacement");
        // Et la recherche ne trouve plus que le nouveau contenu.
        let hits = fts_search(&c, "deuxieme", 10).unwrap();
        assert_eq!(hits.len(), 1);
        let old = fts_search(&c, "premier", 10).unwrap();
        assert!(old.is_empty(), "ancien contenu encore indexé: {old:?}");
    }

    fn fts_count(c: &Connection) -> i64 {
        c.query_row("SELECT COUNT(*) FROM knowledge_fts", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn bulk_delete_clears_each_document_fts() {
        let c = mem_db();
        let items = vec![
            (
                "a.txt".to_string(),
                "s".to_string(),
                "alpha unique".to_string(),
            ),
            (
                "b.txt".to_string(),
                "s".to_string(),
                "beta unique".to_string(),
            ),
            (
                "c.txt".to_string(),
                "s".to_string(),
                "gamma unique".to_string(),
            ),
        ];
        add_many_on(&c, &items, false).unwrap();
        let a = document_id_for(&c, "a.txt").unwrap();
        let b = document_id_for(&c, "b.txt").unwrap();
        delete_documents_chunks(&c, &[a, b]).unwrap();
        assert!(fts_search(&c, "alpha", 10).unwrap().is_empty());
        assert!(fts_search(&c, "beta", 10).unwrap().is_empty());
        assert_eq!(fts_search(&c, "gamma", 10).unwrap().len(), 1);
    }

    #[test]
    fn like_search_treats_wildcards_literally() {
        let c = mem_db();
        add(&c, "taux", "progression de 100% cette semaine", "a.txt");
        add(&c, "taux", "progression de 1000 cette semaine", "b.txt");
        let hits = like_search(&c, "100%", 10).unwrap();
        assert_eq!(hits.len(), 1, "le % doit être littéral: {hits:?}");
        assert_eq!(hits[0].source, "a.txt");

        add(&c, "fichier", "nom a_b exact", "c.txt");
        add(&c, "fichier", "nom axb approximatif", "d.txt");
        let hits = like_search(&c, "a_b", 10).unwrap();
        assert_eq!(hits.len(), 1, "le _ doit être littéral: {hits:?}");
        assert_eq!(hits[0].source, "c.txt");
    }

    #[test]
    fn escape_like_handles_backslash() {
        assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d");
        assert_eq!(escape_like("simple"), "simple");
    }

    #[test]
    fn embedding_cache_round_trips() {
        let c = mem_db();
        let hash = chunk_hash("bonjour le monde");
        assert!(embedding_cache_get(&c, &hash, "mock/model").is_none());
        embedding_cache_put(&c, &hash, "mock/model", &[1.0, 2.5, -3.0]);
        assert_eq!(
            embedding_cache_get(&c, &hash, "mock/model"),
            Some(vec![1.0, 2.5, -3.0])
        );
        // Un autre embedder ne doit pas réutiliser ce vecteur.
        assert!(embedding_cache_get(&c, &hash, "autre/modele").is_none());
    }

    #[test]
    fn embedding_cache_update_adjusts_bytes() {
        let c = mem_db();
        embedding_cache_put(&c, "h", "e", &[1.0; 4]);
        assert_eq!(cache_bytes_on(&c).unwrap(), 16);
        embedding_cache_put(&c, "h", "e", &[1.0; 8]);
        assert_eq!(cache_bytes_on(&c).unwrap(), 32);
        let entries: i64 = c
            .query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entries, 1);
    }

    #[test]
    fn embedding_cache_limit_evicts_oldest_first() {
        let c = mem_db();
        for i in 0..10 {
            embedding_cache_put(&c, &format!("h{i}"), "e", &[i as f32; 4]);
        }
        assert_eq!(cache_bytes_on(&c).unwrap(), 160);
        // 4 entrées × 16 octets = 64 octets.
        let removed = limit_cache_on(&c, 64).unwrap();
        assert_eq!(removed, 6);
        assert_eq!(cache_bytes_on(&c).unwrap(), 64);
        let entries: i64 = c
            .query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entries, 4);
        assert!(embedding_cache_get(&c, "h9", "e").is_some());
        assert!(embedding_cache_get(&c, "h0", "e").is_none());
    }

    #[test]
    fn embedding_cache_purge_resets_bytes() {
        let c = mem_db();
        embedding_cache_put(&c, "h", "e", &[1.0; 4]);
        assert_eq!(cache_bytes_on(&c).unwrap(), 16);
        assert_eq!(c.execute("DELETE FROM embedding_cache", []).unwrap(), 1);
        assert_eq!(cache_bytes_on(&c).unwrap(), 0);
    }

    #[test]
    fn early_out_detects_all_cached_sources() {
        invalidate_history_cache();
        let items = vec![("history:1".to_string(), "user".to_string(), "a".to_string())];
        assert!(!all_history_cached(&items));
        history_cache()
            .lock()
            .unwrap()
            .insert(canonical_source("history:1"), true);
        assert!(all_history_cached(&items));
        invalidate_history_cache();
    }

    #[test]
    fn add_many_indexes_all_sources_and_is_idempotent() {
        invalidate_history_cache();
        let c = mem_db();
        let items = vec![
            (
                "history:1".to_string(),
                "user".to_string(),
                "bonjour le monde".to_string(),
            ),
            (
                "history:2".to_string(),
                "assistant".to_string(),
                "réponse utile".to_string(),
            ),
        ];
        assert_eq!(add_many_on(&c, &items, false).unwrap(), (2, 0));
        let rows: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);

        // Ré-indexer les mêmes sources remplace, ne duplique pas.
        assert_eq!(add_many_on(&c, &items, false).unwrap(), (2, 0));
        let rows: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);

        // Avec le cache d'existence, les mêmes sources sont sautées.
        assert_eq!(add_many_on(&c, &items, true).unwrap(), (0, 2));

        // Une nouvelle source est insérée, les deux anciennes sont sautées.
        let mut more = items.clone();
        more.push((
            "history:3".to_string(),
            "user".to_string(),
            "nouveau message".to_string(),
        ));
        assert_eq!(add_many_on(&c, &more, true).unwrap(), (1, 2));
        let rows: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 3);
    }

    #[test]
    fn deleting_knowledge_cascades_embeddings() {
        let c = mem_db();
        add(&c, "sujet", "contenu", "source");
        let id = c.last_insert_rowid();
        c.execute(
            "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1, 'e', ?2)",
            params![id, f32_to_blob(&[1.0])],
        )
        .unwrap();
        c.execute(
            "DELETE FROM knowledge WHERE document_id = (SELECT id FROM documents WHERE source = 'source')",
            [],
        )
        .unwrap();
        let vectors: i64 = c
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vectors, 0);
    }

    #[test]
    fn score_rows_is_ordered_and_matches_cosine() {
        let qv = vec![1.0f32, 2.0, 3.0];
        let n = 600usize;
        let mut ids: Vec<i64> = Vec::with_capacity(n);
        let mut offsets: Vec<usize> = Vec::with_capacity(n + 1);
        let mut bytes: Vec<u8> = Vec::new();
        offsets.push(0);
        for i in 0..n {
            let v = vec![i as f32 * 0.01, 1.0, 0.5];
            ids.push(i as i64);
            bytes.extend_from_slice(&f32_to_blob(&v));
            offsets.push(bytes.len());
        }
        let scored = score_contiguous(&qv, &ids, &offsets, &bytes);
        assert_eq!(scored.len(), n);
        for (i, (id, score)) in scored.iter().enumerate() {
            assert_eq!(*id, i as i64);
            let v = vec![i as f32 * 0.01, 1.0, 0.5];
            assert!((*score - cosine(&qv, &v)).abs() < 1e-5, "row {i}");
        }
    }

    /// M6 : le mode de recherche doit être dit sans ambiguïté, pas « hybride »
    /// quand la base tourne en FTS5 pur.
    #[test]
    fn search_mode_states_the_truth() {
        // Aucun embedder : FTS5 seul, et on indique comment en configurer un.
        let none = search_mode(None, 0);
        assert!(none.contains("FTS5 seul"), "{none}");
        assert!(none.contains("/embeddings set"), "{none}");
        assert!(!none.contains("hybride"), "{none}");

        // Embedder configuré mais base jamais ingérée avec : toujours FTS5 seul.
        let idle = search_mode(Some("local/bge-m3"), 0);
        assert!(idle.contains("FTS5 seul"), "{idle}");
        assert!(idle.contains("--embed"), "{idle}");
        assert!(!idle.contains("hybride"), "{idle}");

        // Embedder + vecteurs : là seulement, c'est hybride.
        let hybrid = search_mode(Some("local/bge-m3"), 249);
        assert!(hybrid.contains("hybride"), "{hybrid}");
        assert!(hybrid.contains("249"), "{hybrid}");
        assert!(hybrid.contains("local/bge-m3"), "{hybrid}");
    }

    #[test]
    fn progress_text_is_honest_about_what_it_knows() {
        let p = IngestProgress {
            done: 0,
            total: 249,
            elapsed: std::time::Duration::from_secs(5),
        };
        let t = progress_text(p);
        assert!(t.contains("0 / 249"), "{t}");
        assert!(!t.contains("s/chunk"), "pas de vitesse sans chunk : {t}");
        assert!(!t.contains("reste"), "pas d'ETA sans mesure : {t}");

        let p = IngestProgress {
            done: 125,
            total: 250,
            elapsed: std::time::Duration::from_secs(500),
        };
        let t = progress_text(p);
        assert!(t.contains("50 %"), "{t}");
        assert!(t.contains("4.0 s/chunk"), "4 s/chunk attendu : {t}");
        assert!(t.contains("reste"), "ETA attendue : {t}");

        let p = IngestProgress {
            done: 250,
            total: 250,
            elapsed: std::time::Duration::from_secs(1000),
        };
        let t = progress_text(p);
        assert!(t.contains("100 %"), "{t}");
        assert!(!t.contains("reste"), "{t}");
    }

    #[test]
    fn progress_is_reported_every_five_percent_and_at_the_end() {
        assert!(!should_report(0, 250));
        assert!(should_report(12, 250));
        assert!(!should_report(13, 250));
        assert!(should_report(250, 250));
        assert!(should_report(1, 3));
        assert!(should_report(1, 0));
    }

    #[test]
    fn estimate_chunks_is_a_size_ceiling() {
        assert_eq!(estimate_chunks(0), 0);
        assert_eq!(estimate_chunks(1), 1);
        assert_eq!(estimate_chunks(CHUNK_BYTES as i64), 1);
        assert_eq!(estimate_chunks(CHUNK_BYTES as i64 + 1), 2);
        assert_eq!(estimate_chunks(2500), 3);
    }

    #[test]
    fn ingest_state_round_trips_and_updates() {
        let c = mem_db();
        let row = IngestStateRow {
            mtime_ns: 123,
            size: 456,
            embedder: Some("e".into()),
            chunks: 3,
        };
        save_ingest_state(&c, &[("/x".to_string(), row)]).unwrap();
        let map = load_ingest_state(&c).unwrap();
        assert_eq!(map["/x"].mtime_ns, 123);
        assert_eq!(map["/x"].size, 456);
        assert_eq!(map["/x"].embedder.as_deref(), Some("e"));
        assert_eq!(map["/x"].chunks, 3);

        let row = IngestStateRow {
            mtime_ns: 124,
            size: 457,
            embedder: None,
            chunks: 4,
        };
        save_ingest_state(&c, &[("/x".to_string(), row)]).unwrap();
        let map = load_ingest_state(&c).unwrap();
        assert_eq!(map["/x"].mtime_ns, 124);
        assert_eq!(map["/x"].size, 457);
        assert_eq!(map["/x"].embedder, None);
        assert_eq!(map["/x"].chunks, 4);
    }

    #[test]
    fn drop_source_clears_ingest_state() {
        let c = mem_db();
        let row = || IngestStateRow {
            mtime_ns: 1,
            size: 1,
            embedder: None,
            chunks: 1,
        };
        save_ingest_state(
            &c,
            &[
                ("/drop/a".to_string(), row()),
                ("/keep/b".to_string(), row()),
            ],
        )
        .unwrap();
        drop_source_on(&c, "drop").unwrap();
        let map = load_ingest_state(&c).unwrap();
        assert!(!map.contains_key("/drop/a"));
        assert!(map.contains_key("/keep/b"));
    }

    #[test]
    fn purge_missing_clears_ingest_state() {
        let c = mem_db();
        let row = || IngestStateRow {
            mtime_ns: 1,
            size: 1,
            embedder: None,
            chunks: 1,
        };
        save_ingest_state(
            &c,
            &[
                ("/missing/a".to_string(), row()),
                ("/exists/b".to_string(), row()),
            ],
        )
        .unwrap();
        purge_missing_on(&c, |s| s == "/exists/b").unwrap();
        let map = load_ingest_state(&c).unwrap();
        assert!(!map.contains_key("/missing/a"));
        assert!(map.contains_key("/exists/b"));
    }

    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[tokio::test]
    async fn ingest_state_skips_unchanged_and_reprocesses_changed_files() {
        let base = std::env::temp_dir().join(format!(
            "z0-ingest-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let corpus = base.join("corpus");
        let data = base.join("data");
        std::fs::create_dir_all(&corpus).unwrap();
        let old = std::env::var("ZER0_DATA_DIR").ok();
        std::env::set_var("ZER0_DATA_DIR", &data);
        let _guard = EnvGuard {
            key: "ZER0_DATA_DIR",
            old,
        };

        std::fs::write(corpus.join("a.md"), "a".repeat(2500)).unwrap();
        std::fs::write(corpus.join("b.txt"), "bonjour").unwrap();

        let r1 = ingest_dir_with(&corpus, false, &|_| {}).await.unwrap();
        assert_eq!(r1.files, 2);
        assert_eq!(r1.skipped, 0);
        assert!(r1.chunks >= 3, "chunks={}", r1.chunks);

        let r2 = ingest_dir_with(&corpus, false, &|_| {}).await.unwrap();
        assert_eq!(r2.files, 0);
        assert_eq!(r2.chunks, 0);
        assert_eq!(r2.skipped, 2);

        // Taille différente : détecté même si la résolution de mtime est grossière.
        std::fs::write(corpus.join("a.md"), "b".repeat(1300)).unwrap();
        let r3 = ingest_dir_with(&corpus, false, &|_| {}).await.unwrap();
        assert_eq!(r3.files, 1);
        assert_eq!(r3.skipped, 1);
        assert!(r3.chunks >= 1, "chunks={}", r3.chunks);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn purge_removes_only_missing_sources() {
        let c = mem_db();
        add(&c, "a", "contenu a", "/existe/a.txt");
        add(&c, "b", "contenu b", "/absent/b.txt");
        add(&c, "b2", "contenu b2", "/absent/b.txt");
        let removed = purge_missing_on(&c, |s| s.starts_with("/existe")).unwrap();
        assert_eq!(removed, 1, "une source distincte absente");
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        // le FTS suit la suppression (reconstruit)
        let fts: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 1);
    }

    #[test]
    fn drop_source_matches_a_substring() {
        let c = mem_db();
        add(&c, "a", "x", "/kb/livre_pirate.txt");
        add(&c, "b", "y", "/kb/autre.txt");
        assert_eq!(drop_source_on(&c, "pirate").unwrap(), 1);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn one_chunk_per_source_keeps_the_best_one() {
        let mk = |id: i64, src: &str, score: f32| Hit {
            id,
            sujet: "s".into(),
            contenu: "c".into(),
            source: src.into(),
            score,
        };
        let hits = vec![
            mk(1, "/livre", 0.9),
            mk(2, "/livre", 0.8),
            mk(3, "/autre", 0.7),
            mk(4, "/livre", 0.6),
        ];
        let out = one_per_source(hits);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, 1);
        assert_eq!(out[1].id, 3);
    }

    #[test]
    fn canonical_source_keeps_free_ids() {
        assert_eq!(canonical_source("note:projet-x"), "note:projet-x");
        assert_eq!(canonical_source("manuel:123"), "manuel:123");
        assert_eq!(
            canonical_source("https://example.com/x"),
            "https://example.com/x"
        );
    }

    #[test]
    fn canonical_source_unifies_relative_and_absolute() {
        // Même fichier, deux formes → une seule forme canonique. Les chemins
        // sont construits depuis le cwd : `/home/omar0/...` n'existe pas sur
        // la CI (et un chemin absolu Windows ne commence pas par `/`).
        let cwd = std::env::current_dir().unwrap();
        let rel = "base_connaissance/public-apis.tsv";
        let abs_path = cwd.join(rel);
        let abs = canonical_source(&abs_path.to_string_lossy());
        assert!(
            std::path::Path::new(&abs).is_absolute(),
            "forme non absolue : {abs}"
        );
        assert_eq!(
            std::path::Path::new(&abs)
                .file_name()
                .and_then(|n| n.to_str()),
            Some("public-apis.tsv")
        );
        if abs_path.is_file() {
            assert_eq!(canonical_source(rel), abs);
        }
        // `./` et `../` ne changent rien.
        assert_eq!(canonical_source("./x/../y.txt"), canonical_source("y.txt"));
    }

    #[test]
    fn dedupe_merges_relative_and_absolute_forms() {
        let c = mem_db();
        // Chemins construits depuis le cwd réel : sur la CI, `/home/omar0/…`
        // n'existe pas et le test échouait (absolu codé en dur).
        let cwd = std::env::current_dir().unwrap();
        let rel = "base_connaissance/public-apis.tsv";
        let abs = cwd.join(rel);
        let other = cwd.join("base_connaissance/autre.txt");
        add(&c, "a", "contenu absolu", &abs.to_string_lossy());
        add(&c, "a", "contenu relatif", rel);
        add(&c, "b", "autre fichier", &other.to_string_lossy());

        let changed = dedupe_sources_on(&c).unwrap();
        assert!(changed >= 1, "au moins une source fusionnée");
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM knowledge", [], |r| r.get(0))
            .unwrap();
        // Le groupe le plus récent (relatif) est gardé, renommé en canonique ;
        // l'autre fichier reste intact.
        assert_eq!(n, 2);
        let srcs: Vec<String> = c
            .prepare("SELECT source FROM documents ORDER BY source")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(srcs.len(), 2);
        assert!(
            srcs.iter().all(|s| std::path::Path::new(s).is_absolute()),
            "sources non absolues : {srcs:?}"
        );
    }

    #[test]
    fn greetings_produce_no_tokens() {
        // « salut » ne doit déclencher aucune recherche dans la base.
        assert!(tokens("salut").is_empty());
        assert!(tokens("bonjour").is_empty());
        assert!(tokens("merci beaucoup").iter().all(|t| t != "merci"));
        // … mais un vrai mot reste un mot.
        assert_eq!(tokens("salut rust"), vec!["rust".to_string()]);
    }

    #[test]
    fn tokens_filters_short_and_stopwords() {
        // Mots longs non-stopwords conservés.
        assert_eq!(
            tokens("algorithmique boussole"),
            vec!["algorithmique", "boussole"]
        );
        // Tokens < 3 lettres ignorés.
        assert!(tokens("a bb ccc").contains(&"ccc".to_string()));
        assert!(!tokens("a bb").iter().any(|t| t.len() < 3));
        // Stopwords connus retirés.
        assert!(!tokens("les des dans").iter().any(|t| t == "les"));
    }

    #[test]
    fn tokens_handle_unicode_and_punctuation() {
        assert_eq!(tokens("Café, ÉCOLE !"), vec!["café", "école"]);
        assert_eq!(tokens("l'été à Paris"), vec!["paris"]);
    }

    #[test]
    fn tokens_shared_keeps_the_same_content() {
        let a = tokens_shared("cache rust mémoire");
        let b = tokens_shared("cache rust mémoire");
        let wa: Vec<&str> = a.iter().collect();
        let wb: Vec<&str> = b.iter().collect();
        assert_eq!(wa, vec!["cache", "rust", "mémoire"]);
        assert_eq!(wa, wb);
    }

    #[test]
    #[ignore]
    fn bench_tokens() {
        use std::hint::black_box;
        use std::time::Instant;

        let base: String = (0..400)
            .map(|i| format!("ligne {i} : le contenu de test contient des mots repetes\n"))
            .collect();
        let iterations = 2000usize;
        let mut sink = 0usize;

        let t = Instant::now();
        for _ in 0..iterations {
            let toks = tokenize(black_box(&base));
            sink += toks.len();
        }
        eprintln!("tokenize: {:?} (sink={sink})", t.elapsed());

        let t = Instant::now();
        for _ in 0..iterations {
            let toks = tokens_shared(black_box(&base));
            sink += toks.len();
        }
        eprintln!("tokens_shared cache hit: {:?} (sink={sink})", t.elapsed());

        let t = Instant::now();
        for _ in 0..iterations {
            let toks = tokens(black_box(&base));
            sink += toks.len();
        }
        eprintln!("tokens materialized: {:?} (sink={sink})", t.elapsed());

        let varied: Vec<String> = (0..32).map(|i| format!("{base}variante {i}\n")).collect();
        let t = Instant::now();
        for i in 0..iterations {
            let toks = tokens_shared(black_box(&varied[i % varied.len()]));
            sink += toks.len();
        }
        eprintln!("tokens_shared varying: {:?} (sink={sink})", t.elapsed());
    }

    #[test]
    fn migrates_v1_schema_to_documents() {
        let c = Connection::open_in_memory().unwrap();
        // Ancien schéma v1 : `source` dans `knowledge` + index dédié.
        c.execute_batch(
            "CREATE TABLE knowledge(
                 id      INTEGER PRIMARY KEY,
                 sujet   TEXT NOT NULL,
                 contenu TEXT NOT NULL,
                 source  TEXT NOT NULL
             );
             CREATE INDEX knowledge_source ON knowledge(source);
             INSERT INTO knowledge(sujet, contenu, source)
                 VALUES ('s1', 'contenu 1', '/a/f.txt'),
                        ('s2', 'contenu 2', '/a/f.txt'),
                        ('s3', 'contenu 3', '/b/g.txt');
             PRAGMA user_version = 1;",
        )
        .unwrap();

        init(&c).unwrap();

        // La colonne `source` a disparu, `document_id` la remplace.
        let cols = column_names(&c, "knowledge").unwrap();
        assert!(!cols.iter().any(|c| c == "source"));
        assert!(cols.iter().any(|c| c == "document_id"));

        // Deux documents distincts, trois chunks rattachés.
        let docs: i64 = c
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 2);
        let linked: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM knowledge WHERE document_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(linked, 3);

        // La jointure restitue bien la source d'origine.
        let src: String = c
            .query_row(
                "SELECT d.source FROM knowledge k
                 JOIN documents d ON d.id = k.document_id
                 WHERE k.sujet = 's3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(src, "/b/g.txt");
    }

    /// Mesure le cout d'une recherche vectorielle (lecture BLOB + decode +
    /// cosinus) vs le nombre de vecteurs. Lancer :
    /// `cargo test --release bench_vector_search -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_vector_search() {
        use std::time::Instant;

        let dim = 1024usize;
        let qv: Vec<f32> = (0..dim)
            .map(|i| ((i * 37) % 1000) as f32 / 1000.0)
            .collect();
        for n in [1_000usize, 10_000, 50_000] {
            let c = Connection::open_in_memory().unwrap();
            c.execute_batch(
                "CREATE TABLE embeddings(
                     knowledge_id INTEGER PRIMARY KEY,
                     embedder TEXT NOT NULL,
                     vector BLOB NOT NULL
                 );",
            )
            .unwrap();
            c.execute_batch("BEGIN").unwrap();
            {
                let mut st = c
                    .prepare(
                        "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1,'e',?2)",
                    )
                    .unwrap();
                let mut blob = Vec::with_capacity(dim * 4);
                for i in 0..n {
                    blob.clear();
                    for j in 0..dim {
                        blob.extend_from_slice(
                            &(((i * 31 + j) as f32 * 0.0001).sin()).to_le_bytes(),
                        );
                    }
                    st.execute(params![i as i64, &blob]).unwrap();
                }
            }
            c.execute_batch("COMMIT").unwrap();

            let _ = top_k_by_cosine(&c, "e", &qv, 10).unwrap(); // warmup
            let iters = 5;
            let t = Instant::now();
            for _ in 0..iters {
                let _ = top_k_by_cosine(&c, "e", &qv, 10).unwrap();
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / iters as f64;
            println!("VSEARCH n={n:>6}: {ms:>8.2} ms/query (dim {dim})");
        }
    }

    /// Le cache de vecteurs doit etre invalide par la version de la base,
    /// **y compris via le fichier -wal** (mode WAL).
    #[test]
    fn vector_cache_is_invalidated_after_a_write() {
        let dir = std::env::temp_dir().join(format!(
            "z0-vcache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("k.db");
        {
            let c = Connection::open(&db).unwrap();
            c.pragma_update(None, "journal_mode", "WAL").unwrap();
            c.execute_batch(
                "CREATE TABLE embeddings(
                     knowledge_id INTEGER PRIMARY KEY,
                     embedder TEXT NOT NULL,
                     vector BLOB NOT NULL
                 );
                 CREATE INDEX embeddings_embedder ON embeddings(embedder);",
            )
            .unwrap();
            let qv = vec![1.0f32, 0.0, 0.0];
            {
                let mut st = c
                    .prepare(
                        "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1,'e',?2)",
                    )
                    .unwrap();
                for i in 0..3i64 {
                    st.execute(params![i, f32_to_blob(&[0.0, 1.0, 0.0])])
                        .unwrap();
                }
            }
            let first = top_k_cached(&c, &db, "e", &qv, 10).unwrap();
            assert_eq!(first.len(), 3, "3 vecteurs attendus");

            // Ecriture : nouveau vecteur identique a la requete -> rang 1.
            c.execute(
                "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (99,'e',?1)",
                params![f32_to_blob(&qv)],
            )
            .unwrap();

            let second = top_k_cached(&c, &db, "e", &qv, 10).unwrap();
            assert_eq!(second.len(), 4, "cache non invalide apres ecriture (WAL)");
            assert_eq!(second[0].0, 99, "le nouveau vecteur doit etre premier");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Le préchauffage (thread dédié) doit remplir le cache sans recherche.
    #[test]
    fn prewarm_fills_the_cache() {
        let dir = std::env::temp_dir().join(format!(
            "z0-vwarm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("k.db");
        {
            let c = Connection::open(&db).unwrap();
            c.pragma_update(None, "journal_mode", "WAL").unwrap();
            c.execute_batch(
                "CREATE TABLE embeddings(
                     knowledge_id INTEGER PRIMARY KEY,
                     embedder TEXT NOT NULL,
                     vector BLOB NOT NULL
                 );
                 CREATE INDEX embeddings_embedder ON embeddings(embedder);",
            )
            .unwrap();
            {
                let mut st = c
                    .prepare(
                        "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1,'e',?2)",
                    )
                    .unwrap();
                for i in 0..5i64 {
                    st.execute(params![i, f32_to_blob(&[1.0, 0.0])]).unwrap();
                }
            }
            assert!(!vector_cache_warm_for("e", &db), "cache deja chaud ?");
            prewarm_vector_cache(&c, &db, "e", 64 * 1024 * 1024).unwrap();
            assert!(
                vector_cache_warm_for("e", &db),
                "le prewarm n'a pas rempli le cache"
            );
            let r = top_k_cached(&c, &db, "e", &[1.0, 0.0], 10).unwrap();
            assert_eq!(r.len(), 5);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mesure le cache de vecteurs : 1re requete (froide, remplit le cache) vs
    /// regime etabli. Lancer :
    /// `cargo test --release bench_vector_cache -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_vector_cache() {
        use std::time::Instant;

        let dim = 1024usize;
        let n = 20_000usize;
        let qv: Vec<f32> = (0..dim)
            .map(|i| ((i * 37) % 1000) as f32 / 1000.0)
            .collect();
        let dir = std::env::temp_dir().join(format!(
            "z0-vcbench-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("k.db");
        {
            let c = Connection::open(&db).unwrap();
            c.pragma_update(None, "journal_mode", "WAL").unwrap();
            c.execute_batch(
                "CREATE TABLE embeddings(
                     knowledge_id INTEGER PRIMARY KEY,
                     embedder TEXT NOT NULL,
                     vector BLOB NOT NULL
                 );
                 CREATE INDEX embeddings_embedder ON embeddings(embedder);",
            )
            .unwrap();
            c.execute_batch("BEGIN").unwrap();
            {
                let mut st = c
                    .prepare(
                        "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1,'e',?2)",
                    )
                    .unwrap();
                let mut blob = Vec::with_capacity(dim * 4);
                for i in 0..n {
                    blob.clear();
                    for j in 0..dim {
                        blob.extend_from_slice(
                            &(((i * 31 + j) as f32 * 0.0001).sin()).to_le_bytes(),
                        );
                    }
                    st.execute(params![i as i64, &blob]).unwrap();
                }
            }
            c.execute_batch("COMMIT").unwrap();

            c.pragma_update(None, "mmap_size", 256i64 * 1024 * 1024)
                .ok();
            let t = Instant::now();
            let cold = top_k_cached(&c, &db, "e", &qv, 10).unwrap();
            let cold_ms = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(cold.len(), 10);

            let iters = 5;
            let t = Instant::now();
            for _ in 0..iters {
                let _ = top_k_cached(&c, &db, "e", &qv, 10).unwrap();
            }
            let warm_ms = t.elapsed().as_secs_f64() * 1000.0 / iters as f64;
            println!("VCACHE n={n}: cold {cold_ms:.2} ms | warm {warm_ms:.2} ms/query");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_k_batches_matches_full_scan() {
        // Générateur pseudo-aléatoire déterministe (LCG) : évite les vecteurs
        // quasi colinéaires de `sin(i*31+j)` qui saturent le cosinus à 1.0 et
        // rendent le top-k indéterminé (ex æquo exacts en f32).
        fn lcg(state: &mut u64) -> f32 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (*state >> 40) as u32; // 24 bits de poids fort
            (bits as f32 / (1u32 << 24) as f32) * 2.0 - 1.0
        }

        fn full_scan(c: &Connection, embedder: &str, qv: &[f32], limit: usize) -> Vec<(i64, f32)> {
            let rows: Vec<(i64, Vec<u8>)> = c
                .prepare("SELECT knowledge_id, vector FROM embeddings WHERE embedder = ?1")
                .unwrap()
                .query_map(params![embedder], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            let mut v: Vec<(i64, f32)> = rows
                .iter()
                .map(|(id, blob)| {
                    let buf: Vec<f32> = blob
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect();
                    (*id, cosine(qv, &buf))
                })
                .collect();
            if v.len() > limit {
                v.select_nth_unstable_by(limit, by_score_desc);
                v.truncate(limit);
            }
            v.sort_by(by_score_desc);
            v
        }

        let (n, dim, limit) = (2_000usize, 64usize, 10usize);
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE embeddings(
                 knowledge_id INTEGER PRIMARY KEY,
                 embedder TEXT NOT NULL,
                 vector BLOB NOT NULL
             );",
        )
        .unwrap();
        c.execute_batch("BEGIN").unwrap();
        {
            let mut st = c
                .prepare(
                    "INSERT INTO embeddings(knowledge_id, embedder, vector) VALUES (?1,'e',?2)",
                )
                .unwrap();
            let mut blob = Vec::with_capacity(dim * 4);
            let mut state = 0x5EED_1234_ABCD_0001u64;
            for i in 0..n {
                blob.clear();
                for _ in 0..dim {
                    blob.extend_from_slice(&lcg(&mut state).to_le_bytes());
                }
                st.execute(params![i as i64, &blob]).unwrap();
            }
        }
        c.execute_batch("COMMIT").unwrap();

        let mut state = 0xC0FF_EE00_1234_5678u64;
        let qv: Vec<f32> = (0..dim).map(|_| lcg(&mut state)).collect();

        // Garde-fou : les scores doivent être distincts, sinon le top-k est
        // indéterminé et le test ne prouve rien.
        let all: Vec<f32> = {
            let rows: Vec<Vec<u8>> = c
                .prepare("SELECT vector FROM embeddings WHERE embedder = 'e'")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            rows.iter()
                .map(|blob| {
                    let buf: Vec<f32> = blob
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect();
                    cosine(&qv, &buf)
                })
                .collect()
        };
        let mut uniq = all.clone();
        uniq.sort_by(|a, b| a.partial_cmp(b).unwrap());
        uniq.dedup();
        assert!(
            uniq.len() > n / 2,
            "scores trop redondants ({} uniques / {n}) : top-k indéterminé",
            uniq.len()
        );

        let expected = full_scan(&c, "e", &qv, limit);
        let got = top_k_by_cosine(&c, "e", &qv, limit).unwrap();
        assert_eq!(expected.len(), got.len());
        for (x, y) in expected.iter().zip(&got) {
            assert_eq!(x.0, y.0, "ids top-k différents");
            assert!((x.1 - y.1).abs() < 1e-4, "scores différents");
        }
    }

    /// Banc sur la VRAIE base utilisateur (lecture seule, ignore par defaut).
    /// cargo test --release bench_vector_cache_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_vector_cache_real() {
        let path = db_path();
        if !path.exists() {
            eprintln!("base absente : {}", path.display());
            return;
        }
        let c = open().expect("ouverture base");
        let embedder: String = match c.query_row(
            "SELECT embedder FROM embeddings GROUP BY embedder ORDER BY COUNT(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        ) {
            Ok(e) => e,
            Err(_) => {
                eprintln!("aucun embedding dans la base");
                return;
            }
        };
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM embeddings WHERE embedder = ?1",
                params![embedder],
                |r| r.get(0),
            )
            .unwrap();
        let blob: Vec<u8> = c
            .query_row(
                "SELECT vector FROM embeddings WHERE embedder = ?1 LIMIT 1",
                params![embedder],
                |r| r.get(0),
            )
            .unwrap();
        let qv: Vec<f32> = blob
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let limit = 10usize;

        // Froid : cache vide, inclut le chargement des vecteurs.
        {
            let cache = VECTOR_CACHE.get_or_init(|| Mutex::new(None));
            let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
            *g = None;
        }
        let t0 = std::time::Instant::now();
        let cold = top_k_cached(&c, &path, &embedder, &qv, limit).unwrap();
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Chaud : cache deja peuple.
        let reps = 20;
        let t1 = std::time::Instant::now();
        let mut hot = Vec::new();
        for _ in 0..reps {
            hot = top_k_cached(&c, &path, &embedder, &qv, limit).unwrap();
        }
        let hot_ms = t1.elapsed().as_secs_f64() * 1000.0 / reps as f64;

        // Reference : scan par paquets, sans cache.
        let t2 = std::time::Instant::now();
        let scan = top_k_by_cosine(&c, &embedder, &qv, limit).unwrap();
        let scan_ms = t2.elapsed().as_secs_f64() * 1000.0;

        let bytes = n as u64 * blob.len() as u64;
        println!("--- bench_vector_cache_real ---");
        println!("base        : {}", path.display());
        println!("embedder    : {embedder}");
        println!(
            "vecteurs    : {n}  (dim {} f32, {} octets)",
            qv.len(),
            blob.len()
        );
        println!(
            "total octets: {bytes} ({:.2} Mio)",
            bytes as f64 / 1048576.0
        );
        println!(
            "limite cache: {:.2} Mio",
            vector_cache_limit_bytes() as f64 / 1048576.0
        );
        println!("froid       : {cold_ms:.2} ms");
        println!("chaud       : {hot_ms:.2} ms  (moyenne sur {reps})");
        println!("scan direct : {scan_ms:.2} ms");
        if hot_ms > 0.0 {
            println!("gain chaud  : x{:.1}", scan_ms / hot_ms);
        }
        println!("top-5 cache : {:?}", &cold[..cold.len().min(5)]);

        assert_eq!(cold.len(), scan.len(), "taille top-k differente");
        for (a, b) in cold.iter().zip(&scan) {
            assert_eq!(a.0, b.0, "id top-k different (cache vs scan)");
            assert!((a.1 - b.1).abs() < 1e-4, "score different (cache vs scan)");
        }
        for (a, b) in hot.iter().zip(&cold) {
            assert_eq!(a.0, b.0, "id top-k different (chaud vs froid)");
        }
    }
}
