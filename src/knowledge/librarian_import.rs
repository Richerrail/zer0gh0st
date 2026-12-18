//! Import de `the-book-of-secret-knowledge` dans `librarian.db`.
//!
//! Le README amont n'est PAS du Markdown : les entrées sont du HTML
//!   <a href="URL"><b>Nom</b></a> - description<br>
//! Un parseur sur `- [` ne trouve que 13 lignes (des cases à cocher).
//! Ce module utilise donc un parseur HTML manuel : 900 entrées réelles.
//!
//! Portable : aucun chemin en dur, aucun shell, aucun python3.
//! - Le README est téléchargé depuis GitHub, sauf si un clone local est passé.
//! - La base est `librarian::db_path()` (via `config::data_dir()`).
//! - Les métadonnées sont `librarian::meta_path()`.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection};
use std::path::Path;

/// Dépôt amont.
pub const REPO: &str = "trimstray/the-book-of-secret-knowledge";
const RAW_URL: &str =
    "https://raw.githubusercontent.com/trimstray/the-book-of-secret-knowledge/master/README.md";
const API_URL: &str =
    "https://api.github.com/repos/trimstray/the-book-of-secret-knowledge/commits/master";

/// Une ligne extraite du README.
struct Row {
    title: String,
    url: String,
    category: String,
    description: String,
}

/// Retire les balises HTML d'un fragment.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// Extrait `(url, titre, description)` d'une ligne d'entrée, ou `None`.
///
/// Forme attendue : `<a href="URL"><b>Nom</b></a> - description<br>`
fn parse_entry(line: &str) -> Option<(String, String, String)> {
    let line = line.trim_end();
    let href_at = line.find("<a href=\"")?;
    let rest = &line[href_at + "<a href=\"".len()..];
    let url_end = rest.find('"')?;
    let url = &rest[..url_end];
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let after_url = &rest[url_end..];
    let b_open = after_url.find("<b>")?;
    let after_b = &after_url[b_open + "<b>".len()..];
    let b_close = after_b.find("</b>")?;
    let title = strip_tags(&after_b[..b_close]);
    let after_title = &after_b[b_close + "</b>".len()..];
    // La description suit `</a>`, éventuellement précédée de ` - `.
    let desc_raw = match after_title.find("</a>") {
        Some(i) => &after_title[i + "</a>".len()..],
        None => after_title,
    };
    let desc_raw = desc_raw.trim();
    let desc_raw = desc_raw.strip_prefix('-').unwrap_or(desc_raw).trim();
    let desc_raw = desc_raw.strip_suffix("<br>").unwrap_or(desc_raw);
    let description = strip_tags(desc_raw);
    if title.is_empty() {
        return None;
    }
    Some((url.to_string(), title, description))
}

/// Extrait les entrées du README.
fn parse_readme(text: &str) -> Vec<Row> {
    let mut category = String::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#### ") {
            category = rest.split("&nbsp;").next().unwrap_or("").trim().to_string();
            continue;
        }
        if line.starts_with("##### ") {
            continue;
        }
        let Some((url, title, description)) = parse_entry(line) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        rows.push(Row {
            title,
            url,
            category: if category.is_empty() {
                "Uncategorized".to_string()
            } else {
                category.clone()
            },
            description,
        });
    }
    rows
}

/// Télécharge le README amont.
async fn fetch_readme() -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .user_agent("zer0-kb-import")
        .build()?;
    let resp = client
        .get(RAW_URL)
        .send()
        .await
        .with_context(|| format!("téléchargement du README ({RAW_URL})"))?;
    if !resp.status().is_success() {
        return Err(anyhow!("README amont : HTTP {}", resp.status()));
    }
    Ok(resp.text().await?)
}

/// Récupère le SHA du dernier commit amont. `unknown` si l'API échoue.
async fn fetch_commit() -> String {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("zer0-kb-import")
        .build()
    {
        Ok(c) => c,
        Err(_) => return "unknown".to_string(),
    };
    let resp = match client.get(API_URL).send().await {
        Ok(r) if r.status().is_success() => r,
        _ => return "unknown".to_string(),
    };
    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return "unknown".to_string(),
    };
    body.get("sha")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Horodatage UTC `AAAA-MM-JJTHH:MM:SSZ`.
fn now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Conversion civile (algorithme de Howard Hinnant).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Crée le schéma de `librarian.db`.
fn create_schema(c: &Connection) -> Result<()> {
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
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
    )?;
    Ok(())
}

/// Importe la Book dans `librarian.db`.
///
/// `src` : chemin d'un clone local (contient `README.md`). `None` = téléchargement.
/// Renvoie les lignes de sortie pour l'utilisateur.
pub async fn import(src: Option<&str>) -> Result<Vec<String>> {
    let (readme, commit) = match src {
        Some(dir) => {
            let path = Path::new(dir).join("README.md");
            if !path.is_file() {
                return Err(anyhow!("README introuvable : {}", path.display()));
            }
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("lecture de {}", path.display()))?;
            let commit = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            (text, commit)
        }
        None => (fetch_readme().await?, fetch_commit().await),
    };

    let rows = parse_readme(&readme);
    if rows.is_empty() {
        return Err(anyhow!(
            "aucune entrée extraite du README — format amont modifié ?"
        ));
    }

    let db = crate::knowledge::librarian::db_path();
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Réimport propre : on repart d'une base neuve.
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{}{}", db.display(), suffix);
        let _ = std::fs::remove_file(p);
    }

    let now = now_utc();
    let mut c = Connection::open(&db)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    create_schema(&c)?;
    {
        let tx = c.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO entries(title,url,category,description,source,imported_at)
                 VALUES(?,?,?,?,'book',?)",
            )?;
            for r in &rows {
                stmt.execute(params![r.title, r.url, r.category, r.description, now])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO meta(key,value) VALUES(?,?)")?;
            for (k, v) in [
                ("source", REPO.to_string()),
                ("imported_at", now.clone()),
                ("entries_count", rows.len().to_string()),
                ("license", "MIT".to_string()),
            ] {
                stmt.execute(params![k, v])?;
            }
        }
        tx.commit()?;
    }
    c.execute(
        "INSERT INTO entries_fts(entries_fts) VALUES('optimize')",
        [],
    )?;
    let count: i64 = c.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
    drop(c);

    // Métadonnées JSON.
    let meta = serde_json::json!({
        "source": REPO,
        "source_commit": commit,
        "imported_at": now,
        "entries_count": count,
        "license": "MIT",
    });
    let meta_path = crate::knowledge::librarian::meta_path();
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;

    Ok(vec![
        format!("librarian.db : {count} entrées"),
        format!("  base : {}", db.display()),
        format!("  meta : {}", meta_path.display()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ligne_html() {
        let l = r#"<a href="https://nmap.org"><b>Nmap</b></a> - Network scanner<br>"#;
        let (u, t, d) = parse_entry(l).unwrap();
        assert_eq!(u, "https://nmap.org");
        assert_eq!(t, "Nmap");
        assert_eq!(d, "Network scanner");
    }

    #[test]
    fn ignore_ligne_non_entree() {
        assert!(parse_entry("- [ ] une case à cocher").is_none());
        assert!(parse_entry("#### Network").is_none());
    }

    #[test]
    fn categorie_et_dedup() {
        let txt = "#### Tools\n\
                   <a href=\"https://a\"><b>A</b></a> - x<br>\n\
                   <a href=\"https://a\"><b>A bis</b></a> - y<br>\n\
                   <a href=\"https://b\"><b>B</b></a><br>\n";
        let rows = parse_readme(txt);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].category, "Tools");
        assert_eq!(rows[1].description, "");
    }

    #[test]
    fn horodatage_format() {
        let s = now_utc();
        assert_eq!(s.len(), 20);
        assert!(s.ends_with('Z'));
    }
}
