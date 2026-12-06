//! `/upgrade scan` — audit du dépôt pour les développeurs.
//!
//! Aucune modification : lecture de git, des sources et de la base de
//! connaissances, puis écriture d'un rapport dans
//! `~/.local/share/zer0gh0st/upgrade/audit-<date>.{md,json}`.
//!
//! La commande est réservée aux checkouts de développement (`Cargo.toml` +
//! `.git`, ou `ZER0_DEV=1`) : un utilisateur du binaire release n'en a pas
//! l'usage et ne doit pas voir ce rapport.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, Result};

/// Fichiers où un `unwrap()` est considéré comme sensible (chemins chauds).
const HOT_FILES: &[&str] = &[
    "local.rs",
    "vault.rs",
    "config.rs",
    "knowledge.rs",
    "bin/zer0-gw.rs",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    High,
    Medium,
    Low,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::High => "haute",
            Severity::Medium => "moyenne",
            Severity::Low => "basse",
        }
    }
    fn json(self) -> &'static str {
        match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub id: String,
    pub severity: Severity,
    pub title: String,
    pub detail: String,
    pub files: Vec<String>,
    pub effort: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub date: String,
    pub version: String,
    pub branch: String,
    pub dirty: usize,
    pub since_tag: Option<String>,
    pub changed_files: Vec<String>,
    pub findings: Vec<Finding>,
    pub md_path: PathBuf,
    pub json_path: PathBuf,
}

/// La commande est-elle disponible ? (checkout de dev ou `ZER0_DEV=1`)
pub fn is_dev() -> bool {
    if let Ok(v) = std::env::var("ZER0_DEV") {
        let v = v.trim();
        return !matches!(v, "" | "0" | "false" | "off");
    }
    let root = crate::mods::project_root();
    root.join("Cargo.toml").is_file() && root.join(".git").exists()
}

/// Lance l'audit complet (lecture seule).
pub fn scan() -> Result<Report> {
    let root = crate::mods::project_root();
    if !root.join("Cargo.toml").is_file() || !root.join(".git").exists() {
        return Err(anyhow!(
            "pas un checkout de développement : {} (Cargo.toml + .git requis)",
            root.display()
        ));
    }
    let version = cargo_version(&root)?;
    let branch = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    let dirty = git(&root, &["status", "--porcelain"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    let date = git(&root, &["log", "-1", "--format=%cs"]).unwrap_or_else(|| "sans-date".into());

    let since_tag = git(
        &root,
        &["describe", "--tags", "--abbrev=0", "--match", "v*"],
    );
    let changed_files: Vec<String> = match &since_tag {
        Some(tag) => git(&root, &["diff", "--name-only", &format!("{tag}..HEAD")])
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect(),
        None => git(&root, &["log", "--name-only", "--pretty=format:", "-20"])
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect(),
    };

    let mut findings = Vec::new();
    scan_sources(&root, &mut findings);
    scan_backups(&root, &mut findings);
    scan_dirty(&dirty, &mut findings);
    scan_kb(&mut findings);
    scan_since_tag(&changed_files, &mut findings);

    // Tri : haute d'abord, puis par titre (stable pour le futur `fix`).
    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.title.cmp(&b.title))
    });
    for (i, f) in findings.iter_mut().enumerate() {
        f.id = format!("U{}", i + 1);
    }

    let dir = crate::config::data_dir().join("upgrade");
    std::fs::create_dir_all(&dir)?;
    let md_path = dir.join(format!("audit-{date}.md"));
    let json_path = dir.join(format!("audit-{date}.json"));
    let report = Report {
        date,
        version,
        branch,
        dirty,
        since_tag,
        changed_files,
        findings,
        md_path,
        json_path,
    };
    std::fs::write(&report.md_path, render_md(&report))?;
    std::fs::write(&report.json_path, render_json(&report))?;
    Ok(report)
}

fn cargo_version(root: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(root.join("Cargo.toml"))?;
    raw.lines()
        .find_map(|l| l.strip_prefix("version = \""))
        .and_then(|v| v.split('"').next())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("version introuvable dans Cargo.toml"))
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn scan_sources(root: &Path, out: &mut Vec<Finding>) {
    let mut files: Vec<PathBuf> = Vec::new();
    walk(&root.join("src"), &mut files);

    for path in files
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"))
    {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        let production = production_part(&text);
        let is_scanner = rel == "src/upgrade.rs";
        let lines = text.lines().count();

        // 1) unwrap/expect : un finding PAR fichier (cible corrigeable).
        // On ignore les lignes de commentaire : une phrase qui mentionne
        // `.unwrap()` ne doit pas devenir un finding.
        let code_only: String = production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let unwrap = code_only
            .lines()
            .map(|l| count_occurrences(l, ".unwrap()") + count_occurrences(l, ".expect("))
            .sum::<usize>();
        if unwrap > 0 && !is_scanner {
            let hot = HOT_FILES.iter().any(|h| rel.ends_with(*h));
            out.push(Finding {
                id: String::new(),
                severity: if hot && unwrap >= 5 {
                    Severity::Medium
                } else {
                    Severity::Low
                },
                title: format!("{unwrap} unwrap()/expect() dans {rel}"),
                detail: if hot {
                    "Chemin chaud : un I/O raté (permission, disque plein, JSON corrompu) provoque un panic au lieu d'une erreur.".into()
                } else {
                    "Hors chemin chaud ; à convertir si l'entrée est une I/O ou un parsing.".into()
                },
                files: vec![rel.clone()],
                effort: "faible".into(),
            });
        }

        // 2) TODO/FIXME/XXX : uniquement dans les commentaires, par fichier.
        if !is_scanner {
            let todo: usize = production
                .lines()
                .filter(|l| l.trim_start().starts_with("//"))
                .map(|l| {
                    count_occurrences(l, "TODO")
                        + count_occurrences(l, "FIXME")
                        + count_occurrences(l, "XXX")
                })
                .sum();
            if todo > 0 {
                out.push(Finding {
                    id: String::new(),
                    severity: Severity::Low,
                    title: format!("{todo} TODO/FIXME dans {rel}"),
                    detail: "Marqueurs dans les commentaires : à traiter ou supprimer.".into(),
                    files: vec![rel.clone()],
                    effort: "trivial".into(),
                });
            }
        }

        // 3) unsafe réel, par fichier.
        if !is_scanner
            && (code_only.contains("unsafe {")
                || code_only.contains("unsafe fn ")
                || code_only.contains("unsafe impl "))
        {
            out.push(Finding {
                id: String::new(),
                severity: Severity::High,
                title: format!("`unsafe` dans {rel}"),
                detail: "Chaque bloc `unsafe` doit être justifié par un commentaire `// SAFETY:`."
                    .into(),
                files: vec![rel.clone()],
                effort: "moyen".into(),
            });
        }

        // 4) code commenté, par fichier.
        let commented: Vec<String> = production
            .lines()
            .enumerate()
            .filter_map(|(n, line)| {
                commented_code(line).map(|code| format!("ligne {} — {code}", n + 1))
            })
            .collect();
        if !commented.is_empty() {
            out.push(Finding {
                id: String::new(),
                severity: Severity::Low,
                title: format!("{} ligne(s) de code commenté dans {rel}", commented.len()),
                detail: format!(
                    "Code désactivé (pas de la documentation) : à supprimer s'il est mort, à réactiver s'il est utile.\n{}",
                    commented.iter().take(6).cloned().collect::<Vec<_>>().join("\n")
                ),
                files: vec![rel.clone()],
                effort: "faible".into(),
            });
        }

        // 5) gros fichier : refactor manuel, pas une cible de `fix`.
        if lines > 900 {
            out.push(Finding {
                id: String::new(),
                severity: Severity::Low,
                title: format!("{rel} ({lines} lignes) — refactor manuel"),
                detail: "Découpage à faire en plusieurs PR ; `/upgrade fix` ne s'en occupe pas."
                    .into(),
                files: Vec::new(),
                effort: "moyen".into(),
            });
        }
    }
}
/// Partie « production » d'un fichier : tout ce qui précède le **premier**
/// test, qu'il soit une fonction `#[test]` ou un module `#[cfg(test)]`.
fn production_part(text: &str) -> &str {
    let mut offset = text.len();
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with("#[test]") || t.starts_with("#[cfg(test)]") {
            offset = pos;
            break;
        }
        pos += line.len();
    }
    &text[..offset]
}

/// Une ligne `// …` ressemble-t-elle à du **code désactivé** ?
///
/// Heuristique stricte : la prose et la documentation ne doivent jamais être
/// classées « code mort ».
pub fn commented_code(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let rest = t.strip_prefix("//")?;
    if rest.starts_with('/') || rest.starts_with('!') {
        return None; // doc
    }
    let code = rest.trim();
    if code.is_empty() {
        return None;
    }
    const KEYWORDS: &[&str] = &[
        "let ",
        "fn ",
        "pub ",
        "use ",
        "if ",
        "else ",
        "for ",
        "while ",
        "loop ",
        "match ",
        "impl ",
        "struct ",
        "enum ",
        "mod ",
        "return ",
        "break;",
        "continue;",
        "const ",
        "static ",
        "trait ",
        "type ",
        "unsafe ",
        "async fn ",
        "} else",
    ];
    if KEYWORDS.iter().any(|k| code.starts_with(k)) {
        return Some(code);
    }
    if code == "{" || code == "}" || code == "};" {
        return Some(code);
    }
    let words = code.split_whitespace().count();
    if code.ends_with(';')
        && !code.ends_with(" ;")
        && words <= 10
        && (code.contains('(') || code.contains('=') || code.contains("::") || code.contains('!'))
    {
        return Some(code);
    }
    None
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn scan_backups(root: &Path, out: &mut Vec<Finding>) {
    let mut files = Vec::new();
    walk(root, &mut files);
    let baks: Vec<String> = files
        .iter()
        .filter(|p| p.to_string_lossy().ends_with(".zer0.bak"))
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    if !baks.is_empty() {
        out.push(Finding {
            id: String::new(),
            severity: Severity::Low,
            title: format!("{} sauvegarde(s) .zer0.bak", baks.len()),
            detail: "Fichiers de sauvegarde laissés par text_editor : à supprimer ou .gitignore."
                .into(),
            files: baks.into_iter().take(10).collect(),
            effort: "trivial".into(),
        });
    }
}

fn scan_dirty(dirty: &usize, out: &mut Vec<Finding>) {
    if *dirty > 0 {
        out.push(Finding {
            id: String::new(),
            severity: Severity::Low,
            title: format!("{dirty} fichier(s) modifié(s) non commité(s)"),
            detail: "Un scan sur un arbre sale peut attribuer un bug au mauvais commit.".into(),
            files: Vec::new(),
            effort: "trivial".into(),
        });
    }
}

fn scan_kb(out: &mut Vec<Finding>) {
    let Ok(c) = crate::knowledge::open() else {
        return;
    };
    let Ok(mut stmt) = c.prepare(
        "SELECT d.source, COUNT(k.id)
         FROM documents d
         LEFT JOIN knowledge k ON k.document_id = d.id
         GROUP BY d.id, d.source",
    ) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
        return;
    };
    let mut groups: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    for row in rows.flatten() {
        groups
            .entry(crate::knowledge::canonical_source(&row.0))
            .or_default()
            .push(row);
    }
    let dup: Vec<String> = groups
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(canon, v)| {
            let detail: Vec<String> = v.iter().map(|(s, n)| format!("{s} ({n})")).collect();
            format!("{canon} ← {}", detail.join(" + "))
        })
        .collect();
    if !dup.is_empty() {
        out.push(Finding {
            id: String::new(),
            severity: Severity::High,
            title: format!("{} source(s) de connaissance en double", dup.len()),
            detail: "Même fichier indexé sous plusieurs formes : `zer0 kb dedupe` les fusionne."
                .into(),
            files: dup.into_iter().take(6).collect(),
            effort: "trivial".into(),
        });
    }
}

fn scan_since_tag(changed: &[String], out: &mut Vec<Finding>) {
    if changed.is_empty() {
        return;
    }
    out.push(Finding {
        id: String::new(),
        severity: Severity::Low,
        title: format!(
            "{} fichier(s) modifiés depuis la dernière release",
            changed.len()
        ),
        detail: "Périmètre prioritaire pour la revue (le reste n'a pas bougé).".into(),
        files: changed.iter().take(15).cloned().collect(),
        effort: "trivial".into(),
    });
}

fn render_md(r: &Report) -> String {
    let mut s = format!(
        "# Audit `/upgrade scan` — {}\n\n\
         - Version : {}\n- Branche : {}\n- Fichiers modifiés (non commités) : {}\n",
        r.date, r.version, r.branch, r.dirty
    );
    if let Some(tag) = &r.since_tag {
        s.push_str(&format!(
            "- Depuis `{tag}` : {} fichier(s) modifié(s)\n",
            r.changed_files.len()
        ));
    } else {
        s.push_str("- Aucun tag `v*` : périmètre = 20 derniers commits\n");
    }
    s.push_str("\n## Findings\n\n");
    if r.findings.is_empty() {
        s.push_str("Aucun finding.\n");
    }
    for f in &r.findings {
        s.push_str(&format!(
            "### {} — {} ({})\n\n{}\n\n",
            f.id,
            f.title,
            f.severity.label(),
            f.detail
        ));
        if !f.files.is_empty() {
            s.push_str("Fichiers :\n");
            for file in &f.files {
                s.push_str(&format!("- `{file}`\n"));
            }
            s.push('\n');
        }
        s.push_str(&format!("Effort : {}\n\n", f.effort));
    }
    s.push_str("\n_Prochaine étape : `/upgrade fix` (à venir)._\n");
    s
}

fn render_json(r: &Report) -> String {
    let findings: Vec<serde_json::Value> = r
        .findings
        .iter()
        .map(|f| {
            serde_json::json!({
                "id": &f.id,
                "severity": f.severity.json(),
                "title": &f.title,
                "detail": &f.detail,
                "files": &f.files,
                "effort": &f.effort,
            })
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "date": r.date,
        "version": r.version,
        "branch": r.branch,
        "dirty": r.dirty,
        "since_tag": &r.since_tag,
        "changed_files": &r.changed_files,
        "findings": findings,
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

/// Résumé court pour le chat.
pub fn summary(r: &Report) -> String {
    let high = r
        .findings
        .iter()
        .filter(|f| f.severity == Severity::High)
        .count();
    let med = r
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Medium)
        .count();
    let low = r
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Low)
        .count();
    let mut s = format!(
        "🔧 Audit {} — {} finding(s) : {} haute, {} moyenne, {} basse\n",
        r.version,
        r.findings.len(),
        high,
        med,
        low
    );
    for f in &r.findings {
        s.push_str(&format!(
            "  {} [{}] {}\n",
            f.id,
            f.severity.label(),
            f.title
        ));
    }
    s.push_str(&format!(
        "\nRapport : {}\nJSON : {}",
        r.md_path.display(),
        r.json_path.display()
    ));
    s
}

// ---------------------------------------------------------------------------
// Phase 2 : `/upgrade fix`
// ---------------------------------------------------------------------------

/// Finding relu depuis `audit-*.json` (pour le fix).
#[derive(Debug, Clone)]
pub struct FindingView {
    pub id: String,
    pub severity: String,
    pub title: String,
    pub detail: String,
    pub files: Vec<String>,
    pub effort: String,
}

/// Dernier audit JSON disponible.
pub fn latest_json() -> Option<PathBuf> {
    let dir = crate::config::data_dir().join("upgrade");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .max_by_key(|p| p.file_name().map(|n| n.to_os_string()))
}

/// Findings du dernier audit, dans l'ordre du rapport.
pub fn findings() -> Result<Vec<FindingView>> {
    let path = latest_json().ok_or_else(|| anyhow!("aucun audit : `/upgrade scan` d'abord"))?;
    let raw = std::fs::read_to_string(&path)?;
    let v: serde_json::Value = serde_json::from_str(&raw)?;
    let mut out = Vec::new();
    for f in v
        .get("findings")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        out.push(FindingView {
            id: f
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("?")
                .to_string(),
            severity: f
                .get("severity")
                .and_then(|x| x.as_str())
                .unwrap_or("low")
                .to_string(),
            title: f
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            detail: f
                .get("detail")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            files: f
                .get("files")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            effort: f
                .get("effort")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(out)
}

#[derive(Debug)]
pub struct FixOutcome {
    pub branch: String,
    pub diff: String,
    /// Le sous-agent a-t-il modifié au moins un fichier ?
    pub changed: bool,
    pub tests_ok: bool,
    pub tests_tail: String,
    pub message: String,
}

/// Corrige un finding sur une branche `upgrade/<date>`.
///
/// Garde-fous : arbre propre exigé, aucun test modifié, tests lancés après
/// le patch, **revert automatique** si les tests échouent, aucun commit.
pub async fn fix(
    finding: &FindingView,
    settings: &crate::config::Settings,
    system: &str,
    tools: Vec<crate::tools::ToolSpec>,
    options: crate::llm::llama::ChatOptions,
    ui: Option<tokio::sync::mpsc::UnboundedSender<crate::event::UiEvent>>,
) -> Result<FixOutcome> {
    // Un finding qui couvre 8 fichiers n'est pas « une correction » : le
    // sous-agent répond un plan au lieu d'agir. On refuse tôt.
    if finding.files.is_empty() {
        return Err(anyhow!(
            "finding sans fichier cible (état/refactor) : à traiter à la main"
        ));
    }
    if finding.files.len() > 3 {
        return Err(anyhow!(
            "finding trop large ({} fichiers) : `fix` corrige un point ciblé. \
             Re-scanne ou corrige à la main, puis re-scan.",
            finding.files.len()
        ));
    }
    ensure_clean_tree()?;
    let date = latest_json()
        .and_then(|p| {
            p.file_stem()
                .map(|s| s.to_string_lossy().trim_start_matches("audit-").to_string())
        })
        .unwrap_or_else(|| "sans-date".into());
    let branch = format!("upgrade/{date}");
    ensure_branch(&branch)?;

    let mut task = String::from(
        "Tu es un sous-agent de correction de ZER0|GH0ST. Corrige UNIQUEMENT le finding ci-dessous.\n\
         Tu DOIS agir avec les outils, pas décrire un plan : commence par `text_editor` (view)\n\
         le fichier concerné, puis applique la modification minimale avec `text_editor`\n\
         (str_replace/create). Ne réponds JAMAIS « I'll start by… » sans appel d'outil.\n\
         Règles absolues :\n\
         - ne modifie AUCUN test (`#[test]`, `tests/`, `#[cfg(test)]`) ;\n\
         - ne change pas le comportement en dehors du finding ;\n\
         - pas de reformatage global, pas de renommage massif ;\n\
         - si tu ne peux pas corriger proprement, ne modifie rien et explique pourquoi.\n\
         - tu peux lancer `cargo check --offline` pour vérifier.\n\n",
    );
    task.push_str(&format!(
        "Finding {} [{}] : {}\n{}\n",
        finding.id, finding.severity, finding.title, finding.detail
    ));
    if !finding.files.is_empty() {
        task.push_str("Fichiers :\n");
        for f in &finding.files {
            task.push_str(&format!("- {f}\n"));
        }
    }

    let endpoints = crate::route::chain_for_role(settings, "code");
    let (evt_tx, mut evt_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::agent::subagent::SubAgentEvent>();
    if let Some(ui) = ui.clone() {
        tokio::spawn(async move {
            while let Some(ev) = evt_rx.recv().await {
                use crate::agent::subagent::SubAgentEvent as E;
                let line = match ev {
                    E::ToolCall { name, args } => {
                        format!("⚙ {name} {}", args.chars().take(120).collect::<String>())
                    }
                    E::ToolResult { result, .. } => {
                        format!("⚙ → {}", result.lines().next().unwrap_or(""))
                    }
                    E::Fallback { from, to, reason } => {
                        format!("↪ repli {from} → {to} ({reason})")
                    }
                    E::Error(e) => format!("⚠ {e}"),
                    E::Info(i) => i,
                };
                let _ = ui.send(crate::event::UiEvent::Info(line));
            }
        });
    }
    let answer = crate::agent::subagent::run_subagent(
        endpoints,
        system.to_string(),
        task,
        tools,
        options,
        Some(evt_tx),
    )
    .await;

    let diff = git_text(&["diff", "--stat"]).unwrap_or_default();
    if diff.trim().is_empty() {
        return Ok(FixOutcome {
            branch,
            diff: String::new(),
            changed: false,
            tests_ok: false,
            tests_tail: String::new(),
            message: format!("aucune modification appliquée. Réponse du sous-agent :\n{answer}"),
        });
    }

    if let Some(ui) = &ui {
        let _ = ui.send(crate::event::UiEvent::Info("🧪 cargo test --lib…".into()));
    }
    let (tests_ok, tests_tail) = run_tests().await;
    if !tests_ok {
        let _ = git_text(&["checkout", "--", "."]);
        let _ = git_text(&["clean", "-fd"]);
    }
    Ok(FixOutcome {
        branch,
        diff,
        changed: true,
        tests_ok,
        tests_tail,
        message: answer,
    })
}

/// Fichiers modifiés/non suivis du dépôt.
pub fn dirty_files() -> Vec<String> {
    git_text(&["status", "--porcelain"])
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.get(3..).unwrap_or(l).trim().to_string())
        .collect()
}

/// Refuse de travailler sur un arbre sale (le diff serait mélangé), en
/// listant les fichiers et les issues possibles.
pub fn ensure_clean_tree() -> Result<()> {
    let files = dirty_files();
    if !files.is_empty() {
        let mut msg = format!("arbre git sale ({} fichier(s)) :\n", files.len());
        for f in files.iter().take(6) {
            msg.push_str(&format!("  - {f}\n"));
        }
        msg.push_str("→ relis avec `git diff`, puis commit… ou `/upgrade revert` pour annuler.");
        return Err(anyhow!(msg));
    }
    Ok(())
}

/// Annule les modifications en cours (patch d'un `fix` non commité).
pub fn revert() -> Result<Vec<String>> {
    let files = dirty_files();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let _ = git_text(&["checkout", "--", "."]);
    let _ = git_text(&["clean", "-fd"]);
    Ok(files)
}

/// Résumé de l'état : branche, fichiers sales, dernier audit.
pub fn status() -> String {
    let branch = git_text(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "?".into());
    let files = dirty_files();
    let audit = latest_json()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "aucun".into());
    let mut s = format!("branche: {branch}\naudit: {audit}\n");
    if files.is_empty() {
        s.push_str("arbre: propre");
    } else {
        s.push_str(&format!("arbre: {} fichier(s) modifié(s)\n", files.len()));
        for f in files.iter().take(6) {
            s.push_str(&format!("  - {f}\n"));
        }
        s.push_str("/upgrade revert pour annuler, ou commit.");
    }
    s
}

fn ensure_branch(branch: &str) -> Result<()> {
    let current = git_text(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    if current == "main" {
        let exists = git_text(&["rev-parse", "--verify", branch]).is_some();
        if exists {
            git_text(&["switch", branch]);
            // La branche peut dater d'un essai précédent : si `main` a avancé,
            // on refuse de corriger sur une base périmée.
            let up_to_date = Command::new("git")
                .current_dir(crate::mods::project_root())
                .args(["merge-base", "--is-ancestor", "main", "HEAD"])
                .status()
                .map(|st| st.success())
                .unwrap_or(true);
            if !up_to_date {
                return Err(anyhow!(
                    "branche `{branch}` en retard sur `main` : `git merge main` \
                     (ou `/upgrade revert` puis `git switch main` et supprime la branche)"
                ));
            }
        } else {
            git_text(&["switch", "-c", branch]);
        }
    } else if current != branch {
        return Err(anyhow!(
            "branche courante `{current}` : passe sur `main` ou `{branch}`"
        ));
    }
    Ok(())
}

fn git_text(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(crate::mods::project_root())
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `cargo test --offline --lib` avec 2 jobs et un plafond de 15 min.
async fn run_tests() -> (bool, String) {
    let mut cmd = tokio::process::Command::new("cargo");
    cmd.current_dir(crate::mods::project_root())
        .args(["test", "--offline", "--all-targets", "-j", "2"])
        .env("CARGO_BUILD_JOBS", "2")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let fut = cmd.output();
    match tokio::time::timeout(std::time::Duration::from_secs(900), fut).await {
        Ok(Ok(out)) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let tail: String = text
                .lines()
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            (out.status.success(), tail)
        }
        Ok(Err(e)) => (false, format!("cargo test : {e}")),
        Err(_) => (false, "cargo test : interrompu après 15 min".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occurrence_counting_is_literal() {
        assert_eq!(count_occurrences("a.unwrap().unwrap()", ".unwrap()"), 2);
        assert_eq!(count_occurrences("TODO: x\nFIXME", "TODO"), 1);
    }

    #[test]
    fn production_part_stops_at_the_first_test() {
        let t = "fn x() {}\n#[test]\nfn t() { panic!() }\n#[cfg(test)]\nmod tests {}\n";
        let p = production_part(t);
        assert!(p.contains("fn x()"));
        assert!(!p.contains("#[test]"));
        assert!(!p.contains("mod tests"));
        // Un fichier sans test est pris en entier.
        assert_eq!(production_part("fn y() {}\n"), "fn y() {}\n");
    }

    #[test]
    fn commented_code_detects_disabled_code_only() {
        assert!(commented_code("// let x = 1;").is_some());
        assert!(commented_code("  // }").is_some());
        assert!(commented_code("// pub fn f() {").is_some());
        assert!(commented_code("// foo();").is_some());
        // Documentation et prose : jamais « code commenté ».
        assert!(commented_code("/// doc publique").is_none());
        assert!(commented_code("//! doc de module").is_none());
        assert!(commented_code("// le serveur fige, ne pas utiliser").is_none());
        assert!(commented_code("// async (l'outil `0box` → débat → sous-agent).").is_none());
        assert!(commented_code(
            "// Le groupe le plus récent (relatif) est gardé, renommé en canonique ;"
        )
        .is_none());
        assert!(commented_code("// ─── section ───").is_none());
        assert!(commented_code("let x = 1;").is_none());
    }

    #[test]
    #[ignore = "écrit un rapport dans le dossier de données ; lancer à la main"]
    fn scan_smoke() {
        let r = scan().expect("scan");
        println!("{}", summary(&r));
    }

    #[test]
    fn report_renders_ids_and_paths() {
        let r = Report {
            date: "2026-11-05".into(),
            version: "0.7.32".into(),
            branch: "main".into(),
            dirty: 0,
            since_tag: Some("v0.7.31".into()),
            changed_files: vec!["src/a.rs".into()],
            findings: vec![Finding {
                id: "U1".into(),
                severity: Severity::High,
                title: "test".into(),
                detail: "détail".into(),
                files: vec!["src/a.rs".into()],
                effort: "faible".into(),
            }],
            md_path: PathBuf::from("/tmp/a.md"),
            json_path: PathBuf::from("/tmp/a.json"),
        };
        assert!(render_md(&r).contains("### U1"));
        assert!(render_json(&r).contains("\"severity\": \"high\""));
        assert!(summary(&r).contains("U1"));
    }
}
