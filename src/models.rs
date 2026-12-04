use anyhow::{anyhow, Result};
use serde::Deserialize;

use crate::providers::Provider;

/// One model entry as returned by an OpenAI-compatible `/models` endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub name: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub pricing: Option<Pricing>,
    #[serde(default)]
    pub benchmarks: Option<Benchmarks>,
    #[serde(default)]
    pub architecture: Option<Architecture>,
}

/// Capability indices published by OpenRouter (Artificial Analysis).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Benchmarks {
    #[serde(default)]
    pub artificial_analysis: Option<AaBench>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AaBench {
    #[serde(default)]
    pub intelligence_index: Option<f64>,
    #[serde(default)]
    pub coding_index: Option<f64>,
    #[serde(default)]
    pub agentic_index: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[allow(dead_code)]
pub struct Architecture {
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default)]
    pub output_modalities: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Pricing {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub completion: Option<String>,
}

impl Pricing {
    /// Prix par token : `(prompt, completion)` en USD.
    ///
    /// OpenRouter publie ces valeurs par token (`0.000003`), pas par million.
    pub fn per_token(&self) -> Option<(f64, f64)> {
        let prompt = self.prompt.as_deref()?.trim().parse::<f64>().ok()?;
        let completion = self.completion.as_deref()?.trim().parse::<f64>().ok()?;
        Some((prompt, completion))
    }
}

impl ModelEntry {
    pub fn pricing_per_token(&self) -> Option<(f64, f64)> {
        self.pricing.as_ref()?.per_token()
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

/// Query a provider's model list.
pub async fn list(
    http: &reqwest::Client,
    provider: &Provider,
    key: Option<&str>,
) -> Result<Vec<ModelEntry>> {
    // Mode local : le serveur n'expose que le modèle chargé. On liste les GGUF
    // du dossier, sinon `/model` n'affiche rien ou un seul nom de chemin.
    if provider.id == "local" {
        let models = crate::local::scan_models();
        if !models.is_empty() {
            return Ok(models
                .into_iter()
                .map(|(id, path)| ModelEntry {
                    id,
                    name: Some(path.display().to_string()),
                    context_length: None,
                    pricing: None,
                    benchmarks: None,
                    architecture: None,
                })
                .collect());
        }
    }

    // Google : en DIRECT (sans passerelle), la liste passe par l'API native
    // (`?key=`, clé locale). Via la passerelle, l'endpoint OpenAI-compatible
    // `/v1/models` renvoie la liste → on suit le chemin général ci-dessous.
    if provider.id == "google" && !crate::config::gateway_enabled() {
        return list_google(http, key).await;
    }

    // Liste des modèles : passerelle si active (provider intégré), sinon direct.
    // `endpoint_for` est la source unique de vérité (chat ET listing) : quand la
    // passerelle tourne, l'URL pointe vers zer0-gw et la clé est None (injectée
    // par la passerelle) — plus besoin de clé locale pour lister nvidia/openrouter.
    let (base_url, gw_key) = crate::config::endpoint_for(provider);
    let url = format!("{}/models", base_url.trim_end_matches('/'));

    let mut req = http.get(&url);
    if provider.id == "openrouter" {
        // Source unique : `crate::attribution` (le listing et le chat doivent
        // porter le même nom d'app, sinon le tableau de bord fractionne l'agent
        // en deux lignes). La version ne va pas dans le titre : OpenRouter
        // grouperait chaque release séparément.
        for (name, value) in crate::attribution::headers() {
            req = req.header(name, value);
        }
    }
    if let Some(k) = gw_key.as_deref() {
        req = req.bearer_auth(k);
    }
    // Distinguer trois cas, sinon un serveur éteint était annoncé « URL invalide » :
    // 1) URL mal formée (builder) ; 2) injoignable (connect/timeout) ; 3) autre.
    let resp = req.send().await.map_err(|e| {
        if e.is_builder() {
            anyhow!(
                "URL invalide : {url} — vérifie la base_url du provider « {} » (/provider list)",
                provider.id
            )
        } else if e.is_connect() || e.is_timeout() {
            if provider.id == "local" {
                anyhow!(
                    "provider « local » injoignable sur {url} — lance le serveur : \
                     `cd ZER0v1 && scripts/serve.sh` (puis /model)"
                )
            } else {
                anyhow!("provider « {} » injoignable ({url}) : {e}", provider.id)
            }
        } else {
            anyhow!("{url} : {e}")
        }
    })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!(
            "{} — {}",
            status,
            body.chars().take(200).collect::<String>()
        ));
    }
    let parsed: ModelsResponse = resp.json().await?;
    Ok(parsed.data)
}

/// A model is considered free if its id says so or both prices are zero.
pub fn is_free(m: &ModelEntry) -> bool {
    if m.id.ends_with(":free") || m.id.ends_with("/free") {
        return true;
    }
    match &m.pricing {
        Some(p) => is_zero(&p.prompt) && is_zero(&p.completion),
        None => false,
    }
}

fn is_zero(v: &Option<String>) -> bool {
    matches!(
        v.as_deref(),
        Some("0") | Some("0.0") | Some("0.00") | Some("0.000000") | Some("0.0000")
    )
}

/// Google Gemini model list.
///
/// Si la passerelle est active, on passe par elle (`{gw}/google/v1beta/models`)
/// et elle injecte `?key=` — **aucune clé locale**. Sinon, endpoint natif direct
/// avec la clé locale (env/config/coffre).
async fn list_google(http: &reqwest::Client, key: Option<&str>) -> Result<Vec<ModelEntry>> {
    let url = if crate::config::gateway_enabled() {
        // La clé Google est dans zer0-gw ; la passerelle ajoute `?key=`.
        format!(
            "{}/google/v1beta/models?pageSize=200",
            crate::gwclient::gw_base().trim_end_matches('/')
        )
    } else {
        let key = key.ok_or_else(|| {
            anyhow!(
                "clé Google requise pour lister les modèles (endpoint natif, hors passerelle). \
                 Définis GEMINI_API_KEY (env), ou lance zer0-gw + /provider add google <clé> --gw."
            )
        })?;
        format!("https://generativelanguage.googleapis.com/v1beta/models?key={key}&pageSize=200")
    };
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| anyhow!("Google injoignable ({url}) : {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!(
            "{status} — {}",
            body.chars().take(200).collect::<String>()
        ));
    }
    parse_google(resp).await
}

/// Parse la réponse `models` native de Google en `ModelEntry`.
async fn parse_google(resp: reqwest::Response) -> Result<Vec<ModelEntry>> {
    #[derive(Deserialize)]
    struct GResp {
        #[serde(default)]
        models: Vec<GModel>,
    }
    #[derive(Deserialize)]
    struct GModel {
        name: String,
        #[serde(default)]
        display_name: Option<String>,
        #[serde(default)]
        input_token_limit: Option<u64>,
    }

    let parsed: GResp = resp.json().await?;
    Ok(parsed
        .models
        .into_iter()
        .map(|g| ModelEntry {
            id: g
                .name
                .strip_prefix("models/")
                .unwrap_or(&g.name)
                .to_string(),
            name: g.display_name,
            context_length: g.input_token_limit,
            pricing: None,
            benchmarks: None,
            architecture: None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(json: &str) -> ModelEntry {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn free_detection() {
        assert!(is_free(&m(r#"{"id":"meta/llama:free"}"#)));
        assert!(!is_free(&m(r#"{"id":"openai/gpt-4o"}"#)));
        assert!(is_free(&m(
            r#"{"id":"x","pricing":{"prompt":"0","completion":"0"}}"#
        )));
        assert!(!is_free(&m(
            r#"{"id":"y","pricing":{"prompt":"0.1","completion":"0.2"}}"#
        )));
    }

    #[test]
    fn pricing_is_parsed_per_token() {
        let model = m(r#"{"id":"x","pricing":{"prompt":"0.000003","completion":"0.000015"}}"#);
        assert_eq!(model.pricing_per_token(), Some((0.000003, 0.000015)));
        assert_eq!(m(r#"{"id":"x"}"#).pricing_per_token(), None);
        assert_eq!(
            m(r#"{"id":"x","pricing":{"prompt":"n/a","completion":"1"}}"#).pricing_per_token(),
            None
        );
    }
}
