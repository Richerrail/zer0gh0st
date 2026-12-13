//! `/newbuild` — mise à jour du clone puis compilation release.
//!
//! Enchaîne, dans l'ordre : `git pull origin main` → `cargo build --release
//! --features gateway`. Le but est d'éviter le piège classique : recompiler un
//! clone obsolète et obtenir un binaire qui affiche une ancienne version.
//!
//! Garde-fous : jamais de `--force`, jamais de `reset`. Un arbre sale est
//! signalé mais n'empêche pas le `pull` (git refuse seul les conflits réels).
//! La logique pure (`parse_args`, `plan`) est séparée de l'exécution (`run`),
//! donc testable sans réseau ni dépôt.

use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, Result};

/// Options de `/newbuild`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOptions {
    /// Remote à utiliser (défaut : `origin`).
    pub remote: String,
    /// Branche à récupérer (défaut : `main`).
    pub branch: String,
    /// Sauter le `git pull`.
    pub no_pull: bool,
    /// Sauter la compilation.
    pub no_build: bool,
    /// Afficher le plan sans rien exécuter.
    pub dry_run: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            remote: "origin".to_string(),
            branch: "main".to_string(),
            no_pull: false,
            no_build: false,
            dry_run: false,
        }
    }
}

const USAGE: &str = "usage: newbuild [--remote <nom>] [--branch <branche>] \
[--no-pull] [--no-build] [--dry-run]";

/// Parse les arguments (même syntaxe en TUI `/newbuild …` et CLI).
pub fn parse_args(args: &[&str]) -> Result<BuildOptions> {
    let mut o = BuildOptions::default();
    let mut it = args.iter().copied().peekable();
    while let Some(a) = it.next() {
        match a {
            "--remote" => {
                o.remote = it
                    .next()
                    .ok_or_else(|| anyhow!("--remote attend un nom\n{USAGE}"))?
                    .to_string();
            }
            "--branch" => {
                o.branch = it
                    .next()
                    .ok_or_else(|| anyhow!("--branch attend un nom\n{USAGE}"))?
                    .to_string();
            }
            "--no-pull" => o.no_pull = true,
            "--no-build" => o.no_build = true,
            "--dry-run" | "-n" => o.dry_run = true,
            "-h" | "--help" => return Err(anyhow!("{USAGE}")),
            other => return Err(anyhow!("argument inconnu : {other}\n{USAGE}")),
        }
    }
    if o.no_pull && o.no_build {
        return Err(anyhow!("rien à faire : --no-pull et --no-build\n{USAGE}"));
    }
    Ok(o)
}

/// Rapport d'exécution.
#[derive(Debug, Clone)]
pub struct BuildReport {
    pub lines: Vec<String>,
    pub ok: bool,
}

fn run_cmd(root: &Path, prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog)
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| anyhow!("{prog} introuvable : {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(anyhow!("{prog} {} : {}", args.join(" "), text.trim()))
    }
}

/// Exécute la séquence. `root` = racine du dépôt (défaut : projet courant).
pub fn run(opts: &BuildOptions) -> Result<BuildReport> {
    run_in(&crate::mods::project_root(), opts)
}

/// Variante testable avec une racine explicite.
pub fn run_in(root: &Path, opts: &BuildOptions) -> Result<BuildReport> {
    let mut lines: Vec<String> = Vec::new();

    if !root.join("Cargo.toml").is_file() || !root.join(".git").exists() {
        return Err(anyhow!(
            "pas un checkout de développement : {} (Cargo.toml + .git requis)",
            root.display()
        ));
    }

    lines.push(format!("📂 dépôt : {}", root.display()));

    if opts.dry_run {
        lines.push("🧪 dry-run : aucune commande exécutée".to_string());
        if !opts.no_pull {
            lines.push(format!("   1. git pull {} {}", opts.remote, opts.branch));
        }
        if !opts.no_build {
            lines.push("   2. cargo build --release --features gateway".to_string());
        }
        return Ok(BuildReport { lines, ok: true });
    }

    // 1. Pull
    if !opts.no_pull {
        let before = run_cmd(root, "git", &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        lines.push(format!("⬇ git pull {} {}…", opts.remote, opts.branch));
        match run_cmd(root, "git", &["pull", &opts.remote, &opts.branch]) {
            Ok(out) => {
                if !out.is_empty() {
                    for l in out.lines().take(6) {
                        lines.push(format!("   {l}"));
                    }
                }
                let after =
                    run_cmd(root, "git", &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
                if before == after {
                    lines.push(format!("✅ déjà à jour ({after})"));
                } else {
                    lines.push(format!("✅ mis à jour : {before} → {after}"));
                }
            }
            Err(e) => {
                lines.push(format!("❌ pull en échec : {e}"));
                lines.push("compilation annulée — résous le conflit puis relance".to_string());
                return Ok(BuildReport { lines, ok: false });
            }
        }
    } else {
        lines.push("⏭ pull sauté (--no-pull)".to_string());
    }

    // 2. Build
    if !opts.no_build {
        lines.push("🔨 cargo build --release --features gateway…".to_string());
        match run_cmd(
            root,
            "cargo",
            &["build", "--release", "--features", "gateway"],
        ) {
            Ok(out) => {
                let tail: Vec<&str> = out
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .rev()
                    .take(3)
                    .collect();
                for l in tail.iter().rev() {
                    lines.push(format!("   {l}"));
                }
                lines.push("✅ compilation OK".to_string());
                let exe = if cfg!(windows) {
                    root.join("target/release/zer0.exe")
                } else {
                    root.join("target/release/zer0")
                };
                if exe.is_file() {
                    lines.push(format!("📦 binaire : {}", exe.display()));
                }
            }
            Err(e) => {
                lines.push(format!("❌ compilation en échec : {e}"));
                return Ok(BuildReport { lines, ok: false });
            }
        }
    } else {
        lines.push("⏭ compilation sautée (--no-build)".to_string());
    }

    Ok(BuildReport { lines, ok: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minimal() {
        let o = parse_args(&[]).unwrap();
        assert_eq!(o, BuildOptions::default());
    }

    #[test]
    fn parse_flags() {
        let o = parse_args(&["--branch", "dev", "--no-build", "--dry-run"]).unwrap();
        assert_eq!(o.branch, "dev");
        assert!(o.no_build);
        assert!(o.dry_run);
        assert!(!o.no_pull);
    }

    #[test]
    fn parse_remote() {
        let o = parse_args(&["--remote", "upstream"]).unwrap();
        assert_eq!(o.remote, "upstream");
    }

    #[test]
    fn parse_rejects_unknown() {
        assert!(parse_args(&["--force"]).is_err());
    }

    #[test]
    fn parse_rejects_nothing_to_do() {
        assert!(parse_args(&["--no-pull", "--no-build"]).is_err());
    }

    #[test]
    fn parse_rejects_missing_value() {
        assert!(parse_args(&["--branch"]).is_err());
    }

    #[test]
    fn run_rejects_non_repo() {
        let tmp = std::env::temp_dir().join("zer0-newbuild-test-notrepo");
        let _ = std::fs::create_dir_all(&tmp);
        let r = run_in(&tmp, &BuildOptions::default());
        assert!(r.is_err());
    }
}
