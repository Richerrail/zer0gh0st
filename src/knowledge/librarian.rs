//! Accès à `librarian.db` : base de liens curatés (the-book-of-secret-knowledge).
//!
//! Base **séparée** de `knowledge.db`. Règles dures :
//! - `librarian_search` n'ouvre JAMAIS `knowledge.db`.
//! - `knowledge_search` n'ouvre JAMAIS `librarian.db`.
//! - Recherche FTS5 seule (pas d'embeddings).
//!
//! Le cache de lecture (section 16 de la spec) vit dans `knowledge.db`, côté
//! MAIN. Il est isolé dans le sous-module `cache` pour que la règle ci-dessus
//! reste vérifiable à la lecture du code.

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;

/// Chemin de la base de liens curatés.
pub fn db_path() -> PathBuf {
    crate::config::data_dir().join("librarian.db")
}

/// Chemin des métadonnées d'import (JSON).
pub fn meta_path() -> PathBuf {
    crate::config::data_dir().join("librarian_import.json")
}

/// Une entrée de la Book.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: i64,
    pub title: String,
    pub url: String,
    pub category: String,
    pub description: String,
    pub score: f32,
}

/// Métadonnées d'import (honnêteté : date + source + licence).
#[derive(Debug, Clone, Default)]
pub struct ImportMeta {
    pub source: String,
    pub source_commit: String,
    pub imported_at: String,
    pub entries_count: u64,
    pub license: String,
}

impl ImportMeta {
    /// Ligne d'honnêteté injectée dans chaque réponse du sous-agent.
    pub fn honesty_line(&self) -> String {
        if self.imported_at.is_empty() {
            return "Import : date inconnue (base non initialisée)".to_string();
        }
        format!(
            "Import du {} — {} entrées — {} ({})",
            self.imported_at,
            self.entries_count,
            if self.source.is_empty() {
                "source inconnue"
            } else {
                &self.source
            },
            if self.license.is_empty() {
                "licence inconnue"
            } else {
                &self.license
            }
        )
    }
}

/// Ouvre `librarian.db`. Échoue explicitement si la base n'existe pas.
pub fn open() -> Result<Connection> {
    let path = db_path();
    if !path.is_file() {
        return Err(anyhow!(
            "librarian.db absent ({}) — lance scripts/kb-import-librarian.sh",
            path.display()
        ));
    }
    let c = Connection::open(&path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(c)
}

/// Découpe une requête en termes significatifs (alphanumériques, minuscules).
fn tokens(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 && !out.contains(&cur) {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 2 && !out.contains(&cur) {
        out.push(cur);
    }
    out
}

/// Construit une requête FTS5 (guillemets par terme, liaison `op`).
fn fts_query(raw: &str, op: &str) -> String {
    let ts = tokens(raw);
    if ts.is_empty() {
        return String::new();
    }
    let mut q = String::new();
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

/// Échappe les métacaractères LIKE.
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

/// Recherche dans `librarian.db` : FTS5 (AND puis OR), puis repli LIKE.
pub fn search(query: &str, limit: usize) -> Result<Vec<Entry>> {
    let c = open()?;
    search_on(&c, query, limit)
}

/// Variante sur une connexion déjà ouverte (testable en mémoire).
pub fn search_on(c: &Connection, query: &str, limit: usize) -> Result<Vec<Entry>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    for op in [" AND ", " OR "] {
        let q = fts_query(query, op);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = c.prepare(
            "SELECT e.id, e.title, e.url, e.category, COALESCE(e.description,''),
                    bm25(entries_fts) AS rank
             FROM entries_fts
             JOIN entries e ON e.id = entries_fts.rowid
             WHERE entries_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![q, limit as i64], |r| {
            let rank: f64 = r.get(5).unwrap_or(0.0);
            Ok(Entry {
                id: r.get(0)?,
                title: r.get(1)?,
                url: r.get(2)?,
                category: r.get(3)?,
                description: r.get(4)?,
                score: (1.0 / (1.0 + rank.abs())) as f32,
            })
        })?;
        let hits: Vec<Entry> = rows.filter_map(|x| x.ok()).collect();
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    like_search_on(c, query, limit)
}

/// Repli sans FTS5 : LIKE sur titre, catégorie et description.
fn like_search_on(c: &Connection, query: &str, limit: usize) -> Result<Vec<Entry>> {
    let pat = format!("%{}%", escape_like(query.trim()));
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = c.prepare(
        "SELECT id, title, url, category, COALESCE(description,'')
         FROM entries
         WHERE title LIKE ?1 ESCAPE '\\'
            OR category LIKE ?1 ESCAPE '\\'
            OR description LIKE ?1 ESCAPE '\\'
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![pat, limit as i64], |r| {
        Ok(Entry {
            id: r.get(0)?,
            title: r.get(1)?,
            url: r.get(2)?,
            category: r.get(3)?,
            description: r.get(4)?,
            score: 0.5,
        })
    })?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/// Lit les métadonnées d'import depuis la table `meta` de `librarian.db`.
pub fn meta() -> Result<ImportMeta> {
    let c = open()?;
    meta_on(&c)
}

/// Variante sur une connexion déjà ouverte.
pub fn meta_on(c: &Connection) -> Result<ImportMeta> {
    let mut m = ImportMeta::default();
    let mut stmt = c.prepare("SELECT key, value FROM meta")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows.flatten() {
        match row.0.as_str() {
            "source" => m.source = row.1,
            "source_commit" => m.source_commit = row.1,
            "imported_at" => m.imported_at = row.1,
            "entries_count" => m.entries_count = row.1.parse().unwrap_or(0),
            "license" => m.license = row.1,
            _ => {}
        }
    }
    Ok(m)
}

/// Nombre d'entrées dans la base.
pub fn count() -> Result<u64> {
    let c = open()?;
    let n: i64 = c.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
    Ok(n as u64)
}

/// Résumé texte pour `/librarian stats`.
pub fn stats() -> Result<String> {
    let c = open()?;
    let n: i64 = c.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
    let cats: i64 = c.query_row("SELECT COUNT(DISTINCT category) FROM entries", [], |r| {
        r.get(0)
    })?;
    let m = meta_on(&c)?;
    let mut s = String::new();
    s.push_str(&format!("librarian.db : {n} entrées, {cats} catégories\n"));
    s.push_str(&format!("  {}\n", m.honesty_line()));
    s.push_str(&format!("  base : {}\n", db_path().display()));
    Ok(s)
}

/// Formate des entrées pour l'outil `librarian_search` (consommé par le
/// sous-agent, pas par MAIN).
pub fn format_entries(entries: &[Entry], meta: &ImportMeta) -> String {
    let mut s = format!(
        "Book : {} résultat(s)\n{}\n",
        entries.len(),
        meta.honesty_line()
    );
    for e in entries {
        s.push_str(&format!(
            "\n[{}] {}  ({})\n  {}\n  {}\n",
            e.score,
            e.title,
            e.category,
            e.url,
            e.description
                .replace('\n', " ")
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    s
}

// ---------------------------------------------------------------------------
// Cache de lecture (section 16 de la spec) — vit dans `knowledge.db`, côté MAIN.
// ---------------------------------------------------------------------------

/// Synthèse en cache.
#[derive(Debug, Clone)]
pub struct CachedSynthesis {
    pub synthesis: String,
    pub imported_at_book: String,
    pub hit_count: i64,
}

/// Sous-module du cache : ouvre `knowledge.db`, jamais `librarian.db`.
pub mod cache {
    use super::*;
    use sha2::{Digest, Sha256};

    /// Normalise la requête avant hachage.
    fn normalize(q: &str) -> String {
        q.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }

    /// sha256 hexadécimal de la requête normalisée.
    fn query_hash(q: &str) -> String {
        let mut h = Sha256::new();
        h.update(normalize(q).as_bytes());
        let d = h.finalize();
        let mut s = String::with_capacity(64);
        for b in d {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    /// Crée la table si besoin (idempotent).
    fn ensure(c: &Connection) -> Result<()> {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS librarian_cache(
                 query_hash       TEXT PRIMARY KEY,
                 query            TEXT NOT NULL,
                 synthesis        TEXT NOT NULL,
                 tools_mentioned  TEXT NOT NULL DEFAULT '',
                 created_at       TEXT NOT NULL,
                 imported_at_book TEXT NOT NULL,
                 ttl_days         INTEGER NOT NULL DEFAULT 30,
                 hit_count        INTEGER NOT NULL DEFAULT 0
             );",
        )?;
        Ok(())
    }

    /// Cherche une synthèse valide (TTL non expiré).
    pub fn lookup(query: &str) -> Option<CachedSynthesis> {
        let c = super::super::open().ok()?;
        ensure(&c).ok()?;
        let hash = query_hash(query);
        c.query_row(
            "SELECT synthesis, imported_at_book, hit_count
             FROM librarian_cache
             WHERE query_hash = ?1
               AND julianday('now') - julianday(created_at) < ttl_days",
            params![hash],
            |r| {
                Ok(CachedSynthesis {
                    synthesis: r.get(0)?,
                    imported_at_book: r.get(1)?,
                    hit_count: r.get(2)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Incrémente le compteur de lectures.
    pub fn bump(query: &str) -> Result<()> {
        let c = super::super::open()?;
        ensure(&c)?;
        let hash = query_hash(query);
        c.execute(
            "UPDATE librarian_cache SET hit_count = hit_count + 1 WHERE query_hash = ?1",
            params![hash],
        )?;
        Ok(())
    }

    /// Stocke une synthèse (écrase l'ancienne pour la même requête).
    pub fn store(
        query: &str,
        synthesis: &str,
        tools: &[String],
        imported_at_book: &str,
    ) -> Result<()> {
        let c = super::super::open()?;
        ensure(&c)?;
        let hash = query_hash(query);
        c.execute(
            "INSERT INTO librarian_cache
               (query_hash, query, synthesis, tools_mentioned, created_at,
                imported_at_book, ttl_days, hit_count)
             VALUES (?1, ?2, ?3, ?4, datetime('now'), ?5, 30, 0)
             ON CONFLICT(query_hash) DO UPDATE SET
               query = excluded.query,
               synthesis = excluded.synthesis,
               tools_mentioned = excluded.tools_mentioned,
               created_at = excluded.created_at,
               imported_at_book = excluded.imported_at_book,
               ttl_days = excluded.ttl_days,
               hit_count = 0",
            params![hash, query, synthesis, tools.join(","), imported_at_book],
        )?;
        Ok(())
    }

    /// Invalide les entrées antérieures à un import (réimport de la Book).
    pub fn invalidate_before(imported_at: &str) -> Result<usize> {
        let c = super::super::open()?;
        ensure(&c)?;
        let n = c.execute(
            "DELETE FROM librarian_cache WHERE imported_at_book < ?1",
            params![imported_at],
        )?;
        Ok(n)
    }

    /// Vide le cache.
    pub fn clear() -> Result<usize> {
        let c = super::super::open()?;
        ensure(&c)?;
        let n = c.execute("DELETE FROM librarian_cache", [])?;
        Ok(n)
    }

    /// Supprime une entrée précise.
    pub fn forget(query: &str) -> Result<usize> {
        let c = super::super::open()?;
        ensure(&c)?;
        let hash = query_hash(query);
        let n = c.execute(
            "DELETE FROM librarian_cache WHERE query_hash = ?1",
            params![hash],
        )?;
        Ok(n)
    }

    /// Statistiques du cache pour `/librarian cache stats`.
    pub fn stats() -> Result<String> {
        let c = super::super::open()?;
        ensure(&c)?;
        let (n, hits): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(hit_count), 0) FROM librarian_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let avg = if n > 0 { hits as f64 / n as f64 } else { 0.0 };
        Ok(format!(
            "Cache librarian : {n} entrée(s), {hits} lecture(s), {avg:.1} lecture(s)/entrée"
        ))
    }

    /// Liste les synthèses cachées pour `/librarian cache list`.
    pub fn list() -> Result<Vec<String>> {
        let c = super::super::open()?;
        ensure(&c)?;
        let mut stmt = c.prepare(
            "SELECT query, created_at, hit_count, imported_at_book
             FROM librarian_cache ORDER BY created_at DESC LIMIT 50",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(format!(
                "  [{}] {} (hits={}, import={})",
                r.get::<_, String>(1)?,
                r.get::<_, String>(0)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?
            ))
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE entries (
                 id INTEGER PRIMARY KEY,
                 title TEXT NOT NULL,
                 url TEXT NOT NULL,
                 category TEXT NOT NULL,
                 description TEXT,
                 source TEXT NOT NULL DEFAULT 'book',
                 imported_at TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE entries_fts USING fts5(
                 title, category, description,
                 content='entries', content_rowid='id',
                 tokenize='porter unicode61'
             );
             CREATE TRIGGER entries_ai AFTER INSERT ON entries BEGIN
               INSERT INTO entries_fts(rowid,title,category,description)
               VALUES(new.id,new.title,new.category,new.description);
             END;",
        )
        .unwrap();
        c
    }

    #[test]
    fn tokens_drop_short_and_dupes() {
        assert_eq!(
            tokens("Quel outil CLI pour le réseau ?"),
            vec!["quel", "outil", "cli", "pour", "le", "réseau"]
        );
        assert_eq!(tokens("a b c"), Vec::<String>::new());
    }

    #[test]
    fn fts_query_quotes_each_term() {
        assert_eq!(
            fts_query("tmux cheatsheet", " AND "),
            "\"tmux\" AND \"cheatsheet\""
        );
    }

    #[test]
    fn search_finds_entry() {
        let c = mem_db();
        c.execute(
            "INSERT INTO entries(title,url,category,description,imported_at)
             VALUES('bandwhich','https://x','Networks','network monitor','2026-01-01')",
            [],
        )
        .unwrap();
        let hits = search_on(&c, "network monitor", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "bandwhich");
    }

    #[test]
    fn search_empty_query_returns_nothing() {
        let c = mem_db();
        assert!(search_on(&c, "   ", 5).unwrap().is_empty());
    }

    #[test]
    fn meta_reads_keys() {
        let c = mem_db();
        c.execute(
            "INSERT INTO meta VALUES('imported_at','2026-12-17T00:00:00Z')",
            [],
        )
        .unwrap();
        c.execute("INSERT INTO meta VALUES('entries_count','900')", [])
            .unwrap();
        let m = meta_on(&c).unwrap();
        assert_eq!(m.imported_at, "2026-12-17T00:00:00Z");
        assert_eq!(m.entries_count, 900);
        assert!(m.honesty_line().contains("900"));
    }
}
