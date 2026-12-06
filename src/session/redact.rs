//! Redaction de secrets avant persistance (brief PERSISTANCE.md §7.1).
//!
//! Sans dépendance `regex` : on repère les motifs par analyse simple. Le but
//! est d'éviter qu'une clé/Token/PEM n'apparaisse en clair dans le JSONL.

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
    // Recherche ASCII insensible à la casse **sans allocation** : l'ancienne
    // version copiait tout le texte en minuscules à chaque message persisté.
    const KEYS: &[&str] = &[
        "api_key", "apikey", "api-key", "token", "secret", "password",
    ];
    let bytes = s.as_bytes();
    KEYS.iter().any(|key| {
        let k = key.as_bytes();
        bytes
            .windows(k.len())
            .any(|window| window.eq_ignore_ascii_case(k))
    })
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
        if bytes[i..].starts_with(prefix.as_bytes()) {
            // Longueur minimale du token après le préfixe.
            let min = prefix.len() + 16;
            let mut end = (i + min).min(bytes.len());
            // `end` doit tomber sur une frontiere de caractere : sinon `i = j`
            // laisserait `i` au milieu d'un caractere multi-octets.
            while end < bytes.len() && !s.is_char_boundary(end) {
                end += 1;
            }
            // Étendre jusqu'au prochain délimiteur.
            let mut j = end;
            while j < bytes.len() {
                // Octets non-ASCII : ne pas les compter comme continuation du
                // token. `bytes[j] as char` transformerait 0xC3 en 'A'-tilde.
                let b = bytes[j];
                let c = b as char;
                if b < 0x80 && (c.is_ascii_alphanumeric() || c == '-' || c == '_') {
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

    /// Regression : `redact_prefixed` avançait sur des octets. Un secret suivi
    /// d'un caractère multi-octets laissait `i` au milieu d'un caractère et
    /// `s[i..]` paniquait sur `is_char_boundary`.
    #[test]
    fn prefixed_secret_followed_by_multibyte_does_not_panic() {
        let s = "clé sk-ABCDEFGHIJKLMNOPQRSTUV0123 puis éàü fin";
        let r = redact(s);
        assert!(!r.contains("sk-ABCDEFGHIJKLMNOPQRSTUV0123"));
        assert!(r.contains("[REDACTED]"));
    }

    /// Même risque sans aucun token : le préfixe seul tombe sur une frontière.
    #[test]
    fn bare_prefix_inside_multibyte_text_does_not_panic() {
        for s in ["éàüsk-", "草sk-草", "sk-", "😀sk-😀"] {
            let _ = redact(s);
        }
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
