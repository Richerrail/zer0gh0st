//! Outil `search` : point d'entrée unique de recherche (spec §10.1).
//!
//! Route vers `knowledge.db` (projet) ou `librarian.db` (monde) selon
//! `scope`. Défaut : `auto` — le classifieur Rust décide.
//! Le prompt système n'oriente que si le modèle hésite (filet Option A).

use serde_json::json;

use super::ToolSpec;
use crate::knowledge::router::{self, SearchScope};

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "search",
        description: "Single search entry point. scope=project searches the local \
                      knowledge base (this project, files, code). scope=world searches \
                      the curated links base (external CLI tools, cheatsheets, tutorials). \
                      scope=auto lets the router decide. scope=both queries both. \
                      Default: auto.",
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "What to look for." },
                "scope": {
                    "type": "string",
                    "enum": ["auto", "project", "world", "both"],
                    "description": "Search scope (default: auto)."
                },
                "k": { "type": "integer", "description": "Max results (default 5)." }
            },
            "required": ["query"]
        }),
    }
}

pub async fn run(args: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return format!("Erreur: arguments JSON invalides ({e})"),
    };
    let query = v.get("query").and_then(|x| x.as_str()).unwrap_or("");
    if query.trim().is_empty() {
        return "Erreur: `query` manquant".into();
    }
    let scope = v
        .get("scope")
        .and_then(|x| x.as_str())
        .map(SearchScope::parse)
        .unwrap_or(SearchScope::Auto);
    let k = v.get("k").and_then(|x| x.as_u64()).unwrap_or(5).min(25) as usize;

    let res = router::search_router(query, scope, k).await;
    format!("[scope={}]\n{}", res.source, res.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_is_well_formed() {
        let s = spec();
        assert_eq!(s.name, "search");
        assert_eq!(s.parameters["required"][0], "query");
    }
}
