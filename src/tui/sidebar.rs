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

    // Bordure haute avec titre intégré. Le titre est tronqué pour que la ligne
    // ne déborde jamais la largeur `w`.
    let max_title = w.saturating_sub(3); // 2 pour « ╭─ », 1 pour « ╮ »
    let mut t = format!(" {title} ");
    if t.chars().count() > max_title {
        t = t
            .chars()
            .take(max_title.saturating_sub(1))
            .collect::<String>()
            + "…";
    }
    let used = 2 + t.chars().count();
    let mut rest = String::new();
    for _ in used..(w - 1) {
        rest.push('─');
    }
    rest.push('╮');
    let title_span = Span::styled(
        t.clone(),
        Style::default()
            .fg(title_style.fg.unwrap_or(palette::TEXT))
            .bg(title_bg.unwrap_or(PANEL))
            .add_modifier(Modifier::BOLD),
    );
    // Reconstruit la ligne haute en 3 spans (coin, titre, reste).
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

/// Construit la carte Provider. Elle est toujours visible : son rendu est
/// indépendant du reste de la sidebar.
pub fn provider_card(info: &SidebarInfo, w: u16, focused: bool) -> Vec<Line<'static>> {
    let border_color = if focused {
        ratatui::style::Color::Rgb(88, 166, 255)
    } else {
        BORDER
    };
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
    box_lines(
        "⚙ Provider",
        Style::default(),
        None,
        border_color,
        prov_body,
        w,
    )
}

/// Hauteur de la carte zer0chan (2 bordures + 3 lignes de corps).
pub const ZC_H: u16 = 5;

/// Construit la carte zer0chan. Comme le Provider, elle a sa propre zone fixe :
/// un module ouvert ne peut pas la masquer.
pub fn zc_card(info: &SidebarInfo, w: u16, focused: bool) -> Vec<Line<'static>> {
    let border_color = if focused {
        ratatui::style::Color::Rgb(88, 166, 255)
    } else {
        PURPLE
    };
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
    box_lines(
        "✿ zer0chan",
        Style::default().fg(PURPLE),
        None,
        border_color,
        zc_body,
        w,
    )
}

/// Empile les cartes de modules. Le Provider et zer0chan ont leur propre zone
/// fixe : ils ne sont pas ici.
fn build_content(info: &SidebarInfo, w: u16, focus: Option<usize>) -> Vec<Line<'static>> {
    let mut content: Vec<Line<'static>> = Vec::new();
    // 0 = Provider, puis zer0chan s'il est actif. Les cartes continuent après.
    let idx = 1 + info.zc_on as usize;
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

/// Dessine les panneaux sous le Provider (zer0chan, modules). Le Provider est
/// rendu par l'appelant dans sa propre zone. Retourne le max_scroll.
pub fn draw_bottom(
    f: &mut Frame,
    area: Rect,
    info: &SidebarInfo,
    scroll: u16,
    focus: Option<usize>,
) -> u16 {
    draw_rest(f, area, info, scroll, focus)
}

/// Hauteur de la carte Provider (2 bordures + 2 lignes de corps).
pub const PROVIDER_H: u16 = 4;

/// Dessine la sidebar complète : Provider en haut (toujours visible), puis les
/// autres panneaux dans la zone restante scrollable. Retourne le max_scroll.
///
/// L'app appelle `provider_card` + `draw_bottom` séparément (3 zones). Cette
/// fonction reste pour les tests et le rendu en une seule zone.
#[allow(dead_code)]
pub fn draw(
    f: &mut Frame,
    area: Rect,
    info: &SidebarInfo,
    scroll: u16,
    focus: Option<usize>,
) -> u16 {
    if area.height == 0 || area.width == 0 {
        return 0;
    }
    let prov_h = PROVIDER_H.min(area.height);
    let prov_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: prov_h,
    };
    f.render_widget(
        Paragraph::new(provider_card(info, area.width, focus == Some(0))),
        prov_area,
    );

    let after_prov = Rect {
        x: area.x,
        y: area.y + prov_h,
        width: area.width,
        height: area.height.saturating_sub(prov_h),
    };

    let zc_h = if info.zc_on {
        ZC_H.min(after_prov.height)
    } else {
        0
    };
    if zc_h > 0 {
        f.render_widget(
            Paragraph::new(zc_card(info, area.width, focus == Some(1))),
            Rect {
                height: zc_h,
                ..after_prov
            },
        );
    }

    let rest_area = Rect {
        x: area.x,
        y: after_prov.y + zc_h,
        width: area.width,
        height: after_prov.height.saturating_sub(zc_h),
    };

    draw_rest(f, rest_area, info, scroll, focus)
}

/// Dessine uniquement les panneaux sous le Provider.
fn draw_rest(
    f: &mut Frame,
    area: Rect,
    info: &SidebarInfo,
    scroll: u16,
    focus: Option<usize>,
) -> u16 {
    if area.height == 0 || area.width == 0 {
        return 0;
    }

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

    /// Le Provider ne doit jamais disparaître, même scrollé au maximum.
    #[test]
    fn provider_stays_visible_at_max_scroll() {
        let info = SidebarInfo {
            provider: "Anthropic · claude-sonnet-4".into(),
            provider_usage: "52k tok".into(),
            zc_on: true,
            zc_state: "calme... au repos".into(),
            radio: Some("Boards of Canada".into()),
        };
        let backend = TestBackend::new(40, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut max = 0;
        term.draw(|f| {
            max = draw(f, Rect::new(0, 0, 40, 12), &info, u16::MAX, None);
        })
        .unwrap();
        assert!(max > 0, "le contenu doit dépasser la zone basse");
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..12 {
            for x in 0..40 {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        assert!(
            s.contains("Provider"),
            "Provider masqué au scroll max :\n{s}"
        );
    }

    /// Un titre de carte plus large que la sidebar ne doit pas déborder.
    #[test]
    fn long_card_title_is_truncated() {
        let lines = box_lines(
            "ZER0 RADIO — un titre beaucoup trop long pour la sidebar",
            Style::default(),
            None,
            BORDER,
            vec![Line::from("corps")],
            20,
        );
        for line in &lines {
            let w: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
            assert!(w <= 20, "ligne de {w} colonnes > 20 : {line:?}");
        }
    }
}
