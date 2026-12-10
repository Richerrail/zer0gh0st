use serde_json::json;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use super::ToolSpec;

/// Plafond du texte OCR renvoyé au modèle.
const MAX_CHARS: usize = 12_000;
/// Un OCR de capture d'écran dépasse rarement quelques secondes.
const TIMEOUT_SECS: u64 = 90;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "read_image",
        description: "Read the TEXT inside an image (screenshot, photo, diagram) via OCR \
                      (tesseract). Returns image metadata + extracted text. This is OCR, \
                      not visual reasoning: layout/colors are not described.",
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path to a png/jpg/webp/bmp/gif/tiff image." },
                "lang": { "type": "string", "description": "Tesseract languages, e.g. `fra+eng` (default: fra+eng; missing ones fall back to eng)." }
            },
            "required": ["path"]
        }),
    }
}

/// Langues installées (best effort : `/usr/share/tessdata` ou `TESSDATA_PREFIX`).
///
/// Mise en cache : sur Windows/macOS, le dossier `/usr/share/tessdata` est
/// absent et la liste est obtenue en lançant `tesseract --list-langs`. Sans
/// cache, cet exécutable était lancé à **chaque** OCR.
pub fn available_langs() -> &'static [String] {
    static LANGS: OnceLock<Vec<String>> = OnceLock::new();
    LANGS.get_or_init(scan_available_langs).as_slice()
}

fn scan_available_langs() -> Vec<String> {
    let dir = std::env::var("TESSDATA_PREFIX")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/usr/share/tessdata"));
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if let Some(stem) = name.strip_suffix(".traineddata") {
                out.push(stem.to_string());
            }
        }
    }
    if out.is_empty() {
        // macOS/Windows : les traineddata ne sont pas dans /usr/share.
        if let Ok(o) = std::process::Command::new("tesseract")
            .arg("--list-langs")
            .output()
        {
            if o.status.success() {
                for line in String::from_utf8_lossy(&o.stdout).lines().skip(1) {
                    let l = line.trim();
                    if !l.is_empty() && !l.contains(':') && !l.contains(' ') {
                        out.push(l.to_string());
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Garde les langues demandées réellement installées ; repli sur `eng` (ou la
/// première dispo) si aucune ne l'est. Retourne (utilisées, absentes).
pub fn resolve_langs(requested: &str, available: &[String]) -> (String, Vec<String>) {
    if available.is_empty() {
        return (requested.to_string(), Vec::new());
    }
    let mut used = Vec::new();
    let mut missing = Vec::new();
    for want in requested
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if available.iter().any(|a| a == want) {
            used.push(want.to_string());
        } else {
            missing.push(want.to_string());
        }
    }
    if used.is_empty() {
        let fallback = if available.iter().any(|a| a == "eng") {
            "eng".to_string()
        } else {
            available[0].clone()
        };
        used.push(fallback);
    }
    (used.join("+"), missing)
}

/// Extensions acceptées (tesseract lit via Leptonica).
pub fn is_image_path(path: &str) -> bool {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
    )
}

pub async fn run(args: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return format!("Erreur: arguments JSON invalides ({e})"),
    };
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("").trim();
    if path.is_empty() {
        return "Erreur: `path` manquant".into();
    }
    if !std::path::Path::new(path).is_file() {
        return format!("Erreur: fichier introuvable `{path}`");
    }
    if !is_image_path(path) {
        return "Erreur: extension non supportée (png, jpg, jpeg, webp, bmp, gif, tif, tiff)"
            .into();
    }
    let lang = v
        .get("lang")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("fra+eng");

    // Métadonnées (best effort) : dimensions + format, utile pour un screenshot.
    let mut meta = String::new();
    if let Ok(out) = tokio::process::Command::new("identify")
        .args(["-format", "%wx%h %m", path])
        .output()
        .await
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                meta = format!(" ({s})");
            }
        }
    }

    let available = available_langs();
    let (lang, missing) = resolve_langs(lang, available);
    let mut cmd = {
        let mut c = tokio::process::Command::new("tesseract");
        c.arg(path)
            .arg("stdout")
            .arg("-l")
            .arg(&lang)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        c
    };
    let out = match tokio::time::timeout(Duration::from_secs(TIMEOUT_SECS), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return format!(
                "Erreur: impossible de lancer `tesseract` ({e}). {}",
                install_hint()
            )
        }
        Err(_) => return format!("Erreur: OCR interrompu après {TIMEOUT_SECS}s."),
    };

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err.lines().next().unwrap_or("échec inconnu");
        let hint = if err.contains("Failed loading language") {
            format!(" — langue absente : {}", lang_hint())
        } else {
            String::new()
        };
        return format!("Erreur OCR ({first}){hint}");
    }

    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let body = if text.is_empty() {
        "(aucun texte détecté — image sans texte, ou langue non installée)".to_string()
    } else {
        text.chars().take(MAX_CHARS).collect()
    };
    let mut out = format!("Image `{path}`{meta}\nOCR tesseract (lang={lang}) :\n{body}");
    if !missing.is_empty() {
        out.push_str(&format!(
            "\nNote: langue(s) absente(s) : {} — repli sur {lang}. {}",
            missing.join(", "),
            lang_hint()
        ));
    }
    out
}

/// Consigne d'installation de tesseract, adaptée à l'OS courant.
fn install_hint() -> &'static str {
    if cfg!(target_os = "windows") {
        "Installe-le : `winget install --id UB-Mannheim.TesseractOCR -e` \
         (puis `tesseract --list-langs` pour vérifier)."
    } else if cfg!(target_os = "macos") {
        "Installe-le : `brew install tesseract tesseract-lang`."
    } else {
        "Installe-le : `sudo apt install tesseract-ocr tesseract-ocr-fra` (Debian/Ubuntu), \
         `sudo dnf install tesseract tesseract-langpack-fra` (Fedora), \
         `sudo pacman -S tesseract tesseract-data-fra` (Arch)."
    }
}

/// Consigne d'installation des données de langue, adaptée à l'OS courant.
fn lang_hint() -> &'static str {
    if cfg!(target_os = "windows") {
        "télécharge `fra.traineddata` depuis github.com/tesseract-ocr/tessdata \
         et copie-le dans `C:\\Program Files\\Tesseract-OCR\\tessdata\\` \
         (ou choisis `lang: eng`)."
    } else if cfg!(target_os = "macos") {
        "`brew install tesseract-lang` (ou choisis `lang: eng`)."
    } else {
        "`sudo apt install tesseract-ocr-fra` (Debian/Ubuntu), \
         `sudo dnf install tesseract-langpack-fra` (Fedora), \
         `sudo pacman -S tesseract-data-fra` (Arch) — ou choisis `lang: eng`."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_extensions_are_accepted_case_insensitively() {
        assert!(is_image_path("/tmp/a.PNG"));
        assert!(is_image_path("capture.jpeg"));
        assert!(is_image_path("x.webp"));
        assert!(!is_image_path("notes.txt"));
        assert!(!is_image_path("archive.tar.gz"));
        assert!(!is_image_path("sans_extension"));
    }

    #[test]
    fn resolve_langs_falls_back_and_reports_missing() {
        let avail = vec!["eng".to_string(), "osd".to_string()];
        assert_eq!(
            resolve_langs("fra+eng", &avail),
            ("eng".to_string(), vec!["fra".to_string()])
        );
        assert_eq!(
            resolve_langs("eng", &avail),
            ("eng".to_string(), Vec::new())
        );
        // aucune info sur les langues : on ne prétend rien
        assert_eq!(
            resolve_langs("fra+eng", &[]),
            ("fra+eng".to_string(), Vec::new())
        );
    }

    #[test]
    fn spec_is_well_formed() {
        let s = spec();
        assert_eq!(s.name, "read_image");
        assert_eq!(s.parameters["required"][0], "path");
    }
}
