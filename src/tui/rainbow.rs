//! Banner arc-en-ciel du header (brief §13).
//!
//! Seul élément multi-couleurs animé du TUI. La bordure du header est neutre au
//! repos et parcourt l'arc-en-ciel (400 ms/frame) uniquement quand l'agent
//! travaille. Le texte du header ne change jamais.

use ratatui::style::Color;

/// Palette arc-en-ciel (6 teintes).
pub const RAINBOW: [Color; 6] = [
    Color::Rgb(248, 81, 73),   // rouge
    Color::Rgb(210, 153, 34),  // ambre
    Color::Rgb(63, 185, 80),   // vert
    Color::Rgb(88, 166, 255),  // bleu
    Color::Rgb(188, 140, 255), // violet
    Color::Rgb(255, 123, 200), // rose
];

/// Couleur neutre au repos (bordure).
pub const NEUTRAL: Color = Color::Rgb(48, 54, 61);

/// Frame courante (0..RAINBOW.len()) à partir de la phase d'animation.
pub fn frame(anim_phase: u32) -> usize {
    (anim_phase as usize / 6) % RAINBOW.len()
}

/// Couleur de la bordure : arc-en-ciel si l'agent travaille, neutre sinon.
pub fn color(anim_phase: u32, working: bool) -> Color {
    if working {
        RAINBOW[frame(anim_phase)]
    } else {
        NEUTRAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_at_rest() {
        assert_eq!(color(0, false), NEUTRAL);
        assert_eq!(color(123, false), NEUTRAL);
    }

    #[test]
    fn cycles_through_rainbow_when_working() {
        let mut seen = std::collections::HashSet::new();
        for p in (0..60u32).step_by(6) {
            seen.insert(color(p, true));
        }
        // Les 6 teintes doivent apparaître sur un cycle complet.
        assert_eq!(seen.len(), RAINBOW.len());
    }

    #[test]
    fn frame_wraps_within_bounds() {
        for p in 0..600u32 {
            assert!(frame(p) < RAINBOW.len());
        }
    }
}
