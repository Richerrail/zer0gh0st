//! Cartes de tool call « rassurantes » (brief IMPLEMENTATION.md §4 & §12).
//!
//! Un tool call = un objet d'interface : icône, verbe, cible, badge de risque,
//! statut, portée, cwd, diff, avertissement, boutons. Rien ne s'exécute sans
//! être d'abord affiché comme proposition.
//!
//! Module additif : fournit `render_tool_call` et `build_card_body`, utilisés
//! ensuite par le transcript. Aucun effet tant qu'il n'est pas câblé.
//!
//! Le rendu complet (`ToolCard`, `render_tool_call`, `build_card_body`…) est
//! exercé par les tests unitaires ; seul `card_notice` est branché à ce stade.
//! D'où l'`allow(dead_code)` ciblé, en attendant le câblage du transcript.
#![allow(dead_code)]

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use super::risk::{palette, RiskLevel, ToolCallStatus};

/// Carte de tool call côté UI (indépendante du format wire de l'agent).
#[derive(Debug, Clone)]
pub struct ToolCard {
    #[allow(dead_code)]
    pub id: String,
    pub verb: String,
    pub target: String,
    pub risk: RiskLevel,
    pub status: ToolCallStatus,
    pub scope: Option<String>,
    pub cwd: Option<String>,
    /// Lignes de diff / aperçu (préfixées `+`, `-` ou neutre).
    pub preview: Vec<String>,
}

impl ToolCard {
    pub fn new(
        id: impl Into<String>,
        verb: impl Into<String>,
        target: impl Into<String>,
        risk: RiskLevel,
    ) -> Self {
        Self {
            id: id.into(),
            verb: verb.into(),
            target: target.into(),
            risk,
            status: ToolCallStatus::Pending,
            scope: None,
            cwd: None,
            preview: Vec::new(),
        }
    }
}

fn status_span(status: &ToolCallStatus) -> Span<'static> {
    let (txt, color) = status.span();
    Span::styled(txt, Style::default().fg(color))
}

fn badge_span(risk: RiskLevel) -> Span<'static> {
    Span::styled(
        format!(" {} ", risk.label()),
        Style::default()
            .fg(risk.accent())
            .bg(risk.badge_bg())
            .add_modifier(Modifier::BOLD),
    )
}

/// Construit le corps de la carte (header + portée + cwd + diff + avertissement
/// + boutons). Factorisé pour être réutilisé par le rendu clippé.
pub fn build_card_body(call: &ToolCard) -> Vec<Line<'static>> {
    let accent = call.risk.accent();
    let mut body: Vec<Line<'static>> = Vec::new();

    // Header : icône + verbe + cible + badge + statut.
    body.push(Line::from(vec![
        Span::styled(
            format!(" {} ", call.risk.icon()),
            Style::default().fg(accent),
        ),
        Span::styled(call.verb.clone(), Style::default().fg(palette::MUTED)),
        Span::raw(" "),
        Span::styled(
            call.target.clone(),
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        badge_span(call.risk),
        Span::raw("  "),
        status_span(&call.status),
    ]));

    if let Some(scope) = &call.scope {
        body.push(Line::from(Span::styled(
            format!("Portée : {scope} "),
            Style::default().fg(palette::MUTED),
        )));
    }
    if let Some(cwd) = &call.cwd {
        body.push(Line::from(Span::styled(
            format!("cwd {cwd} "),
            Style::default().fg(palette::MUTED),
        )));
    }
    for line in &call.preview {
        let style = if line.starts_with('+') {
            Style::default()
                .fg(palette::GREEN)
                .bg(Color::Rgb(18, 38, 26))
        } else if line.starts_with('-') {
            Style::default().fg(palette::RED).bg(Color::Rgb(45, 19, 21))
        } else {
            Style::default().fg(palette::DIM)
        };
        body.push(Line::from(Span::styled(line.clone(), style)));
    }
    if call.risk.is_destructive() {
        body.push(Line::from(Span::styled(
            "⛨ Action irréversible. Aucune exécution sans confirmation explicite.",
            Style::default().fg(palette::RED),
        )));
    }
    body.push(Line::from(""));
    body.push(buttons_line(call));
    body
}

use ratatui::style::Color;

/// Découpe un `Line` stylé en plusieurs lignes de largeur ≤ `width`, en
/// préservant le style de chaque segment (wrap caractère par caractère).
pub fn wrap_line_styled(line: &Line, width: u16) -> Vec<Line<'static>> {
    let w = width.max(1) as usize;
    // Aplatit en (caractère, style).
    let mut cells: Vec<(char, Style)> = Vec::new();
    for sp in &line.spans {
        for ch in sp.content.chars() {
            cells.push((ch, sp.style));
        }
    }
    if cells.is_empty() {
        return vec![Line::from("")];
    }
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut i = 0;
    while i < cells.len() {
        let end = (i + w).min(cells.len());
        // Regroupe par style sur la tranche.
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut cur_style = cells[i].1;
        let mut cur = String::new();
        for &(ch, st) in &cells[i..end] {
            if st != cur_style && !cur.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut cur), cur_style));
                cur_style = st;
            }
            cur.push(ch);
        }
        if !cur.is_empty() {
            spans.push(Span::styled(cur, cur_style));
        }
        rows.push(Line::from(spans));
        i = end;
    }
    rows
}

/// Corps d'une carte rendu en lignes colorées wrappées, barre d'accent à gauche.
pub fn render_card_lines(call: &ToolCard, width: u16) -> Vec<Line<'static>> {
    let accent = call.risk.accent();
    let inner_w = width.saturating_sub(2).max(1);
    let mut out: Vec<Line<'static>> = Vec::new();
    for body_line in build_card_body(call) {
        for row in wrap_line_styled(&body_line, inner_w) {
            let mut spans: Vec<Span<'static>> =
                vec![Span::styled("▎", Style::default().fg(accent))];
            spans.extend(row.spans);
            out.push(Line::from(spans));
        }
    }
    // Ligne d'espacement après la carte.
    out.push(Line::from(Span::styled("▎", Style::default().fg(accent))));
    out
}

/// Verbe lisible dérivé du risque (pour les notices de transcript).
fn verb_for(risk: RiskLevel) -> &'static str {
    match risk {
        RiskLevel::ReadOnly => "Lire",
        RiskLevel::Write => "Modifier",
        RiskLevel::Delete => "Supprimer",
        RiskLevel::Network => "Réseau",
        RiskLevel::Shell => "Shell",
    }
}

/// Carte de tool call formatée en texte (pour un `ChatMessage::notice`).
/// Change l'allure « log brut » en carte structurée dans le transcript.
pub fn card_notice(name: &str, args: &str, status: ToolCallStatus) -> String {
    let risk = RiskLevel::classify(name, args);
    let verb = verb_for(risk);
    let target = crate::tui::summarize_tool_call(name, args);
    let (stxt, _sc) = status.span();
    format!(
        "{} {}  {}   [ {} ]   {}",
        risk.icon(),
        verb,
        target,
        risk.label(),
        stxt
    )
}

/// Carte déjà construite → texte de notice (une ligne).
///
/// Utilisé par `TurnComplete` pour réinsérer les cartes du tour après le
/// `truncate` du transcript : on ne dispose plus du `name`/`args` d'origine,
/// seulement du `ToolCard`.
pub fn card_notice_text(call: &ToolCard) -> String {
    let (stxt, _sc) = call.status.span();
    format!(
        "{} {}  {}   [ {} ]   {}",
        call.risk.icon(),
        call.verb,
        call.target,
        call.risk.label(),
        stxt
    )
}

fn buttons_line(call: &ToolCard) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    match call.status {
        ToolCallStatus::AwaitingConfirmation => {
            if call.risk.is_destructive() {
                spans.push(Span::styled(
                    " [ Dry-run d'abord ] ",
                    Style::default()
                        .fg(Color::Rgb(255, 255, 255))
                        .bg(Color::Rgb(31, 111, 235)),
                ));
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                " [ Annuler ] ",
                Style::default().fg(palette::TEXT),
            ));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                " [ Confirmer ] ",
                Style::default()
                    .fg(Color::Rgb(255, 255, 255))
                    .bg(Color::Rgb(35, 134, 54)),
            ));
        }
        ToolCallStatus::Done { .. } | ToolCallStatus::Failed(_) => {
            spans.push(Span::styled(
                " [ Voir le détail ] ",
                Style::default().fg(palette::MUTED),
            ));
            spans.push(Span::styled(
                " [ Annuler ] ",
                Style::default().fg(palette::MUTED),
            ));
        }
        _ => {}
    }
    Line::from(spans)
}

/// Rend une carte complète dans `area`.
#[allow(dead_code)]
pub fn render_tool_call(f: &mut Frame, area: Rect, call: &ToolCard) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(ratatui::symbols::border::ROUNDED)
        .border_style(Style::default().fg(palette::BORDER))
        .style(Style::default().bg(palette::PANEL));
    f.render_widget(block, area);

    let inner = Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: area.width.saturating_sub(4),
        height: area.height.saturating_sub(2),
    };
    f.render_widget(
        Paragraph::new(build_card_body(call))
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::Rgb(201, 209, 217))),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn buffer_text(area: Rect, call: &ToolCard) -> String {
        let backend = TestBackend::new(area.width, area.height);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| render_tool_call(f, area, call)).unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn read_card_shows_verb_target_and_badge() {
        let mut c = ToolCard::new("1", "Lire", "src/auth/session.ts", RiskLevel::ReadOnly);
        c.status = ToolCallStatus::Done { ms: 12 };
        let out = buffer_text(Rect::new(0, 0, 80, 6), &c);
        assert!(out.contains("Lire"));
        assert!(out.contains("src/auth/session.ts"));
        assert!(out.contains("LECTURE SEULE"));
        assert!(out.contains("terminé"));
    }

    #[test]
    fn destructive_card_shows_warning_and_dry_run() {
        let mut c = ToolCard::new("2", "Shell", "rm -rf node_modules", RiskLevel::Shell);
        c.status = ToolCallStatus::AwaitingConfirmation;
        c.scope = Some("./node_modules".into());
        let out = buffer_text(Rect::new(0, 0, 90, 8), &c);
        assert!(out.contains("SUPPRESSION") || out.contains("SHELL"));
        assert!(out.contains("irréversible"));
        assert!(out.contains("Dry-run"));
    }

    #[test]
    fn render_card_lines_wraps_and_adds_accent() {
        let mut c = ToolCard::new("m1", "Modifier", "src/auth/session.ts", RiskLevel::Write);
        c.status = ToolCallStatus::AwaitingConfirmation;
        c.preview = vec!["+ if (!token) return req.cookies.session ?? null".into()];
        let rows = render_card_lines(&c, 40);
        assert!(!rows.is_empty());
        let first: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(first.starts_with('▎'));
        let all: String = rows
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.clone()))
            .collect::<Vec<_>>()
            .join("");
        assert!(all.contains("Modifier"));
        for l in &rows {
            let w: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
            assert!(w <= 40, "ligne trop large: {w}");
        }
    }

    #[test]
    fn card_notice_is_structured() {
        let n = card_notice("code_exec", "rm -rf node_modules", ToolCallStatus::Running);
        assert!(n.contains("Shell"));
        assert!(n.contains("SHELL"));
        assert!(n.contains("en cours"));
        let r = card_notice("text_editor", "{}", ToolCallStatus::Done { ms: 5 });
        assert!(r.contains("Modifier"));
        assert!(r.contains("ÉCRITURE"));
        assert!(r.contains("terminé"));
    }

    #[test]
    fn write_card_shows_diff_lines_colored() {
        let mut c = ToolCard::new("3", "Modifier", "src/auth/session.ts", RiskLevel::Write);
        c.status = ToolCallStatus::AwaitingConfirmation;
        c.preview = vec![
            "  const token = req.headers.authorization".into(),
            "- if (!token) return null".into(),
            "+ if (!token) return req.cookies.session ?? null".into(),
        ];
        let out = buffer_text(Rect::new(0, 0, 90, 10), &c);
        assert!(out.contains("ÉCRITURE"));
        assert!(out.contains("if (!token)"));
        assert!(out.contains("Confirmer"));
    }
}
