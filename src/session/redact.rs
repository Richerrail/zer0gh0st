//! Redaction de secrets avant persistance (brief PERSISTANCE.md §7.1).
//!
//! Sans dépendance `regex` : on repère les motifs par analyse simple. Le but
//! est d'éviter qu'une clé/Token/PEM n'apparaisse en clair dans le JSONL.

use memchr::{memchr, memchr3};

/// Taille échantillonnée avant de décider si un scan complet vaut le coup.
const RARE_SAMPLE: usize = 1_024;

/// Vrai si le texte contient une lettre rare présente dans tous les mots-clés
/// (`api_key`/`apikey`/`api-key`/`token` → k, `secret` → c, `password` → w,
/// `api_key` → y). Si aucune n'est présente, aucun mot-clé ne peut l'être.
fn has_rare_letter(bytes: &[u8]) -> bool {
    memchr3(b'k', b'w', b'c', bytes).is_some()
        || memchr(b'y', bytes).is_some()
        || memchr3(b'K', b'W', b'C', bytes).is_some()
        || memchr(b'Y', bytes).is_some()
}

/// Remplace les secrets par `[REDACTED]`.
pub fn redact(input: &str) -> String {
    // Cas dominant : un message normal ne contient aucun marqueur. On évite
    // alors les multiples copies complètes (PEM, 3 préfixes, 6 clés).
    if !may_contain_secret(input) {
        return input.to_string();
    }

    let mut out = input.to_string();

    // Blocs PEM complets.
    if out.contains("-----BEGIN ") {
        out = redact_pem(&out);
    }
    // Tokens à préfixe connu.
    for prefix in ["sk-", "ghp_", "AKIA"] {
        if out.contains(prefix) {
            out = redact_prefixed(&out, prefix);
        }
    }
    // Assignations clé/valeur (api_key=..., token: ..., secret: ...).
    // Sans `=` ni `:`, aucune assignation n'est possible.
    if out.contains('=') || out.contains(':') {
        out = redact_assignments(&out);
    }
    out
}

fn may_contain_secret(s: &str) -> bool {
    if s.contains("-----BEGIN ") || s.contains("sk-") || s.contains("ghp_") || s.contains("AKIA") {
        return true;
    }
    // Pré-filtre : les textes sans aucune lettre rare (logs numériques,
    // identifiants hexadécimaux…) ne peuvent contenir aucun mot-clé. On paie
    // un scan `memchr` mais on évite la copie minuscule + 6 `contains`.
    let bytes = s.as_bytes();
    let sampled = bytes.len().min(RARE_SAMPLE);
    if !has_rare_letter(&bytes[..sampled]) && (sampled == bytes.len() || !has_rare_letter(bytes)) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    [
        "api_key", "apikey", "api-key", "token", "secret", "password",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

fn redact_pem(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_block = false;
    for line in s.lines() {
        if line.contains("-----BEGIN ") {
            in_block = true;
            out.push_str("[REDACTED]\n");
            continue;
        }
        if line.contains("-----END ") {
            in_block = false;
            continue;
        }
        if !in_block {
            out.push_str(line);
            out.push('\n');
        }
    }
    // Préserve l'absence de newline final si l'entrée n'en avait pas.
    if !s.ends_with('\n') {
        while out.ends_with('\n') {
            out.pop();
        }
    }
    out
}

fn redact_prefixed(s: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with(prefix) {
            // Longueur minimale du token après le préfixe.
            let min = prefix.len() + 16;
            let end = (i + min).min(bytes.len());
            // Étendre jusqu'au prochain délimiteur.
            let mut j = end;
            while j < bytes.len() {
                let c = bytes[j] as char;
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    j += 1;
                } else {
                    break;
                }
            }
            if j - i >= min {
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_assignments(s: &str) -> String {
    // Un seul passage : on cherche n'importe laquelle des clés, puis on
    // valide `clé : valeur` / `clé = valeur`. L'ancienne version faisait six
    // passes, chacune avec une copie `to_lowercase()` de tout le texte.
    const API_KEYS: &[&str] = &["api_key", "apikey", "api-key"];
    const TOKEN_KEYS: &[&str] = &["token"];
    const SECRET_KEYS: &[&str] = &["secret"];
    const PASSWORD_KEYS: &[&str] = &["password"];

    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let first = bytes[i].to_ascii_lowercase();
        let candidates: &[&str] = match first {
            b'a' => API_KEYS,
            b't' => TOKEN_KEYS,
            b's' => SECRET_KEYS,
            b'p' => PASSWORD_KEYS,
            _ => &[],
        };
        let before_ok = i == 0 || !is_word(bytes[i - 1] as char);

        if before_ok {
            for &key in candidates {
                let ke = i + key.len();
                if ke > bytes.len() {
                    continue;
                }
                let Some(word) = s.get(i..ke) else {
                    continue;
                };
                if !word.eq_ignore_ascii_case(key) {
                    continue;
                }

                let mut j = ke;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if j >= bytes.len() || (bytes[j] != b':' && bytes[j] != b'=') {
                    continue;
                }
                j += 1;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                let quote = if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let q = bytes[j];
                    j += 1;
                    Some(q)
                } else {
                    None
                };
                let vstart = j;
                while j < bytes.len() {
                    let c = bytes[j];
                    if let Some(q) = quote {
                        if c == q {
                            break;
                        }
                    } else if c == b' ' || c == b'\n' || c == b'\r' || c == b'"' || c == b'\'' {
                        break;
                    }
                    j += 1;
                }
                if j > vstart {
                    out.push_str(&s[copied..vstart]);
                    out.push_str("[REDACTED]");
                    i = j;
                    copied = j;
                    break;
                }
            }
        }

        if i >= bytes.len() {
            break;
        }
        let ch = s[i..].chars().next().expect("index de caractère valide");
        i += ch.len_utf8();
    }

    out.push_str(&s[copied..]);
    out
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_prefixed_tokens() {
        let s = "clé sk-ABCDEFGHIJKLMNOPQRSTUV0123 visible";
        let r = redact(s);
        assert!(!r.contains("sk-ABCDEFGHIJKLMNOPQRSTUV0123"));
        assert!(r.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_assignments() {
        assert!(redact("api_key = supersecretvalue123").contains("[REDACTED]"));
        assert!(redact("token: abcdefghijklmnop").contains("[REDACTED]"));
        assert!(redact("password= hunter2hunter2hunter2").contains("[REDACTED]"));
    }

    #[test]
    fn redacts_multiple_and_case_insensitive_assignments() {
        let s = "API_KEY = valeur1 token: valeur2 password='valeur3'";
        let r = redact(s);
        assert_eq!(r.matches("[REDACTED]").count(), 3, "{r}");
        assert!(!r.contains("valeur1"));
        assert!(!r.contains("valeur2"));
        assert!(!r.contains("valeur3"));
    }

    #[test]
    fn redacts_pem_block() {
        let s = "-----BEGIN RSA KEY-----\nMIIEabc\nline2\n-----END RSA KEY-----";
        let r = redact(s);
        assert!(!r.contains("MIIEabc"));
        assert!(r.contains("[REDACTED]"));
    }

    #[test]
    fn leaves_harmless_text_untouched() {
        let s = "la session est terminée proprement";
        assert_eq!(redact(s), s);
    }

    #[test]
    fn rare_prefilter_does_not_miss_keys() {
        for s in [
            "api_key = valeur",
            "APIKEY = valeur",
            "api-key: valeur",
            "TOKEN: valeur",
            "SECRET = valeur",
            "PASSWORD: valeur",
        ] {
            assert!(redact(s).contains("[REDACTED]"), "{s}");
        }
        // Aucune lettre rare : le pré-filtre doit pouvoir conclure sans scan.
        let numeric = "0123456789 /tmp/fil_ 42 valeur=7";
        assert_eq!(redact(numeric), numeric);
    }

    #[test]
    fn prose_mentioning_a_key_without_value_is_untouched() {
        let s = "ce token est absent, ce secret aussi, sans deux-points";
        assert_eq!(redact(s), s);
    }

    #[test]
    #[ignore]
    fn bench_redact() {
        use std::hint::black_box;
        use std::time::Instant;

        let benign = "ligne de log sans information sensible : chemin /tmp/fichier et valeur 42\n"
            .repeat(4_000);
        let secret = format!(
            "{}\napi_key = sk-ABCDEFGHIJKLMNOPQRSTUV0123\n{}",
            "contexte normal\n".repeat(4_000),
            "fin\n".repeat(100)
        );
        let iters = 100usize;

        for (name, text) in [("benign", &benign), ("secret", &secret)] {
            let t = Instant::now();
            let mut sink = 0usize;
            for _ in 0..iters {
                sink += redact(black_box(text)).len();
            }
            eprintln!(
                "redact {name}: {:?} for {iters} iterations ({} bytes, sink={sink})",
                t.elapsed(),
                text.len()
            );
        }
    }
}
