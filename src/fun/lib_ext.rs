//! Nommage des bibliotheques dynamiques de modules `fun`.
//!
//! Un module est une bibliotheque dynamique chargee par `libloading`. Le nom
//! depend de la plateforme :
//!
//! - Windows : `.dll`
//! - macOS   : `.dylib`
//! - ailleurs : `.so`
//!
//! Le code d'origine cherchait `.so` en dur. Sous Windows, le chargement de
//! modules echouait donc toujours.

use std::path::{Path, PathBuf};

/// Extension des bibliotheques dynamiques sur la plateforme courante.
pub const DLL_EXTENSION: &str = if cfg!(target_os = "windows") {
    "dll"
} else if cfg!(target_os = "macos") {
    "dylib"
} else {
    "so"
};

/// Extension du fichier de signature d'un module.
///
/// Elle vaut `<dll>.<sig>`, par exemple `dll.sig` sous Windows.
pub const SIGNATURE_EXTENSION: &str = if cfg!(target_os = "windows") {
    "dll.sig"
} else if cfg!(target_os = "macos") {
    "dylib.sig"
} else {
    "so.sig"
};

/// `true` si `path` porte l'extension d'une bibliotheque de module.
pub fn is_module_library(path: &Path) -> bool {
    path.extension()
        .map(|x| x.eq_ignore_ascii_case(DLL_EXTENSION))
        .unwrap_or(false)
}

/// Construit le chemin de la bibliotheque d'un module nomme `name`.
///
/// Le prefixe `lib` est ajoute sur Unix, comme le fait le linker.
pub fn module_path(dir: &Path, name: &str) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        dir.join(format!("{name}.{DLL_EXTENSION}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        dir.join(format!("lib{name}.{DLL_EXTENSION}"))
    }
}

/// Construit le chemin du fichier de signature associe a `library`.
pub fn signature_path(library: &Path) -> PathBuf {
    library.with_extension(SIGNATURE_EXTENSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_is_never_empty() {
        assert!(!DLL_EXTENSION.is_empty());
        assert!(!SIGNATURE_EXTENSION.is_empty());
        assert!(SIGNATURE_EXTENSION.starts_with(DLL_EXTENSION));
    }

    #[test]
    fn module_library_detection_ignores_case() {
        let p = Path::new("zer0fun.pong").with_extension(DLL_EXTENSION);
        assert!(is_module_library(&p));

        let upper = p.with_extension(DLL_EXTENSION.to_ascii_uppercase());
        assert!(is_module_library(&upper));
    }

    #[test]
    fn non_library_is_rejected() {
        assert!(!is_module_library(Path::new("notes.txt")));
        assert!(!is_module_library(Path::new("zer0do")));
        assert!(!is_module_library(Path::new("a.so.sig")));
    }

    #[test]
    fn module_path_ends_with_the_platform_extension() {
        let p = module_path(Path::new("mods"), "pong");
        assert_eq!(p.extension().unwrap(), DLL_EXTENSION);
        assert!(p.to_string_lossy().contains("pong"));
    }

    #[test]
    fn signature_path_follows_the_library_path() {
        let lib = module_path(Path::new("mods"), "pong");
        let sig = signature_path(&lib);
        assert!(sig.to_string_lossy().ends_with(SIGNATURE_EXTENSION));
        assert_ne!(sig, lib);
    }
}
