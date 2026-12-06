//! Journal JSONL des décisions du code mode (append-only, flush).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use super::{CapabilityId, Provenance, Verdict};

/// Écrit chaque décision dans `decisions.jsonl` (dossier d'état zer0gh0st).
pub struct DecisionLog {
    path: PathBuf,
}

impl DecisionLog {
    pub fn open() -> io::Result<Self> {
        Self::open_in(&crate::code_mode::state_dir())
    }

    /// Ouvre le journal dans un dossier précis (tests / setups portables).
    pub fn open_in(dir: &std::path::Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("decisions.jsonl");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let _ = file;
        Ok(Self { path })
    }

    /// Journalise une décision (best-effort).
    pub fn record(
        &self,
        cap: CapabilityId,
        args: &[(String, String)],
        provs: &[(String, Provenance)],
        verdict: &Verdict,
    ) {
        let provs: Vec<serde_json::Value> = provs
            .iter()
            .map(|(n, p)| serde_json::json!({ "arg": n, "provenance": format!("{p:?}") }))
            .collect();
        let line = serde_json::json!({
            "ts": crate::session::now_rfc3339(),
            "capability": cap.id(),
            "args": args,
            "provenance": provs,
            "decision": format!("{:?}", verdict.decision),
            "rationale": verdict.rationale,
        });
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

use std::io;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_mode::{ApprovalGate, Provenance};

    #[test]
    fn log_writes_a_json_line() {
        let dir = std::env::temp_dir().join(format!("z0cm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("decisions.jsonl");
        let log = DecisionLog { path: path.clone() };
        let g = ApprovalGate::new("/w");
        let v = g.evaluate(
            CapabilityId::FsRead,
            &[("path".into(), "/etc/passwd".into())],
            &[("path".into(), Provenance::Model)],
        );
        log.record(
            CapabilityId::FsRead,
            &[("path".into(), "/etc/passwd".into())],
            &[("path".into(), Provenance::Model)],
            &v,
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("fs.read"));
        assert!(content.contains("Deny"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
