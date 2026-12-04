//! Header épuré (maquette) : texte à gauche, badges à droite, séparateur fin.
//!
//! Pas de fond gris épais, pas de pastilles macOS. Le texte `zer0gh0st — session`
//! commence à gauche avec un padding. À droite : module fun actif (si présent),
//! zer0chan, micro, MODE SÛR, et un bouton STOP rouge cliquable. La ligne de
//! séparation (1px) prend la couleur arc-en-ciel quand l'agent travaille.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use super::risk::palette;

pub struct HeaderInfo {
    pub session_id: String,
    pub safe_mode: bool,
    /// `/yolo` actif : confirmations destructives contournées.
    pub yolo: bool,
    pub zc_on: bool,
    pub mic_on: bool,
    pub think: bool,
    #[allow(dead_code)]
    pub radio_on: bool,
    /// Nom du module fun actif (ex: "radio"), si présent.
    pub module: Option<String>,
    #[allow(dead_code)]
    pub rainbow: ratatui::style::Color,
    /// L'agent travaille (LED animées).
    pub working: bool,
    /// Index de la LED allumée (0..6) quand `working`.
    pub led_step: usize,
    // Sous-titre.
    pub workspace: String,
    pub branch: String,
    pub tool_calls: u32,
    pub approved: u32,
    pub errors: u32,
}

impl Default for HeaderInfo {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            safe_mode: true,
            yolo: false,
            zc_on: false,
            mic_on: false,
            think: false,
            radio_on: false,
            module: None,
            rainbow: palette::BORDER,
            working: false,
            led_step: 0,
            workspace: "~".into(),
            branch: String::new(),
            tool_calls: 0,
            approved: 0,
            errors: 0,
        }
    }
}

fn short_session(id: &str) -> String {
    id.strip_prefix("sess_")
        .unwrap_or(id)
        .chars()
        .take(14)
        .collect()
}

const PURPLE: ratatui::style::Color = ratatui::style::Color::Rgb(188, 140, 255);
const GREEN: ratatui::style::Color = ratatui::style::Color::Rgb(63, 185, 80);
const RED: ratatui::style::Color = ratatui::style::Color::Rgb(248, 81, 73);

fn badge(text: &str, fg: ratatui::style::Color, filled: bool) -> Span<'static> {
    if filled {
        Span::styled(
            format!(" {text} "),
            Style::default()
                .fg(fg)
                .bg(palette::PANEL)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(format!(" {text} "), Style::default().fg(palette::MUTED))
    }
}

/// Dessine le header. Retourne le Rect du bouton STOP (pour le clic souris).
pub struct HeaderHit {
    pub stop: Option<Rect>,
    pub think: Option<Rect>,
}

pub fn draw(f: &mut Frame, area: Rect, info: &HeaderInfo) -> HeaderHit {
    let header_area = Rect { height: 1, ..area };
    let border_area = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };

    // Gauche : 6 LED (statiques au repos, chenillard 500 ms quand l'agent
    // travaille) + titre + session (padding 1).
    let mut left: Vec<Span<'static>> = vec![Span::raw(" ")];
    let leds = [
        ratatui::style::Color::Rgb(248, 81, 73),
        ratatui::style::Color::Rgb(210, 153, 34),
        ratatui::style::Color::Rgb(63, 185, 80),
        ratatui::style::Color::Rgb(88, 166, 255),
        ratatui::style::Color::Rgb(188, 140, 255),
        ratatui::style::Color::Rgb(255, 123, 200),
    ];
    let dim = ratatui::style::Color::Rgb(48, 54, 61);
    for (i, c) in leds.iter().enumerate() {
        let lit = !info.working || i == info.led_step % 6;
        left.push(Span::styled(
            "●",
            Style::default().fg(if lit { *c } else { dim }),
        ));
    }
    left.push(Span::raw(" "));
    left.push(Span::styled(
        "zer0gh0st",
        Style::default()
            .fg(palette::TEXT)
            .add_modifier(Modifier::BOLD),
    ));
    let sid = short_session(&info.session_id);
    if !sid.is_empty() {
        left.push(Span::styled(
            format!(" — session {sid}"),
            Style::default().fg(palette::MUTED),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(left)), header_area);

    // Droite : badges (span, largeur) dans l'ordre exact.
    fn pair(sp: Span<'static>) -> (Span<'static>, u16) {
        let w = sp.content.chars().count() as u16;
        (sp, w)
    }
    let mut right: Vec<(Span<'static>, u16)> = Vec::new();
    {
        if let Some(m) = &info.module {
            right.push(pair(badge(&format!("⚛ {m}"), palette::BLUE, true)));
        }
        right.push(pair(badge(
            if info.zc_on {
                "🌸 zer0chan"
            } else {
                "🌸 zer0chan · F8"
            },
            PURPLE,
            info.zc_on,
        )));
        right.push(pair(badge(
            if info.mic_on {
                "📣 micro"
            } else {
                "📣 micro · F10"
            },
            if info.mic_on { GREEN } else { RED },
            info.mic_on,
        )));
        // Badge think (cliquable, F11).
        let think_text = format!(" 🧠 think {} ", if info.think { "ON" } else { "OFF" });
        let think_w = think_text.chars().count() as u16;
        let think_span = Span::styled(
            think_text,
            Style::default()
                .fg(if info.think { GREEN } else { palette::MUTED })
                .bg(palette::PANEL)
                .add_modifier(Modifier::BOLD),
        );
        right.push((think_span, think_w));
        if info.yolo {
            right.push(pair(badge("⚠ YOLO", RED, true)));
        }
        right.push(pair(badge("⛨ MODE SÛR", GREEN, info.safe_mode)));
        // Bouton STOP (rouge, cliquable).
        let stop_text = " ✋🏻 stop ESC ";
        let stop_w = stop_text.chars().count() as u16;
        right.push((
            Span::styled(
                stop_text,
                Style::default()
                    .fg(ratatui::style::Color::Rgb(255, 255, 255))
                    .bg(RED)
                    .add_modifier(Modifier::BOLD),
            ),
            stop_w,
        ));
    }

    // Rect cliquables (stop, think) par largeur cumulée depuis la droite.
    let total_w: u16 = right.iter().map(|(_, w)| *w).sum();
    let mut x = area.x + area.width.saturating_sub(total_w);
    let mut stop_rect = None;
    let mut think_rect = None;
    for (sp, w) in &right {
        let rect = Rect {
            x,
            y: area.y,
            width: *w,
            height: 1,
        };
        if sp.content.contains("stop ESC") {
            stop_rect = Some(rect);
        } else if sp.content.contains("think") {
            think_rect = Some(rect);
        }
        x += *w;
    }

    let spans: Vec<Span<'static>> = right.into_iter().map(|(sp, _)| sp).collect();
    f.render_widget(
        Paragraph::new(Line::from(spans)).alignment(ratatui::layout::Alignment::Right),
        header_area,
    );

    // Séparateur fin (1px) : couleur neutre fixe (plus d'animation arc-en-ciel).
    let line = "─".repeat(area.width as usize);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            line,
            Style::default().fg(ratatui::style::Color::Rgb(48, 54, 61)),
        ))),
        border_area,
    );

    HeaderHit {
        stop: stop_rect,
        think: think_rect,
    }
}

/// Sous-titre : workspace/branch (gauche) + compteurs (droite, vert).
pub fn draw_sub(f: &mut Frame, area: Rect, info: &HeaderInfo) {
    let left = Line::from(vec![
        Span::styled(" ", Style::default()),
        Span::styled("workspace ", Style::default().fg(palette::MUTED)),
        Span::styled(info.workspace.clone(), Style::default().fg(palette::DIM)),
        Span::styled("  ·  branche ", Style::default().fg(palette::MUTED)),
        Span::styled(
            if info.branch.is_empty() {
                "—"
            } else {
                &info.branch
            },
            Style::default().fg(palette::DIM),
        ),
    ]);
    f.render_widget(Paragraph::new(left), area);

    let right = Line::from(Span::styled(
        format!(
            "{} tool calls · {} approuvés · {} erreur ",
            info.tool_calls, info.approved, info.errors
        ),
        Style::default().fg(if info.errors > 0 {
            palette::RED
        } else {
            palette::GREEN
        }),
    ));
    f.render_widget(
        Paragraph::new(right).alignment(ratatui::layout::Alignment::Right),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn header_has_badges_and_stop() {
        let info = HeaderInfo {
            session_id: "sess_20261128T214701_032a26".into(),
            module: Some("radio".into()),
            zc_on: true,
            safe_mode: true,
            ..Default::default()
        };
        let backend = TestBackend::new(120, 2);
        let mut term = Terminal::new(backend).unwrap();
        let mut stop = None;
        term.draw(|f| {
            stop = draw(f, Rect::new(0, 0, 120, 2), &info).stop;
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..2 {
            for x in 0..120 {
                s.push_str(buf[(x, y)].symbol());
            }
        }
        assert!(s.contains("zer0gh0st"));
        assert!(s.contains("session"));
        assert!(s.contains("radio"));
        assert!(s.contains("zer0chan"));
        assert!(s.contains("MODE SÛR"));
        assert!(s.contains("stop ESC"));
        assert!(stop.is_some());
    }
}
