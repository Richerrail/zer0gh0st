//! Identité applicative : les en-têtes qui disent **qui** appelle le fournisseur.
//!
//! OpenRouter affiche le nom de l'app dans la colonne « App » de son tableau de bord
//! (page Activity / Logs). Sans en-têtes d'attribution, la colonne affiche
//! **« Unknown »** : le trafic reste groupé par clé API, mais l'agent devient
//! impossible à distinguer des autres clients de la même clé.
//!
//! Les en-têtes reconnus par OpenRouter :
//! - `HTTP-Referer` : l'URL de l'app. **Obligatoire** avec le titre (le titre seul
//!   ne crée pas de page app) ;
//! - `X-OpenRouter-Title` : le nom affiché (alias rétrocompatible `X-Title`) ;
//! - `X-OpenRouter-Categories` : les catégories du classement (ex. `cli-agent`).
//!
//! Deux règles à retenir :
//!
//! 1. **Le nom est stable** (pas de version dedans). OpenRouter groupe les
//!    requêtes par nom d'app : `ZER0|GH0ST/0.9.0` puis `ZER0|GH0ST/0.9.1`
//!    créeraient deux apps distinctes. La version va dans le `User-Agent`.
//! 2. **La passerelle doit les relayer.** `zer0-gw` intercepte la requête, injecte
//!    la clé et relaie vers l'upstream : sans relais explicite, les en-têtes
//!    d'attribution s'arrêtent à la passerelle et OpenRouter ne voit rien.
//!    Voir `src/bin/zer0-gw.rs` (`FORWARDED_HEADERS`).

/// Nom affiché de l'app chez les fournisseurs (tableaux de bord, classements).
///
/// Stable dans le temps : ne pas y mettre la version.
pub const APP_TITLE: &str = "ZER0|GH0ST";

/// Catégorie du classement OpenRouter (agents en ligne de commande).
pub const APP_CATEGORY: &str = "cli-agent";

/// URL de l'app — requise avec le titre pour que l'attribution soit retenue.
///
/// Source unique : le dépôt GitHub canonique.
pub fn app_url() -> String {
    format!("https://github.com/{}", crate::update::REPO)
}

/// Les en-têtes d'attribution, prêts à poser sur une requête.
///
/// L'ordre est celui du doc OpenRouter : URL d'abord, puis titre, puis catégories.
pub fn headers() -> [(&'static str, String); 3] {
    [
        ("HTTP-Referer", app_url()),
        ("X-OpenRouter-Title", APP_TITLE.to_string()),
        ("X-OpenRouter-Categories", APP_CATEGORY.to_string()),
    ]
}

/// `true` si l'URL cible OpenRouter — en direct (`https://openrouter.ai/api/v1`)
/// ou via la passerelle locale (`http://127.0.0.1:<port>/openrouter/v1`).
///
/// Le passage par la passerelle compte : c'est elle qui parle à OpenRouter.
pub fn is_openrouter(base_url: &str) -> bool {
    base_url.contains("openrouter")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_stable_and_carries_no_version() {
        // Une version dans le titre créerait une nouvelle app à chaque release.
        assert_eq!(APP_TITLE, "ZER0|GH0ST");
        assert!(!APP_TITLE.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn headers_carry_url_title_and_category() {
        let h = headers();
        assert_eq!(h[0].0, "HTTP-Referer");
        assert_eq!(h[0].1, "https://github.com/Richerrail/zer0gh0st");
        assert_eq!(h[1].0, "X-OpenRouter-Title");
        assert_eq!(h[1].1, APP_TITLE);
        assert_eq!(h[2].0, "X-OpenRouter-Categories");
        assert_eq!(h[2].1, APP_CATEGORY);
    }

    #[test]
    fn openrouter_is_detected_direct_and_through_the_gateway() {
        assert!(is_openrouter("https://openrouter.ai/api/v1"));
        assert!(is_openrouter("http://127.0.0.1:8787/openrouter/v1"));
        assert!(!is_openrouter("http://127.0.0.1:8787/local/v1"));
        assert!(!is_openrouter("https://api.moonshot.ai/v1"));
    }
}
