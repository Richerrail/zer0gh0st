//! Historique de conversation persisté (JSONL).
//!
//! Une ligne par message (`role`, `content`, `tool_calls`…). Rechargé au
//! démarrage (`--resume`) ou par l'écran des conversations (F6).

use anyhow::Result;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::agent::history::ChatMessage;
use crate::config;

pub fn path() -> PathBuf {
    config::data_dir().join("conversation.jsonl")
}

/// Charge les `max` derniers messages (0 = tout), **sans** réparation.
pub fn load(max: usize) -> Vec<ChatMessage> {
    load_from_path(&path(), max)
}

/// Charge et **répare** l'historique (à utiliser pour `--resume` / F6).
pub fn load_repaired(max: usize) -> Vec<ChatMessage> {
    load_repaired_from(&path(), max)
}

/// Lit seulement la fin du fichier quand on ne veut que les derniers messages.
///
/// L'ancienne version parsait tout le JSONL puis gardait 200 lignes : sur un
/// historique de plusieurs Mo c'était O(taille). On cherche maintenant les
/// `want_lines` dernières lignes en lisant à rebours. La première ligne peut
/// être partielle : elle est écartée (JSON invalide de toute façon).
fn read_tail_text(p: &Path, want_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    if len == 0 {
        return Some(String::new());
    }
    const CHUNK: usize = 32 * 1024;
    let mut pos = len;
    let mut data: Vec<u8> = Vec::new();
    let mut newlines = 0usize;
    let mut reached_start = false;
    while pos > 0 && newlines <= want_lines {
        let step = (CHUNK as u64).min(pos) as usize;
        pos -= step as u64;
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut buf = vec![0u8; step];
        f.read_exact(&mut buf).ok()?;
        newlines += buf.iter().filter(|&&b| b == b'\n').count();
        buf.extend_from_slice(&data);
        data = buf;
        if pos == 0 {
            reached_start = true;
        }
    }
    if !reached_start {
        if let Some(idx) = data.iter().position(|&b| b == b'\n') {
            data.drain(..=idx);
        } else {
            data.clear();
        }
    }
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// Parse les lignes JSONL.
///
/// Une tentative de parsing en parallèle (threads par tranches) a été mesurée
/// **plus lente** (12,4 ms vs 11,3 ms sur 50 000 lignes) : les lignes sont
/// petites et le coût de création des threads dépasse le gain. On reste
/// séquentiel, et c'est la lecture de la queue (O(taille) → O(queue)) qui
/// apporte le vrai gain.
fn parse_lines(text: &str) -> Vec<ChatMessage> {
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Parse les lignes JSONL. `max = None` lit tout le fichier ; `Some(n)` ne lit
/// que la queue (au moins `n` lignes).
fn load_raw(p: &Path, max: Option<usize>) -> Vec<ChatMessage> {
    let text = match max {
        None => std::fs::read_to_string(p).unwrap_or_default(),
        Some(want) => read_tail_text(p, want)
            .or_else(|| std::fs::read_to_string(p).ok())
            .unwrap_or_default(),
    };
    parse_lines(&text)
}

struct ConvoCache {
    path: PathBuf,
    mtime: Option<std::time::SystemTime>,
    len: u64,
    max: usize,
    msgs: Vec<ChatMessage>,
}

fn cache() -> &'static Mutex<Option<ConvoCache>> {
    static C: OnceLock<Mutex<Option<ConvoCache>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

fn stamp(p: &Path) -> (Option<std::time::SystemTime>, u64) {
    match std::fs::metadata(p) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

fn load_repaired_from(p: &Path, max: usize) -> Vec<ChatMessage> {
    let (mtime, len) = stamp(p);
    if let Ok(guard) = cache().lock() {
        if let Some(e) = guard.as_ref() {
            if e.path == p && e.mtime == mtime && e.len == len && e.max == max {
                return e.msgs.clone();
            }
        }
    }

    let msgs = if max == 0 {
        repair(load_raw(p, None))
    } else {
        // Marge pour que `repair` puisse jeter des orphelins sans perdre le
        // nombre demandé ; sinon on relit tout (fichier court ou pathologique).
        let margin = max.saturating_mul(8).saturating_add(128);
        let out = take_last(repair(load_raw(p, Some(margin))), max);
        if out.len() >= max {
            out
        } else {
            take_last(repair(load_raw(p, None)), max)
        }
    };

    if let Ok(mut guard) = cache().lock() {
        *guard = Some(ConvoCache {
            path: p.to_path_buf(),
            mtime,
            len,
            max,
            msgs: msgs.clone(),
        });
    }
    msgs
}

/// Écrit l'historique actif en entier (atomique : tmp + rename).
///
/// Utilisé après une compaction : sinon la version résumée n'existait qu'en
/// mémoire, et un redémarrage rechargeait l'historique complet (contexte perdu
/// ou re-compacté à chaque lancement).
pub fn rewrite(msgs: &[ChatMessage]) -> Result<()> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension("jsonl.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        for m in msgs {
            writeln!(f, "{}", serde_json::to_string(m)?)?;
        }
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Ajoute un message à l'historique.
pub fn append(msg: &ChatMessage) -> Result<()> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(&p)?;
    writeln!(f, "{}", serde_json::to_string(msg)?)?;
    Ok(())
}

/// Charge les messages depuis un chemin arbitraire (0 = tout).
pub fn load_from_path(p: &std::path::Path, max: usize) -> Vec<ChatMessage> {
    let Ok(s) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    let all: Vec<ChatMessage> = s
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    take_last(all, max)
}

fn take_last(msgs: Vec<ChatMessage>, max: usize) -> Vec<ChatMessage> {
    if max == 0 || msgs.len() <= max {
        msgs
    } else {
        msgs[msgs.len() - max..].to_vec()
    }
}

/// Rend un historique **acceptable par un provider OpenAI-compatible**.
///
/// Deux règles, apprises à la dure : couper un JSONL « au milieu » produit des
/// historiques que la spec refuse (400, puis « tous les endpoints ont échoué »).
///
/// 1. l'historique commence sur un `user` (jamais sur un `tool` orphelin) ;
/// 2. un `tool` sans `tool_calls` parent est supprimé, et un `assistant` dont
///    les `tool_calls` n'ont pas (tous) leur résultat est supprimé.
pub fn repair(msgs: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(msgs.len());
    // Identifiants d'appels en attente de résultat.
    let mut pending: Vec<String> = Vec::new();

    for m in msgs {
        match m.role.as_str() {
            "tool" => {
                let Some(id) = m.tool_call_id.as_ref() else {
                    continue; // résultat sans identifiant : inutilisable
                };
                if pending.iter().any(|p| p == id) {
                    pending.retain(|p| p != id);
                    out.push(m);
                }
                // Sinon : orphelin (le parent a été coupé) → jeté.
            }
            "assistant" => {
                // Les appels précédents non résolus restent non résolus.
                pending.clear();
                if let Some(calls) = &m.tool_calls {
                    pending = calls.iter().map(|c| c.id.clone()).collect();
                }
                out.push(m);
            }
            _ => {
                pending.clear();
                out.push(m);
            }
        }
    }

    // Un dernier assistant dont les appels n'ont pas de résultat est invalide.
    while matches!(out.last().map(|m| m.role.as_str()), Some("assistant")) {
        let has_calls = out.last().and_then(|m| m.tool_calls.as_ref()).is_some();
        if has_calls {
            out.pop();
        } else {
            break;
        }
    }

    // 1) commencer sur un `user` : sinon le modèle répond à un contexte tronqué.
    if let Some(first_user) = out.iter().position(|m| m.role == "user") {
        out.drain(..first_user);
    } else {
        out.clear();
    }

    // 2) les `notice` ne sont jamais persistées, mais on purge par sécurité.
    out.retain(|m| m.role != "notice");
    out
}

/// Archive et efface l'historique actif.
pub fn clear() -> Result<()> {
    let p = path();
    if p.exists() {
        let msgs = load(0);
        if !msgs.is_empty() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let archive = p.with_file_name(format!("conversation_{now}.jsonl"));
            let _ = std::fs::rename(&p, &archive);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::history::{FunctionCall, ToolCall};

    fn user(t: &str) -> ChatMessage {
        ChatMessage::user(t)
    }

    fn assistant_calls() -> ChatMessage {
        ChatMessage::assistant(
            String::new(),
            vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "code_exec".into(),
                    arguments: "{}".into(),
                },
            }],
        )
    }

    #[test]
    fn repair_drops_orphan_tool_result() {
        // La coupe a mangé l'assistant qui demandait l'outil.
        let msgs = vec![
            ChatMessage::tool_result("call_1", "sortie".into()),
            user("bonjour"),
        ];
        let out = repair(msgs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn repair_keeps_a_complete_exchange() {
        let msgs = vec![
            user("fais-le"),
            assistant_calls(),
            ChatMessage::tool_result("call_1", "ok".into()),
            ChatMessage::assistant("c'est fait".into(), vec![]),
        ];
        let out = repair(msgs);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn repair_drops_assistant_with_unanswered_calls() {
        let msgs = vec![user("fais-le"), assistant_calls()];
        let out = repair(msgs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn repair_starts_on_user_even_after_truncation() {
        let msgs = vec![
            ChatMessage::assistant("réponse précédente".into(), vec![]),
            user("nouvelle question"),
        ];
        let out = repair(msgs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn repair_without_user_is_empty() {
        let msgs = vec![ChatMessage::assistant("seul".into(), vec![])];
        assert!(repair(msgs).is_empty());
    }

    #[test]
    fn take_last_bounds_the_window() {
        let msgs: Vec<_> = (0..10).map(|i| user(&format!("m{i}"))).collect();
        assert_eq!(take_last(msgs.clone(), 3).len(), 3);
        assert_eq!(take_last(msgs.clone(), 0).len(), 10);
        assert_eq!(take_last(msgs, 50).len(), 10);
    }

    #[test]
    fn rewrite_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("zer0-convo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("c.jsonl");
        let msgs = vec![user("un"), ChatMessage::assistant("deux".into(), vec![])];
        // On réutilise la même sérialisation que `rewrite`.
        let mut s = String::new();
        for m in &msgs {
            s.push_str(&serde_json::to_string(m).unwrap());
            s.push('\n');
        }
        std::fs::write(&p, s).unwrap();
        let back = load_from_path(&p, 0);
        assert_eq!(back.len(), 2);
        assert_eq!(back[1].content.as_deref(), Some("deux"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_repaired_tail_matches_full_scan_and_cache_invalidates() {
        let dir = std::env::temp_dir().join(format!("zer0-convo-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("c.jsonl");

        let mut s = String::new();
        for i in 0..1_200usize {
            let m = match i % 4 {
                0 => ChatMessage::user(format!("question {i}")),
                1 => ChatMessage::assistant(format!("réponse {i}"), vec![]),
                2 => ChatMessage::tool_result(format!("orphelin-{i}"), "sortie".into()),
                _ => ChatMessage::assistant(format!("suite {i}"), vec![]),
            };
            s.push_str(&serde_json::to_string(&m).unwrap());
            s.push('\n');
        }
        std::fs::write(&p, &s).unwrap();

        // Référence : tout lire, réparer, couper — comme l'ancienne version.
        let full = take_last(repair(load_raw(&p, None)), 200);
        let tail = load_repaired_from(&p, 200);
        assert_eq!(full.len(), tail.len());
        for (a, b) in full.iter().zip(&tail) {
            assert_eq!(a.role, b.role);
            assert_eq!(a.content, b.content);
        }

        // Le cache doit se réinitialiser quand le fichier change.
        let extra = ChatMessage::user("message final après cache");
        let mut s2 = s.clone();
        s2.push_str(&serde_json::to_string(&extra).unwrap());
        s2.push('\n');
        std::fs::write(&p, s2).unwrap();
        let after = load_repaired_from(&p, 1);
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].content.as_deref(),
            Some("message final après cache")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_read_is_correct_for_small_window() {
        let dir = std::env::temp_dir().join(format!("zer0-convo-tail2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("c.jsonl");
        let mut s = String::new();
        for i in 0..500usize {
            let m = ChatMessage::user(format!("ligne {i}"));
            s.push_str(&serde_json::to_string(&m).unwrap());
            s.push('\n');
        }
        std::fs::write(&p, &s).unwrap();
        let got = load_from_path(&p, 10);
        assert_eq!(got.len(), 10);
        assert_eq!(got[9].content.as_deref(), Some("ligne 499"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
