//! Persistance de session « en flux » (brief PERSISTANCE.md).
//!
//! Append-only JSONL + `meta.json` atomique + rejeu d'événements. Chaque
//! événement est écrit et flushé immédiatement : un crash ne perd au pire que
//! le dernier événement. Aucun secret en clair (redaction à l'écriture).
//!
//! Module additif, sans dépendance nouvelle (std + serde/serde_json/chrono).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub mod redact;
pub use redact::redact;

/// Version du schéma courant.
pub const SCHEMA_VERSION: u32 = 1;

/// Raison de fin de session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    Clean,
    Crash,
    Killed,
    Error,
}

/// Issue d'un tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolOutcome {
    Done,
    Failed,
    Blocked,
}

/// Métadonnées résumées (pour `--list` sans rejeu).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub schema_version: u32,
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub ended_at: Option<String>,
    pub end_reason: EndReason,
    pub workspace: String,
    pub branch: String,
    pub user: String,
    pub safe_mode: bool,
    pub model: String,
    pub tool_call_count: u32,
    pub message_count: u32,
    pub bytes_transcript: u64,
    /// Cout cumule de la session en USD, d'apres les `UiEvent::Usage`.
    /// Persiste pour que la reprise (`--continue`) retablisse le total.
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Événement de transcript (un par ligne, append-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionEvent {
    Header {
        schema_version: u32,
        session_id: String,
        created_at: String,
        workspace: String,
        branch: String,
        user: String,
        model: String,
    },
    Message {
        ts: String,
        role: String,
        content: String,
    },
    ToolCallProposed {
        ts: String,
        id: String,
        verb: String,
        target: String,
        risk: String,
        args_preview: Vec<String>,
        scope: Option<String>,
        cwd: Option<String>,
    },
    ToolCallAwaitingConfirmation {
        ts: String,
        id: String,
    },
    ToolCallConfirmed {
        ts: String,
        id: String,
        dry_run: bool,
    },
    ToolCallCancelled {
        ts: String,
        id: String,
    },
    ToolCallStarted {
        ts: String,
        id: String,
    },
    ToolCallFinished {
        ts: String,
        id: String,
        outcome: ToolOutcome,
        duration_ms: u64,
        stdout_tail: Option<String>,
        stderr_tail: Option<String>,
    },
    PermissionChanged {
        ts: String,
        kind: String,
        policy: String,
    },
    Note {
        ts: String,
        content: String,
    },
    Closed {
        ts: String,
        reason: EndReason,
    },
}

/// Racine des sessions (XDG, portable).
pub fn session_dir_root() -> PathBuf {
    if let Ok(x) = std::env::var("ZER0GH0ST_STATE_DIR") {
        return PathBuf::from(x);
    }
    dirs::state_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"))
        .join("zer0gh0st/sessions")
}

/// Écriture append-only avec flush immédiat.
pub struct TranscriptWriter {
    file: BufWriter<File>,
    #[allow(dead_code)]
    path: PathBuf,
}

impl TranscriptWriter {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: BufWriter::new(file),
            path: path.to_path_buf(),
        })
    }

    pub fn append(&mut self, event: &SessionEvent) -> io::Result<()> {
        let line = serde_json::to_string(event)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.file.flush()?;
        if std::env::var("ZER0GH0ST_FSYNC").is_ok() {
            self.file.get_ref().sync_data()?;
        }
        Ok(())
    }
}

/// Écriture atomique de `meta.json` (temp + rename).
pub fn write_meta_atomic(path: &Path, meta: &SessionMeta) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".meta.{}.tmp", meta.id));
    let data = serde_json::to_string_pretty(meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Charge les événements, tolérant une dernière ligne tronquée (crash).
/// Retourne `(events, truncated)`.
pub fn load_events(path: &Path) -> io::Result<(Vec<SessionEvent>, bool)> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let lines: Vec<io::Result<String>> = reader.lines().collect();
    let last = lines.len().saturating_sub(1);
    let mut events = Vec::new();
    let mut truncated = false;
    for (i, line) in lines.into_iter().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEvent>(&line) {
            Ok(ev) => events.push(ev),
            Err(_) if i == last => {
                truncated = true;
                break;
            }
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
        }
    }
    Ok((events, truncated))
}

/// État minimal reconstruit par rejeu.
#[derive(Debug, Default)]
pub struct ReplayState {
    pub workspace: String,
    pub branch: String,
    pub user: String,
    pub model: String,
    pub safe_mode: bool,
    /// Statut final par id de tool call : "done" | "failed" | "blocked" | "running".
    pub tool_status: Vec<(String, String)>,
    pub message_count: u32,
    /// Messages rejoués (role, content) pour réafficher le transcript.
    pub messages: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct ReplayResult {
    pub state: ReplayState,
    pub warnings: Vec<String>,
    pub truncated: bool,
    /// Metadonnees de la session, si `meta.json` est lisible. Permet de
    /// restaurer le cout cumule a la reprise.
    pub meta: Option<SessionMeta>,
}

/// Rejoue les événements pour reconstruire l'état.
pub fn replay(events: &[SessionEvent]) -> ReplayResult {
    let mut state = ReplayState::default();
    let mut warnings = Vec::new();
    let mut status: Vec<(String, String)> = Vec::new();

    for ev in events {
        match ev {
            SessionEvent::Header {
                workspace,
                branch,
                user,
                model,
                ..
            } => {
                state.workspace = workspace.clone();
                state.branch = branch.clone();
                state.user = user.clone();
                state.model = model.clone();
            }
            SessionEvent::Message { role, content, .. } => {
                state.message_count += 1;
                state.messages.push((role.clone(), redact(content)));
            }
            SessionEvent::ToolCallProposed { id, .. } => {
                status.push((id.clone(), "pending".into()));
            }
            SessionEvent::ToolCallStarted { id, .. } => {
                set_status(&mut status, id, "running");
            }
            SessionEvent::ToolCallFinished {
                id,
                outcome,
                duration_ms,
                ..
            } => {
                let s = match outcome {
                    ToolOutcome::Done => format!("done:{duration_ms}"),
                    ToolOutcome::Failed => "failed".into(),
                    ToolOutcome::Blocked => "blocked".into(),
                };
                set_status(&mut status, id, &s);
            }
            SessionEvent::ToolCallCancelled { id, .. } => {
                set_status(&mut status, id, "blocked");
            }
            _ => {}
        }
    }

    // Un tool call resté "running" après rejeu = interrompu par un crash.
    for (id, s) in status.iter_mut() {
        if s == "running" {
            *s = "failed:interrompu".into();
            warnings.push(format!("tool call {id} interrompu (session non terminée)"));
        }
    }
    state.tool_status = status;

    ReplayResult {
        state,
        warnings,
        truncated: false,
        meta: None,
    }
}

fn set_status(status: &mut [(String, String)], id: &str, new: &str) {
    if let Some(entry) = status.iter_mut().find(|(i, _)| i == id) {
        entry.1 = new.to_string();
    }
}

/// Résumé d'une session pour l'écran `--list` (sans rejeu).
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub workspace: String,
    pub model: String,
    pub end_reason: EndReason,
    pub tool_call_count: u32,
    pub updated_at: String,
}

/// Liste les sessions récentes (tente `meta.json`, sinon compte le JSONL).
pub fn list_sessions() -> Vec<SessionSummary> {
    let root = session_dir_root();
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&root) else {
        return out;
    };
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let meta_path = dir.join("meta.json");
        if let Ok(data) = fs::read_to_string(&meta_path) {
            if let Ok(m) = serde_json::from_str::<SessionMeta>(&data) {
                out.push(SessionSummary {
                    id: m.id,
                    workspace: m.workspace,
                    model: m.model,
                    end_reason: m.end_reason,
                    tool_call_count: m.tool_call_count,
                    updated_at: m.updated_at,
                });
                continue;
            }
        }
        // Fallback : compte les lignes du transcript.
        let tpath = dir.join("transcript.jsonl");
        let (events, _) = load_events(&tpath).unwrap_or_default();
        let tools = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::ToolCallProposed { .. }))
            .count() as u32;
        out.push(SessionSummary {
            id,
            workspace: String::new(),
            model: String::new(),
            end_reason: EndReason::Crash,
            tool_call_count: tools,
            updated_at: String::new(),
        });
    }
    // Tri par updated_at décroissant (lexicographique sur rfc3339).
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    out
}

/// Résout l'id de la session la plus récente.
pub fn find_latest_id() -> Option<String> {
    list_sessions().into_iter().next().map(|s| s.id)
}

/// Résout un préfixe d'id. Retourne `Ok(id)` si unique, sinon la liste des
/// candidats (ambigu) ou `None` si introuvable.
pub fn find_by_prefix(prefix: &str) -> Result<String, Vec<String>> {
    let matches: Vec<String> = list_sessions()
        .into_iter()
        .map(|s| s.id)
        .filter(|id| id.starts_with(prefix))
        .collect();
    match matches.len() {
        0 => Err(Vec::new()),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => Err(matches),
    }
}

/// Charge et rejoue une session par id.
pub fn load_and_replay(id: &str) -> io::Result<ReplayResult> {
    let dir = session_dir_root().join(id);
    let (events, truncated) = load_events(&dir.join("transcript.jsonl"))?;
    let mut r = replay(&events);
    r.truncated = truncated;
    // `meta.json` best-effort : un fichier absent ou corrompu ne doit pas
    // empecher la reprise du transcript.
    r.meta = fs::read_to_string(dir.join("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<SessionMeta>(&s).ok());
    Ok(r)
}

fn reason_label(r: EndReason) -> &'static str {
    match r {
        EndReason::Clean => "✓ propre",
        EndReason::Crash => "⚠ crash",
        EndReason::Killed => "⚠ kill",
        EndReason::Error => "✗ erreur",
    }
}

/// Écran `--list-sessions` (texte, utilisable en pipe). Retourne un code de
/// sortie 0.
pub fn cli_list() -> anyhow::Result<()> {
    let sessions = list_sessions();
    if sessions.is_empty() {
        println!(
            "Aucune session persistée (dossier {}).",
            session_dir_root().display()
        );
        return Ok(());
    }
    println!("SESSIONS RÉCENTES");
    println!("{}", "─".repeat(72));
    for s in sessions.iter().take(20) {
        println!(
            "  {:<10} {:<10} {:<20} {:<16} {} outils",
            short_id(&s.id),
            reason_label(s.end_reason),
            truncate(&s.workspace, 20),
            truncate(&s.model, 16),
            s.tool_call_count
        );
    }
    println!("{}", "─".repeat(72));
    println!("Reprendre : zer0 --continue   |   zer0 --resume-id <id>");
    Ok(())
}

fn short_id(id: &str) -> String {
    id.strip_prefix("sess_")
        .unwrap_or(id)
        .chars()
        .take(10)
        .collect()
}

/// Horodatage courant : `(sess_<YYYYMMDD>T<HHMMSS>_<hex>, rfc3339)`.
fn now_stamp() -> (String, String) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil_from_days (Howard Hinnant).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let hex = {
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        let c = C.fetch_add(1, Ordering::Relaxed);
        let v = (secs & 0xff_ffff) ^ (std::process::id() as u64) ^ (c << 8);
        format!("{:06x}", v & 0xff_ffff)
    };
    let id = format!("sess_{y:04}{m:02}{d:02}T{h:02}{mi:02}{s:02}_{}", &hex[..6]);
    let rfc = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z");
    (id, rfc)
}

/// Horodatage RFC3339 courant (pour les événements).
pub fn now_rfc3339() -> String {
    now_stamp().1
}

/// Append une ligne d'usage (tokens/coût) dans `~/.local/share/zer0gh0st/usage.jsonl`.
/// Best-effort : ne casse jamais le tour si l'écriture échoue.
pub fn log_usage(model: &str, input_tokens: u64, output_tokens: u64, cost: f64) {
    let dir = dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
        .join("zer0gh0st");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("usage.jsonl");
    let line = serde_json::json!({
        "timestamp": now_rfc3339(),
        "model": model,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cost": cost,
    });
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
    }
}

/// Crée une nouvelle session (dossier + Header + meta.json atomique).
/// Retourne `(id, writer, meta)`.
pub fn create_session(
    workspace: &str,
    branch: &str,
    user: &str,
    model: &str,
) -> io::Result<(String, TranscriptWriter, SessionMeta, LockGuard)> {
    let (id, ts) = now_stamp();
    let dir = session_dir_root().join(&id);
    fs::create_dir_all(&dir)?;
    // Le dossier de session contient le transcript : prive au proprietaire.
    crate::platform::restrict_permissions(&dir, true)?;
    // Verrou exclusif (brief §9) : un nouveau dossier est toujours libre.
    let lock = try_lock(&dir)
        .ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "session déjà verrouillée"))?;
    let tpath = dir.join("transcript.jsonl");
    let mut writer = TranscriptWriter::create(&tpath)?;
    writer.append(&SessionEvent::Header {
        schema_version: SCHEMA_VERSION,
        session_id: id.clone(),
        created_at: ts.clone(),
        workspace: workspace.into(),
        branch: branch.into(),
        user: user.into(),
        model: model.into(),
    })?;
    let meta = SessionMeta {
        schema_version: SCHEMA_VERSION,
        id: id.clone(),
        created_at: ts.clone(),
        updated_at: ts,
        ended_at: None,
        end_reason: EndReason::Crash,
        workspace: workspace.into(),
        branch: branch.into(),
        user: user.into(),
        safe_mode: false,
        model: model.into(),
        tool_call_count: 0,
        message_count: 0,
        bytes_transcript: 0,
        cost_usd: 0.0,
        tags: Vec::new(),
    };
    write_meta_atomic(&dir.join("meta.json"), &meta)?;
    Ok((id, writer, meta, lock))
}

/// Réécrit `meta.json` atomiquement pour la session courante (brief §10.4).
/// À appeler après chaque événement (pas sur chaque token).
pub fn save_meta(meta: &SessionMeta) {
    let dir = session_dir_root().join(&meta.id);
    let _ = write_meta_atomic(&dir.join("meta.json"), meta);
}

/// Termine proprement une session : Closed + meta à jour (atomique).
pub fn close_session(writer: &mut TranscriptWriter, meta: &mut SessionMeta, reason: EndReason) {
    let (_, ts) = now_stamp();
    let _ = writer.append(&SessionEvent::Closed {
        ts: ts.clone(),
        reason,
    });
    meta.updated_at = ts.clone();
    meta.ended_at = Some(ts);
    meta.end_reason = reason;
    let dir = session_dir_root().join(&meta.id);
    let _ = write_meta_atomic(&dir.join("meta.json"), meta);
}

/// Verrou exclusif par session (brief §9). Best-effort, sans dépendance :
/// `create_new` sur un fichier `lock`. Le verrou est relâché au Drop.
pub struct LockGuard {
    _file: File,
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Tente de verrouiller un dossier de session. `None` si déjà verrouillé.
pub fn try_lock(dir: &Path) -> Option<LockGuard> {
    let path = dir.join("lock");
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => Some(LockGuard { _file: file, path }),
        Err(_) => None,
    }
}

/// Configuration de rétention (brief §7.3). Valeurs par défaut prudentes.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    pub max_sessions: usize,
    pub max_total_bytes: u64,
    pub purge_empty: bool,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            max_sessions: 100,
            max_total_bytes: 200_000_000,
            purge_empty: true,
        }
    }
}

/// Purge les sessions les plus anciennes / vides / trop volumineuses.
/// Ne purge **jamais** la session courante. Log dans `purge.log`.
pub fn purge(current_id: &str, cfg: &RetentionConfig) -> Vec<String> {
    let root = session_dir_root();
    let mut removed = Vec::new();

    // Réunir les dossiers de session avec taille + vide + updated_at.
    struct Ent {
        id: String,
        dir: PathBuf,
        size: u64,
        empty: bool,
        updated: String,
    }
    let mut ents: Vec<Ent> = Vec::new();
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            let id = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let tpath = dir.join("transcript.jsonl");
            let size = fs::metadata(&tpath).map(|m| m.len()).unwrap_or(0);
            let (events, _) = load_events(&tpath).unwrap_or_default();
            let empty = events.is_empty();
            let updated = fs::read_to_string(dir.join("meta.json"))
                .ok()
                .and_then(|d| serde_json::from_str::<SessionMeta>(&d).ok())
                .map(|m| m.updated_at)
                .unwrap_or_default();
            ents.push(Ent {
                id,
                dir,
                size,
                empty,
                updated,
            });
        }
    }

    // 1) Sessions vides (sauf la courante).
    if cfg.purge_empty {
        ents.retain(|e| {
            if e.id != current_id && e.empty {
                removed.push(e.id.clone());
                let _ = fs::remove_dir_all(&e.dir);
                false
            } else {
                true
            }
        });
    }

    // 2) Nombre max : purge les plus anciennes (updated_at croissant), jamais
    // la courante (quitte à rester au-dessus de la limite).
    ents.sort_by(|a, b| a.updated.cmp(&b.updated));
    let over = ents.len().saturating_sub(cfg.max_sessions);
    let mut to_remove = over;
    let mut kept: Vec<Ent> = Vec::new();
    for e in ents.drain(..) {
        if to_remove > 0 && e.id != current_id {
            removed.push(e.id.clone());
            let _ = fs::remove_dir_all(&e.dir);
            to_remove -= 1;
        } else {
            kept.push(e);
        }
    }
    ents = kept;

    // 3) Taille totale max : purge les plus anciennes restantes.
    let mut total: u64 = ents.iter().map(|e| e.size).sum();
    let mut i = 0;
    while total > cfg.max_total_bytes && i < ents.len() {
        if ents[i].id != current_id {
            total = total.saturating_sub(ents[i].size);
            let e = ents.remove(i);
            removed.push(e.id.clone());
            let _ = fs::remove_dir_all(&e.dir);
        } else {
            i += 1;
        }
    }

    if !removed.is_empty() {
        let log = root.join("purge.log");
        let ts = now_rfc3339();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log) {
            let _ = writeln!(f, "{ts} purged: {}", removed.join(", "));
        }
    }
    removed
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Sérialise les tests qui mutent `ZER0GH0ST_STATE_DIR` (env global).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!("z0sess_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn create_append_close_then_resume_round_trip() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let root = std::env::temp_dir().join(format!("z0env_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        std::env::set_var("ZER0GH0ST_STATE_DIR", &root);

        let (id, mut w, mut meta, _lock) =
            create_session("~/projets/demo", "fix/session", "rrichard", "local").unwrap();
        w.append(&SessionEvent::Message {
            ts: "t".into(),
            role: "user".into(),
            content: "corrige le token".into(),
        })
        .unwrap();
        w.append(&SessionEvent::Message {
            ts: "t".into(),
            role: "assistant".into(),
            content: "Je corrige.".into(),
        })
        .unwrap();
        close_session(&mut w, &mut meta, EndReason::Clean);

        // --list-sessions voit la session.
        let list = list_sessions();
        assert!(list.iter().any(|s| s.id == id));

        // --continue la retrouve et la rejoue.
        let latest = find_latest_id().unwrap();
        assert_eq!(latest, id);
        let r = load_and_replay(&id).unwrap();
        assert_eq!(r.state.messages.len(), 2);
        assert_eq!(r.state.messages[0].1, "corrige le token");

        std::env::remove_var("ZER0GH0ST_STATE_DIR");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_is_exclusive_per_session() {
        let dir = tmp();
        let g1 = try_lock(&dir);
        assert!(g1.is_some());
        // Deuxième verrou sur le même dossier → refusé.
        assert!(try_lock(&dir).is_none());
        drop(g1);
        // Après relâchement, on peut re-verrouiller.
        assert!(try_lock(&dir).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_respects_max_sessions_and_keeps_current() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let root = std::env::temp_dir().join(format!("z0purge_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        std::env::set_var("ZER0GH0ST_STATE_DIR", &root);

        // 5 sessions factices, updated_at croissant.
        for i in 0..5 {
            let id = format!("sess_2026112{i}T000000_00000{i}");
            let dir = root.join(&id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("transcript.jsonl"),
                r#"{"type":"Note","ts":"t","content":"x"}
"#,
            )
            .unwrap();
            let meta = SessionMeta {
                schema_version: 1,
                id: id.clone(),
                created_at: "t".into(),
                updated_at: format!("2026-11-2{i}T00:00:00Z"),
                ended_at: None,
                end_reason: EndReason::Clean,
                workspace: "w".into(),
                branch: String::new(),
                user: "u".into(),
                safe_mode: false,
                model: "m".into(),
                tool_call_count: 0,
                message_count: 0,
                bytes_transcript: 0,
                cost_usd: 0.0,
                tags: vec![],
            };
            write_meta_atomic(&dir.join("meta.json"), &meta).unwrap();
        }

        // Courante = la 3e (index 2). max_sessions = 2 → 3 purgées max, jamais la courante.
        let current = "sess_20261122T000000_000002";
        let cfg = RetentionConfig {
            max_sessions: 2,
            max_total_bytes: u64::MAX,
            purge_empty: false,
        };
        let removed = purge(current, &cfg);
        assert!(
            root.join(current).exists(),
            "la session courante n'est jamais purgée"
        );
        assert_eq!(removed.len(), 3, "3 sessions purgées pour max_sessions=2");
        assert!(root.join("purge.log").exists());
        assert!(!removed.iter().any(|r| r == current));

        std::env::remove_var("ZER0GH0ST_STATE_DIR");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_then_replay_reconstructs_state() {
        let dir = tmp();
        let path = dir.join("transcript.jsonl");
        let mut w = TranscriptWriter::create(&path).unwrap();
        w.append(&SessionEvent::Header {
            schema_version: 1,
            session_id: "sess_test".into(),
            created_at: "t0".into(),
            workspace: "~/projets/demo".into(),
            branch: "fix/session".into(),
            user: "rrichard".into(),
            model: "local".into(),
        })
        .unwrap();
        w.append(&SessionEvent::ToolCallProposed {
            ts: "t1".into(),
            id: "a".into(),
            verb: "Lire".into(),
            target: "src/x".into(),
            risk: "ReadOnly".into(),
            args_preview: vec![],
            scope: None,
            cwd: None,
        })
        .unwrap();
        w.append(&SessionEvent::ToolCallStarted {
            ts: "t2".into(),
            id: "a".into(),
        })
        .unwrap();
        w.append(&SessionEvent::ToolCallFinished {
            ts: "t3".into(),
            id: "a".into(),
            outcome: ToolOutcome::Done,
            duration_ms: 12,
            stdout_tail: None,
            stderr_tail: None,
        })
        .unwrap();

        let (events, trunc) = load_events(&path).unwrap();
        assert!(!trunc);
        let r = replay(&events);
        assert_eq!(r.state.workspace, "~/projets/demo");
        assert_eq!(r.state.tool_status[0], ("a".into(), "done:12".into()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_last_line_is_tolerated() {
        let dir = tmp();
        let path = dir.join("t.jsonl");
        let mut w = TranscriptWriter::create(&path).unwrap();
        w.append(&SessionEvent::Note {
            ts: "t".into(),
            content: "ok".into(),
        })
        .unwrap();
        // Ligne tronquée (simule un crash en pleine écriture).
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"type\":\"Note\",\"ts\":\"t\"").unwrap();
        f.flush().unwrap();

        let (events, trunc) = load_events(&path).unwrap();
        assert!(trunc);
        assert_eq!(events.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_after_replay_becomes_interrupted() {
        let dir = tmp();
        let path = dir.join("t.jsonl");
        let mut w = TranscriptWriter::create(&path).unwrap();
        w.append(&SessionEvent::ToolCallProposed {
            ts: "t".into(),
            id: "x".into(),
            verb: "Shell".into(),
            target: "rm -rf x".into(),
            risk: "Shell".into(),
            args_preview: vec![],
            scope: None,
            cwd: None,
        })
        .unwrap();
        w.append(&SessionEvent::ToolCallStarted {
            ts: "t".into(),
            id: "x".into(),
        })
        .unwrap();
        let (events, _) = load_events(&path).unwrap();
        let r = replay(&events);
        assert_eq!(r.state.tool_status[0].1, "failed:interrompu");
        assert!(!r.warnings.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
