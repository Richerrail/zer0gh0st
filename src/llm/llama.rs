use anyhow::{anyhow, Result};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::header::RETRY_AFTER;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::history::{ChatMessage, FunctionCall, ToolCall};
use crate::event::UiEvent;
use crate::http_client::HTTP_CLIENT;
use crate::tools::ToolSpec;

/// Hard cap on a single streamed response (guards against runaway/looping models).
const MAX_STREAM_CHARS: usize = 1_000_000;
/// Abort a stream that sends nothing for this long.
/// Silences tolérés entre deux tokens. Un modèle local sur 2 cœurs peut
/// dépasser 2 min de préfill : 240 s par défaut, réglable par
/// `ZER0_STREAM_IDLE_SECS` (secondes, > 0).
fn stream_idle_timeout() -> Duration {
    parse_idle_secs(std::env::var("ZER0_STREAM_IDLE_SECS").ok().as_deref())
}

/// Refuse de démarrer une génération locale si le CPU est déjà en surchauffe.
fn thermal_gate(options: &ChatOptions) -> Result<(), ChatError> {
    if !options.local {
        return Ok(());
    }
    match crate::thermal::check() {
        crate::thermal::Guard::Kill(t) => {
            let _ = crate::local::stop_if_owned();
            Err(ChatError::Setup {
                err: anyhow!(
                    "🌡 {t:.0} °C — surchauffe : serveur local arrêté (seuil ZER0_TEMP_KILL)"
                ),
                status: None,
            })
        }
        crate::thermal::Guard::Stop(t) => Err(ChatError::Setup {
            err: anyhow!(
                "🌡 {t:.0} °C — génération refusée pour protéger la machine \
                 (seuil ZER0_TEMP_STOP)"
            ),
            status: None,
        }),
        _ => Ok(()),
    }
}

/// Délai **total** d'une requête non-streamée : un modèle local lent peut
/// dépasser les 180 s du client partagé (préfill à ~4 tok/s). Réglable par
/// `ZER0_HTTP_TIMEOUT_SECS` (défaut 600 s).
fn request_timeout(options: &ChatOptions) -> Duration {
    if options.stream {
        // En flux, le silence entre tokens est déjà surveillé : pas de plafond
        // total, sinon une génération longue mais active serait coupée.
        Duration::from_secs(24 * 3600)
    } else {
        parse_total_secs(std::env::var("ZER0_HTTP_TIMEOUT_SECS").ok().as_deref())
    }
}

fn parse_total_secs(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(600))
}

/// Analyse `ZER0_STREAM_IDLE_SECS` (séparé pour être testable sans env).
fn parse_idle_secs(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(240))
}

/// Plafond de sortie pour les modèles `:free` : les providers comptent souvent
/// la sortie **réservée** contre le quota, et un `max_tokens` élevé rapproche
/// le 429 sans rien apporter sur une réponse normale.
const FREE_MAX_TOKENS: u32 = 2048;

/// `max_tokens` effectif (pur, testable).
fn effective_max_tokens(model: &str, requested: u32) -> u32 {
    if model.to_ascii_lowercase().contains(":free") {
        requested.min(FREE_MAX_TOKENS)
    } else {
        requested
    }
}

/// Comment les outils sont exposés au modèle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ToolsMode {
    /// API OpenAI `tools` + `tool_choice` (cloud, llama.cpp récent).
    #[default]
    Native,
    /// Protocole texte `<tool_call>{…}</tool_call>` : nécessaire quand le
    /// serveur local ne sait pas (ou plus) construire la grammaire des outils.
    Prompt,
}

/// Per-request generation options.
#[derive(Clone, Debug)]
pub struct ChatOptions {
    pub max_tokens: u32,
    pub thinking: bool,
    pub temperature: f32,
    pub tools_mode: ToolsMode,
    /// `false` = réponse complète en un bloc (`stream: false`). Utile quand un
    /// serveur local laisse de longs silences pendant le préfill.
    pub stream: bool,
    /// Provider local : active le garde-fou thermique pendant la génération.
    pub local: bool,
}

impl Default for ChatOptions {
    fn default() -> Self {
        Self {
            max_tokens: 2048,
            thinking: false,
            temperature: 0.3,
            tools_mode: ToolsMode::Native,
            stream: true,
            local: false,
        }
    }
}

/// Distinguishes failures that are safe to fail over from mid-stream failures.
#[derive(Debug)]
pub enum ChatError {
    /// Failed before any token was emitted (connect / status / request build).
    Setup {
        err: anyhow::Error,
        status: Option<u16>,
    },
    /// Failed after streaming started; tokens may already be visible.
    Mid(anyhow::Error),
    /// Quota définitif (journalier / crédits) : réessayer ou basculer vers un
    /// autre modèle `:free` du même compte ne sert à rien.
    Quota { detail: String },
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatError::Setup { err, .. } | ChatError::Mid(err) => write!(f, "{err:#}"),
            ChatError::Quota { detail } => write!(f, "quota épuisé : {detail}"),
        }
    }
}

impl std::error::Error for ChatError {}

/// Minimal OpenAI-compatible client for `llama-server`.
#[derive(Clone)]
pub struct ApiClient {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    http: reqwest::Client,
}

impl ApiClient {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
            api_key,
            http: HTTP_CLIENT.clone(),
        }
    }

    /// Stream a chat completion. Emits tokens through `ui` and returns the full
    /// assistant text plus any requested tool calls.
    pub async fn stream_chat(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        options: &ChatOptions,
        ui: &UnboundedSender<UiEvent>,
    ) -> Result<(String, Vec<ToolCall>, Option<String>), ChatError> {
        let mut msgs: Vec<serde_json::Value> = Vec::with_capacity(messages.len() + 1);
        msgs.push(json!({ "role": "system", "content": system }));
        for m in messages {
            // Defensive: never forward UI-only roles to the server.
            if !matches!(m.role.as_str(), "user" | "assistant" | "tool" | "system") {
                continue;
            }
            msgs.push(m.to_wire_json());
        }

        // Cache d'input (prompt caching) : marque le prompt système comme bloc
        // « ephemeral » pour Anthropic / OpenRouter. Le préfixe système (stable)
        // est alors mis en cache côté provider → `cached_tokens` renvoyé dans
        // l'usage (affiché + loggé). Sans effet sur les autres providers.
        let cache_enabled =
            self.base_url.contains("openrouter") || self.base_url.contains("anthropic");
        if cache_enabled {
            if let Some(sys) = msgs.first_mut() {
                sys["content"] = json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": { "type": "ephemeral" }
                }]);
            }
            // Cache incrémental : marque aussi le DERNIER message → le provider
            // met en cache système + historique jusqu'à ce point. Au tour suivant,
            // ce préfixe est réutilisé (cached_tokens ↑). 2 points de cache (<= 4).
            if msgs.len() > 1 {
                if let Some(last) = msgs.last_mut() {
                    mark_cache_control(last);
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "messages": msgs,
            "stream": options.stream,
            "temperature": options.temperature,
            "max_tokens": effective_max_tokens(&self.model, options.max_tokens),
        });
        // `chat_template_kwargs` est un paramètre llama.cpp/vLLM : l'endpoint OpenAI-compat
        // de Google le REJETTE (400 « Unknown name "chat_template_kwargs" ») — bug constaté
        // en débat 0box (rôle reasoning via gemma). On ne l'envoie pas à Google.
        // (base_url peut être l'URL directe OU celle de la passerelle `/google/v1` — d'où
        // le simple « google » qui couvre les deux.)
        if !self.base_url.contains("google") {
            body["chat_template_kwargs"] = json!({ "enable_thinking": options.thinking });
        }
        // OpenRouter's unified reasoning control (Qwen uses chat_template_kwargs).
        // « openrouter » couvre l'URL directe (openrouter.ai) et la passerelle (/openrouter/v1).
        if self.base_url.contains("openrouter") {
            body["reasoning"] = json!({ "enabled": options.thinking });
            // Demande l'usage réel (tokens + cache + coût) dans le flux.
            if options.stream {
                body["stream_options"] = json!({ "include_usage": true });
            }
        }

        if options.tools_mode == ToolsMode::Native && !tools.is_empty() {
            let specs: Vec<serde_json::Value> = tools.iter().map(ToolSpec::to_openai).collect();
            body["tools"] = json!(specs);
            body["tool_choice"] = json!("auto");
        }

        // Refus immédiat si la machine est déjà trop chaude (local seulement).
        thermal_gate(options)?;

        let url = format!("{}/chat/completions", self.base_url);
        // Étiquette d'usage (suivi 200/429, voir `quota`) — identique aux labels de `route`.
        let quota_label = crate::quota::label_for(&self.base_url, &self.model);

        // Build request with proper headers
        let req_builder = || {
            let mut req = self
                .http
                .post(&url)
                .json(&body)
                .timeout(request_timeout(options));
            if self.base_url.contains("openrouter") {
                req = attribution(req);
            }
            if let Some(k) = &self.api_key {
                req = req.bearer_auth(k);
            }
            req
        };

        // Retry loop for 429 (rate limit) with exponential backoff + Retry-After header
        let mut retries = 3;
        let resp = loop {
            if !crate::budget::try_consume() {
                return Err(ChatError::Setup {
                    err: anyhow!(
                        "budget d'appels LLM épuisé ({}) pour ce tour — réduis le périmètre \
                         (sous-agents 0box) ou augmente ZER0_MAX_LLM_CALLS",
                        crate::budget::max_calls()
                    ),
                    status: None,
                });
            }
            let req = req_builder();
            let resp = req.send().await.map_err(|e| ChatError::Setup {
                err: e.into(),
                status: None,
            })?;

            if resp.status() == 429 {
                // Retry-After doit être lu avant `text()` (qui consomme la réponse).
                let wait = resp
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(2u64.pow(3 - retries));
                let text = resp.text().await.unwrap_or_default();
                crate::quota::record_rate_limited(&quota_label, &text);
                if let Some(detail) = definitive_quota(&text) {
                    // Inutile de réessayer : attendre la réinitialisation ou
                    // changer de modèle gratuit ne rendra pas de quota.
                    return Err(ChatError::Quota { detail });
                }
                if retries == 0 {
                    return Err(ChatError::Setup {
                        err: anyhow!("429: {}", text.chars().take(200).collect::<String>()),
                        status: Some(429),
                    });
                }
                let _ = ui.send(UiEvent::Info(format!(
                    "⏳ Rate limited (429), retrying in {}s...",
                    wait
                )));
                tokio::time::sleep(Duration::from_secs(wait)).await;
                retries -= 1;
                continue;
            }

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let mut msg = format!("{status}: {}", text.chars().take(200).collect::<String>());
                if matches!(status.as_u16(), 401 | 403) {
                    msg.push_str(&format!(
                        "\n— clé absente ou refusée. Vérifie `zer0 provider list`, que le coffre \
                         est déverrouillé, et la config : {}",
                        crate::config::global_path().display()
                    ));
                }
                return Err(ChatError::Setup {
                    err: anyhow!(msg),
                    status: Some(status.as_u16()),
                });
            }
            crate::quota::record_success(&quota_label);
            break resp;
        };

        if !options.stream {
            let raw = resp.text().await.map_err(|e| ChatError::Mid(e.into()))?;
            return parse_completion(&raw, options, ui);
        }

        let mut stream = resp.bytes_stream().eventsource();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut partial: Vec<PartialCall> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut emitted: usize = 0;
        let mut last_thermal = std::time::Instant::now();
        let mut warned_thermal = false;
        // Un flux n'est valide que s'il annonce sa fin (`[DONE]` ou `finish_reason`).
        // Sinon on a peut-être perdu la fin d'un `tool_call` (JSON tronqué) :
        // c'était jusqu'ici retourné comme un succès, en silence.
        let mut terminal = false;

        loop {
            let idle = stream_idle_timeout();
            let ev = match tokio::time::timeout(idle, stream.next()).await {
                Ok(Some(ev)) => ev.map_err(|e| ChatError::Mid(e.into()))?,
                Ok(None) => break,
                Err(_) => {
                    return Err(ChatError::Mid(anyhow!(
                        "flux inactif pendant {} s : connexion coupée en cours de réponse",
                        idle.as_secs()
                    )));
                }
            };
            let data = ev.data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                terminal = true;
                break;
            }
            let chunk: StreamChunk = match serde_json::from_str(data) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // Usage réel (OpenRouter) : tokens + cache + coût → TUI.
            if let Some(u) = &chunk.usage {
                let cached = u
                    .prompt_tokens_details
                    .as_ref()
                    .map(|d| d.cached_tokens)
                    .unwrap_or(0);
                let _ = ui.send(UiEvent::Usage {
                    input: u.prompt_tokens,
                    output: u.completion_tokens,
                    cached,
                    cost: u.cost.unwrap_or(0.0),
                });
            }
            for choice in chunk.choices {
                if choice.finish_reason.is_some() {
                    terminal = true;
                    finish_reason = choice.finish_reason.clone();
                }
                if let Some(text) = choice.delta.content {
                    if !text.is_empty() {
                        emitted += text.len();
                        content.push_str(&text);
                        let _ = ui.send(UiEvent::Token(text));
                    }
                }
                if let Some(reason) = choice.delta.reasoning_content {
                    if !reason.is_empty() {
                        emitted += reason.len();
                        reasoning.push_str(&reason);
                        let _ = ui.send(UiEvent::Reasoning(reason));
                    }
                }
                if let Some(calls) = choice.delta.tool_calls {
                    for tc in calls {
                        merge_call(&mut partial, tc);
                    }
                }
            }
            // Surveillance thermique toutes les 2 s : on coupe AVANT la
            // surchauffe, au lieu de laisser le noyau redémarrer la machine.
            if options.local && last_thermal.elapsed() >= Duration::from_secs(2) {
                last_thermal = std::time::Instant::now();
                match crate::thermal::check() {
                    crate::thermal::Guard::Kill(t) => {
                        let _ = crate::local::stop_if_owned();
                        return Err(ChatError::Mid(anyhow!(
                            "🌡 {t:.0} °C — surchauffe : génération coupée et serveur local arrêté \
                             (seuil ZER0_TEMP_KILL)"
                        )));
                    }
                    crate::thermal::Guard::Stop(t) => {
                        return Err(ChatError::Mid(anyhow!(
                            "🌡 {t:.0} °C — génération interrompue pour protéger la machine \
                             (seuil ZER0_TEMP_STOP, réglable par ZER0_TEMP_STOP)"
                        )));
                    }
                    crate::thermal::Guard::Warn(t) if !warned_thermal => {
                        warned_thermal = true;
                        let _ = ui.send(UiEvent::Info(format!(
                            "🌡 {t:.0} °C — ça chauffe (seuil d'arrêt : ZER0_TEMP_STOP)"
                        )));
                    }
                    _ => {}
                }
            }
            if crate::cancel::is_cancelled() {
                let _ = ui.send(UiEvent::Info("⏹ génération interrompue".into()));
                break;
            }
            if emitted > MAX_STREAM_CHARS {
                let _ = ui.send(UiEvent::Info(
                    "⚠ réponse trop longue (limite 1 Mo) : flux coupé".into(),
                ));
                break;
            }
        }

        if !terminal && (!content.trim().is_empty() || !partial.is_empty()) {
            let _ = ui.send(UiEvent::Info(
                "⚠ flux clos sans marqueur de fin ([DONE]/finish_reason) — réponse \
                 possiblement incomplète"
                    .into(),
            ));
            if finish_reason.is_none() {
                finish_reason = Some("eof".into());
            }
        }

        if finish_reason.as_deref() == Some("length") {
            let _ = ui.send(UiEvent::Info(
                "⚠ réponse tronquée : limite de tokens atteinte (augmente --max-tokens)".into(),
            ));
        }

        // Some providers return empty content in streaming mode (e.g. vLLM
        // diffusion models) while the non-streaming call works. Retry once
        // without streaming (with retry on 429).
        if content.trim().is_empty() && partial.is_empty() {
            let mut body2 = body.clone();
            body2["stream"] = json!(false);

            let mut retries2 = 3;
            loop {
                if !crate::budget::try_consume() {
                    return Err(ChatError::Setup {
                        err: anyhow!("budget d'appels LLM épuisé pour ce tour"),
                        status: None,
                    });
                }
                let mut req2 = self.http.post(&url).json(&body2);
                if self.base_url.contains("openrouter") {
                    req2 = attribution(req2);
                }
                if let Some(k) = &self.api_key {
                    req2 = req2.bearer_auth(k);
                }
                match req2.send().await {
                    Ok(resp2) if resp2.status() == 429 => {
                        let wait = resp2
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|h| h.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(2u64.pow(3 - retries2));
                        // Limites éventuelles dans les en-têtes (avant le corps).
                        crate::quota::record_limits(
                            &quota_label,
                            crate::quota::header_u64(resp2.headers(), crate::quota::LIMIT_HEADERS),
                            crate::quota::header_u64(resp2.headers(), crate::quota::REMAIN_HEADERS),
                        );
                        let text = resp2.text().await.unwrap_or_default();
                        crate::quota::record_rate_limited(&quota_label, &text);
                        if retries2 == 0 {
                            break;
                        }
                        let _ = ui.send(UiEvent::Info(format!(
                            "⏳ Rate limited (429), retrying in {}s...",
                            wait
                        )));
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        retries2 -= 1;
                        continue;
                    }
                    Ok(resp2) if !resp2.status().is_success() => {
                        // Ne pas masquer la cause : un 401/404 ici doit remonter
                        // (turn.rs peut alors basculer d'endpoint).
                        let status = resp2.status();
                        let body = resp2.text().await.unwrap_or_default();
                        return Err(ChatError::Setup {
                            err: anyhow!(
                                "{status} (repli non-streaming) : {}",
                                body.chars().take(200).collect::<String>()
                            ),
                            status: Some(status.as_u16()),
                        });
                    }
                    Ok(resp2) => {
                        crate::quota::record_success(&quota_label);
                        crate::quota::record_limits(
                            &quota_label,
                            crate::quota::header_u64(resp2.headers(), crate::quota::LIMIT_HEADERS),
                            crate::quota::header_u64(resp2.headers(), crate::quota::REMAIN_HEADERS),
                        );
                        if let Ok(v) = resp2.json::<serde_json::Value>().await {
                            if let Some(msg) = v["choices"].get(0).and_then(|ch| ch.get("message"))
                            {
                                let c = msg.get("content").and_then(|x| x.as_str()).unwrap_or("");
                                if !c.is_empty() {
                                    content = c.to_string();
                                    let _ = ui.send(UiEvent::Token(c.to_string()));
                                } else if let Some(r) =
                                    msg.get("reasoning_content").and_then(|x| x.as_str())
                                {
                                    if !r.is_empty() {
                                        reasoning = r.to_string();
                                    }
                                }
                            }
                        }
                        break;
                    }
                    Err(e) => {
                        return Err(ChatError::Setup {
                            err: e.into(),
                            status: None,
                        });
                    }
                }
            }
        }

        // Last resort: some reasoning models put everything in reasoning_content and
        // leave content empty. Use the reasoning as the answer instead of failing over.
        if content.trim().is_empty() && partial.is_empty() && !reasoning.trim().is_empty() {
            let _ = ui.send(UiEvent::Info(
                "↪ réponse issue du raisonnement (`content` vide)".into(),
            ));
            content = reasoning.clone();
        }

        let (clean, prompt_calls) = finalize_content(content, options);
        content = clean;

        let mut calls: Vec<ToolCall> = partial
            .into_iter()
            .filter(|c| !c.name.is_empty())
            .map(|c| ToolCall {
                id: if c.id.is_empty() {
                    format!("call_{}", c.index)
                } else {
                    c.id
                },
                kind: "function".into(),
                function: FunctionCall {
                    name: c.name,
                    arguments: if c.arguments.is_empty() {
                        "{}".into()
                    } else {
                        c.arguments
                    },
                },
            })
            .collect();
        calls.extend(prompt_calls);

        Ok((content, calls, finish_reason))
    }
}

/// Détecte un 429 **définitif** (quota journalier, crédits épuisés) d'après le
/// corps renvoyé par le provider. Retourne un message court, ou `None` si la
/// limite est probablement passagère (rafale par minute).
/// Ajoute `cache_control: ephemeral` au contenu d'un message (string → bloc
/// texte ; tableau → dernier bloc). Best-effort, sans effet si pas de contenu.
fn mark_cache_control(msg: &mut serde_json::Value) {
    let is_str = matches!(msg.get("content"), Some(serde_json::Value::String(_)));
    if is_str {
        let text = msg["content"].as_str().unwrap_or("").to_string();
        msg["content"] = json!([{
            "type": "text",
            "text": text,
            "cache_control": { "type": "ephemeral" }
        }]);
    } else if let Some(arr) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
        if let Some(last) = arr.last_mut() {
            last["cache_control"] = json!({ "type": "ephemeral" });
        }
    }
}

fn definitive_quota(body: &str) -> Option<String> {
    let b = body.to_ascii_lowercase();
    let daily = b.contains("free-models-per-day")
        || b.contains("per-day")
        || b.contains("per day")
        || b.contains("daily limit")
        || b.contains("daily quota")
        || b.contains("quota exceeded")
        || b.contains("insufficient credits")
        || b.contains("not enough credits");
    if !daily {
        return None;
    }
    let msg: String = body.chars().filter(|c| !c.is_control()).take(220).collect();
    Some(msg.trim().to_string())
}

/// Nettoyage commun streaming / non-streaming : retire le bruit du modèle et,
/// en mode « prompt », extrait les appels `<tool_call>` du texte.
fn finalize_content(raw: String, options: &ChatOptions) -> (String, Vec<ToolCall>) {
    let content = sanitize_content(&raw);
    if options.tools_mode == ToolsMode::Prompt {
        parse_prompt_tool_calls(&content)
    } else {
        (content, Vec::new())
    }
}

/// Réponse complète (`stream: false`).
#[derive(serde::Deserialize)]
struct ChatCompletion {
    #[serde(default)]
    choices: Vec<CompletionChoice>,
}

#[derive(serde::Deserialize)]
struct CompletionChoice {
    message: CompletionMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct CompletionMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>,
}

/// Affiche un texte déjà complet par petits morceaux : la TUI garde un
/// rendu progressif même sans flux réseau.
fn emit_in_chunks(text: &str, ui: &UnboundedSender<UiEvent>, reasoning: bool) {
    let chars: Vec<char> = text.chars().collect();
    for part in chars.chunks(64) {
        let s: String = part.iter().collect();
        let _ = if reasoning {
            ui.send(UiEvent::Reasoning(s))
        } else {
            ui.send(UiEvent::Token(s))
        };
    }
}

fn parse_completion(
    raw: &str,
    options: &ChatOptions,
    ui: &UnboundedSender<UiEvent>,
) -> Result<(String, Vec<ToolCall>, Option<String>), ChatError> {
    let parsed: ChatCompletion = serde_json::from_str(raw).map_err(|e| {
        ChatError::Mid(anyhow!(
            "réponse JSON invalide ({e}) : {}",
            raw.chars().take(200).collect::<String>()
        ))
    })?;
    let Some(choice) = parsed.choices.into_iter().next() else {
        return Err(ChatError::Mid(anyhow!(
            "réponse vide du serveur : {}",
            raw.chars().take(200).collect::<String>()
        )));
    };
    if let Some(r) = choice.message.reasoning_content.as_deref() {
        if !r.is_empty() {
            emit_in_chunks(r, ui, true);
        }
    }
    let raw_content = choice.message.content.unwrap_or_default();
    if !raw_content.is_empty() {
        emit_in_chunks(&raw_content, ui, false);
    }
    let (content, mut calls) = finalize_content(raw_content, options);
    calls.extend(choice.message.tool_calls.unwrap_or_default());
    Ok((content, calls, choice.finish_reason))
}

/// Extrait les appels d'outils d'un texte au format `<tool_call>…</tool_call>`.
///
/// Tolérant sur la forme : `{"name":…,"arguments":{…}}` ou
/// `{"tool":…,"args":{…}}`, et arguments en chaîne JSON ou en objet.
/// Retourne le texte nettoyé et les appels (ids synthétiques `local_N`).
pub fn parse_prompt_tool_calls(content: &str) -> (String, Vec<ToolCall>) {
    let mut clean = String::with_capacity(content.len());
    let mut calls = Vec::new();
    let mut rest = content;
    loop {
        let Some(start) = rest.find("<tool_call>") else {
            clean.push_str(rest);
            break;
        };
        clean.push_str(&rest[..start]);
        let after = &rest[start + "<tool_call>".len()..];
        let Some(end) = after.find("</tool_call>") else {
            // Bloc non fermé : on garde le texte tel quel (le modèle a été coupé).
            clean.push_str(&rest[start..]);
            break;
        };
        let block = after[..end].trim();
        let json = block
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
            let name = v
                .get("name")
                .or_else(|| v.get("tool"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let args = v
                .get("arguments")
                .or_else(|| v.get("args"))
                .or_else(|| v.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !name.is_empty() {
                let arguments = match args {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                calls.push(ToolCall {
                    id: format!("local_{}", calls.len() + 1),
                    kind: "function".into(),
                    function: FunctionCall { name, arguments },
                });
            }
        }
        rest = &after[end + "</tool_call>".len()..];
    }
    (clean.trim().to_string(), calls)
}

/// En-têtes d'attribution envoyés à OpenRouter (tableau de bord + `HTTP-Referer`).
///
/// Source unique : `crate::attribution`. Le nom est **stable** (sans version) :
/// OpenRouter groupe les requêtes par nom d'app, une version dans le titre
/// créerait une nouvelle app à chaque release. La version reste dans le
/// `User-Agent`.
///
/// ⚠️ Ces en-têtes ne suffisent pas : la passerelle (`zer0-gw`) doit les relayer
/// vers l'upstream, sinon ils s'arrêtent à la frontière et OpenRouter affiche
/// toujours « Unknown ». Voir `FORWARDED_HEADERS` dans `src/bin/zer0-gw.rs`.
fn attribution(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let mut req = req;
    for (name, value) in crate::attribution::headers() {
        req = req.header(name, value);
    }
    req
}

/// Retire les tokens spéciaux qui fuient (`<|im_end|>`, `<|eot_id|>`…).
///
/// **Ne touche pas aux blancs.** La version précédente terminait par
/// `out.split_whitespace().collect::<Vec<_>>().join(" ")`, ce qui écrasait les
/// retours à la ligne et l'indentation de *chaque* réponse assistant : le code
/// relu (et renvoyé au modèle au tour suivant) arrivait aplati sur une ligne.
/// On se contente désormais de supprimer les lignes vides excédentaires.
fn sanitize_content(s: &str) -> String {
    collapse_blank_lines(&strip_special_tokens(s))
}

/// Supprime les séquences `<|…|>` dont le contenu est un identifiant de token
/// (`alnum` + `_`). Tout le reste est laissé intact : on ne mange pas de texte
/// arbitraire au motif qu'il commence par `<|`.
fn strip_special_tokens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("<|") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        if let Some(end) = after.find("|>") {
            let inner = &after[..end];
            let is_token = !inner.is_empty()
                && inner.len() <= 40
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if is_token {
                rest = &after[end + 2..];
                continue;
            }
        }
        out.push_str("<|");
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Réduit les suites de lignes vides (`\n\n\n…` → `\n\n`), sans toucher à
/// l'indentation ni aux espaces significatifs.
fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut newlines = 0usize;
    for c in s.chars() {
        if c == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(c);
            }
        } else {
            newlines = 0;
            out.push(c);
        }
    }
    out
}

#[derive(Default)]
struct PartialCall {
    index: usize,
    id: String,
    name: String,
    arguments: String,
}

fn merge_call(partial: &mut Vec<PartialCall>, delta: ToolCallDelta) {
    let idx = delta.index;
    while partial.len() <= idx {
        partial.push(PartialCall {
            index: partial.len(),
            ..Default::default()
        });
    }
    let slot = &mut partial[idx];
    if let Some(id) = delta.id {
        slot.id.push_str(&id);
    }
    if let Some(f) = delta.function {
        if let Some(name) = f.name {
            slot.name.push_str(&name);
        }
        if let Some(args) = f.arguments {
            slot.arguments.push_str(&args);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_stream_total_timeout_defaults_to_600s() {
        assert_eq!(parse_total_secs(None).as_secs(), 600);
        assert_eq!(parse_total_secs(Some("900")).as_secs(), 900);
        assert_eq!(parse_total_secs(Some("-1")).as_secs(), 600);
        let non_stream = ChatOptions {
            stream: false,
            ..ChatOptions::default()
        };
        assert_eq!(request_timeout(&non_stream).as_secs(), 600);
        let streaming = ChatOptions::default();
        assert!(request_timeout(&streaming).as_secs() > 600);
    }

    #[test]
    fn stream_idle_defaults_to_240s_and_honours_env() {
        assert_eq!(parse_idle_secs(None).as_secs(), 240);
        assert_eq!(parse_idle_secs(Some("600")).as_secs(), 600);
        assert_eq!(parse_idle_secs(Some("0")).as_secs(), 240);
        assert_eq!(parse_idle_secs(Some("nope")).as_secs(), 240);
    }

    #[test]
    fn prompt_tool_calls_are_parsed_and_removed_from_text() {
        let text = "Je vérifie.\n<tool_call>{\"name\":\"code_exec\",\"arguments\":{\"command\":\"ls\"}}</tool_call>";
        let (clean, calls) = parse_prompt_tool_calls(text);
        assert_eq!(clean, "Je vérifie.");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "code_exec");
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);
    }

    #[test]
    fn prompt_tool_calls_accept_string_args_and_fences() {
        let text = "<tool_call>```json\n{\"tool\":\"task_add\",\"args\":\"{\\\"text\\\":\\\"x\\\"}\"}\n```</tool_call>";
        let (clean, calls) = parse_prompt_tool_calls(text);
        assert!(clean.is_empty());
        assert_eq!(calls[0].function.name, "task_add");
        assert!(calls[0].function.arguments.contains("text"));
    }

    #[test]
    fn unterminated_prompt_tool_call_is_left_as_text() {
        let (clean, calls) = parse_prompt_tool_calls("avant <tool_call>{\"name\":\"x\"");
        assert!(calls.is_empty());
        assert!(clean.contains("avant"));
    }

    #[test]
    #[ignore]
    fn bench_strip_special_tokens() {
        use std::hint::black_box;
        use std::time::Instant;

        let text =
            "réponse normale avec du texte et du code\n<tool_call>{\"name\":\"x\"}</tool_call>\n"
                .repeat(200);
        let iters = 5_000usize;
        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iters {
            sink += strip_special_tokens(black_box(&text)).len();
        }
        eprintln!(
            "strip_special_tokens: {:?} for {iters} iterations ({} bytes, sink={sink})",
            t.elapsed(),
            text.len()
        );
    }

    #[test]
    fn free_models_get_a_lower_output_cap() {
        assert_eq!(effective_max_tokens("vendor/x:free", 8192), 2048);
        assert_eq!(effective_max_tokens("VENDOR/X:FREE", 1000), 1000);
        assert_eq!(effective_max_tokens("vendor/x", 8192), 8192);
        assert_eq!(effective_max_tokens("vendor/x:free", 512), 512);
    }

    #[test]
    fn definitive_quota_is_recognised() {
        assert!(definitive_quota(
            r#"{"error":{"message":"Rate limit exceeded: free-models-per-day"}}"#
        )
        .is_some());
        assert!(definitive_quota("daily limit reached").is_some());
        assert!(definitive_quota("Insufficient credits").is_some());
        // Une rafale par minute n'est PAS définitive : on réessaie.
        assert!(definitive_quota("rate limit exceeded, retry in 3s").is_none());
        assert!(definitive_quota("").is_none());
    }

    #[test]
    fn markdown_and_indentation_are_preserved() {
        let md = "Voici le code:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n- item 1\n- item 2\n";
        assert_eq!(sanitize_content(md), md);
    }

    #[test]
    fn table_alignment_is_preserved() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(sanitize_content(t), t);
    }

    #[test]
    fn leaked_special_tokens_are_removed() {
        assert_eq!(sanitize_content("bonjour<|im_end|>"), "bonjour");
        assert_eq!(sanitize_content("a<|eot_id|>b<|end_of_text|>c"), "abc");
    }

    #[test]
    fn non_token_angle_pipes_are_kept() {
        // Pas un identifiant de token : on ne détruit rien.
        let s = "comparaison a <| b et c |> d";
        assert_eq!(sanitize_content(s), s);
        let s2 = "code: `<|pas un token|>`";
        assert_eq!(sanitize_content(s2), s2);
    }

    #[test]
    fn excessive_blank_lines_are_collapsed() {
        assert_eq!(sanitize_content("a\n\n\n\n\nb"), "a\n\nb");
        assert_eq!(sanitize_content("a\n\nb"), "a\n\nb");
    }

    #[test]
    fn attribution_uses_a_single_source_of_truth() {
        // Le titre est stable (pas de version) : OpenRouter groupe par nom d'app.
        assert_eq!(crate::attribution::APP_TITLE, "ZER0|GH0ST");
        assert_eq!(crate::update::REPO, "Richerrail/zer0gh0st");
        let h = crate::attribution::headers();
        assert_eq!(h[0].1, "https://github.com/Richerrail/zer0gh0st");
        assert_eq!(h[1].1, "ZER0|GH0ST");
    }

    #[test]
    fn tool_call_arguments_are_not_altered() {
        let args = "{\n  \"path\": \"/tmp/a b\",\n  \"command\": \"create\"\n}";
        assert_eq!(sanitize_content(args), args);
    }
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    /// Bloc d'usage (OpenRouter, si `stream_options.include_usage`).
    #[serde(default)]
    usage: Option<StreamUsage>,
}

#[derive(Deserialize, Default)]
struct StreamUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    #[allow(dead_code)]
    total_tokens: u64,
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}
