//! Redaction de secrets avant persistance (brief PERSISTANCE.md §7.1).
//!
//! Sans dépendance `regex` : on repère les motifs par analyse simple. Le but
//! est d'éviter qu'une clé/Token/PEM n'apparaisse en clair dans le JSONL.

/// Remplace les secrets par `[REDACTED]`.
pub fn redact(input: &str) -> String {
    let mut out = input.to_string();

    // Blocs PEM complets.
    out = redact_pem(&out);
    // Tokens à préfixe connu.
    out = redact_prefixed(&out, "sk-");
    out = redact_prefixed(&out, "ghp_");
    out = redact_prefixed(&out, "AKIA");
    // Assignations clé/valeur (api_key=..., token: ..., secret: ...).
    out = redact_assignments(&out);
    out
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
    // Repère `key = value` / `key: value` où key ∈ {api_key, token, secret, password}.
    let keys = [
        "api_key", "apikey", "api-key", "token", "secret", "password",
    ];
    let mut out = s.to_string();
    for k in keys {
        out = redact_one_assignment(&out, k);
    }
    out
}

fn redact_one_assignment(s: &str, key: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut search_from = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Cherche la clé à partir de i (insensible à la casse).
        if let Some(rel) = lower[i..].find(key) {
            let kstart = i + rel;
            let ke = kstart + key.len();
            // Doit être un début de mot.
            let before_ok = kstart == 0 || !is_word(bytes[kstart - 1] as char);
            if !before_ok {
                out.push_str(&s[i..=kstart]);
                i = kstart + 1;
                continue;
            }
            // Après la clé, on attend `:` ou `=` puis la valeur.
            let mut j = ke;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b':' || bytes[j] == b'=') {
                j += 1;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                // Valeur = jusqu'au prochain espace/guillemet/retour.
                let vstart = j;
                while j < bytes.len() {
                    let c = bytes[j] as char;
                    if c == ' ' || c == '\n' || c == '\r' || c == '"' || c == '\'' {
                        break;
                    }
                    j += 1;
                }
                if j > vstart {
                    out.push_str(&s[i..vstart]);
                    out.push_str("[REDACTED]");
                    i = j;
                    search_from = i;
                    continue;
                }
            }
            out.push_str(&s[i..=kstart]);
            i = kstart + 1;
            search_from = i;
        } else {
            out.push_str(&s[i..]);
            break;
        }
    }
    let _ = search_from;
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
}
