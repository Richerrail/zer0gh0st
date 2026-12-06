use crate::agent::history::ChatMessage;
use crate::llm::llama::{ChatError, ChatOptions};
use crate::route::Endpoint;
use sha2::{Digest, Sha256};

/// Source stable et unique par ancien message indexé dans la base.
///
/// `history:<sha256(role + contenu)>` : deux compactions successives du même
/// message remplacent ses chunks au lieu de les dupliquer.
fn history_source(role: &str, content: &str) -> String {
    let mut h = Sha256::new();
    h.update(role.as_bytes());
    h.update(b"\0");
    h.update(content.as_bytes());
    format!("history:{:x}", h.finalize())
}

/// Rough token estimate (chars / 4).
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let chars: usize = messages
        .iter()
        .filter_map(|m| m.content.as_ref())
        .map(|c| c.chars().count())
        .sum();
    chars / 4
}

/// Seuil de compaction pour une fenêtre de contexte donnée.
///
/// 60 % de la fenêtre **réelle** du modèle, plafonné à 4 000 tokens.
/// Avant, ce calcul était dupliqué (TUI ×2) et `telegram.rs` utilisait 4 000
/// en dur : sur un modèle 200 k il compactait 50× trop tôt, sur un 8 k trop
/// tard. Une seule définition, un seul comportement.
///
/// Le plancher de 4 000 a été retiré : sur un modèle local à `n_ctx = 2048`
/// il imposait un seuil **supérieur à la fenêtre**, donc la compaction ne se
/// déclenchait jamais et le serveur renvoyait `exceed_context_size_error`.
/// Le seuil suit maintenant la fenêtre vers le bas (2048 -> 1 228).
pub fn budget_for(context_window: u64) -> usize {
    let sixty = (context_window as f64 * 0.6) as usize;
    if context_window == 0 {
        return 4_000;
    }
    sixty.min(4_000)
}

/// Garde-fou dur : coupe les messages les plus anciens jusqu'à tenir dans
/// `max_tokens`. La compaction est asynchrone (appel LLM) et ne protège pas
/// d'un dépassement immédiat ; ceci s'exécute juste avant l'envoi.
///
/// Le message système (index 0) est toujours conservé. On retire par blocs
/// du plus ancien au plus récent, en gardant au moins le dernier message.
pub fn fit_to_window(messages: &mut Vec<ChatMessage>, max_tokens: usize) {
    if max_tokens == 0 || messages.len() <= 2 {
        return;
    }
    let mut dropped = 0usize;
    while estimate_tokens(messages) > max_tokens && messages.len() > 2 {
        // Conserve l'index 0 (système) : on retire l'index 1.
        messages.remove(1);
        dropped += 1;
    }
    if dropped > 0 {
        // Trace discrète : le modèle sait que l'historique a été tronqué.
        // `notice` est réservé à l'affichage ; on utilise un vrai message
        // système pour que le modèle en tienne compte.
        let note = ChatMessage::system(format!(
            "[{dropped} message(s) ancien(s) retiré(s) pour tenir dans la fenêtre]"
        ));
        messages.insert(1, note);
    }
}

/// Why a compaction did or did not happen.
#[derive(Debug, Clone)]
pub enum CompactOutcome {
    Compacted,
    /// Not enough messages to bother.
    Skipped,
    /// No utility endpoint available.
    NoModel,
    Failed(String),
}

impl CompactOutcome {
    /// Human-readable message for the UI.
    pub fn message(&self) -> String {
        match self {
            CompactOutcome::Compacted => "Historique compacté.".to_string(),
            CompactOutcome::Skipped => "Rien à compacter (conversation trop courte).".to_string(),
            CompactOutcome::NoModel => {
                "Aucun modèle pour le rôle `utility` (essaie `/role auto`).".to_string()
            }
            CompactOutcome::Failed(e) => format!("Compaction échouée: {e}"),
        }
    }
}

/// Summarize the older part of the conversation, keeping `keep_recent` messages.
///
/// Tries each endpoint of the utility chain in order (failover).
pub async fn compact_now(
    utility: Vec<Endpoint>,
    system: &str,
    messages: Vec<ChatMessage>,
    keep_recent: usize,
) -> (Vec<ChatMessage>, CompactOutcome) {
    if messages.len() <= keep_recent + 1 {
        return (messages, CompactOutcome::Skipped);
    }
    if utility.is_empty() {
        return (messages, CompactOutcome::NoModel);
    }

    let split = messages.len() - keep_recent;
    let recent: Vec<ChatMessage> = messages[split..].to_vec();

    let mut transcript = String::new();
    for m in &messages[..split] {
        let role = match m.role.as_str() {
            "user" => "Utilisateur",
            "assistant" => "Zer0",
            "tool" => "Outil",
            _ => "Système",
        };
        if let Some(c) = &m.content {
            transcript.push_str(&format!("{role}: {c}\n"));
        }
    }

    let prompt = format!(
        "Résume la conversation suivante de façon factuelle et compacte (max 200 mots). \
         Conserve les décisions, chemins de fichiers, préférences et faits importants. \
         Ne donne pas d'instructions, ne commente pas.\n\n{transcript}"
    );
    let req = vec![ChatMessage::user(prompt)];
    let options = ChatOptions {
        max_tokens: 512,
        thinking: false,
        temperature: 0.3,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };

    // Quiet channel: compaction tokens never reach the chat.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut last_err = String::new();

    for ep in utility.iter() {
        match ep
            .client()
            .stream_chat(system, &req, &[], &options, &tx)
            .await
        {
            Ok((summary, _, _)) if !summary.trim().is_empty() => {
                let summary = summary.trim().to_string();
                // RAG : indexe les anciens tours dans knowledge.db (best-effort,
                // sans embeddings) pour les ré-injecter par pertinence aux tours
                // suivants — le contexte ne grossit plus, on retrouve l'utile.
                let mut items = Vec::new();
                for m in &messages[..split] {
                    if let Some(c) = &m.content {
                        if c.trim().is_empty() {
                            continue;
                        }
                        items.push((history_source(&m.role, c), m.role.clone(), c.clone()));
                    }
                }
                if !items.is_empty() {
                    let _ = crate::knowledge::add_many(items, true).await;
                }
                let mut out = Vec::with_capacity(recent.len() + 1);
                out.push(ChatMessage::assistant(
                    format!("[Résumé des échanges précédents]\n{summary}"),
                    Vec::new(),
                ));
                out.extend(recent);
                return (out, CompactOutcome::Compacted);
            }
            Ok(_) => {
                last_err = format!("réponse vide de {}", ep.label);
            }
            Err(ChatError::Setup { err, .. }) => {
                last_err = format!("{}: {err}", ep.label);
            }
            Err(ChatError::Mid(e)) => {
                last_err = format!("{}: {e}", ep.label);
            }
            // Quota de compte : passer au modèle suivant ne changerait rien.
            Err(ChatError::Quota { detail }) => {
                last_err = format!("{}: quota épuisé — {detail}", ep.label);
                break;
            }
        }
    }

    (messages, CompactOutcome::Failed(last_err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_sources_are_stable_and_unique() {
        assert_eq!(
            history_source("user", "même message"),
            history_source("user", "même message")
        );
        assert_ne!(
            history_source("user", "même message"),
            history_source("assistant", "même message")
        );
        assert_ne!(
            history_source("user", "même message"),
            history_source("user", "autre message")
        );
    }

    /// B6 : seuil unique = 60 % de la fenêtre, plafonné à 4 000.
    #[test]
    fn budget_for_follows_the_window() {
        // Fenêtre inconnue (0) : défaut 4 000.
        assert_eq!(budget_for(0), 4_000);
        // Petite fenêtre : le seuil suit la fenêtre vers le bas.
        // 2048 (défaut local) -> 1 228, sous la fenêtre.
        assert_eq!(budget_for(2_048), 1_228);
        assert_eq!(budget_for(4_000), 2_400);
        assert_eq!(budget_for(6_000), 3_600);
        // 8 k -> 4 800, plafonné à 4 000.
        assert_eq!(budget_for(8_000), 4_000);
        assert_eq!(budget_for(128_000), 4_000);
        assert_eq!(budget_for(200_000), 4_000);
        assert_eq!(budget_for(1_000_000), 4_000);
    }

    /// Le seuil ne doit jamais dépasser la fenêtre du modèle.
    #[test]
    fn budget_never_exceeds_the_window() {
        for w in [512u64, 1_024, 2_048, 4_096, 8_192, 32_768] {
            assert!(
                budget_for(w) < w as usize,
                "seuil {} >= fenêtre {w}",
                budget_for(w)
            );
        }
    }

    /// Le garde-fou dur coupe l'historique et garde le message système.
    #[test]
    fn fit_to_window_drops_oldest_and_keeps_system() {
        let mut msgs = vec![ChatMessage::system("sys")];
        for i in 0..50 {
            msgs.push(ChatMessage::user(format!(
                "message {i} {}",
                "x".repeat(400)
            )));
        }
        let before = estimate_tokens(&msgs);
        assert!(before > 1_000);
        fit_to_window(&mut msgs, 1_000);
        assert!(estimate_tokens(&msgs) <= 1_000, "toujours trop gros");
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert!(msgs.len() < 51);
    }

    /// Rien à faire si l'historique tient déjà.
    #[test]
    fn fit_to_window_is_a_noop_when_it_fits() {
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("court")];
        let before = msgs.len();
        fit_to_window(&mut msgs, 10_000);
        assert_eq!(msgs.len(), before);
    }

    /// B6 : le seuil doit croître avec la fenêtre, jamais régresser.
    #[test]
    fn budget_for_is_monotonic() {
        let windows = [
            1_000u64, 2_048, 4_000, 8_000, 32_000, 128_000, 200_000, 1_000_000,
        ];
        let budgets: Vec<usize> = windows.iter().map(|w| budget_for(*w)).collect();
        for pair in budgets.windows(2) {
            assert!(pair[1] >= pair[0], "seuil non monotone : {budgets:?}");
        }
    }
}
