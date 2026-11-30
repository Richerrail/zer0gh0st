//! `zer0-gw` — passerelle de clés (sidecar ZER0│GH0ST).
//!
//! Problème : le coffre chiffre les clés **au repos**, mais tant que la clé est
//! résolue dans le processus agent (`config::key_for`), un agent compromis peut
//! la lire en mémoire et l'envoyer ailleurs. Solution : **la clé ne vit plus
//! dans l'agent**.
//!
//! - `zer0-gw` est le seul processus qui détient les clés (`/etc/zer0-gw`,
//!   lisible par l'utilisateur `zer0-gw` uniquement).
//! - L'agent appelle `http://127.0.0.1:8787/{provider}/v1/...` **sans aucune clé**.
//! - La passerelle injecte l'en-tête `Authorization` vers le vrai provider.
//!
//! Réduction de surface :
//! - loopback uniquement (rejet explicite de toute autre source) ;
//! - méthodes POST/GET seulement ;
//! - chemins en liste blanche (défaut : `/v1/chat/completions`, `/v1/models`,
//!   `/v1/embeddings` — ce dernier sert à la mémoire sémantique) ;
//! - rate-limit par provider (fenêtre fixe d'une minute) ;
//! - plafond de taille de requête, timeouts (connect + total) ;
//! - pas de suivi de redirections (pas de relais implicite) ;
//! - **journal JSON sans corps de requête et sans clé** — jamais.
//!
//! Ce que ça ne protège pas : l'abus du relais (l'agent peut demander un appel
//! provider et consommer du quota — d'où rate-limit + plafonds côté provider),
//! et tout ce qui reste listé dans SAFETY.md. Un processus qui exécute du code
//! arbitraire n'est pas devenu digne de confiance : sa clé est devenue
//! inatteignable, c'est différent.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

// ─────────────────────────────────────────────────────────────────────────────
// Configuration (TOML, ex. /etc/zer0-gw/gw.toml, chmod 640 root:zer0-gw)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct GwConfig {
    #[serde(default = "default_listen")]
    listen: String,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    providers: HashMap<String, ProviderCfg>,
    /// Fichier des clés déposées (géré par la passerelle ; défaut :
    /// `keys.managed` à côté de gw.toml).
    #[serde(default)]
    keys_file: Option<String>,
    /// Jeton exigé par les endpoints `/admin/*` (en-tête `x-zer0-admin`).
    ///
    /// Pourquoi : « loopback + écriture seule » protège la **confidentialité**
    /// de la clé, pas l'**intégrité** du service. Sans jeton, n'importe quel
    /// processus local peut remplacer la clé d'un provider (l'agent enverrait
    /// alors ses prompts sur le compte d'un autre) ou la supprimer (déni de
    /// service). Absent = comportement historique (loopback seul), avec un
    /// avertissement au démarrage. Surchargeable par `ZER0_GW_ADMIN_TOKEN`.
    #[serde(default)]
    admin_token: Option<String>,
}

fn default_listen() -> String {
    "127.0.0.1:8787".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct Limits {
    /// Appels max par provider et par minute (l'agent partage ce plafond).
    requests_per_minute: u32,
    /// Plafond de taille du corps de requête (octets).
    max_body_bytes: usize,
    connect_timeout_secs: u64,
    /// Timeout total par appel (SSE long inclus).
    upstream_timeout_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            requests_per_minute: 120,
            max_body_bytes: 4 * 1024 * 1024,
            connect_timeout_secs: 10,
            upstream_timeout_secs: 300,
        }
    }
}

/// Attribution OpenRouter : le nom de l'app dans le tableau de bord (colonne « App »).
///
/// Sans ces en-têtes, OpenRouter affiche « Unknown » pour tout le trafic de la
/// passerelle. La passerelle étant le **dernier** point de contact avec
/// l'upstream, c'est ici que l'attribution est assurée.
///
/// Les constantes sont dupliquées à la main : `zer0-gw` ne lie **pas** la lib
/// `zer0` (la passerelle qui détient les clés ne doit pas embarquer le code de
/// l'agent). Elles doivent rester identiques à `src/attribution.rs`.
const OPENROUTER_ATTRIBUTION: [(&str, &str); 3] = [
    ("HTTP-Referer", "https://github.com/Richerrail/zer0gh0st"),
    ("X-OpenRouter-Title", "ZER0|GH0ST"),
    ("X-OpenRouter-Categories", "cli-agent"),
];

/// En-têtes de la requête entrante relayés vers l'upstream.
///
/// - `content-type` / `accept` : structurels, indispensables au routage.
/// - `http-referer`, `x-title`, `x-openrouter-title`, `x-openrouter-categories` :
///   attribution. Ils sont posés par l'agent (`src/attribution.rs`) — les
///   **relayer** est indispensable, sinon ils s'arrêtent ici et OpenRouter
///   affiche « Unknown ».
/// - `x-session-id` : affinité de session (sticky routing + cache prompt).
///   Opaque pour l'upstream, sans effet de bord.
const FORWARDED_HEADERS: [&str; 7] = [
    "content-type",
    "accept",
    "http-referer",
    "x-title",
    "x-openrouter-title",
    "x-openrouter-categories",
    "x-session-id",
];

/// `true` si la requête entrante porte déjà une attribution (l'agent l'a posée).
///
/// Si oui, on ne l'écrase pas : la valeur de l'agent prime (l'utilisateur peut
/// l'avoir surchargée via `models.json`).
fn has_attribution(headers: &HeaderMap) -> bool {
    headers.contains_key("http-referer")
        || headers.contains_key("x-title")
        || headers.contains_key("x-openrouter-title")
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderCfg {
    /// Base du provider, sans le suffixe `/v1/...`.
    /// Ex. OpenRouter : `https://openrouter.ai/api` ; llama-server : `http://127.0.0.1:8080`.
    base_url: String,
    /// Clé en clair (déconseillé) — préférer `api_key_env`.
    #[serde(default)]
    api_key: Option<String>,
    /// Nom de la variable d'environnement contenant la clé (via `EnvironmentFile`).
    #[serde(default)]
    api_key_env: Option<String>,
    /// Si défini, la clé est passée en **paramètre d'URL** `?<name>=<clé>`
    /// (au lieu de `Authorization: Bearer`). Ex. Google natif : `api_key_query = "key"`.
    #[serde(default)]
    api_key_query: Option<String>,
    /// Chemins autorisés pour ce provider (défaut : chat/completions + models).
    #[serde(default)]
    allowed_paths: Option<Vec<String>>,
}

/// Résolution de la clé d'un provider (**pur** : testable sans muter
/// l'environnement — les tests Rust tournent en parallèle, y muter l'env
/// serait une course et rendait la CI instable).
/// Ordre : clé littérale → variable d'environnement.
fn key_from(literal: Option<&str>, env_value: Option<&str>) -> Option<String> {
    if let Some(k) = literal.map(str::trim).filter(|k| !k.is_empty()) {
        return Some(k.to_owned());
    }
    env_value
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

impl ProviderCfg {
    /// Résout la clé (variable d'env prioritaire dans les faits : `api_key` ne
    /// devrait servir qu'aux tests). Aucune clé n'est jamais journalisée.
    fn key(&self) -> Option<String> {
        let env_value = self
            .api_key_env
            .as_ref()
            .and_then(|e| std::env::var(e).ok());
        key_from(self.api_key.as_deref(), env_value.as_deref())
    }
}

impl GwConfig {
    fn load(path: &str) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("lecture de la configuration ({path})"))?;
        let cfg: GwConfig = toml::from_str(&raw).context("configuration invalide")?;
        anyhow::ensure!(!cfg.providers.is_empty(), "aucun [providers.*] défini");
        for (id, p) in &cfg.providers {
            anyhow::ensure!(
                p.base_url.starts_with("http://") || p.base_url.starts_with("https://"),
                "provider `{id}` : base_url doit commencer par http(s)://"
            );
        }
        Ok(cfg)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// État + rate-limit (fenêtre fixe d'une minute, par provider)
// ─────────────────────────────────────────────────────────────────────────────

struct AppState {
    cfg: GwConfig,
    http: reqwest::Client,
    windows: Mutex<HashMap<String, Window>>,
    /// Clés déposées via `/admin/keys` (id provider → clé). Jamais journalisées.
    keys: Mutex<HashMap<String, String>>,
    /// Fichier de persistance (ex. `/etc/zer0-gw/keys.env`).
    keys_path: String,
    /// Jeton admin effectif (config ou env). `None` = pas d'authentification.
    admin_token: Option<String>,
    /// Fichier des providers ajoutés à chaud (`/admin/providers`). Écrit par la
    /// passerelle (comme keys) — JAMAIS gw.toml, qui reste root/lecture seule.
    providers_path: String,
    /// Providers ajoutés à chaud (via `/admin/providers`), non présents dans
    /// gw.toml au démarrage. Persistés dans `providers.managed`.
    dynamic: RwLock<HashMap<String, ProviderCfg>>,
}

/// Résolution d'une clé, par ordre : dépôt admin → variable d'env → gw.toml.
fn resolve_key(keys: &HashMap<String, String>, id: &str, pcfg: &ProviderCfg) -> Option<String> {
    if let Some(k) = keys.get(id) {
        return Some(k.clone());
    }
    pcfg.key()
}

/// Verrouille un `Mutex` en récupérant d'un empoisonnement éventuel.
///
/// Un panic survenu dans un autre thread ne doit pas tuer la passerelle :
/// on reprend le garde (`into_inner`) au lieu de paniquer à nouveau. Un
/// gateway qui meurt = plus aucun accès aux modèles (DoS local).
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AppState {
    fn key_for(&self, id: &str, pcfg: &ProviderCfg) -> Option<String> {
        resolve_key(&lock(&self.keys), id, pcfg)
    }

    /// Config d'un provider : d'abord les providers dynamiques (ajoutés via
    /// `/admin/providers`), sinon ceux chargés depuis gw.toml.
    fn provider_cfg(&self, id: &str) -> Option<ProviderCfg> {
        if let Some(p) = self
            .dynamic
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
        {
            return Some(p.clone());
        }
        self.cfg.providers.get(id).cloned()
    }

    fn has_provider(&self, id: &str) -> bool {
        self.provider_cfg(id).is_some()
    }

    /// Tous les ids connus (gw.toml + dynamiques), triés et dédoublonnés.
    fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.cfg.providers.keys().cloned().collect();
        ids.extend(
            self.dynamic
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .cloned(),
        );
        ids.sort();
        ids.dedup();
        ids
    }
}

/// Charge le fichier des clés déposées : lignes `provider=clé` (commentaires `#`
/// ignorés). Fichier entièrement géré par la passerelle.
fn load_keys(path: &str) -> HashMap<String, String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// Réécrit le fichier des clés déposées (fichier **entièrement géré**) puis
/// chmod 600. Écriture atomique (tmp + rename) : jamais d'état partiel exposé.
fn save_keys(path: &str, keys: &HashMap<String, String>) -> std::io::Result<()> {
    let mut out = String::from("# Clés déposées via /provider add — fichier géré par zer0-gw.\n");
    let mut entries: Vec<(&String, &String)> = keys.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (id, key) in entries {
        out.push_str(&format!("{id}={key}\n"));
    }
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
}

#[derive(Debug)]
struct Window {
    count: u32,
    start: Instant,
}

fn window_allow(windows: &mut HashMap<String, Window>, provider: &str, rpm: u32) -> bool {
    let win = windows.entry(provider.to_owned()).or_insert(Window {
        count: 0,
        start: Instant::now(),
    });
    if win.start.elapsed() >= Duration::from_secs(60) {
        win.count = 0;
        win.start = Instant::now();
    }
    if win.count >= rpm {
        false
    } else {
        win.count += 1;
        true
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Routage / sécurité
// ─────────────────────────────────────────────────────────────────────────────

/// Découpe `/{provider}/{v…}/...` → `("provider", "v…/...")`.
/// Le sous-chemin doit commencer par une version (`v1/`, `v1beta/`, `v4/`…).
fn split_provider(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix('/')?;
    let (provider, subpath) = rest.split_once('/')?;
    if provider.is_empty() {
        return None;
    }
    let b = subpath.as_bytes();
    if !(b.len() > 1 && b[0] == b'v' && b[1].is_ascii_digit()) {
        return None;
    }
    Some((provider, subpath))
}

/// `true` si le dernier segment du chemin est une version d'API (`v1`, `v4`, `v1beta`…).
fn ends_with_api_version(base: &str) -> bool {
    matches!(base.rsplit('/').next(), Some(seg)
        if seg.len() > 1 && seg.as_bytes()[0] == b'v' && seg.as_bytes()[1].is_ascii_digit())
}

/// `v1/chat/completions` → `Some("chat/completions")` (retire le segment de version).
fn strip_version_prefix(sub: &str) -> Option<&str> {
    let (seg, rest) = sub.split_once('/')?;
    let b = seg.as_bytes();
    if b.len() > 1 && b[0] == b'v' && b[1].is_ascii_digit() {
        Some(rest)
    } else {
        None
    }
}

/// Construit l'URL upstream : `base_url` + `/` + `subpath` (+ query).
/// Le `/` est indispensable (`...com` + `v1/models` → `...comv1/models` sinon).
/// Si la base contient déjà une version (`…/paas/v4`) et que le sous-chemin
/// commence aussi par une version, on retire celle du sous-chemin : sinon on
/// obtient `…/paas/v4/v1/chat/completions` → 404 (cas z.ai).
fn upstream_url(base_url: &str, subpath: &str, query: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    let sub = if ends_with_api_version(base) {
        strip_version_prefix(subpath).unwrap_or(subpath)
    } else {
        subpath
    };
    let mut url = format!("{base}/{sub}");
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    url
}

/// Liste blanche de chemins : défaut conservateur, surchargeable par provider.
fn path_allowed(pcfg: &ProviderCfg, subpath: &str) -> bool {
    let want = format!("/{subpath}");
    match &pcfg.allowed_paths {
        Some(list) => list.iter().any(|p| p.trim_end_matches('/') == want),
        // Indépendant du numéro de version : v1/, v1beta/, v4/…
        // (Google: v1beta/openai/chat/completions). Le 1er segment doit être une
        // version et aucun `..` (anti-traversée) ; on finit par un endpoint connu.
        None => {
            let first = subpath.split('/').next().unwrap_or("");
            let b = first.as_bytes();
            let is_version = b.len() > 1 && b[0] == b'v' && b[1].is_ascii_digit();
            let no_traversal = !subpath.split('/').any(|s| s == "..");
            is_version
                && no_traversal
                && (subpath.ends_with("/models")
                    || subpath.ends_with("/chat/completions")
                    || subpath.ends_with("/embeddings"))
        }
    }
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, format!("{msg}\n")).into_response()
}

/// Journal JSON sur stderr (journald) — jamais de corps, jamais de clé.
fn log_line(event: &str, fields: serde_json::Value) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut v = serde_json::json!({ "ts": ts, "event": event });
    if let (Some(obj), Some(extra)) = (v.as_object_mut(), fields.as_object()) {
        for (k, val) in extra {
            obj.insert(k.clone(), val.clone());
        }
    }
    eprintln!("{v}");
}

async fn proxy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let started = Instant::now();

    // 1) Loopback uniquement — la passerelle n'existe que pour l'agent local.
    if !peer.ip().is_loopback() {
        return err(StatusCode::FORBIDDEN, "accès loopback uniquement");
    }

    // 2) Format de chemin et provider connu.
    let Some((provider_id, subpath)) = split_provider(uri.path()) else {
        return err(StatusCode::NOT_FOUND, "format attendu : /{provider}/v1/…");
    };
    let Some(pcfg) = state.provider_cfg(provider_id) else {
        return err(StatusCode::NOT_FOUND, "provider inconnu");
    };

    // 3) Méthode et chemin en liste blanche.
    if !matches!(method, Method::POST | Method::GET) {
        return err(
            StatusCode::METHOD_NOT_ALLOWED,
            "seules POST et GET sont autorisées",
        );
    }
    if !path_allowed(&pcfg, subpath) {
        return err(StatusCode::FORBIDDEN, "chemin non autorisé");
    }

    // 4) Rate-limit par provider.
    let rpm = state.cfg.limits.requests_per_minute;
    if !window_allow(&mut lock(&state.windows), provider_id, rpm) {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limit zer0-gw (réessayez plus tard)",
        );
    }

    // 5) Construction de l'appel upstream : la clé est injectée ICI, jamais
    //    transmise par l'agent (l'en-tête Authorization entrant est ignoré).
    let model = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });

    let mut url = upstream_url(&pcfg.base_url, subpath, uri.query());
    // Auth : soit Bearer (OpenAI-compatible), soit `?<name>=<clé>` (API native
    // type Google). Pour un provider à `api_key_query`, les chemins OpenAI-compat
    // (qui contiennent `openai`) gardent le Bearer ; les autres (ex. `v1beta/models`)
    // utilisent la query.
    let query_auth = pcfg
        .api_key_query
        .as_deref()
        .filter(|_| !subpath.contains("openai"));
    if let Some(name) = query_auth {
        if let Some(key) = state.key_for(provider_id, &pcfg) {
            let sep = if url.contains('?') { '&' } else { '?' };
            url.push(sep);
            url.push_str(name);
            url.push('=');
            url.push_str(&key);
        }
    }

    let Ok(rm) = reqwest::Method::from_bytes(method.as_str().as_bytes()) else {
        return err(StatusCode::METHOD_NOT_ALLOWED, "méthode invalide");
    };

    let mut req = state
        .http
        .request(rm, &url)
        .timeout(Duration::from_secs(state.cfg.limits.upstream_timeout_secs));
    for name in FORWARDED_HEADERS {
        if let Some(v) = headers.get(name) {
            req = req.header(name, v);
        }
    }
    // Attribution par défaut : si l'agent n'en a pas posé (client tiers, appel
    // direct à la passerelle), c'est la passerelle qui l'assure — c'est elle
    // qui parle à OpenRouter.
    if provider_id == "openrouter" && !has_attribution(&headers) {
        for (name, value) in OPENROUTER_ATTRIBUTION {
            req = req.header(name, value);
        }
    }
    if query_auth.is_none() {
        if let Some(key) = state.key_for(provider_id, &pcfg) {
            req = req.bearer_auth(key);
        }
    }

    let req_bytes = body.len();
    let upstream = match req.body(body).send().await {
        Ok(r) => r,
        Err(e) => {
            log_line(
                "upstream_error",
                serde_json::json!({ "provider": provider_id, "error": e.to_string() }),
            );
            return err(StatusCode::BAD_GATEWAY, "upstream injoignable");
        }
    };

    // 6) Réponse en flux (SSE inclus), seul content-type est recopié.
    let status = upstream.status();
    let ct = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(code);
    if let Some(ct) = ct {
        builder = builder.header("content-type", ct);
    }

    let resp = match builder.body(Body::from_stream(upstream.bytes_stream())) {
        Ok(r) => r,
        Err(e) => {
            log_line(
                "response_error",
                serde_json::json!({ "provider": provider_id, "error": e.to_string() }),
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "erreur de réponse");
        }
    };

    log_line(
        "proxy",
        serde_json::json!({
            "peer": peer.to_string(),
            "provider": provider_id,
            "path": subpath,
            "model": model,
            "status": status.as_u16(),
            "req_bytes": req_bytes,
            "duration_ms": started.elapsed().as_millis() as u64,
        }),
    );

    resp
}

// ────────────────────────────────────────────────
// Endpoints admin (loopback + écriture : déposer une clé, jamais la lire)
// ────────────────────────────────────────────────

fn loopback_or_403(peer: SocketAddr) -> Option<Response> {
    (!peer.ip().is_loopback()).then(|| err(StatusCode::FORBIDDEN, "accès loopback uniquement"))
}

/// Vérifie loopback **et** (si configuré) le jeton admin.
///
/// Comparaison à temps constant (les jetons font la même longueur) pour ne pas
/// offrir un oracle de timing sur un endpoint local.
fn admin_guard(peer: SocketAddr, headers: &HeaderMap, token: Option<&str>) -> Option<Response> {
    if let Some(r) = loopback_or_403(peer) {
        return Some(r);
    }
    let Some(expected) = token else {
        return None; // pas de jeton configuré : comportement historique
    };
    let got = headers
        .get("x-zer0-admin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(got.as_bytes(), expected.as_bytes()) {
        None
    } else {
        Some(err(
            StatusCode::UNAUTHORIZED,
            "jeton admin requis (en-tête x-zer0-admin)",
        ))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `GET /health` — état de la passerelle + *présence* des clés (jamais leur valeur).
async fn health(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    if let Some(r) = loopback_or_403(peer) {
        return r;
    }
    let ids = state.provider_ids();
    let keys = lock(&state.keys);
    let providers: serde_json::Map<String, serde_json::Value> = ids
        .iter()
        .map(|id| {
            let has = state
                .provider_cfg(id)
                .map(|p| resolve_key(&keys, id, &p).is_some())
                .unwrap_or(false);
            (id.clone(), serde_json::json!({ "has_key": has }))
        })
        .collect();
    Json(serde_json::json!({ "ok": true, "providers": providers })).into_response()
}

/// `GET /admin/keys` — providers et présence d'une clé (booléen, jamais la valeur).
async fn admin_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Some(r) = admin_guard(peer, &headers, state.admin_token.as_deref()) {
        return r;
    }
    let ids = state.provider_ids();
    let keys = lock(&state.keys);
    let providers: serde_json::Map<String, serde_json::Value> = ids
        .iter()
        .map(|id| {
            let p = state.provider_cfg(id);
            let has = p
                .as_ref()
                .map(|p| resolve_key(&keys, id, p).is_some())
                .unwrap_or(false);
            let env_key = p.and_then(|p| p.api_key_env);
            (
                id.clone(),
                serde_json::json!({
                    "has_key": has,
                    "env_key": env_key,
                }),
            )
        })
        .collect();
    Json(serde_json::json!({ "ok": true, "keys": providers })).into_response()
}

/// `POST /admin/keys/:provider` — dépose une clé (`{"api_key": "…"}`).
/// Écriture seule : la valeur n'est jamais renvoyée ni journalisée.
async fn admin_set(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = admin_guard(peer, &headers, state.admin_token.as_deref()) {
        return r;
    }
    let id = provider.trim().to_ascii_lowercase();
    if !state.has_provider(&id) {
        return err(StatusCode::NOT_FOUND, "provider inconnu de zer0-gw");
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "corps JSON attendu : {\"api_key\":\"…\"}",
            )
        }
    };
    let key = parsed
        .get("api_key")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= 4096);
    let Some(key) = key else {
        return err(StatusCode::BAD_REQUEST, "api_key manquante ou invalide");
    };
    {
        let mut keys = lock(&state.keys);
        keys.insert(id.clone(), key.to_string());
        if let Err(e) = save_keys(&state.keys_path, &keys) {
            log_line(
                "admin_persist_error",
                serde_json::json!({ "provider": id, "error": e.to_string() }),
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("échec d'écriture du fichier de clés : {e}"),
            );
        }
    }
    log_line("admin_key_set", serde_json::json!({ "provider": id }));
    Json(serde_json::json!({ "ok": true, "provider": id })).into_response()
}

/// `DELETE /admin/keys/:provider` — oublie une clé (idempotent).
async fn admin_delete(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(provider): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(r) = admin_guard(peer, &headers, state.admin_token.as_deref()) {
        return r;
    }
    let id = provider.trim().to_ascii_lowercase();
    {
        let mut keys = lock(&state.keys);
        keys.remove(&id);
        if let Err(e) = save_keys(&state.keys_path, &keys) {
            log_line(
                "admin_persist_error",
                serde_json::json!({ "provider": id, "error": e.to_string() }),
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("échec d'écriture du fichier de clés : {e}"),
            );
        }
    }
    log_line("admin_key_deleted", serde_json::json!({ "provider": id }));
    Json(serde_json::json!({ "ok": true, "provider": id })).into_response()
}

/// Charge les providers « à chaud » : lignes `id=base_url` (commentaires `#`
/// ignorés). Fichier entièrement géré par la passerelle (`providers.managed`).
fn load_managed_providers(path: &str) -> HashMap<String, ProviderCfg> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .filter(|(id, url)| {
            let id = id.trim();
            let url = url.trim();
            !id.is_empty() && (url.starts_with("http://") || url.starts_with("https://"))
        })
        .map(|(id, url)| {
            (
                id.trim().to_ascii_lowercase(),
                ProviderCfg {
                    base_url: url.trim().to_string(),
                    api_key: None,
                    api_key_env: None,
                    api_key_query: None,
                    allowed_paths: None,
                },
            )
        })
        .collect()
}

/// Réécrit le fichier des providers « à chaud » (fichier **entièrement géré**)
/// puis chmod 640. Atomique (tmp + rename). Évite de toucher gw.toml (root,
/// lecture seule pour le compte de service `zer0-gw`).
fn save_managed_providers(path: &str, provs: &HashMap<String, ProviderCfg>) -> std::io::Result<()> {
    let mut out =
        String::from("# Providers ajoutés via /provider add — fichier géré par zer0-gw.\n");
    let mut entries: Vec<(&String, &ProviderCfg)> = provs.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (id, p) in entries {
        out.push_str(&format!("{id}={}\n", p.base_url));
    }
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o640));
    }
    std::fs::rename(&tmp, path)
}

/// `POST /admin/providers` — enregistre/maj un provider (`{id, base_url}`).
/// Écriture seule (aucune clé). Persiste dans gw.toml et l'expose à chaud.
async fn admin_upsert_provider(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = admin_guard(peer, &headers, state.admin_token.as_deref()) {
        return r;
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "corps JSON attendu : {\"id\":…,\"base_url\":…}",
            )
        }
    };
    let id = parsed
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let valid_id = !id.is_empty()
        && id.len() <= 64
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !valid_id {
        return err(
            StatusCode::BAD_REQUEST,
            "id invalide (a-z 0-9 _ -, ≤ 64, alphanumérique en tête)",
        );
    }
    let base_url = parsed
        .get("base_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return err(
            StatusCode::BAD_REQUEST,
            "base_url invalide (http(s)://… attendu)",
        );
    }
    let pcfg = ProviderCfg {
        base_url: base_url.to_string(),
        api_key: None,
        api_key_env: None,
        api_key_query: None,
        allowed_paths: None,
    };
    {
        let mut dynp = state.dynamic.write().unwrap_or_else(|e| e.into_inner());
        dynp.insert(id.clone(), pcfg);
        if let Err(e) = save_managed_providers(&state.providers_path, &dynp) {
            log_line(
                "admin_persist_error",
                serde_json::json!({ "provider": id, "error": e.to_string() }),
            );
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("échec d'écriture du fichier providers : {e}"),
            );
        }
    }
    log_line(
        "admin_provider_upsert",
        serde_json::json!({ "provider": id }),
    );
    Json(serde_json::json!({ "ok": true, "provider": id, "base_url": base_url })).into_response()
}

fn router(state: Arc<AppState>) -> Router {
    let max_body = state.cfg.limits.max_body_bytes;
    Router::new()
        .route("/health", get(health))
        .route("/admin/keys", get(admin_list))
        .route(
            "/admin/keys/:provider",
            post(admin_set).delete(admin_delete),
        )
        .route("/admin/providers", post(admin_upsert_provider))
        .fallback(proxy)
        .layer(DefaultBodyLimit::max(max_body))
        .with_state(state)
}

// ─────────────────────────────────────────────────────────────────────────────
// main
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/etc/zer0-gw/gw.toml".to_owned());
    let cfg = GwConfig::load(&path)?;

    if !cfg.listen.starts_with("127.0.0.1") && !cfg.listen.starts_with("[::1]") {
        log_line(
            "warn",
            serde_json::json!({
                "msg": "écoute non-loopback — zer0-gw est conçu pour 127.0.0.1",
                "listen": cfg.listen,
            }),
        );
    }

    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(cfg.limits.connect_timeout_secs))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("zer0-gw/", env!("CARGO_PKG_VERSION")))
        .build()?;

    // Fichier des clés déposées : `keys_file` de gw.toml, sinon keys.managed
    // à côté de gw.toml (keys.env reste réservé aux variables d'env systemd).
    let keys_path = cfg.keys_file.clone().unwrap_or_else(|| {
        std::path::Path::new(&path)
            .parent()
            .map(|d| d.join("keys.managed").to_string_lossy().into_owned())
            .unwrap_or_else(|| "keys.managed".to_string())
    });
    let mut keys = load_keys(&keys_path);
    // Providers ajoutés à chaud (`/admin/providers`) : fichier dédié à côté de
    // gw.toml (gw.toml reste root / lecture seule pour le compte de service).
    let providers_path = std::path::Path::new(&path)
        .parent()
        .map(|d| d.join("providers.managed").to_string_lossy().into_owned())
        .unwrap_or_else(|| "providers.managed".to_string());
    let dynamic = load_managed_providers(&providers_path);
    // Ne gérer que les clés des providers connus (gw.toml + managed) : le reste
    // (variables d'env MAJUSCULES) est laissé au fichier et rechargé par systemd.
    keys.retain(|id, _| cfg.providers.contains_key(id) || dynamic.contains_key(id));

    // Jeton admin : variable d'environnement prioritaire (systemd), sinon gw.toml.
    // Absent → endpoints admin ouverts à tout processus local (comportement
    // historique) : on le dit au démarrage, une fois, en clair.
    let admin_token = std::env::var("ZER0_GW_ADMIN_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| cfg.admin_token.clone().filter(|t| !t.trim().is_empty()));
    if admin_token.is_none() {
        log_line(
            "warn",
            serde_json::json!({
                "msg": "aucun jeton admin : /admin/keys est accessible à tout processus local. \
                        Définis admin_token dans gw.toml (ou ZER0_GW_ADMIN_TOKEN).",
            }),
        );
    }

    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        http,
        windows: Mutex::new(HashMap::new()),
        keys: Mutex::new(keys.clone()),
        keys_path: keys_path.clone(),
        admin_token,
        providers_path: providers_path.clone(),
        dynamic: RwLock::new(dynamic),
    });

    let app = router(state);
    let addr: SocketAddr = cfg.listen.parse().context("listen invalide")?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    log_line(
        "start",
        serde_json::json!({
            "addr": addr.to_string(),
            "providers": cfg.providers.keys().cloned().collect::<Vec<_>>(),
            "keys_path": keys_path,
            "keys_loaded": keys.len(),
        }),
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn lock_recovers_from_a_poisoned_mutex() {
    let m = std::sync::Mutex::new(7u8);
    let _ = std::panic::catch_unwind(|| {
        let _guard = m.lock().unwrap();
        panic!("panic sous verrou");
    });
    // Le mutex est empoisonné : `lock()` doit quand même rendre la valeur.
    assert_eq!(*lock(&m), 7);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_guard_rejects_non_loopback() {
        let peer: SocketAddr = "10.0.0.2:1234".parse().unwrap();
        let hs = HeaderMap::new();
        assert!(admin_guard(peer, &hs, None).is_some());
    }

    #[test]
    fn admin_guard_requires_token_when_configured() {
        let peer: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let hs = HeaderMap::new();
        assert!(admin_guard(peer, &hs, Some("secret")).is_some());
    }

    #[test]
    fn admin_guard_accepts_matching_token() {
        let peer: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let mut hs = HeaderMap::new();
        hs.insert("x-zer0-admin", "secret".parse().unwrap());
        assert!(admin_guard(peer, &hs, Some("secret")).is_none());
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn attribution_headers_are_relayed_not_dropped() {
        // Régression : la passerelle ne relayait que `content-type`/`accept`.
        // Les en-têtes d'attribution posés par l'agent s'arrêtaient donc à la
        // frontière, et OpenRouter affichait « Unknown » pour tout le trafic.
        for name in [
            "http-referer",
            "x-title",
            "x-openrouter-title",
            "x-openrouter-categories",
            "x-session-id",
        ] {
            assert!(
                FORWARDED_HEADERS.contains(&name),
                "{name} doit être relayé vers l'upstream"
            );
        }
    }

    #[test]
    fn incoming_attribution_is_detected() {
        let mut hs = HeaderMap::new();
        assert!(!has_attribution(&hs));
        // `HeaderMap` normalise en minuscules : la casse du client n'importe pas.
        hs.insert("HTTP-Referer", "https://x".parse().unwrap());
        assert!(has_attribution(&hs));
    }

    #[test]
    fn gateway_attribution_is_pinned() {
        // La passerelle ne lie pas la lib (elle détient les clés) : les
        // constantes sont dupliquées. Ce test les fige pour attraper la dérive.
        assert_eq!(
            OPENROUTER_ATTRIBUTION[0],
            ("HTTP-Referer", "https://github.com/Richerrail/zer0gh0st")
        );
        assert_eq!(
            OPENROUTER_ATTRIBUTION[1],
            ("X-OpenRouter-Title", "ZER0|GH0ST")
        );
        assert_eq!(
            OPENROUTER_ATTRIBUTION[2],
            ("X-OpenRouter-Categories", "cli-agent")
        );
    }

    fn pcfg(base: &str, allowed: Option<Vec<&str>>) -> ProviderCfg {
        ProviderCfg {
            base_url: base.to_owned(),
            api_key: None,
            api_key_env: None,
            api_key_query: None,
            allowed_paths: allowed.map(|l| l.into_iter().map(str::to_owned).collect()),
        }
    }

    #[test]
    fn split_provider_ok() {
        assert_eq!(
            split_provider("/openrouter/v1/chat/completions"),
            Some(("openrouter", "v1/chat/completions"))
        );
        assert_eq!(
            split_provider("/local/v1/models"),
            Some(("local", "v1/models"))
        );
    }

    #[test]
    fn split_provider_rejects() {
        // pas de provider → rejet
        assert_eq!(split_provider("/v1/chat/completions"), None);
        // pas de suffixe /v1/ → rejet
        assert_eq!(split_provider("/openrouter/keys"), None);
        assert_eq!(split_provider("/openrouter"), None);
        assert_eq!(split_provider("/"), None);
    }

    #[test]
    fn default_allowlist_is_conservative() {
        let p = pcfg("https://x.example", None);
        assert!(path_allowed(&p, "v1/chat/completions"));
        assert!(path_allowed(&p, "v1/models"));
        assert!(path_allowed(&p, "v1/embeddings")); // mémoire sémantique
        assert!(path_allowed(&p, "v1beta/models")); // Google natif, version-agnostique
        assert!(path_allowed(&p, "v1beta/openai/chat/completions")); // Google OpenAI-compat
        assert!(!path_allowed(&p, "v1/keys"));
        assert!(!path_allowed(&p, "admin/v1/chat/completions"));
        assert!(!path_allowed(&p, "v1/chat/completions/../../secret"));
    }

    #[test]
    fn custom_allowlist_overrides() {
        let p = pcfg("https://x.example", Some(vec!["/v1/embeddings"]));
        assert!(path_allowed(&p, "v1/embeddings"));
        assert!(!path_allowed(&p, "v1/chat/completions"));
    }

    #[test]
    fn rate_window_limits_per_minute() {
        let mut w = HashMap::new();
        assert!(window_allow(&mut w, "openrouter", 2));
        assert!(window_allow(&mut w, "openrouter", 2));
        assert!(!window_allow(&mut w, "openrouter", 2));
        // l'autre provider a son propre compteur
        assert!(window_allow(&mut w, "nvidia", 2));
    }

    #[test]
    fn key_from_env_and_blank_ignored() {
        // Fonction **pure** : pas de mutation d'environnement (course en
        // parallèle → la CI devenait instable).
        // Littéral vide → ignoré.
        assert_eq!(key_from(Some("  "), None), None);
        // Littéral → il prime.
        assert_eq!(
            key_from(Some("sk-test"), Some("sk-env")),
            Some("sk-test".to_owned())
        );
        // Sinon la variable d'environnement.
        assert_eq!(key_from(None, Some("sk-env")), Some("sk-env".to_owned()));
        // Variable vide → ignorée.
        assert_eq!(key_from(None, Some("  ")), None);
    }

    #[test]
    fn config_rejects_bad_base_url() {
        let dir = std::env::temp_dir().join("zer0-gw-test-bad");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("gw.toml");
        std::fs::write(&path, "[providers.x]\nbase_url = \"ftp://non-http\"\n").unwrap();
        assert!(GwConfig::load(path.to_str().unwrap()).is_err());
    }

    #[test]
    fn upstream_url_joins_with_slash() {
        assert_eq!(
            upstream_url("https://integrate.api.nvidia.com", "v1/models", None),
            "https://integrate.api.nvidia.com/v1/models"
        );
        // base avec slash final → un seul slash
        assert_eq!(
            upstream_url(
                "https://openrouter.ai/api/",
                "v1/chat/completions",
                Some("a=1")
            ),
            "https://openrouter.ai/api/v1/chat/completions?a=1"
        );
        // base SANS version → version du sous-chemin conservée
        assert_eq!(
            upstream_url("https://openrouter.ai/api", "v1/models", None),
            "https://openrouter.ai/api/v1/models"
        );
        // base AVEC version (z.ai) → pas de double préfixe
        assert_eq!(
            upstream_url("https://api.z.ai/api/paas/v4", "v1/chat/completions", None),
            "https://api.z.ai/api/paas/v4/chat/completions"
        );
        assert_eq!(
            upstream_url("https://api.z.ai/api/paas/v4", "v1/models", None),
            "https://api.z.ai/api/paas/v4/models"
        );
    }

    #[test]
    fn resolve_key_order_store_env_literal() {
        let mut keys = HashMap::new();
        let mut p = pcfg("https://x.example", None);
        p.api_key = Some("literal".to_owned());
        p.api_key_env = Some("ZGW_UNSET_KEY".to_owned());
        // littéral seul
        assert_eq!(resolve_key(&keys, "x", &p), Some("literal".to_owned()));
        // dépôt admin prioritaire
        keys.insert("x".to_owned(), "deposed".to_owned());
        assert_eq!(resolve_key(&keys, "x", &p), Some("deposed".to_owned()));
    }

    #[test]
    fn save_and_load_keys_roundtrip_and_remove() {
        let dir = std::env::temp_dir().join("zer0-gw-test-keys");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("keys.managed");

        let mut keys = HashMap::new();
        keys.insert("openrouter".to_owned(), "sk-test".to_owned());
        keys.insert("nvidia".to_owned(), "nvapi-test".to_owned());
        save_keys(path.to_str().unwrap(), &keys).unwrap();

        let reloaded = load_keys(path.to_str().unwrap());
        assert_eq!(
            reloaded.get("openrouter").map(String::as_str),
            Some("sk-test")
        );
        assert_eq!(
            reloaded.get("nvidia").map(String::as_str),
            Some("nvapi-test")
        );

        // Retrait : la clé doit disparaître du fichier (fichier 100 % géré).
        keys.remove("openrouter");
        save_keys(path.to_str().unwrap(), &keys).unwrap();
        let reloaded = load_keys(path.to_str().unwrap());
        assert!(
            !reloaded.contains_key("openrouter"),
            "clé retirée encore présente"
        );
        assert_eq!(
            reloaded.get("nvidia").map(String::as_str),
            Some("nvapi-test")
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# Clés déposées"));
    }
}
