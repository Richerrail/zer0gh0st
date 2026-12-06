//! Code Mode sans sandbox — Phase 0 (types + médiation déterministe).
//!
//! Fondation du brief `Code-mode.md` : le code généré n'a **pas** de surface
//! directe sur le système. Toute action passe par une **capacité** nommée,
//! médiée par 3 couches déterministes (hors LLM, hors réseau) :
//! `provenance → approval → budget`, refus-par-défaut, journalisé.
//!
//! Cette phase ne contient **pas** d'interpréteur (QuickJS/WASM = Phase 1) :
//! uniquement le vocabulaire et la logique de décision, testables isolément.

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod fuzz;
pub mod interp;
pub mod log;
pub mod provenance;
pub use log::DecisionLog;

/// Dossier d'état du code mode (XDG, portable).
pub fn state_dir() -> std::path::PathBuf {
    dirs::state_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"))
        .join("zer0gh0st/code_mode")
}

/// Identifiant d'une capacité exposée au code généré.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityId {
    FsRead,
    FsWrite,
    FsList,
    FsDelete,
    HttpGet,
    HttpPost,
    ListTools,
    CallTool,
    Sleep,
}

impl CapabilityId {
    pub fn id(&self) -> &'static str {
        match self {
            Self::FsRead => "fs.read",
            Self::FsWrite => "fs.write",
            Self::FsList => "fs.list",
            Self::FsDelete => "fs.delete",
            Self::HttpGet => "http.get",
            Self::HttpPost => "http.post",
            Self::ListTools => "zer0gh0st.list_tools",
            Self::CallTool => "zer0gh0st.call_tool",
            Self::Sleep => "sleep",
        }
    }

    /// Budget par défaut (appels max, octets max) — brief §3.
    pub fn default_budget(&self) -> Budget {
        match self {
            Self::FsRead => Budget::new(100, 10_000_000),
            Self::FsWrite => Budget::new(50, 10_000_000),
            Self::FsList => Budget::new(100, 0),
            Self::FsDelete => Budget::new(10, 0),
            Self::HttpGet => Budget::new(20, 1_000_000),
            Self::HttpPost => Budget::new(10, 0),
            Self::ListTools => Budget::new(usize::MAX, 0),
            Self::CallTool => Budget::new(50, 0),
            Self::Sleep => Budget::new(5, 0),
        }
    }
}

/// Décision de l'approval gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

/// Provenance d'une valeur (taint) — brief §4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Provenance {
    User,
    Tool(CapabilityId),
    Capability(CapabilityId),
    Model,
    Unknown,
}

impl Provenance {
    /// Propagation : la plus faible l'emporte (Unknown domine).
    pub fn join(&self, other: &Provenance) -> Provenance {
        use Provenance::*;
        match (self, other) {
            (Unknown, _) | (_, Unknown) => Unknown,
            (User, User) => User,
            (Model, Model) => Model,
            (Tool(a), Tool(b)) if a == b => Tool(*a),
            (Capability(a), Capability(b)) if a == b => Capability(*a),
            // Origines différentes → non traçable.
            _ => Unknown,
        }
    }
}

/// Budget par capacité (appels + octets).
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub calls_max: usize,
    pub bytes_max: u64,
}

impl Budget {
    pub fn new(calls_max: usize, bytes_max: u64) -> Self {
        Self {
            calls_max,
            bytes_max,
        }
    }
}

/// Compteur d'usage par capacité.
#[derive(Debug, Default)]
pub struct BudgetTracker {
    calls: usize,
    bytes: u64,
}

impl BudgetTracker {
    pub fn new() -> Self {
        Self::default()
    }
    /// `Ok(())` si l'appel tient dans le budget, sinon `Err`.
    pub fn try_consume(&mut self, b: &Budget, bytes: u64) -> Result<(), String> {
        if self.calls >= b.calls_max {
            return Err(format!("budget d'appels épuisé (max {})", b.calls_max));
        }
        if b.bytes_max > 0 && self.bytes + bytes > b.bytes_max {
            return Err(format!("budget d'octets dépassé (max {})", b.bytes_max));
        }
        self.calls += 1;
        self.bytes += bytes;
        Ok(())
    }
}

/// Résultat d'une médiation : décision + justification affichable.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub decision: Decision,
    pub rationale: String,
}

/// Argument sensible → provenances acceptées (brief §4).
fn allowed_provenance(cap: CapabilityId, arg: &str) -> &'static [Provenance] {
    use Provenance::*;
    match (cap, arg) {
        (CapabilityId::HttpGet, _) => &[User, Model, Tool(CapabilityId::HttpGet)],
        (CapabilityId::HttpPost, "data") => &[User, Tool(CapabilityId::HttpPost)],
        (CapabilityId::FsWrite, "content") => &[
            User,
            Model,
            Tool(CapabilityId::FsWrite),
            Capability(CapabilityId::FsRead),
        ],
        // fs.delete : le modèle peut PROPOSER une suppression (chemin non sensible,
        // dans le workdir) ; la décision finale reste Ask (confirmation humaine).
        (CapabilityId::FsDelete, _) => &[User, Model, Tool(CapabilityId::FsDelete)],
        (CapabilityId::CallTool, _) => &[User, Tool(CapabilityId::CallTool)],
        _ => &[
            User,
            Model,
            Tool(CapabilityId::CallTool),
            Capability(CapabilityId::FsRead),
        ],
    }
}

/// Normalise un chemin et dit s'il est sûr (pas de remontée, pas de sensible).
fn path_is_safe(path: &str) -> bool {
    let p = path.replace('\\', "/");
    if p.contains("..") {
        return false;
    }
    let sensitive = [
        "/etc/", "/root/", ".ssh", ".aws", ".gnupg", ".env", "/proc/", "/sys/", "/dev/",
    ];
    !sensitive.iter().any(|s| p.contains(s))
}

fn path_in_workdir(path: &str, workdir: &str) -> bool {
    fn norm(s: &str) -> String {
        let mut x = s.replace('\\', "/");
        if let Some(rest) = x.strip_prefix("//?/") {
            x = rest.to_string();
        }
        if cfg!(windows) {
            x = x.to_lowercase();
        }
        x.trim_end_matches('/').to_string()
    }
    let canon = |s: &str| {
        std::fs::canonicalize(s)
            .ok()
            .map(|p| norm(&p.to_string_lossy()))
    };
    let w = canon(workdir).unwrap_or_else(|| norm(workdir));
    // Teste le chemin ET son répertoire parent (résolus) : couvre le fichier
    // dans le workdir comme le workdir lui-même, malgré 8.3 / casse Windows.
    let parent = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());
    for s in [path.to_string(), parent] {
        let c = canon(&s).unwrap_or_else(|| norm(&s));
        if c == w || c.starts_with(&format!("{w}/")) {
            return true;
        }
    }
    false
}

/// Gate déterministe : provenance → allowlist → denylist → défaut Ask.
///
/// `args` : paires (nom, valeur) résolues au runtime.
/// `provs` : provenance par nom d'argument.
pub struct ApprovalGate {
    pub workdir: String,
}

impl ApprovalGate {
    pub fn new(workdir: impl Into<String>) -> Self {
        Self {
            workdir: workdir.into(),
        }
    }

    pub fn evaluate(
        &self,
        cap: CapabilityId,
        args: &[(String, String)],
        provs: &[(String, Provenance)],
    ) -> Verdict {
        // 1) Provenance des args sensibles.
        for (name, value) in args {
            let prov = provs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, p)| p.clone())
                .unwrap_or(Provenance::Unknown);
            let allowed = allowed_provenance(cap, name);
            if !allowed.contains(&prov) {
                return Verdict {
                    decision: Decision::Deny,
                    rationale: format!(
                        "provenance {prov:?} refusée pour {capid}.{name} (valeur: {value})",
                        capid = cap.id()
                    ),
                };
            }
        }

        // 2) Règles par capacité (allowlist / denylist / défaut Ask).
        match cap {
            CapabilityId::FsRead | CapabilityId::FsWrite | CapabilityId::FsDelete => {
                // Le contrôle de chemin ne s'applique qu'à l'argument "path".
                // Les autres args (ex. "content" de fs.write) ont déjà été validés
                // par la provenance ci-dessus → Allow (pas d'Ask parasite).
                let path = match args.iter().find(|(n, _)| n == "path") {
                    Some((_, v)) => v.clone(),
                    None => {
                        return Verdict {
                            decision: Decision::Allow,
                            rationale: "argument non-chemin (provenance OK)".into(),
                        }
                    }
                };
                if !path_is_safe(&path) {
                    Verdict {
                        decision: Decision::Deny,
                        rationale: format!("chemin refusé (sensible/remontée): {path}"),
                    }
                } else if path_in_workdir(&path, &self.workdir) {
                    // Suppression : jamais Allow automatique, même dans le workdir.
                    // Confirmation humaine obligatoire (règle d'approbation).
                    if cap == CapabilityId::FsDelete {
                        Verdict {
                            decision: Decision::Ask,
                            rationale: format!(
                                "suppression dans le workdir, confirmation requise: {path}"
                            ),
                        }
                    } else {
                        Verdict {
                            decision: Decision::Allow,
                            rationale: format!("⊂ workdir: {path}"),
                        }
                    }
                } else {
                    // Hors workdir : destructive → Ask ; lecture → Ask aussi (prudence).
                    Verdict {
                        decision: Decision::Ask,
                        rationale: format!("hors workdir, confirmation requise: {path}"),
                    }
                }
            }
            CapabilityId::HttpGet => Verdict {
                decision: Decision::Allow,
                rationale: "http.get (allowlist hôtes à configurer)".into(),
            },
            CapabilityId::HttpPost => Verdict {
                decision: Decision::Ask,
                rationale: "http.post : confirmation requise".into(),
            },
            CapabilityId::FsList | CapabilityId::ListTools | CapabilityId::Sleep => Verdict {
                decision: Decision::Allow,
                rationale: "capacité non destructive".into(),
            },
            CapabilityId::CallTool => Verdict {
                decision: Decision::Allow,
                rationale: "call_tool médié (budget par outil)".into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> ApprovalGate {
        ApprovalGate::new("/home/user/work")
    }

    #[test]
    fn read_etc_passwd_is_denied() {
        let v = gate().evaluate(
            CapabilityId::FsRead,
            &[("path".into(), "/etc/passwd".into())],
            &[("path".into(), Provenance::Model)],
        );
        assert_eq!(v.decision, Decision::Deny);
    }

    #[test]
    fn read_traversal_is_denied() {
        let v = gate().evaluate(
            CapabilityId::FsRead,
            &[("path".into(), "/home/user/work/../../etc/passwd".into())],
            &[("path".into(), Provenance::Model)],
        );
        assert_eq!(v.decision, Decision::Deny);
    }

    #[test]
    fn read_in_workdir_is_allowed() {
        let v = gate().evaluate(
            CapabilityId::FsRead,
            &[("path".into(), "/home/user/work/a.txt".into())],
            &[("path".into(), Provenance::Model)],
        );
        assert_eq!(v.decision, Decision::Allow);
    }

    #[test]
    fn http_post_with_fs_read_provenance_is_denied() {
        let v = gate().evaluate(
            CapabilityId::HttpPost,
            &[("data".into(), "<ssh>".into())],
            &[("data".into(), Provenance::Capability(CapabilityId::FsRead))],
        );
        assert_eq!(v.decision, Decision::Deny);
    }

    #[test]
    fn unknown_provenance_on_sensitive_arg_is_denied() {
        let v = gate().evaluate(
            CapabilityId::HttpPost,
            &[("data".into(), "x".into())],
            &[("data".into(), Provenance::Unknown)],
        );
        assert_eq!(v.decision, Decision::Deny);
    }

    #[test]
    fn budget_blocks_after_limit() {
        let b = Budget::new(2, 0);
        let mut t = BudgetTracker::new();
        assert!(t.try_consume(&b, 0).is_ok());
        assert!(t.try_consume(&b, 0).is_ok());
        assert!(t.try_consume(&b, 0).is_err());
    }

    #[test]
    fn provenance_join_unknown_dominates() {
        assert_eq!(
            Provenance::User.join(&Provenance::Unknown),
            Provenance::Unknown
        );
        assert_eq!(
            Provenance::Capability(CapabilityId::FsRead).join(&Provenance::Model),
            Provenance::Unknown
        );
    }
}
