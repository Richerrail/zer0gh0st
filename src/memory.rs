use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config;
use crate::http_client;
use crate::providers;
use crate::util::cosine;

/// One persistent memory entry. Always stored as `untrusted`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub text: String,
    /// Optional query that makes this entry honestly testable later.
    #[serde(default)]
    pub trigger: Option<String>,
    /// Which embedder produced `vector` (never mixed silently).
    #[serde(default)]
    pub embedder: Option<String>,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    pub trust: String,
    pub created_at: u64,
    #[serde(default)]
    pub tags: Vec<String>,
}

pub fn store_path() -> PathBuf {
    config::data_dir().join("memory.jsonl")
}

pub fn load() -> Vec<MemoryEntry> {
    let p = store_path();
    // Fichiers courants : lecture complète (plus rapide). Gros fichiers :
    // streaming avec buffer réutilisé pour borner le pic mémoire, au prix
    // d'environ 15-20 % de temps sur la lecture initiale (puis cache).
    const STREAM_ABOVE: u64 = 8 * 1024 * 1024;
    let stream = std::fs::metadata(&p)
        .map(|m| m.len() >= STREAM_ABOVE)
        .unwrap_or(false);
    if !stream {
        let Ok(s) = std::fs::read_to_string(&p) else {
            return Vec::new();
        };
        return s
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
    }
    let Ok(f) = std::fs::File::open(&p) else {
        return Vec::new();
    };
    parse_lines_stream(BufReader::new(f))
}

/// Parse un flux JSONL avec **un seul buffer réutilisé** (pas d'allocation par
/// ligne, pas de fichier entier en mémoire).
fn parse_lines_stream<R: BufRead>(mut reader: R) -> Vec<MemoryEntry> {
    let mut buf: Vec<u8> = Vec::with_capacity(4 * 1024);
    let mut out = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Ok(e) = serde_json::from_str::<MemoryEntry>(line) {
                    out.push(e);
                }
            }
            Err(_) => break,
        }
    }
    out
}

/// Cache des entrées parsées, invalidé par `(mtime, taille)` du JSONL.
struct LoadCache {
    stamp: (u64, u64),
    entries: Arc<Vec<MemoryEntry>>,
}

static LOAD_CACHE: OnceLock<Mutex<Option<LoadCache>>> = OnceLock::new();

fn load_cache() -> &'static Mutex<Option<LoadCache>> {
    LOAD_CACHE.get_or_init(|| Mutex::new(None))
}

fn invalidate_cache() {
    if let Ok(mut guard) = load_cache().lock() {
        *guard = None;
    }
}

fn file_stamp() -> Option<(u64, u64)> {
    let meta = std::fs::metadata(store_path()).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((mtime, meta.len()))
}

/// Version mémorisée pour la recherche : évite de relire/parser le JSONL à
/// chaque `memory_search`. Les écritures invalident explicitement le cache.
fn load_cached() -> Arc<Vec<MemoryEntry>> {
    let stamp = file_stamp();
    if let Some(stamp) = stamp {
        if let Ok(guard) = load_cache().lock() {
            if let Some(cache) = &*guard {
                if cache.stamp == stamp {
                    return cache.entries.clone();
                }
            }
        }
    }
    let entries = Arc::new(load());
    if let Some(stamp) = stamp {
        if let Ok(mut guard) = load_cache().lock() {
            *guard = Some(LoadCache {
                stamp,
                entries: entries.clone(),
            });
        }
    }
    entries
}

/// Entrées partagées via le cache. Lecture seule : le `Arc` évite de reparser
/// le JSONL et partage la même copie entre appelants.
pub fn cached_entries() -> Arc<Vec<MemoryEntry>> {
    load_cached()
}

fn rewrite(entries: &[MemoryEntry]) -> Result<()> {
    let p = store_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Écriture incrémentale et **atomique** : un fichier temporaire, sync, puis
    // `rename`. Une coupure laisse l'ancienne mémoire intacte.
    let tmp = p.with_extension("jsonl.tmp");
    {
        let mut w = BufWriter::new(std::fs::File::create(&tmp)?);
        for e in entries {
            serde_json::to_writer(&mut w, e)?;
            w.write_all(b"\n")?;
        }
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    // La memoire contient des faits durables : lisible par le proprietaire.
    crate::platform::restrict_permissions(&tmp, false)?;
    if let Err(e) = std::fs::rename(&tmp, &p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    invalidate_cache();
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateOutcome {
    pub found: bool,
    pub reembedded: bool,
    pub degraded_reason: Option<String>,
}

/// Corrige une entrée existante. Ré-embedding seulement si le texte change.
pub async fn update(
    id: &str,
    text: Option<String>,
    trigger: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<UpdateOutcome> {
    let mut entries = load();
    let Some(idx) = entries.iter().position(|e| e.id == id) else {
        return Ok(UpdateOutcome {
            found: false,
            reembedded: false,
            degraded_reason: None,
        });
    };

    let mut reembedded = false;
    let mut reason = None;
    if let Some(t) = text {
        let t = t.trim().to_string();
        if t.is_empty() {
            return Err(anyhow!("texte vide"));
        }
        if t != entries[idx].text {
            entries[idx].text = t;
            match embedder_id() {
                Some(embedder) => match embed(&entries[idx].text).await {
                    Ok(v) => {
                        entries[idx].vector = Some(v);
                        entries[idx].embedder = Some(embedder);
                        reembedded = true;
                    }
                    Err(e) => {
                        entries[idx].vector = None;
                        entries[idx].embedder = None;
                        reason = Some(format!("embedding échoué: {e}"));
                    }
                },
                None => {
                    entries[idx].vector = None;
                    entries[idx].embedder = None;
                    reason = Some("aucun embedder configuré".into());
                }
            }
        }
    }
    if let Some(t) = trigger {
        entries[idx].trigger = if t.trim().is_empty() {
            None
        } else {
            Some(t.trim().to_string())
        };
    }
    if let Some(t) = tags {
        entries[idx].tags = t;
    }
    rewrite(&entries)?;
    Ok(UpdateOutcome {
        found: true,
        reembedded,
        degraded_reason: reason,
    })
}

/// Delete one entry. Returns true if it existed.
pub fn forget(id: &str) -> Result<bool> {
    let entries = load();
    let before = entries.len();
    let kept: Vec<MemoryEntry> = entries.into_iter().filter(|e| e.id != id).collect();
    let removed = kept.len() != before;
    if removed {
        rewrite(&kept)?;
    }
    Ok(removed)
}

/// Delete all entries.
pub fn clear() -> Result<()> {
    rewrite(&[])
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("m{nanos:x}")
}

fn append(e: &MemoryEntry) -> Result<()> {
    let p = store_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(&p)?;
    writeln!(f, "{}", serde_json::to_string(e)?)?;
    invalidate_cache();
    Ok(())
}

// ---------------------------------------------------------------- embeddings

/// Configured embedder id, e.g. `local/bge-m3` — or `None` if unset.
pub fn embedder_id() -> Option<String> {
    let g = config::load_global_arc();
    let e = g.embeddings.clone()?;
    let provider = e.provider?;
    let model = e.model?;
    Some(format!("{provider}/{model}"))
}

/// Résout l'endpoint d'embedding : (modèle, base_url, clé).
async fn embedding_target_common(ensure_local: bool) -> Result<(String, String, Option<String>)> {
    let g = config::load_global_arc();
    let e = g
        .embeddings
        .clone()
        .ok_or_else(|| anyhow!("aucun embedder configuré"))?;
    let provider_id = e
        .provider
        .ok_or_else(|| anyhow!("provider d'embedding manquant"))?;
    let model = e
        .model
        .ok_or_else(|| anyhow!("modèle d'embedding manquant"))?;
    let provider =
        providers::find(&provider_id).ok_or_else(|| anyhow!("provider inconnu: {provider_id}"))?;
    // Embedder local : le serveur (llama-server --embeddings) est démarré à la
    // demande pour l'ingestion. Sur le chemin de **recherche**, on ne démarre
    // pas : on teste une disponibilité rapide et mémorisée, sinon on retombe
    // en FTS sans payer 1,2 s par message.
    if provider.id == "local-embed" {
        if ensure_local {
            crate::local::ensure_embed(Some(&model)).await?;
        } else if !crate::local::embed_available().await {
            return Err(anyhow!("serveur d'embedding local indisponible"));
        }
    }
    // Même transport que le chat : passerelle si elle tourne (clé jamais dans
    // l'agent), sinon direct. Sinon l'embedding partait en direct → 401.
    let (base_url, key) = config::endpoint_for(&provider);
    Ok((model, base_url, key))
}

async fn embedding_target() -> Result<(String, String, Option<String>)> {
    embedding_target_common(true).await
}

async fn embedding_target_search() -> Result<(String, String, Option<String>)> {
    embedding_target_common(false).await
}

/// Vrai si le modele cible est servi par le `llama-server` local.
///
/// `local-embed/...` est le prefixe pose par `zer0 embeddings set local-embed`.
/// On teste aussi le nom court, au cas ou le prefixe serait absent.
fn is_local_embedder(model: &str) -> bool {
    let m = model.trim();
    m.starts_with("local-embed/")
        || m.starts_with("local/")
        || m == "bge-m3"
        || m.starts_with("bge-m3")
}

/// Normalise un texte pour l'embedder **local** (llama-server).
///
/// Constat mesure sur `llama-server` b13004 et b13024 : `POST /v1/embeddings`
/// renvoie `500 invalid unordered_map<K, T> key` des que le texte contient un
/// blanc vertical (`\n`, `\r`, `\t`) ou l'un des caracteres absents du
/// vocabulaire du modele (`\u{2026}` ellipsis, `\u{00b2}` carre). Verifie
/// avec curl : le defaut est dans le serveur, pas dans zer0.
///
/// On remplace donc ces caracteres par un equivalent ASCII avant l'appel. Le
/// texte stocke dans `knowledge` reste **intact** : seule la requete
/// d'embedding est normalisee. Les providers distants ne sont pas touches.
pub fn sanitize_for_local_embedder(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_sanitize) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        push_ascii_fallback(&mut out, ch, false);
    }
    Cow::Owned(collapse_spaces(&out))
}

/// Vrai si le caractere doit etre remplace avant l'appel a l'embedder local.
///
/// Liste mesuree sur `llama-server` b13004 : blancs verticaux, espaces
/// Unicode, exposants, indices, fractions, prime, ellipsis, TM.
fn needs_sanitize(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\t' | '\u{0b}' | '\u{0c}'
            | '\u{00a0}' | '\u{1680}' | '\u{180e}'
            | '\u{2000}'..='\u{200d}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
            | '\u{00aa}' | '\u{00ba}' | '\u{00b2}' | '\u{00b3}' | '\u{00b4}' | '\u{00b9}'
            | '\u{00bc}' | '\u{00bd}' | '\u{00be}'
            | '\u{02dc}' | '\u{2011}' | '\u{2026}' | '\u{2033}' | '\u{2034}' | '\u{2122}'
            | '\u{2153}' | '\u{2154}'
            | '\u{2070}'..='\u{207c}'
            | '\u{2080}'..='\u{2082}'
    )
}

/// Ecrit `ch` dans `out`, avec un equivalent ASCII si le serveur le refuse.
///
/// En mode `strict`, tout caractere non-ASCII sans equivalence connue devient
/// `?`. Sinon il est conserve tel quel.
fn push_ascii_fallback(out: &mut String, ch: char, strict: bool) {
    let before = out.len();
    match ch {
        '\n'
        | '\r'
        | '\t'
        | '\u{0b}'
        | '\u{0c}'
        | '\u{00a0}'
        | '\u{1680}'
        | '\u{180e}'
        | '\u{2000}'..='\u{200d}'
        | '\u{2028}'
        | '\u{2029}'
        | '\u{202f}'
        | '\u{205f}'
        | '\u{3000}'
        | '\u{feff}' => out.push(' '),
        '\u{00aa}' => out.push('a'),
        '\u{00ba}' => out.push('o'),
        '\u{00b2}' => out.push('2'),
        '\u{00b3}' => out.push('3'),
        '\u{00b9}' => out.push('1'),
        '\u{00b4}' => out.push('\''),
        '\u{00bc}' => out.push_str("1/4"),
        '\u{00bd}' => out.push_str("1/2"),
        '\u{00be}' => out.push_str("3/4"),
        '\u{02dc}' => out.push('~'),
        '\u{2011}' => out.push('-'),
        '\u{2026}' => out.push_str("..."),
        '\u{2033}' => out.push('"'),
        '\u{2034}' => out.push_str("'''"),
        '\u{2122}' => out.push_str("(TM)"),
        '\u{2153}' => out.push_str("1/3"),
        '\u{2154}' => out.push_str("2/3"),
        '\u{2070}' => out.push('0'),
        '\u{2074}'..='\u{2079}' => {
            let digit = (ch as u32 - 0x2074 + 4) as u8;
            out.push((b'0' + digit) as char);
        }
        '\u{207a}' => out.push('+'),
        '\u{207b}' => out.push('-'),
        '\u{207c}' => out.push('='),
        '\u{2080}' => out.push('0'),
        '\u{2081}' => out.push('1'),
        '\u{2082}' => out.push('2'),
        _ => {}
    }
    if out.len() == before {
        if strict && !ch.is_ascii() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
}

/// Compacte les espaces multiples crees par la substitution.
fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(ch);
    }
    out
}

/// Version stricte : tout caractere non-ASCII est remplace. Utilisee en dernier
/// recours si le serveur local refuse encore la requete normalisee.
pub fn sanitize_ascii_strict(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        push_ascii_fallback(&mut out, ch, true);
    }
    collapse_spaces(&out)
}

/// Nombre de retries sur erreurs transitoires (0 = désactivé).
fn embed_retry_max() -> u32 {
    crate::util::env_u64("ZER0_EMBED_RETRY_MAX", 3, 0).min(6) as u32
}

/// Call an OpenAI-compatible `/embeddings` endpoint (peut démarrer l'embedder local).
pub async fn embed(text: &str) -> Result<Vec<f32>> {
    let target = embedding_target().await?;
    embed_with_target(text, target).await
}

/// Cache LRU borné des vecteurs de **requêtes** (pas les chunks).
///
/// Une requête déjà vue (retry, renvoi, outil) ne rappelle pas l'embedder :
/// utile quand la veille l'a arrêté. 128 × 1024 f32 ≈ 512 Kio.
const QUERY_EMBED_CACHE_MAX: usize = 128;

struct QueryEmbedCache {
    /// (embedder, sha256(texte), vecteur)
    entries: VecDeque<(String, String, Vec<f32>)>,
}

static QUERY_EMBED_CACHE: std::sync::OnceLock<std::sync::Mutex<QueryEmbedCache>> =
    std::sync::OnceLock::new();

fn query_embed_cache() -> &'static std::sync::Mutex<QueryEmbedCache> {
    QUERY_EMBED_CACHE.get_or_init(|| {
        std::sync::Mutex::new(QueryEmbedCache {
            entries: VecDeque::new(),
        })
    })
}

fn text_hash(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    format!("{:x}", h.finalize())
}

fn query_cache_get(embedder: &str, hash: &str) -> Option<Vec<f32>> {
    let mut cache = query_embed_cache().lock().ok()?;
    let pos = cache
        .entries
        .iter()
        .position(|(e, h, _)| e == embedder && h == hash)?;
    let entry = cache.entries.remove(pos)?;
    let vector = entry.2.clone();
    cache.entries.push_front(entry);
    Some(vector)
}

fn query_cache_put(embedder: &str, hash: String, vector: &[f32]) {
    if let Ok(mut cache) = query_embed_cache().lock() {
        cache
            .entries
            .retain(|(e, h, _)| !(e == embedder && h == &hash));
        cache
            .entries
            .push_front((embedder.to_string(), hash, vector.to_vec()));
        while cache.entries.len() > QUERY_EMBED_CACHE_MAX {
            cache.entries.pop_back();
        }
    }
}

/// Embedding d'une **requête de recherche** : ne démarre jamais le serveur
/// local et échoue vite s'il est absent, pour laisser le repli FTS.
pub async fn embed_for_search(text: &str) -> Result<Vec<f32>> {
    let embedder = embedder_id();
    let hash = embedder.as_ref().map(|_| text_hash(text));
    if let (Some(e), Some(h)) = (embedder.as_deref(), hash.as_deref()) {
        if let Some(vector) = query_cache_get(e, h) {
            return Ok(vector);
        }
    }
    let target = embedding_target_search().await?;
    let vector = embed_with_target(text, target).await?;
    if let (Some(e), Some(h)) = (embedder.as_deref(), hash) {
        query_cache_put(e, h, &vector);
    }
    Ok(vector)
}

/// POSTe un corps `{"model":…,"input":…}` sur `{base}/embeddings`.
async fn post_embeddings(
    url: &str,
    model: &str,
    key: &Option<String>,
    input: &serde_json::Value,
) -> Result<reqwest::Response> {
    let body = serde_json::json!({ "model": model, "input": input });
    http_client::send_with_retry(
        || {
            let mut req = http_client::HTTP_CLIENT.post(url).json(&body);
            if let Some(k) = key {
                req = req.bearer_auth(k.as_str());
            }
            req
        },
        embed_retry_max(),
    )
    .await
    .map_err(anyhow::Error::from)
}

async fn embed_with_target(
    text: &str,
    (model, base_url, key): (String, String, Option<String>),
) -> Result<Vec<f32>> {
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    // llama-server local casse sur les blancs verticaux et quelques caracteres
    // hors vocabulaire : on normalise la requete, pas le texte stocke.
    let local = is_local_embedder(&model);
    let payload = if local {
        sanitize_for_local_embedder(text).into_owned()
    } else {
        text.to_string()
    };
    let mut resp = post_embeddings(&url, &model, &key, &serde_json::json!(payload)).await?;
    if local && !resp.status().is_success() {
        // Dernier recours : ASCII strict, pour ne pas perdre le chunk.
        let strict = sanitize_ascii_strict(text);
        resp = post_embeddings(&url, &model, &key, &serde_json::json!(strict)).await?;
    }
    if !resp.status().is_success() {
        let st = resp.status();
        let t = resp.text().await.unwrap_or_default();
        return Err(anyhow!(
            "embeddings {st}: {}",
            t.chars().take(160).collect::<String>()
        ));
    }
    let v: serde_json::Value = resp.json().await?;
    let arr = v["data"][0]["embedding"]
        .as_array()
        .ok_or_else(|| anyhow!("réponse d'embedding invalide"))?;
    Ok(arr
        .iter()
        .filter_map(|x| x.as_f64().map(|f| f as f32))
        .collect())
}

/// Embeddings de plusieurs textes en **une seule requête** (`input` tableau).
///
/// Beaucoup de providers OpenAI-compatibles acceptent un tableau ; cela évite
/// un aller-retour HTTP par chunk. L'ordre est reconstruit via `index` (ou la
/// position) et vérifié contre la taille demandée.
pub async fn embed_batch(texts: &[String]) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let (model, base_url, key) = embedding_target().await?;
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    // Meme normalisation que `embed` : le serveur local refuse les blancs
    // verticaux et quelques caracteres hors vocabulaire.
    let local = is_local_embedder(&model);
    let payload: Vec<String> = if local {
        texts
            .iter()
            .map(|t| sanitize_for_local_embedder(t).into_owned())
            .collect()
    } else {
        texts.to_vec()
    };
    let mut resp = post_embeddings(&url, &model, &key, &serde_json::json!(payload)).await?;
    if local && !resp.status().is_success() {
        // Dernier recours : ASCII strict, pour ne pas perdre les chunks.
        let strict: Vec<String> = texts.iter().map(|t| sanitize_ascii_strict(t)).collect();
        resp = post_embeddings(&url, &model, &key, &serde_json::json!(strict)).await?;
    }
    if !resp.status().is_success() {
        let st = resp.status();
        let t = resp.text().await.unwrap_or_default();
        return Err(anyhow!(
            "embeddings {st}: {}",
            t.chars().take(160).collect::<String>()
        ));
    }
    let v: serde_json::Value = resp.json().await?;
    let arr = v["data"]
        .as_array()
        .ok_or_else(|| anyhow!("réponse d'embedding invalide"))?;
    if arr.len() != texts.len() {
        bail!(
            "réponse d'embedding incomplète : {} vecteur(s) pour {} texte(s)",
            arr.len(),
            texts.len()
        );
    }
    let mut out: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
    for (position, item) in arr.iter().enumerate() {
        let index = item["index"]
            .as_u64()
            .map(|i| i as usize)
            .unwrap_or(position);
        if index >= out.len() {
            bail!("index d'embedding hors bornes : {index}");
        }
        let embedding = item["embedding"]
            .as_array()
            .ok_or_else(|| anyhow!("réponse d'embedding invalide"))?;
        out[index] = Some(
            embedding
                .iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect(),
        );
    }
    out.into_iter()
        .map(|v| v.ok_or_else(|| anyhow!("réponse d'embedding incomplète")))
        .collect()
}

// --------------------------------------------------------------------- save

#[derive(Debug, Clone, Serialize)]
pub struct SaveOutcome {
    pub id: String,
    pub embedded: bool,
    pub embedder: Option<String>,
    pub probeable: bool,
    pub trust: String,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
}

pub async fn save(text: &str, trigger: Option<String>, tags: Vec<String>) -> Result<SaveOutcome> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(anyhow!("texte vide"));
    }

    let embedder = embedder_id();
    let mut degraded = true;
    let mut reason: Option<String>;

    let vector = match &embedder {
        Some(_) => match embed(&text).await {
            Ok(v) => {
                degraded = false;
                reason = None;
                Some(v)
            }
            Err(e) => {
                reason = Some(format!("embedding échoué: {e}"));
                None
            }
        },
        None => {
            reason = Some("aucun embedder configuré".into());
            None
        }
    };
    if vector.is_none() && reason.is_none() {
        reason = Some("vecteur absent".into());
    }

    let entry = MemoryEntry {
        id: new_id(),
        text,
        trigger: trigger.filter(|t| !t.trim().is_empty()),
        embedder: if vector.is_some() { embedder } else { None },
        vector,
        trust: "untrusted".into(),
        created_at: now(),
        tags,
    };
    // Écriture du JSONL hors du runtime async.
    let to_write = entry.clone();
    tokio::task::spawn_blocking(move || append(&to_write))
        .await
        .map_err(|e| anyhow!("écriture mémoire interrompue: {e}"))??;

    Ok(SaveOutcome {
        id: entry.id,
        embedded: entry.vector.is_some(),
        embedder: entry.embedder,
        probeable: entry.trigger.is_some(),
        trust: entry.trust,
        degraded,
        degraded_reason: reason,
    })
}

// ------------------------------------------------------------------- search

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub id: String,
    pub text: String,
    pub score: f32,
    pub embedder: Option<String>,
    pub trigger: Option<String>,
    pub trust: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    pub total: usize,
    pub probeable: usize,
    pub probed: usize,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
    pub ranking_meaningful: bool,
    pub trust_enforced: bool,
    pub embedders_seen: Vec<String>,
}

/// Classe deux entrées mémoire par score décroissant (tie-break par id).
fn rank_by_score(a: &(f32, &MemoryEntry), b: &(f32, &MemoryEntry)) -> std::cmp::Ordering {
    b.0.partial_cmp(&a.0)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.1.id.cmp(&b.1.id))
}

pub async fn search(query: &str, k: usize) -> SearchOutcome {
    // `load_cached()` parse le JSONL hors du worker async ; le cache évite de
    // relire tout le fichier à chaque `memory_search`.
    let entries = tokio::task::spawn_blocking(load_cached)
        .await
        .unwrap_or_default();
    let total = entries.len();
    let probeable = entries.iter().filter(|e| e.trigger.is_some()).count();

    let mut seen: Vec<&str> = entries
        .iter()
        .filter_map(|e| e.embedder.as_deref())
        .collect();
    seen.sort_unstable();
    seen.dedup();
    let embedders_seen: Vec<String> = seen.into_iter().map(str::to_string).collect();

    let query_embedder = embedder_id();
    let mut degraded = false;
    let mut reason: Option<String> = None;
    let mut ranking_meaningful = false;
    let mut hits: Vec<Hit> = Vec::new();
    let mut used_vectors = false;

    if let Some(qe) = &query_embedder {
        match embed_for_search(query).await {
            Ok(qv) => {
                used_vectors = true;
                let mut scored: Vec<(f32, &MemoryEntry)> = entries
                    .iter()
                    .filter(|e| e.embedder.as_deref() == Some(qe.as_str()) && e.vector.is_some())
                    .map(|e| (cosine(&qv, e.vector.as_ref().unwrap()), e))
                    .collect();
                if k == 0 {
                    scored.clear();
                } else if scored.len() > k {
                    scored.select_nth_unstable_by(k, rank_by_score);
                    scored.truncate(k);
                }
                scored.sort_by(rank_by_score);
                hits = scored
                    .into_iter()
                    .take(k)
                    .map(|(s, e)| Hit {
                        id: e.id.clone(),
                        text: e.text.clone(),
                        score: s,
                        embedder: e.embedder.clone(),
                        trigger: e.trigger.clone(),
                        trust: e.trust.clone(),
                    })
                    .collect();

                // Ranking is only meaningful within one embedding space.
                let mismatched = entries
                    .iter()
                    .any(|e| e.vector.is_some() && e.embedder.as_deref() != Some(qe.as_str()));
                ranking_meaningful = !mismatched;
                if mismatched {
                    degraded = true;
                    reason = Some(
                        "vecteurs de plusieurs modèles d'embedding → classement inter-espaces non significatif"
                            .into(),
                    );
                }
            }
            Err(e) => {
                degraded = true;
                reason = Some(format!("embedding de la requête échoué: {e}"));
            }
        }
    } else {
        degraded = true;
        reason = Some("aucun embedder configuré → recherche par sous-chaîne".into());
    }

    if !used_vectors {
        let q = query.to_ascii_lowercase();
        let mut scored: Vec<(f32, &MemoryEntry)> = entries
            .iter()
            .filter(|e| e.text.to_ascii_lowercase().contains(&q))
            .map(|e| (1.0, e))
            .collect();
        if k == 0 {
            scored.clear();
        } else if scored.len() > k {
            scored.select_nth_unstable_by(k, rank_by_score);
            scored.truncate(k);
        }
        scored.sort_by(rank_by_score);
        hits = scored
            .into_iter()
            .take(k)
            .map(|(s, e)| Hit {
                id: e.id.clone(),
                text: e.text.clone(),
                score: s,
                embedder: e.embedder.clone(),
                trigger: e.trigger.clone(),
                trust: e.trust.clone(),
            })
            .collect();
        ranking_meaningful = false;
    }

    SearchOutcome {
        hits,
        total,
        probeable,
        probed: 0,
        degraded,
        degraded_reason: reason,
        ranking_meaningful,
        trust_enforced: false,
        embedders_seen,
    }
}

/// Human-readable honesty header for a search result.
pub fn format_outcome(o: &SearchOutcome) -> String {
    let mut s = format!(
        "Mémoire — {} résultat(s) / {} entrée(s)\n",
        o.hits.len(),
        o.total
    );
    s.push_str(&format!(
        "  degraded            : {}{}\n",
        o.degraded,
        o.degraded_reason
            .as_ref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    ));
    s.push_str(&format!(
        "  ranking_meaningful  : {}\n",
        o.ranking_meaningful
    ));
    s.push_str(&format!(
        "  trust_enforced      : {} (toutes les entrées = untrusted)\n",
        o.trust_enforced
    ));
    s.push_str(&format!(
        "  testables/probées/total : {}/{}/{}\n",
        o.probeable, o.probed, o.total
    ));
    if !o.embedders_seen.is_empty() {
        s.push_str(&format!(
            "  embedders           : {}\n",
            o.embedders_seen.join(", ")
        ));
    }
    if o.hits.is_empty() {
        s.push_str("  (aucun résultat)");
    }
    for h in &o.hits {
        let trig = if h.trigger.is_some() {
            " · testable"
        } else {
            ""
        };
        s.push_str(&format!(
            "\n  [{:.2}] {}{}  · {}\n      {}\n",
            h.score,
            h.id,
            trig,
            h.trust,
            h.text.replace('\n', " ")
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            text: text.to_string(),
            trigger: None,
            embedder: None,
            vector: None,
            trust: "untrusted".into(),
            created_at: 1,
            tags: vec![],
        }
    }

    #[test]
    fn parse_lines_stream_ignore_les_lignes_invalides() {
        let line = serde_json::to_string(&entry("a", "bonjour")).unwrap();
        let data = format!("{line}\n\npas du json\n{line}\r\n");
        let got = parse_lines_stream(std::io::Cursor::new(data));
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "a");
        assert_eq!(got[1].text, "bonjour");
    }

    #[test]
    fn query_cache_is_bounded_and_reuses_vectors() {
        query_cache_put("test-embedder", "hash-a".into(), &[1.0, 2.0]);
        assert_eq!(
            query_cache_get("test-embedder", "hash-a"),
            Some(vec![1.0, 2.0])
        );
        assert_eq!(query_cache_get("test-embedder", "absent"), None);

        for i in 0..(QUERY_EMBED_CACHE_MAX + 8) {
            query_cache_put("test-embedder", format!("k{i}"), &[i as f32]);
        }
        let len = query_embed_cache().lock().unwrap().entries.len();
        assert!(len <= QUERY_EMBED_CACHE_MAX, "cache non borne: {len}");
    }

    #[test]
    fn sanitize_remplace_les_caracteres_refuses_par_llama_server() {
        let input = "a\u{00a0}b\u{200a}c\u{00b2}d\u{2026}e\u{200b}f\u{feff}g";
        let out = sanitize_for_local_embedder(input);
        assert!(out.is_ascii(), "non ASCII restant: {out:?}");
        assert_eq!(out, "a b c2d...e f g");
    }

    #[test]
    fn sanitize_laisse_le_texte_propre_intact() {
        let input = "Amdahl law: speedup = 1/(1-p)";
        assert!(matches!(
            sanitize_for_local_embedder(input),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn sanitize_strict_force_l_ascii() {
        let out = sanitize_ascii_strict("caf\u{00e9} \u{4e2d}\u{6587}");
        assert!(out.is_ascii(), "non ASCII restant: {out:?}");
        assert!(out.starts_with("caf"));
    }
}
