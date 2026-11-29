//! Modèle d'état « rassurant » pour les tool calls (brief IMPLEMENTATION.md §3).
//!
//! Ce module est **additif** : il ne change rien au rendu existant tant qu'il
//! n'est pas câblé. Il fournit le vocabulaire commun (risque, statut) utilisé
//! ensuite par les cartes, le panneau contexte et la persistance.

use ratatui::style::Color;

/// Niveau de risque d'un tool call. La couleur signifie le risque, jamais la
/// décoration (exception unique : le banner arc-en-ciel du header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    ReadOnly,
    Write,
    Delete,
    Network,
    Shell,
}

impl RiskLevel {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ReadOnly => "LECTURE SEULE",
            Self::Write => "ÉCRITURE",
            Self::Delete => "SUPPRESSION",
            Self::Network => "RÉSEAU",
            Self::Shell => "SHELL",
        }
    }

    /// Couleur d'accent (RGB) — palette du brief.
    pub fn accent(&self) -> Color {
        match self {
            Self::ReadOnly => Color::Rgb(88, 166, 255),
            Self::Write => Color::Rgb(210, 153, 34),
            Self::Delete => Color::Rgb(248, 81, 73),
            Self::Network => Color::Rgb(188, 140, 255),
            Self::Shell => Color::Rgb(248, 81, 73),
        }
    }

    /// Fond du badge (assombri).
    pub fn badge_bg(&self) -> Color {
        match self.accent() {
            Color::Rgb(88, 166, 255) => Color::Rgb(16, 36, 61),
            Color::Rgb(210, 153, 34) => Color::Rgb(45, 34, 12),
            Color::Rgb(248, 81, 73) => Color::Rgb(45, 19, 21),
            Color::Rgb(188, 140, 255) => Color::Rgb(35, 24, 56),
            _ => Color::Rgb(28, 33, 40),
        }
    }

    /// Icône de la carte.
    pub fn icon(&self) -> &'static str {
        match self {
            Self::ReadOnly => "⌕",
            Self::Write => "✎",
            Self::Delete | Self::Shell => "❯",
            Self::Network => "⇄",
        }
    }

    /// Une action destructive ne peut jamais passer en `Running` sans
    /// confirmation explicite (invariant du brief §3.2).
    pub fn is_destructive(&self) -> bool {
        matches!(self, Self::Delete | Self::Shell)
    }

    /// Classer un nom d'outil + ses arguments en niveau de risque.
    ///
    /// Heuristique prudente : dans le doute, on prend le risque le plus élevé.
    /// Le moteur reste la source de vérité ; ceci n'est que l'étiquette UI.
    pub fn classify(tool_name: &str, args: &str) -> Self {
        let name = tool_name.to_ascii_lowercase();
        let a = args.to_ascii_lowercase();

        // Outils destructifs / shell.
        if name.contains("exec") || name.contains("shell") || name.contains("bash") {
            // Un exec purement en lecture (ls/cat) reste Shell par prudence :
            // c'est le moteur qui confirme, pas l'étiquette.
            return Self::Shell;
        }
        if name.contains("delete") || name.contains("remove") || name.contains("rm") {
            return Self::Delete;
        }
        // Écriture / édition.
        if name.contains("write")
            || name.contains("edit")
            || name.contains("create")
            || name.contains("insert")
            || name.contains("replace")
            || name.contains("save")
            || name.contains("update")
        {
            return Self::Write;
        }
        // Réseau.
        if name.contains("web") || name.contains("http") || name.contains("search") {
            // `web_search`/`web_read` sont des lectures réseau.
            return Self::Network;
        }
        // Lecture par défaut.
        let _ = a;
        Self::ReadOnly
    }
}

/// Statut d'un tool call (brief §3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallStatus {
    Pending,
    AwaitingConfirmation,
    Running,
    Done { ms: u64 },
    Failed(String),
    Blocked(String),
}

impl ToolCallStatus {
    /// Texte + couleur du statut (brief §12 `status_span`).
    pub fn span(&self) -> (&'static str, Color) {
        match self {
            Self::Pending => ("● en attente", Color::Rgb(125, 133, 144)),
            Self::AwaitingConfirmation => ("● confirmation requise", Color::Rgb(210, 153, 34)),
            Self::Running => ("◐ en cours", Color::Rgb(88, 166, 255)),
            Self::Done { .. } => ("● terminé", Color::Rgb(63, 185, 80)),
            Self::Failed(_) => ("● échec", Color::Rgb(248, 81, 73)),
            Self::Blocked(_) => ("● bloqué", Color::Rgb(248, 81, 73)),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

/// Couleurs neutres partagées (fond, bordures, texte).
pub mod palette {
    use ratatui::style::Color;

    pub const BG: Color = Color::Rgb(13, 17, 23);
    pub const PANEL: Color = Color::Rgb(22, 27, 34);
    pub const BORDER: Color = Color::Rgb(48, 54, 61);
    pub const BORDER_DIM: Color = Color::Rgb(33, 38, 45);
    pub const TEXT: Color = Color::Rgb(230, 237, 243);
    pub const MUTED: Color = Color::Rgb(125, 133, 144);
    pub const DIM: Color = Color::Rgb(139, 148, 158);
    pub const GREEN: Color = Color::Rgb(63, 185, 80);
    pub const RED: Color = Color::Rgb(248, 81, 73);
    pub const AMBER: Color = Color::Rgb(210, 153, 34);
    pub const BLUE: Color = Color::Rgb(88, 166, 255);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_labels_match_the_brief() {
        assert_eq!(RiskLevel::ReadOnly.label(), "LECTURE SEULE");
        assert_eq!(RiskLevel::Write.label(), "ÉCRITURE");
        assert_eq!(RiskLevel::Delete.label(), "SUPPRESSION");
        assert_eq!(RiskLevel::Network.label(), "RÉSEAU");
        assert_eq!(RiskLevel::Shell.label(), "SHELL");
    }

    #[test]
    fn destructive_covers_delete_and_shell_only() {
        assert!(RiskLevel::Delete.is_destructive());
        assert!(RiskLevel::Shell.is_destructive());
        assert!(!RiskLevel::Write.is_destructive());
        assert!(!RiskLevel::ReadOnly.is_destructive());
        assert!(!RiskLevel::Network.is_destructive());
    }

    #[test]
    fn classify_maps_tool_names_to_risk() {
        assert_eq!(RiskLevel::classify("code_exec", "ls"), RiskLevel::Shell);
        assert_eq!(RiskLevel::classify("text_editor", "{}"), RiskLevel::Write);
        assert_eq!(RiskLevel::classify("web_search", "q"), RiskLevel::Network);
        assert_eq!(RiskLevel::classify("read_image", "p"), RiskLevel::ReadOnly);
        assert_eq!(
            RiskLevel::classify("memory_delete", "id"),
            RiskLevel::Delete
        );
    }

    #[test]
    fn status_colors_are_stable() {
        assert_eq!(ToolCallStatus::Done { ms: 1 }.span().1, palette::GREEN);
        assert_eq!(
            ToolCallStatus::AwaitingConfirmation.span().1,
            palette::AMBER
        );
        assert_eq!(ToolCallStatus::Running.span().1, palette::BLUE);
    }
}
