//! Panneau « Contexte de la session » toujours visible (brief §2.4 & §11.3).
//!
//! Rendu compact : permissions sur une ligne, fichiers touchés, environnement,
//! règles, snapshot. La couleur signifie le risque (vert autorisé / ambre
//! confirmer / rouge refusé), jamais la décoration.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use super::risk::palette;

/// Politique d'une permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Allow,
    Ask,
    Deny,
}

impl Policy {
    fn color(&self) -> ratatui::style::Color {
        match self {
            Self::Allow => palette::GREEN,
            Self::Ask => palette::AMBER,
            Self::Deny => palette::RED,
        }
    }
}

/// Données affichées par le panneau (clonées depuis l'état de l'app).
#[derive(Debug, Clone)]
pub struct ContextInfo {
    #[allow(dead_code)]
    pub session_id: String,
    #[allow(dead_code)]
    pub workspace: String,
    #[allow(dead_code)]
    pub branch: String,
    #[allow(dead_code)]
    pub model: String,
    #[allow(dead_code)]
    pub safe_mode: bool,
    pub read: Policy,
    pub write: Policy,
    pub shell: Policy,
    pub network: Policy,
    pub touched_files: Vec<String>,
    pub snapshot_available: bool,
}

impl Default for ContextInfo {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            workspace: "~".into(),
            branch: String::new(),
            model: String::new(),
            safe_mode: false,
            read: Policy::Allow,
            write: Policy::Ask,
            shell: Policy::Ask,
            network: Policy::Deny,
            touched_files: Vec::new(),
            snapshot_available: true,
        }
    }
}

/// Pastille d'état d'une permission : vert = autorisé, ambre = confirmer,
/// rouge = refusé. La couleur porte le sens, jamais la décoration.
fn dot(p: Policy) -> Span<'static> {
    Span::styled("●", Style::default().fg(p.color()))
}

/// Une permission en une ligne : `Read ●`.
fn perm_item(label: &'static str, p: Policy) -> Vec<Span<'static>> {
    vec![
        Span::styled(label, Style::default().fg(palette::TEXT)),
        dot(p),
        Span::raw(" "),
    ]
}

/// Ligne compacte des 4 permissions. Tient sur une seule ligne de panneau.
fn perms_line(info: &ContextInfo) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::styled(
        "PERM ",
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    )];
    spans.extend(perm_item("Read ", info.read));
    spans.extend(perm_item("Write ", info.write));
    spans.extend(perm_item("Shell ", info.shell));
    spans.extend(perm_item("Net ", info.network));
    Line::from(spans)
}

fn section(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    ))
}

/// Lignes « RÈGLES ACTIVES », dérivées des politiques réelles.
///
/// Une ligne par niveau : `allow`, `ask`, `deny`. Une ligne vide est omise.
fn rules_lines(info: &ContextInfo) -> Vec<Line<'static>> {
    let mut allow: Vec<&str> = Vec::new();
    let mut ask: Vec<&str> = Vec::new();
    let mut deny: Vec<&str> = Vec::new();

    for (label, p) in [
        ("read", info.read),
        ("write", info.write),
        ("shell", info.shell),
        ("network", info.network),
    ] {
        match p {
            Policy::Allow => allow.push(label),
            Policy::Ask => ask.push(label),
            Policy::Deny => deny.push(label),
        }
    }

    let mut out = Vec::new();
    for (level, items) in [("allow", allow), ("ask", ask), ("deny", deny)] {
        if items.is_empty() {
            continue;
        }
        out.push(Line::from(Span::styled(
            format!("{level} : {}", items.join(" · ")),
            Style::default().fg(palette::TEXT),
        )));
    }
    out
}

/// Construit les lignes du panneau (version compacte).
///
/// Les permissions tiennent sur une ligne. Le provider et le modèle sont
/// affichés dans la carte Provider : rien n'est répété ici.
pub fn build_lines(info: &ContextInfo) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();

    out.push(perms_line(info));

    out.push(section(&format!(
        "FICHIERS TOUCHÉS ({})",
        info.touched_files.len()
    )));
    if info.touched_files.is_empty() {
        out.push(Line::from(Span::styled(
            "aucun pour l'instant",
            Style::default().fg(palette::DIM),
        )));
    } else {
        for f in info.touched_files.iter().take(4) {
            out.push(Line::from(vec![
                Span::styled("• ", Style::default().fg(palette::AMBER)),
                Span::styled(f.clone(), Style::default().fg(palette::TEXT)),
            ]));
        }
    }

    out.push(section("RÈGLES ACTIVES"));
    for line in rules_lines(info) {
        out.push(line);
    }

    if info.snapshot_available {
        out.push(Line::from(Span::styled(
            "⛨ Snapshot avant écriture",
            Style::default().fg(palette::GREEN),
        )));
    }

    out
}

/// Dessine le panneau dans `area`.
#[allow(dead_code)]
pub fn draw(f: &mut Frame, area: Rect, info: &ContextInfo) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(ratatui::symbols::border::ROUNDED)
        .border_style(Style::default().fg(palette::BORDER))
        .style(Style::default().bg(palette::PANEL))
        .title(Span::styled(
            " ⛨ Contexte de la session ",
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(build_lines(info))
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(palette::TEXT)),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn panel_shows_permissions_and_snapshot() {
        let info = ContextInfo::default();
        let backend = TestBackend::new(40, 24);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, Rect::new(0, 0, 40, 24), &info))
            .unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..24 {
            for x in 0..40 {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        assert!(s.contains("Contexte de la session"));
        assert!(s.contains("PERM"));
        assert!(s.contains("Read"));
        assert!(s.contains("Snapshot avant écriture"));
    }

    #[test]
    fn permissions_fit_on_one_line() {
        let lines = build_lines(&ContextInfo::default());
        assert!(lines[0].spans.len() > 1, "4 permissions sur 1 ligne");
        let first: String = lines[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        for label in ["Read", "Write", "Shell", "Net"] {
            assert!(first.contains(label), "permission {label} manquante");
        }
        // La ligne doit tenir dans la largeur du panneau (40 col - 2 bordures).
        assert!(first.chars().count() <= 38, "trop large : {first}");
    }

    #[test]
    fn compact_panel_is_shorter_than_15_lines() {
        let lines = build_lines(&ContextInfo::default());
        assert!(
            lines.len() <= 10,
            "panneau trop haut : {} lignes",
            lines.len()
        );
    }

    #[test]
    fn rules_follow_real_policies() {
        // Réseau en `Ask` : la règle doit dire `ask`, jamais `deny`.
        let info = ContextInfo {
            network: Policy::Ask,
            ..Default::default()
        };
        let joined: String = build_lines(&info)
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("ask : write · shell · network"));
        assert!(!joined.contains("deny : network outbound"));
    }

    #[test]
    fn rules_omit_empty_levels() {
        let info = ContextInfo {
            read: Policy::Allow,
            write: Policy::Allow,
            shell: Policy::Allow,
            network: Policy::Allow,
            ..Default::default()
        };
        let lines = rules_lines(&info);
        assert_eq!(lines.len(), 1, "un seul niveau : allow");
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "allow : read · write · shell · network");
    }

    #[test]
    fn touched_files_are_listed() {
        let info = ContextInfo {
            touched_files: vec!["src/auth/session.ts".into()],
            ..Default::default()
        };
        let lines = build_lines(&info);
        let joined: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.clone()))
            .collect::<Vec<_>>()
            .join("");
        assert!(joined.contains("src/auth/session.ts"));
        assert!(joined.contains("FICHIERS TOUCHÉS (1)"));
    }
}
