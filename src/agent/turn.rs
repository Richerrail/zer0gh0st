use tokio::sync::mpsc::UnboundedSender;

use crate::agent::history::ChatMessage;
use crate::event::UiEvent;
use crate::llm::llama::{ApiClient, ChatError, ChatOptions, ToolsMode};
use crate::route::{self, Endpoint};
use crate::tools::{self, ToolSpec};

pub(crate) const MAX_ITERATIONS: usize = 8;
/// Hard ceiling on tool calls within a single turn.
pub(crate) const MAX_TOOL_CALLS: usize = 24;

/// Endpoint retenu pour le tour, avec la réponse du premier appel.
///
/// (client, contenu, appels d'outils, raison d'arrêt, endpoint d'origine)
type ChosenEndpoint = (
    ApiClient,
    String,
    Vec<crate::agent::history::ToolCall>,
    Option<String>,
    Endpoint,
);

/// Budget d'itérations par tour, surchargeable à chaud via `/maxit`.
/// 0 = valeur par défaut (constante).
///
/// La surcharge est un `static` de processus : elle reste active pour TOUS les
/// tours de la session en cours, et retombe au défaut à la fermeture du
/// processus. Elle n'est jamais remise à zéro entre deux tours.
static MAX_ITERATIONS_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Nombre courant d'itérations max par tour.
pub fn max_iterations() -> usize {
    let v = MAX_ITERATIONS_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if v == 0 {
        MAX_ITERATIONS
    } else {
        v
    }
}

/// Définit le budget d'itérations (0 = réinitialise au défaut).
pub fn set_max_iterations(n: usize) {
    MAX_ITERATIONS_OVERRIDE.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Nombre courant d'appels d'outils max par tour.
///
/// `/maxit` pilote les deux budgets avec la même valeur : une itération peut
/// émettre plusieurs appels d'outils, donc plafonner les appels sous les
/// itérations rendrait la surcharge inopérante.
pub fn max_tool_calls() -> usize {
    let v = MAX_ITERATIONS_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if v == 0 {
        MAX_TOOL_CALLS
    } else {
        v
    }
}

/// Définit le budget d'itérations ET d'appels d'outils (0 = défaut).
pub fn set_max_tool_calls(n: usize) {
    MAX_ITERATIONS_OVERRIDE.store(n, std::sync::atomic::Ordering::Relaxed);
}
/// Reprises automatiques après une réponse tronquée (`finish_reason = length`).
const MAX_CONTINUATIONS: u32 = 4;

/// Run one user turn over an ordered endpoint chain.
///
/// The first model call fails over across endpoints (setup failures only),
/// with exponential backoff on HTTP 429. Once an endpoint answers, the rest
/// of the turn sticks to it.
/// Une erreur de *setup* justifie-t-elle de basculer vers l'endpoint suivant ?
///
/// Oui pour le réseau et les statuts qui peuvent dépendre du provider
/// (clé, crédit, accès, modèle, indisponibilité). Non pour une erreur
/// **déterministe** (400/422) — sauf si elle parle d'outils, auquel cas un autre
/// modèle peut les supporter.
fn should_failover(status: Option<u16>, err: &str) -> bool {
    match status {
        None => true,
        Some(400 | 422) => {
            let e = err.to_ascii_lowercase();
            e.contains("tool") || e.contains("function") || e.contains("not support")
        }
        Some(408 | 409 | 425 | 429) => true,
        Some(s) if (500..=599).contains(&s) => true,
        Some(_) => true,
    }
}

/// Message final quand aucun endpoint n'a répond, jamais vide.
fn failure_message(last_err: &str, skipped: &[String]) -> String {
    if !last_err.trim().is_empty() {
        return format!("tous les endpoints ont échoué — dernier : {last_err}");
    }
    if skipped.is_empty() {
        return "aucun endpoint n'a répondu (chaîne vide ?)".to_string();
    }
    format!(
        "aucun endpoint disponible : {} marqué(s) en échec récent (nouvel essai dans ≤ 120 s). \
         Vérifie que le serveur local tourne (`scripts/serve.sh`) ou change de provider.",
        skipped.join(", ")
    )
}

/// Copie des messages envoyée au provider : les blocs ```diff``` y sont
/// plafonnés à `diff::MODEL_MAX_LINES`.
///
/// La conversation garde le diff complet (l'utilisateur le lit, replié ou non) ;
/// le modèle, lui, n'a pas besoin de relire ce qu'il vient d'écrire.
/// Plafonne une sortie d'outil volumineuse : garde la tête + la queue et
/// résume le milieu. Réduit le contexte envoyé au modèle.
fn cap_output(s: &str) -> String {
    const MAX: usize = 4_000;
    if s.len() <= MAX {
        return s.to_string();
    }
    let head = MAX / 3;
    let tail = MAX / 3;
    let head_s: String = s.chars().take(head).collect();
    let tail_s: String = s
        .chars()
        .rev()
        .take(tail)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let hidden = s.len().saturating_sub(head + tail);
    format!("{head_s}\n… [{hidden} octets masqués] …\n{tail_s}")
}

fn wire_messages(
    messages: &[crate::agent::history::ChatMessage],
) -> Vec<crate::agent::history::ChatMessage> {
    fn cap(m: &crate::agent::history::ChatMessage) -> crate::agent::history::ChatMessage {
        let mut m = m.clone();
        if let Some(c) = &m.content {
            if c.contains("```diff") {
                m.content = Some(crate::diff::cap_diff_blocks(
                    c,
                    crate::diff::MODEL_MAX_LINES,
                ));
            }
        }
        m
    }

    // Le clonage + le cap des diffs sont indépendants message par message.
    // En dessous d'un seuil, le coût de création des threads dépasse le travail.
    const MIN_PARALLEL: usize = 256;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    if messages.len() < MIN_PARALLEL || workers <= 1 {
        return messages.iter().map(cap).collect();
    }

    let mut slots: Vec<Option<crate::agent::history::ChatMessage>> = vec![None; messages.len()];
    let per = messages.len().div_ceil(workers);
    std::thread::scope(|scope| {
        for (out, part) in slots.chunks_mut(per).zip(messages.chunks(per)) {
            scope.spawn(move || {
                for (slot, m) in out.iter_mut().zip(part) {
                    *slot = Some(cap(m));
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| m.expect("slot wire_messages rempli"))
        .collect()
}

/// Comme `wire_messages`, mais borne l'historique à la fenêtre de l'endpoint.
///
/// Le mode local tourne avec une fenêtre fixe (`ZER0_CTX`, 2048 par défaut).
/// La compaction est asynchrone (appel LLM) et peut ne pas avoir tourné : sans
/// ce garde-fou, le serveur renvoie `exceed_context_size_error` (400) et le
/// tour est perdu. Le garde-fou est ici, dans le chemin d'envoi, pour qu'aucun
/// appel ne puisse l'oublier.
fn wire_messages_for(
    messages: &[crate::agent::history::ChatMessage],
    ep: &Endpoint,
) -> Vec<crate::agent::history::ChatMessage> {
    let mut out = wire_messages(messages);
    if ep.provider_id == "local" {
        let window = crate::local::context_window();
        let budget = crate::agent::compact::budget_for(window);
        crate::agent::compact::fit_to_window(&mut out, budget);
    }
    out
}

pub async fn run_turn(
    endpoints: Vec<Endpoint>,
    system: String,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolSpec>,
    options: ChatOptions,
    ui: UnboundedSender<UiEvent>,
) {
    // B5 : le drapeau d'annulation n'est remis à zéro QUE pour un tour de haut
    // niveau (TUI / CLI / Telegram). Il était auparavant dans
    // `run_turn_budgeted`, donc chaque tour de sous-agent 0box l'effaçait :
    // un `/stop` posé pendant le tour N était annulé au démarrage du tour N+1.
    crate::cancel::clear();
    run_turn_budgeted(
        endpoints,
        system,
        messages,
        tools,
        options,
        ui,
        max_iterations(),
        max_tool_calls(),
    )
    .await
}

/// Comme `run_turn`, mais avec un budget d'endiguement explicite. Le débat 0box
/// (MAIN exécute un plan multi-étapes : vérifier + créer + marquer) a montré que
/// le budget par défaut (8 itérations) ne laisse même pas place aux `task_update`
/// après vérification des livrables — les tours 0box passent donc un budget élargi,
/// toujours borné (principe d'endiguement respecté : jamais illimité).
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_budgeted(
    endpoints: Vec<Endpoint>,
    system: String,
    mut messages: Vec<ChatMessage>,
    tools: Vec<ToolSpec>,
    options: ChatOptions,
    ui: UnboundedSender<UiEvent>,
    max_iterations: usize,
    max_tool_calls: usize,
) {
    if crate::cancel::is_cancelled() {
        let _ = ui.send(UiEvent::Info("⏹ génération interrompue".into()));
        let _ = ui.send(UiEvent::TurnComplete(messages));
        return;
    }
    if endpoints.is_empty() {
        let _ = ui.send(UiEvent::Error("aucun endpoint configuré".into()));
        return;
    }

    // Les modèles `:free` ont un quota de requêtes serré : un tour ne doit pas
    // consommer 8 appels. On plafonne à 4 itérations.
    let free_chain = endpoints.iter().any(|e| e.model.contains(":free"));
    let max_iterations = if free_chain {
        max_iterations.min(4)
    } else {
        max_iterations
    };

    // Budget partagé par tous les appels LLM de ce tour, sous-agents `0box`
    // compris. Le compteur n'est remis à zéro qu'au premier niveau.
    let _budget = crate::budget::TurnGuard::enter();

    // --- first call, with failover across the ordered chain ---
    let mut chosen: Option<ChosenEndpoint> = None;
    let mut last_err = String::new();
    // Endpoints sautés parce qu'ils sont marqués en échec récent : sans cette
    // liste, si TOUS sont sautés, le message final était vide.
    let mut skipped: Vec<String> = Vec::new();

    'endpoints: for ep in endpoints.iter() {
        if route::is_failed(&ep.label) {
            skipped.push(ep.label.clone());
            let _ = ui.send(UiEvent::Info(format!(
                "⏭ {} ignoré (échec récent)",
                ep.label
            )));
            continue;
        }

        let client = ep.client();

        let wire = wire_messages_for(&messages, ep);
        let response = tokio::select! {
            biased;
            _ = crate::cancel::cancelled() => {
                let _ = ui.send(UiEvent::TurnComplete(messages));
                return;
            }
            response = client.stream_chat(&system, &wire, &tools, &options, &ui) => response,
        };
        match response {
            Ok((content, calls, _)) if content.trim().is_empty() && calls.is_empty() => {
                // Model produced nothing usable (e.g. reasoning-only) → fail over.
                route::mark_failed(&ep.label);
                let _ = ui.send(UiEvent::Info(format!(
                    "⚠ {} a renvoyé une réponse vide → endpoint suivant",
                    ep.label
                )));
                last_err = format!("réponse vide de {}", ep.label);
                continue 'endpoints;
            }
            Ok((content, calls, finish)) => {
                route::clear_failed(&ep.label);
                let _ = ui.send(UiEvent::Active(ep.label.clone()));
                chosen = Some((client.clone(), content, calls, finish, ep.clone()));
                break 'endpoints;
            }
            Err(ChatError::Setup { err, status }) => {
                // Un 429 sur un modèle gratuit est un plafond de compte : la
                // chaîne de bascule est faite des mêmes modèles `:free`.
                if status == Some(429) && ep.model.contains(":free") {
                    route::mark_failed(&ep.label);
                    let _ = ui.send(UiEvent::Error(format!(
                        "limite atteinte sur {} ({err})\n\
                         Les modèles `:free` partagent le quota du compte : pas de bascule.",
                        ep.label
                    )));
                    return;
                }
                // Le backoff 429 est fait **une seule fois**, dans le client
                // (`llm::llama`, qui honore `Retry-After`). Ici, un 429 signifie
                // donc « essais épuisés » : on bascule d'endpoint au lieu
                // d'empiler un second backoff.
                route::mark_failed(&ep.label);
                let hint = match status {
                    Some(401) => " — clé API invalide ou absente",
                    Some(402) => " — crédit épuisé",
                    Some(403) => " — accès/modèle refusé par le provider",
                    Some(404) => " — modèle ou endpoint introuvable",
                    _ => "",
                };
                if !should_failover(status, &err.to_string()) {
                    // Erreur déterministe : elle se reproduira à l'identique sur
                    // tous les endpoints. Basculer ne ferait que consommer du
                    // quota et du temps.
                    let _ = ui.send(UiEvent::Error(format!(
                        "{} : erreur déterministe{hint} ({err}) — pas de bascule",
                        ep.label
                    )));
                    return;
                }
                let _ = ui.send(UiEvent::Info(format!(
                    "⚠ {} indisponible{hint} ({err}) → endpoint suivant",
                    ep.label
                )));
                last_err = format!("{err}");
                continue 'endpoints;
            }
            Err(ChatError::Quota { detail }) => {
                // Quota de compte : basculer vers un autre `:free` ne rend pas
                // de quota, et réessayer ne fait que retarder le message.
                route::mark_failed(&ep.label);
                let _ = ui.send(UiEvent::Error(format!(
                    "quota épuisé sur {} — {detail}\n\
                     Attends la réinitialisation, ajoute du crédit chez le provider, \
                     ou passe en local (`/provider use local`).",
                    ep.label
                )));
                return;
            }
            Err(ChatError::Mid(e)) => {
                let _ = ui.send(UiEvent::Error(format!(
                    "erreur en cours de flux ({}): {e}",
                    ep.label
                )));
                return;
            }
        }
    }

    let Some((client, mut content, mut calls, mut finish, chosen_ep)) = chosen else {
        let _ = ui.send(UiEvent::Error(failure_message(&last_err, &skipped)));
        return;
    };

    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut total_calls: usize = 0;
    let mut continuations: u32 = 0;
    // `true` tant qu'aucune réponse finale en texte n'a été produite. Si la
    // boucle s'arrête (budget, itérations, boucle détectée), on force une
    // dernière génération SANS outils : l'utilisateur ne doit jamais avoir à
    // appuyer sur F7 pour obtenir une synthèse.
    let mut need_final = true;
    let mut cancelled = false;
    let mut stop_reason: Option<String> = None;

    for _ in 0..max_iterations {
        let assistant = if options.tools_mode == ToolsMode::Prompt && !calls.is_empty() {
            // Sans API `tools`, on garde la trace de l'appel dans le texte.
            let mut text = content.clone();
            for c in &calls {
                text.push_str(&format!(
                    "\n<tool_call>{{\"name\":\"{}\",\"arguments\":{}}}</tool_call>",
                    c.function.name, c.function.arguments
                ));
            }
            ChatMessage::assistant(text, Vec::new())
        } else {
            ChatMessage::assistant(content.clone(), calls.clone())
        };
        messages.push(assistant.clone());

        if calls.is_empty() {
            // Réponse tronquée (limite de tokens) → on REPREND automatiquement
            // au lieu de laisser l'utilisateur appuyer sur F7.
            if finish.as_deref() == Some("length") && continuations < MAX_CONTINUATIONS {
                continuations += 1;
                messages.push(ChatMessage::user(
                    "Continue EXACTEMENT là où tu t'es arrêté, sans répéter ce qui précède.",
                ));
                let _ = ui.send(UiEvent::Info(format!(
                    "↪ réponse tronquée → reprise automatique ({continuations}/{MAX_CONTINUATIONS})"
                )));
                let wire = wire_messages_for(&messages, &chosen_ep);
                let response = tokio::select! {
                    biased;
                    _ = crate::cancel::cancelled() => {
                        let _ = ui.send(UiEvent::TurnComplete(messages));
                        return;
                    }
                    response = client.stream_chat(&system, &wire, &tools, &options, &ui) => response,
                };
                match response {
                    Ok((c, cs, f)) => {
                        content = c;
                        calls = cs;
                        finish = f;
                        continue;
                    }
                    Err(e) => {
                        let _ = ui.send(UiEvent::Error(format!("{e}")));
                        cancelled = true;
                        break;
                    }
                }
            }
            need_final = false;
            break;
        }

        for call in &calls {
            if crate::cancel::is_cancelled() {
                cancelled = true;
                break;
            }
            // Loop containment: repeated identical calls or a global budget.
            total_calls += 1;
            let fp = format!("{}|{}", call.function.name, call.function.arguments);
            let n = seen.entry(fp).or_insert(0);
            *n += 1;
            if *n >= 3 {
                let _ = ui.send(UiEvent::Info(format!(
                    "boucle détectée : `{}` appelé {} fois avec les mêmes arguments → arrêt",
                    call.function.name, *n
                )));
                stop_reason = Some("boucle détectée".into());
                break;
            }
            if total_calls > max_tool_calls {
                let _ = ui.send(UiEvent::Info(format!(
                    "budget d'appels d'outils dépassé ({max_tool_calls}) → arrêt"
                )));
                stop_reason = Some("budget d'outils".into());
                break;
            }

            let _ = ui.send(UiEvent::ToolCall {
                name: call.function.name.clone(),
                args: call.function.arguments.clone(),
            });

            // Invariant de confirmation (brief §3.2) : une action destructive
            // (Delete/Shell) doit être confirmée avant exécution. Sans UI
            // (headless), `confirm::request` retourne Cancel → on n'exécute
            // jamais en silence.
            let risk = crate::tui::risk::RiskLevel::classify(
                &call.function.name,
                &call.function.arguments,
            );
            let result = if risk.is_destructive() {
                // Le modal est envoyé par `confirm::request` uniquement s'il y a
                // réellement une attente. En mode /yolo, `request` confirme
                // immédiatement : aucun modal ne doit s'ouvrir et bloquer la
                // barre de chat.
                match crate::confirm::request(
                    &call.function.name,
                    &call.function.arguments,
                    risk,
                    None,
                    None,
                )
                .await
                {
                    crate::confirm::Decision::Confirm => {
                        tools::execute_boxed(&call.function.name, &call.function.arguments).await
                    }
                    crate::confirm::Decision::DryRun => format!(
                        "[dry-run] action destructive non exécutée : {} {}",
                        call.function.name, call.function.arguments
                    ),
                    crate::confirm::Decision::Cancel => format!(
                        "[annulé] action destructive refusée par l'utilisateur : {} {}",
                        call.function.name, call.function.arguments
                    ),
                }
            } else {
                // `execute_boxed` (effacement de type) : casse le cycle de types
                // async (l'outil `0box` → débat → sous-agent → outils → …).
                tools::execute_boxed(&call.function.name, &call.function.arguments).await
            };
            let _ = ui.send(UiEvent::ToolResult(result.clone()));
            // Résume les sorties volumineuses avant de les stocker dans le
            // contexte (le modèle n'a pas besoin de 50 Ko de logs).
            let stored = cap_output(&result);
            let tool_msg = if options.tools_mode == ToolsMode::Prompt {
                // Pas de rôle `tool` sans `tool_calls` : on répond en `user`.
                ChatMessage::user(format!(
                    "Résultat de l'outil `{}` :\n{}",
                    call.function.name, stored
                ))
            } else {
                ChatMessage::tool_result(call.id.clone(), stored)
            };
            messages.push(tool_msg);
            // Ne jamais relancer le modèle ou un autre outil après un arrêt,
            // y compris quand le dernier outil vient juste de se terminer.
            if crate::cancel::is_cancelled() {
                cancelled = true;
                break;
            }
        }

        // Budget/boucle/annulation : on ne relance pas le modèle avec des
        // outils, on passe à la réponse finale.
        if cancelled || stop_reason.is_some() {
            break;
        }

        // Subsequent calls stay on the chosen endpoint, but remain interruptible.
        let wire = wire_messages_for(&messages, &chosen_ep);
        let response = tokio::select! {
            biased;
            _ = crate::cancel::cancelled() => {
                let _ = ui.send(UiEvent::TurnComplete(messages));
                return;
            }
            response = client.stream_chat(&system, &wire, &tools, &options, &ui) => response,
        };
        match response {
            Ok((c, cs, f)) => {
                content = c;
                calls = cs;
                finish = f;
            }
            Err(e) => {
                let _ = ui.send(UiEvent::Error(format!("{e}")));
                cancelled = true;
                break;
            }
        }
    }

    // Réponse finale forcée : sans elle, un tour qui a consommé son budget
    // d'outils se terminerait sur un outil, sans synthèse (l'utilisateur
    // devait taper F7 à répétition).
    if need_final && !cancelled {
        let why = stop_reason.unwrap_or_else(|| "limite d'itérations".into());
        let _ = ui.send(UiEvent::Info(format!(
            "⏳ {why} atteinte → réponse finale sans outils"
        )));
        messages.push(ChatMessage::user(
            "Tu as atteint la limite d'outils pour ce tour. Réponds MAINTENANT en texte, \
             sans appeler d'outil : résume ce qui a été fait, ce qui reste, et l'état exact.",
        ));
        let wire = wire_messages_for(&messages, &chosen_ep);
        let response = tokio::select! {
            biased;
            _ = crate::cancel::cancelled() => {
                let _ = ui.send(UiEvent::TurnComplete(messages));
                return;
            }
            response = client.stream_chat(&system, &wire, &[], &options, &ui) => response,
        };
        match response {
            Ok((c, _cs, _f)) => {
                if !c.trim().is_empty() {
                    messages.push(ChatMessage::assistant(c, Vec::new()));
                }
            }
            Err(e) => {
                let _ = ui.send(UiEvent::Error(format!("réponse finale impossible : {e}")));
            }
        }
    }

    let _ = ui.send(UiEvent::TurnComplete(messages));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_iterations_override_is_used_and_resettable() {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        set_max_iterations(0);
        assert_eq!(max_iterations(), MAX_ITERATIONS);
        set_max_iterations(17);
        assert_eq!(max_iterations(), 17);
        set_max_iterations(0);
        assert_eq!(max_iterations(), MAX_ITERATIONS);
    }

    #[test]
    fn cap_output_truncates_large_outputs() {
        let big = "x".repeat(10_000);
        let capped = cap_output(&big);
        assert!(capped.len() < big.len());
        assert!(capped.contains("masqués"));
        // Petit output inchangé.
        assert_eq!(cap_output("ok"), "ok");
    }

    #[test]
    fn wire_copy_caps_diffs_but_the_conversation_keeps_them() {
        // 20 lignes de diff dans le message d'outil.
        let mut body =
            String::from("Fichier écrit: /tmp/x.rs (+20 / -0)\n```diff\n@@ -0,0 +1,20 @@\n");
        for i in 1..=20 {
            body.push_str(&format!("+ ligne {i}\n"));
        }
        body.push_str("```");
        let msgs = vec![crate::agent::history::ChatMessage::tool_result(
            "id1",
            body.clone(),
        )];

        let wire = wire_messages(&msgs);
        let sent = wire[0].content.as_deref().unwrap();
        // Lignes de contenu du bloc : l'en-tête `@@` compte, pas les fences ni la
        // ligne « … omises ».
        let kept = sent
            .lines()
            .filter(|l| l.starts_with("@@") || l.starts_with("+ "))
            .count();
        assert_eq!(
            kept,
            crate::diff::MODEL_MAX_LINES,
            "plafond modèle non appliqué : {sent}"
        );
        assert!(sent.contains("ligne(s) de diff omises"), "{sent}");
        assert!(
            !sent.contains("+ ligne 12"),
            "ligne au-delà du plafond envoyée : {sent}"
        );

        // La conversation d'origine n'est pas touchée : 20 lignes visibles.
        let shown = msgs[0].content.as_deref().unwrap();
        assert_eq!(shown.lines().filter(|l| l.starts_with("+ ")).count(), 20);
        assert_eq!(shown, body);
    }

    #[test]
    fn wire_copy_leaves_plain_tool_output_alone() {
        let msgs = vec![crate::agent::history::ChatMessage::tool_result(
            "id2",
            "Code exécuté (exit 0)\na\nb\nc".to_string(),
        )];
        let wire = wire_messages(&msgs);
        assert_eq!(wire[0].content, msgs[0].content);
    }

    use super::{failure_message, should_failover};

    #[test]
    fn failure_message_is_never_empty() {
        let msg = failure_message("", &["local/qwen".to_string()]);
        assert!(msg.contains("local/qwen"));
        assert!(msg.contains("aucun endpoint"));
        assert!(!failure_message("", &[]).trim().is_empty());
        let with_err = failure_message("connexion refusée", &[]);
        assert!(with_err.contains("connexion refusée"));
    }

    #[test]
    fn failover_is_selective() {
        // réseau : on bascule
        assert!(should_failover(None, "connexion refusée"));
        // dépend du provider : on bascule
        for s in [401u16, 402, 403, 404, 408, 409, 429, 500, 502, 503] {
            assert!(should_failover(Some(s), "n'importe quoi"), "statut {s}");
        }
        // déterministe : on ne bascule pas
        assert!(!should_failover(Some(400), "invalid request: bad json"));
        assert!(!should_failover(Some(422), "unprocessable entity"));
        // … sauf si un autre modèle peut supporter les outils
        assert!(should_failover(Some(400), "model does not support tools"));
        assert!(should_failover(Some(400), "function calling unsupported"));
    }

    #[test]
    fn wire_messages_parallel_preserves_order_and_caps() {
        use crate::agent::history::ChatMessage;

        fn seq(msgs: &[ChatMessage]) -> Vec<ChatMessage> {
            msgs.iter()
                .map(|m| {
                    let mut m = m.clone();
                    if let Some(c) = &m.content {
                        if c.contains("```diff") {
                            m.content = Some(crate::diff::cap_diff_blocks(
                                c,
                                crate::diff::MODEL_MAX_LINES,
                            ));
                        }
                    }
                    m
                })
                .collect()
        }

        // >= MIN_PARALLEL pour emprunter le chemin parallèle.
        let n = 300usize;
        let diff = format!(
            "```diff\n{}```\n",
            (0..200)
                .map(|i| format!("+ ligne {i}\n"))
                .collect::<String>()
        );
        let plain = "texte simple ".repeat(50);
        let mut msgs = Vec::with_capacity(n);
        for i in 0..n {
            let body = if i % 3 == 1 {
                diff.clone()
            } else {
                plain.clone()
            };
            if i % 2 == 0 {
                msgs.push(ChatMessage::user(body));
            } else {
                msgs.push(ChatMessage::assistant(body, vec![]));
            }
        }

        let expected = seq(&msgs);
        let got = wire_messages(&msgs);
        assert_eq!(expected.len(), got.len());
        for (x, y) in expected.iter().zip(&got) {
            assert_eq!(x.role, y.role);
            assert_eq!(x.content, y.content);
        }
    }
}
