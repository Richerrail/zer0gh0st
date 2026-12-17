//! Routeur de recherche : `knowledge` (projet local) vs `librarian` (monde).
//!
//! Spec §10.1 (Option B). Un seul point d'entrée : `search_router`.
//! Le classifieur est déterministe et testable. Le défaut est `Both` :
//! on ne devine pas quand le signal est faible.
//!
//! Règles dures :
//! - `Project` interroge `knowledge.db` ; si vide, repli sur `librarian`.
//! - `World` lit le cache, sinon appelle le sous-agent `librarian` ;
//!   si vide, repli sur `knowledge.db`.
//! - `Both` interroge les deux et concatène.

use super::librarian;

/// Portée de recherche demandée par l'appelant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    Auto,
    Project,
    World,
    Both,
}

impl SearchScope {
    /// Parse la valeur texte d'un argument d'outil.
    pub fn parse(s: &str) -> SearchScope {
        match s.trim().to_lowercase().as_str() {
            "project" | "projet" => SearchScope::Project,
            "world" | "monde" => SearchScope::World,
            "both" | "les_deux" => SearchScope::Both,
            _ => SearchScope::Auto,
        }
    }
}

/// Mots-clés qui signalent une question sur le projet local.
const PROJECT_KEYS: &[&str] = &[
    "mon ",
    "ma ",
    "mes ",
    "notre ",
    "ce projet",
    "le projet",
    "src/",
    "fn ",
    "route_prompt",
    "config",
    "fichier",
    "où est défini",
    "où est définie",
    "où est ",
    "dans le code",
    "cargo",
];

/// Mots-clés qui signalent une question sur un outil externe.
const WORLD_KEYS: &[&str] = &[
    "cheatsheet",
    "outil cli",
    "outil ",
    "pentest",
    "smb",
    "commande ",
    "tmux",
    "vim",
    "linux",
    "réseau",
    "reseau",
    "quel outil",
    "quelle commande",
];

/// Classe une requête en `Project`, `World` ou `Both`.
///
/// Défaut : `Both`. Un signal faible ne doit pas produire une réponse fausse.
pub fn classify_query(q: &str) -> SearchScope {
    let q = q.to_lowercase();
    let p = PROJECT_KEYS.iter().any(|k| q.contains(k));
    let w = WORLD_KEYS.iter().any(|k| q.contains(k));
    match (p, w) {
        (true, false) => SearchScope::Project,
        (false, true) => SearchScope::World,
        _ => SearchScope::Both,
    }
}

/// Résultat du routeur : texte prêt à afficher + origine.
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub text: String,
    pub source: &'static str,
    /// Vrai si la source n'a rien trouvé (déclenche le repli).
    pub empty: bool,
}

impl SearchResult {
    fn new(text: String, source: &'static str, empty: bool) -> Self {
        SearchResult {
            text,
            source,
            empty,
        }
    }
}

/// Interroge le projet local (`knowledge.db`).
async fn project(query: &str, k: usize) -> SearchResult {
    let (hits, degraded) = super::search(query, k).await;
    let empty = hits.is_empty();
    let text = super::format_hits(&hits, &degraded);
    SearchResult::new(text, "project", empty)
}

/// Interroge le monde (`librarian.db`), avec cache de lecture.
async fn world(query: &str) -> SearchResult {
    if let Some(c) = librarian::cache::lookup(query) {
        let _ = librarian::cache::bump(query);
        return SearchResult::new(c.synthesis, "world_cache", false);
    }
    let out = crate::agent::librarian::run(query).await;
    let empty = out.contains("aucune entrée pertinente");
    if !empty {
        let imported = librarian::meta()
            .map(|m| m.imported_at)
            .unwrap_or_default();
        let _ = librarian::cache::store(query, &out, &[], &imported);
    }
    SearchResult::new(out, "world", empty)
}

/// Point d'entrée unique (spec §10.1).
pub async fn search_router(query: &str, scope: SearchScope, k: usize) -> SearchResult {
    let resolved = match scope {
        SearchScope::Auto => classify_query(query),
        other => other,
    };
    match resolved {
        SearchScope::Project => {
            let p = project(query, k).await;
            if p.empty {
                world(query).await
            } else {
                p
            }
        }
        SearchScope::World => {
            let w = world(query).await;
            if w.empty {
                project(query, k).await
            } else {
                w
            }
        }
        SearchScope::Both | SearchScope::Auto => {
            let p = project(query, k).await;
            let w = world(query).await;
            let text = format!("{}\n\n{}", p.text.trim_end(), w.text.trim_end());
            SearchResult::new(text, "both", p.empty && w.empty)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_project_vs_world() {
        assert!(matches!(
            classify_query("mon fichier config"),
            SearchScope::Project
        ));
        assert!(matches!(
            classify_query("outil CLI réseau"),
            SearchScope::World
        ));
        assert!(matches!(
            classify_query("cheatsheet tmux"),
            SearchScope::World
        ));
        assert!(matches!(
            classify_query("où est définie route_prompt"),
            SearchScope::Project
        ));
    }

    #[test]
    fn classify_ambiguous_is_both() {
        assert!(matches!(classify_query("bonjour"), SearchScope::Both));
    }

    #[test]
    fn scope_parse_defaults_to_auto() {
        assert_eq!(SearchScope::parse("world"), SearchScope::World);
        assert_eq!(SearchScope::parse("n'importe quoi"), SearchScope::Auto);
    }
}
