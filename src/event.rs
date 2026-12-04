use crate::agent::history::ChatMessage;

/// Events sent from background agent turns back to the TUI.
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// Watchlist `0cg` : réponse de l'API (devises déjà analysées).
    CgQuotes(Vec<crate::fun::cg::Quote>),
    /// Watchlist `0cg` : échec (réseau, HTTP, JSON) — affiché tel quel.
    CgError(String),
    /// A streamed token of the assistant response.
    Token(String),
    /// A streamed token of the model's internal reasoning (thinking models).
    Reasoning(String),
    /// The model is requesting a tool call.
    ToolCall { name: String, args: String },
    /// L'agent demande confirmation pour une action destructive (brief §9).
    /// La TUI affiche un modal ; la réponse passe par `confirm::respond`.
    ConfirmRequest {
        tool: String,
        args: String,
        risk: crate::tui::risk::RiskLevel,
    },
    /// A tool finished and produced this output.
    ToolResult(String),
    /// The whole turn finished; carries the FULL conversation.
    TurnComplete(Vec<ChatMessage>),
    /// The conversation history was compacted (summary + recent messages).
    Compacted(Vec<ChatMessage>),
    /// The endpoint actually used (after any failover).
    Active(String),
    /// Something went wrong during the turn.
    Error(String),
    /// A local informational message.
    #[allow(dead_code)]
    Info(String),
    /// Une tâche planifiée est arrivée à échéance.
    TaskDue(String),
    /// Zero-chan a transcrit une commande vocale.
    Voice(String),
    /// Vote : compteur de stars GitHub + état du compte (jeton présent ou non).
    VoteState {
        stars: Option<u64>,
        starred: Option<bool>,
    },
    /// Fenêtre de contexte rapportée par le provider (tokens).
    ContextWindow(u64),
    /// Prix par token du modèle actif (USD), pour l'estimation live.
    ModelPricing { prompt: f64, completion: f64 },
    /// Liste de modèles reçue : ouvre le sélecteur de modèle.
    ModelList(Vec<crate::models::ModelEntry>),
    /// Liste de modèles demandée par l'assistant de démarrage (ne l'ouvre pas
    /// dans le sélecteur : elle alimente l'écran du wizard).
    WizardModels(Vec<crate::models::ModelEntry>),
    /// Liste de modèles `:free` pour le sélecteur `/free`.
    FreeModels(Vec<crate::models::ModelEntry>),
    /// Le bot Telegram a demandé à s'éteindre (/shutdown).
    TelegramShutdown,
    /// Usage réel renvoyé par le provider (OpenRouter) : tokens + cache + coût.
    Usage {
        input: u64,
        output: u64,
        cached: u64,
        cost: f64,
    },
    /// Un débat 0box s'est terminé (ou a été interrompu par `/stop`).
    /// La TUI s'en sert pour remettre `streaming` à `false` : sans ça, `/stop`
    /// restait armé après la fin du débat et le message final mentait.
    DebateEnd { cancelled: bool },
}
