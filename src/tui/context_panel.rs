//! Panneau « Contexte de la session » toujours visible (brief §2.4 & §11.3).
//!
//! Rendu additif : permissions, fichiers touchés, environnement, règles,
//! snapshot/undo. La couleur signifie le risque (vert autorisé / ambre
//! confirmer / gris refusé), jamais la décoration.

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
    fn label(&self) -> &'static str {
        match self {
            Self::Allow => "✓ autorisé",
            Self::Ask => "⚠ confirmer",
            Self::Deny => "✗ refusé",
        }
    }
    fn color(&self) -> ratatui::style::Color {
        match self {
            Self::Allow => palette::GREEN,
            Self::Ask => palette::AMBER,
            Self::Deny => palette::MUTED,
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
    pub branch: String,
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

fn rule_line(label: &str, p: Policy) -> Line<'static> {
    Line::from(vec![
        Span::styled(label.to_string(), Style::default().fg(palette::TEXT)),
        Span::styled(format!("  {}", p.label()), Style::default().fg(p.color())),
    ])
}

/// Construit les lignes du panneau.
pub fn build_lines(info: &ContextInfo) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();

    out.push(Line::from(Span::styled(
        "PERMISSIONS",
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    )));
    out.push(rule_line("lecture", info.read));
    out.push(rule_line("écriture", info.write));
    out.push(rule_line("shell", info.shell));
    out.push(rule_line("réseau", info.network));

    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        format!("FICHIERS TOUCHÉS ({})", info.touched_files.len()),
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    )));
    if info.touched_files.is_empty() {
        out.push(Line::from(Span::styled(
            "aucun pour l'instant",
            Style::default().fg(palette::DIM),
        )));
    } else {
        for f in info.touched_files.iter().take(6) {
            out.push(Line::from(vec![
                Span::styled("• ", Style::default().fg(palette::AMBER)),
                Span::styled(f.clone(), Style::default().fg(palette::TEXT)),
            ]));
        }
    }

    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "ENVIRONNEMENT",
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    )));
    if !info.model.is_empty() {
        out.push(Line::from(Span::styled(
            format!("modèle {}", info.model),
            Style::default().fg(palette::TEXT),
        )));
    }
    if !info.branch.is_empty() {
        out.push(Line::from(Span::styled(
            format!("branche {}", info.branch),
            Style::default().fg(palette::TEXT),
        )));
    }

    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "RÈGLES ACTIVES",
        Style::default()
            .fg(palette::MUTED)
            .add_modifier(Modifier::BOLD),
    )));
    out.push(Line::from(Span::styled(
        "ask : write · shell · delete",
        Style::default().fg(palette::TEXT),
    )));
    out.push(Line::from(Span::styled(
        "deny : network outbound",
        Style::default().fg(palette::TEXT),
    )));

    out.push(Line::from(""));
    if info.snapshot_available {
        out.push(Line::from(Span::styled(
            "⛨ Snapshot avant écriture",
            Style::default().fg(palette::GREEN),
        )));
        out.push(Line::from(Span::styled(
            "Réversible via /undo (24 h).",
            Style::default().fg(palette::MUTED),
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
        assert!(s.contains("PERMISSIONS"));
        assert!(s.contains("lecture"));
        assert!(s.contains("Snapshot avant écriture"));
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
