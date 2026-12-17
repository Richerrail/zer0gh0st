//! Outil interne `librarian_search` : interroge `librarian.db` (liens curatés).
//!
//! Réservé au sous-agent `librarian`. MAIN ne l'appelle pas directement :
//! il passe par `delegate(role="librarian")`, qui reçoit une synthèse courte.
//! Contrainte dure : cet outil n'ouvre JAMAIS `knowledge.db`.

use serde_json::json;

use super::ToolSpec;
use crate::knowledge::librarian;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "librarian_search",
        description: "Search the curated links base (the-book-of-secret-knowledge): \
                      CLI tools, cheatsheets, tutorials, pentest resources. Returns \
                      title, URL, category and description. Use it for 'which tool for X' \
                      questions, not for questions about the local project.",
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "What tool or topic to look for." },
                "k": { "type": "integer", "description": "Max results (default 8)." }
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
    let k = v.get("k").and_then(|x| x.as_u64()).unwrap_or(8).min(25) as usize;

    let q = query.to_string();
    let res = tokio::task::spawn_blocking(move || {
        let entries = librarian::search(&q, k)?;
        let meta = librarian::meta()?;
        Ok::<String, anyhow::Error>(librarian::format_entries(&entries, &meta))
    })
    .await;

    match res {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => format!("Erreur librarian_search : {e}"),
        Err(_) => "Erreur librarian_search : tâche bloquante interrompue".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_is_well_formed() {
        let s = spec();
        assert_eq!(s.name, "librarian_search");
        assert_eq!(s.parameters["required"][0], "query");
    }
}
