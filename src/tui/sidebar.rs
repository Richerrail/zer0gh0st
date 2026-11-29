//! Sidebar droite scrollable (maquette §5/§6 révisée).
//!
//! Conteneur en colonne, `overflow-y: auto` : panneaux empilés avec espacement,
//! chacun une « card » (fond #161b22, bordure #30363d, coins arrondis). La
//! sidebar a son propre scroll (indépendant du transcript) + scrollbar fine
//! (#30363d) + indicateurs dégradés haut/bas.
//!
//! Ordre : Contexte (toujours) · Provider (toujours) · zer0chan (si actif) ·
//! Radio (si ouvert).

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use super::risk::palette;

/// Infos des panneaux (le Contexte est dessiné séparément, en haut).
pub struct SidebarInfo {
    pub provider: String,
    pub provider_usage: String,
    pub zc_on: bool,
    pub zc_state: String,
    /// Some(piste) si la radio est ouverte.
    pub radio: Option<String>,
}

const PANEL: ratatui::style::Color = palette::PANEL;
const BORDER: ratatui::style::Color = palette::BORDER;
const PURPLE: ratatui::style::Color = ratatui::style::Color::Rgb(188, 140, 255);
const BLUE_TITLE_BG: ratatui::style::Color = ratatui::style::Color::Rgb(16, 36, 61);

fn bg(mut style: Style) -> Style {
    style.bg = Some(PANEL);
    style
}

/// Force un fond `PANEL` sur tous les spans d'une ligne.
#[allow(dead_code)]
fn rebg(line: Line<'static>) -> Line<'static> {
    Line::from(
        line.spans
            .into_iter()
            .map(|s| Span::styled(s.content, bg(s.style)))
            .collect::<Vec<_>>(),
    )
}

/// Construit une « card » (bordure + titre + corps) en lignes de largeur `w`.
fn box_lines(
    title: &str,
    title_style: Style,
    title_bg: Option<ratatui::style::Color>,
    border_color: ratatui::style::Color,
    body: Vec<Line<'static>>,
    w: u16,
) -> Vec<Line<'static>> {
    let w = w.max(4) as usize;
    let inner = w.saturating_sub(2);
    let mut out: Vec<Line<'static>> = Vec::new();

    // Bordure haute avec titre intégré.
    let mut top = String::from("╭─");
    let t = format!(" {title} ");
    top.push_str(&t);
    let used = 2 + t.chars().count();
    for _ in used..(w - 1) {
        top.push('─');
    }
    top.push('╮');
    let title_span = Span::styled(
        format!(" {title} "),
        Style::default()
            .fg(title_style.fg.unwrap_or(palette::TEXT))
            .bg(title_bg.unwrap_or(PANEL))
            .add_modifier(Modifier::BOLD),
    );
    // Reconstruit la ligne haute en 3 spans (coin, titre, reste).
    let rest: String = top.chars().skip(2 + t.chars().count()).collect();
    out.push(Line::from(vec![
        Span::styled("╭─", bg(Style::default().fg(border_color))),
        title_span,
        Span::styled(rest, bg(Style::default().fg(border_color))),
    ]));

    // Corps (wrappé à inner, bg PANEL, entouré de │).
    for bl in body {
        for wrapped in super::cards::wrap_line_styled(&bl, inner as u16) {
            let content: String = wrapped.spans.iter().map(|s| s.content.as_ref()).collect();
            let pad = inner.saturating_sub(content.chars().count());
            let mut spans = vec![Span::styled("│", bg(Style::default().fg(border_color)))];
            spans.extend(
                wrapped
                    .spans
                    .into_iter()
                    .map(|s| Span::styled(s.content, bg(s.style))),
            );
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), bg(Style::default())));
            }
            spans.push(Span::styled("│", bg(Style::default().fg(border_color))));
            out.push(Line::from(spans));
        }
    }

    // Bordure basse.
    let bottom = "╰".to_string() + &"─".repeat(w.saturating_sub(2)) + "╯";
    out.push(Line::from(Span::styled(
        bottom,
        bg(Style::default().fg(border_color)),
    )));
    out
}

/// Empile les panneaux (avec espacement) et retourne les lignes de contenu.
fn build_content(info: &SidebarInfo, w: u16, focus: Option<usize>) -> Vec<Line<'static>> {
    let mut content: Vec<Line<'static>> = Vec::new();
    let mut idx = 0usize;
    let mut push_panel = |lines: Vec<Line<'static>>| {
        if !content.is_empty() {
            content.push(Line::from("")); // espacement ~12px
        }
        content.extend(lines);
    };
    let blue = ratatui::style::Color::Rgb(88, 166, 255);
    let border_for = |i: usize, base: ratatui::style::Color| {
        if focus == Some(i) {
            blue
        } else {
            base
        }
    };

    // 1) Provider (index 0, toujours).
    let is_free = info.provider.to_lowercase().contains(":free");
    let badge = if is_free {
        Span::styled(
            " FREE ",
            bg(Style::default()
                .fg(ratatui::style::Color::Rgb(63, 185, 80))
                .add_modifier(Modifier::BOLD)),
        )
    } else {
        Span::styled(
            " PAID ",
            bg(Style::default()
                .fg(ratatui::style::Color::Rgb(210, 153, 34))
                .add_modifier(Modifier::BOLD)),
        )
    };
    let prov_body = vec![
        Line::from(vec![
            Span::styled("◉ ", bg(Style::default().fg(palette::BLUE))),
            Span::styled(
                info.provider.clone(),
                bg(Style::default().fg(palette::TEXT)),
            ),
            Span::styled("  ▾", bg(Style::default().fg(palette::MUTED))),
            Span::raw(" "),
            badge,
        ]),
        Line::from(Span::styled(
            info.provider_usage.clone(),
            bg(Style::default().fg(palette::MUTED)),
        )),
    ];
    push_panel(box_lines(
        "⚙ Provider",
        Style::default(),
        None,
        border_for(idx, BORDER),
        prov_body,
        w,
    ));
    idx += 1;

    // 3) zer0chan (si actif).
    if info.zc_on {
        let zc_body = vec![
            Line::from(vec![
                Span::styled(" /\\_/\\  ", bg(Style::default().fg(PURPLE))),
                Span::styled(
                    format!("💬 {} ", info.zc_state),
                    bg(Style::default().fg(palette::MUTED)),
                ),
            ]),
            Line::from(vec![Span::styled(
                "( o.o )  ",
                bg(Style::default().fg(PURPLE)),
            )]),
            Line::from(vec![Span::styled(
                " > ^ <   ",
                bg(Style::default().fg(PURPLE)),
            )]),
        ];
        push_panel(box_lines(
            "✿ zer0chan",
            Style::default().fg(PURPLE),
            None,
            border_for(idx, PURPLE),
            zc_body,
            w,
        ));
        idx += 1;
    }

    // 4) Radio (si ouvert).
    if let Some(track) = &info.radio {
        let radio_body = vec![
            Line::from(vec![
                Span::styled("♪ ", bg(Style::default().fg(palette::GREEN))),
                Span::styled(track.clone(), bg(Style::default().fg(palette::TEXT))),
            ]),
            Line::from(Span::styled(
                "▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬▬",
                bg(Style::default().fg(palette::BORDER)),
            )),
            Line::from(Span::styled(
                "⏮   ⏸   ⏭",
                bg(Style::default().fg(palette::TEXT)),
            )),
        ];
        push_panel(box_lines(
            "♪ /radio        /close",
            Style::default(),
            Some(BLUE_TITLE_BG),
            border_for(idx, BORDER),
            radio_body,
            w,
        ));
    }

    content
}

/// Dessine la sidebar scrollable. Retourne le max_scroll (pour l'état).
pub fn draw_bottom(
    f: &mut Frame,
    area: Rect,
    info: &SidebarInfo,
    scroll: u16,
    focus: Option<usize>,
) -> u16 {
    draw(f, area, info, scroll, focus)
}

pub fn draw(
    f: &mut Frame,
    area: Rect,
    info: &SidebarInfo,
    scroll: u16,
    focus: Option<usize>,
) -> u16 {
    let content = build_content(info, area.width, focus);
    let total = content.len() as u16;
    let max = total.saturating_sub(area.height);

    f.render_widget(Paragraph::new(content).scroll((scroll.min(max), 0)), area);

    // Indicateurs dégradés (haut/bas) si dépassement.
    if max > 0 {
        let grad = "▔";
        if scroll > 0 {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    grad.to_string(),
                    Style::default().fg(palette::BORDER),
                ))),
                Rect { height: 1, ..area },
            );
        }
        if scroll < max {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    grad.to_string(),
                    Style::default().fg(palette::BORDER),
                ))),
                Rect {
                    y: area.y + area.height.saturating_sub(1),
                    height: 1,
                    ..area
                },
            );
        }
        // Scrollbar fine (#30363d) à droite.
        let track_h = area.height as i64;
        let thumb_h = ((area.height as i64 * area.height as i64) / (total as i64).max(1))
            .clamp(1, track_h) as u16;
        let max_i = max as i64;
        let thumb_y = area.y + ((scroll as i64 * (track_h - thumb_h as i64)) / max_i.max(1)) as u16;
        let bar_x = area.x + area.width.saturating_sub(1);
        for dy in 0..thumb_h {
            let y = thumb_y + dy;
            if y < area.y + area.height {
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "│",
                        Style::default().fg(palette::BORDER),
                    ))),
                    Rect {
                        x: bar_x,
                        y,
                        width: 1,
                        height: 1,
                    },
                );
            }
        }
    }

    max
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn text(info: &SidebarInfo, scroll: u16) -> String {
        let backend = TestBackend::new(40, 30);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            draw(f, Rect::new(0, 0, 40, 30), info, scroll, None);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..30 {
            for x in 0..40 {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn panels_present_and_conditional() {
        let base = SidebarInfo {
            provider: "Anthropic · claude-sonnet-4".into(),
            provider_usage: "52k tok".into(),
            zc_on: false,
            zc_state: "en veille".into(),
            radio: None,
        };
        let out = text(&base, 0);
        assert!(out.contains("Provider"));
        assert!(!out.contains("zer0chan"), "zer0chan masqué si inactif");
        assert!(!out.contains("/radio"), "radio masquée si fermée");

        let full = SidebarInfo {
            zc_on: true,
            zc_state: "calme... au repos".into(),
            radio: Some("Boards of Canada".into()),
            ..base
        };
        // Vue haute (60 lignes) pour voir tous les panneaux empilés.
        let backend = TestBackend::new(40, 60);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            draw(f, Rect::new(0, 0, 40, 60), &full, 0, None);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut out2 = String::new();
        for y in 0..60 {
            for x in 0..40 {
                out2.push_str(buf[(x, y)].symbol());
            }
            out2.push('\n');
        }
        assert!(out2.contains("zer0chan"));
        assert!(out2.contains("calme... au repos"));
        assert!(out2.contains("/radio"));
    }
}
