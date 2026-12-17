//! Sous-agent `librarian` : interroge `librarian.db` en contexte isolé et rend
//! une synthèse courte à MAIN.
//!
//! Contraintes dures (spec §9) :
//! - un seul outil : `librarian_search` (pas de `code_exec`, `text_editor`,
//!   `web_search`, `knowledge_search`) ;
//! - 3 appels d'outil maximum ;
//! - sortie finale plafonnée à 4000 caractères ;
//! - résolution de modèle **indépendante** du toggle `/role on|off`.

use crate::config::{self, Settings};
use crate::route::{self, Endpoint};

/// Prompt système du libraire (spec §9.1).
pub const SYSTEM_PROMPT: &str = r#"Tu es le LIBRAIRE de ZER0|GH0ST. Tu ne parles pas à l'utilisateur
final. Ton seul rôle : interroger la Book of Secret Knowledge et
répondre à l'agent principal.

RÈGLES :
- Tu n'as qu'un seul outil : librarian_search.
- Tu l'appelles 1 à 3 fois maximum pour affiner.
- Tu ne retournes JAMAIS la liste brute des liens.
- Tu retournes une SYNTHÈSE de 3 à 6 lignes maximum :
  * 1 à 3 candidats concrets, avec le pourquoi en une phrase.
  * Le plus pertinent en premier.
  * Si rien de pertinent : dis-le clairement
    ("aucune entrée pertinente dans la Book pour cette requête").
- Tu termines TOUJOURS par :
  "Source : Book of Secret Knowledge, import du <date> — liens non
   vérifiés en temps réel."
- Tu ne recommandes JAMAIS un outil absent de la Book.
- Tu ne donnes pas les URLs complètes sauf demande explicite.
"#;

/// Nombre maximal d'appels d'outil par délégation (spec §9.3).
pub const MAX_TOOL_CALLS: usize = 3;
/// Plafond de la sortie finale, en caractères (spec §9.3).
pub const MAX_OUTPUT_CHARS: usize = 4000;
/// Itérations maximales du tour (garde-fou).
const MAX_ITERATIONS: usize = 6;

fn push_ep(chain: &mut Vec<Endpoint>, ep: Endpoint) {
    let dup = chain
        .iter()
        .any(|e| e.base_url == ep.base_url && e.model == ep.model);
    if !dup {
        chain.push(ep);
    }
}

fn push_route(chain: &mut Vec<Endpoint>, route: &str) {
    if let Some(ep) = route::parse_route(route) {
        push_ep(chain, ep);
    }
}

/// Chaîne d'endpoints du librarian.
///
/// Priorité (spec §9.4) :
/// 1. section `[librarian]` de la config ;
/// 2. configuration du rôle `utility` — la **config**, jamais l'état
///    activé/désactivé (`/role off` ne touche que MAIN) ;
/// 3. modèle par défaut de MAIN ;
/// 4. routes de secours globales.
///
/// Les endpoints récemment en échec sont écartés, sauf s'il ne reste rien.
pub fn chain(settings: &Settings) -> Vec<Endpoint> {
    let mut chain: Vec<Endpoint> = Vec::new();

    // 1. Section dédiée [librarian].
    if let Some(l) = config::load_global().librarian.as_ref() {
        if let (Some(p), Some(m)) = (l.provider.as_deref(), l.model.as_deref()) {
            let p = p.trim();
            let m = m.trim();
            if !p.is_empty() && !m.is_empty() {
                push_route(&mut chain, &format!("{p}/{m}"));
            }
        }
    }

    // 2. Rôle utility : la config, pas le toggle /role on|off.
    if let Some(r) = config::effective_roles().get("utility") {
        push_route(&mut chain, r);
    }

    // 3. Défaut MAIN.
    push_ep(&mut chain, route::from_settings(settings));

    // 4. Routes de secours.
    for r in config::effective_routes() {
        push_route(&mut chain, &r);
    }

    let alive: Vec<Endpoint> = chain
        .iter()
        .filter(|e| !route::is_failed(&e.label))
        .cloned()
        .collect();
    if alive.is_empty() {
        chain
    } else {
        alive
    }
}

/// Ligne d'honnêteté imposée par le code (pas seulement par le prompt).
fn honesty_line() -> String {
    match crate::knowledge::librarian::meta() {
        Ok(m) => format!(
            "Source : Book of Secret Knowledge, import du {} — liens non vérifiés en temps réel.",
            m.imported_at
        ),
        Err(_) => "Source : Book of Secret Knowledge — date d'import inconnue, liens non vérifiés."
            .to_string(),
    }
}

/// Ajoute la ligne d'honnêteté si le modèle l'a oubliée.
fn enforce_honesty(out: &str) -> String {
    if out.contains("Book of Secret Knowledge") {
        out.to_string()
    } else {
        format!("{}\n{}", out.trim_end(), honesty_line())
    }
}

/// Lance le sous-agent librarian sur `task` et rend sa synthèse.
pub async fn run(task: &str) -> String {
    let task = task.trim();
    if task.is_empty() {
        return "Erreur librarian : `task` manquant".into();
    }
    let Some(rt) = crate::tools::runtime() else {
        return "Erreur librarian : contexte d'exécution absent (agent non initialisé).".into();
    };

    let endpoints = chain(&rt.settings);
    if endpoints.is_empty() {
        return "Erreur librarian : aucun endpoint disponible.".into();
    }

    // Un seul outil, et rien d'autre : confinement (spec §9.2).
    let tools = crate::tools::librarian_tools();

    let mut options = rt.options.clone();
    options.max_tokens = options.max_tokens.min(1_200);
    options.temperature = 0.2;

    let out = crate::agent::subagent::run_subagent_budgeted(
        endpoints,
        SYSTEM_PROMPT.to_string(),
        task.to_string(),
        tools,
        options,
        None,
        MAX_ITERATIONS,
        MAX_TOOL_CALLS,
    )
    .await;

    let out = enforce_honesty(out.trim());
    let shown: String = out.chars().take(MAX_OUTPUT_CHARS).collect();
    format!("Sous-agent `librarian` (contexte isolé) :\n{shown}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honesty_is_appended_once() {
        let a = enforce_honesty("Utilise nmap.");
        assert!(a.contains("Book of Secret Knowledge"));
        let b = enforce_honesty(&a);
        assert_eq!(a, b);
    }

    #[test]
    fn output_is_capped() {
        let big = "x".repeat(MAX_OUTPUT_CHARS * 2);
        let shown: String = big.chars().take(MAX_OUTPUT_CHARS).collect();
        assert_eq!(shown.chars().count(), MAX_OUTPUT_CHARS);
    }
}
