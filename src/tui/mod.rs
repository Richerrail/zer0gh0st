mod banner;
mod blueprint;
mod cards;
mod context_panel;
mod header;
mod menu;
mod neon;
mod picker;
mod provider_add;
mod rainbow;
pub mod risk;
mod sidebar;
mod whale;
mod wizard;

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use std::thread;
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::agent::history::ChatMessage;
use crate::config::{self, Settings};
use crate::event::UiEvent;
use crate::http_client;
use crate::llm::llama::ChatOptions;
use crate::models;
use crate::providers;
use crate::route;
use crate::select;
use crate::theme;
use crate::tools::ToolSpec;

/// Assemble le prompt système de base et, si elle existe, le texte du persona.
/// (fonction pure : testable sans App ni disque)
fn compose_system(base: &str, persona: Option<(&str, &str)>) -> String {
    match persona {
        Some((name, content)) => format!("{base}\n\n## Persona : {name}\n{content}"),
        None => base.to_string(),
    }
}

/// Aide par défaut : uniquement ce dont un nouvel utilisateur a besoin.
/// Le reste est derrière `/help all` (le pouvoir reste, le bruit part).
const HELP_SHORT: &str =
    "Commandes essentielles (tape `/` pour la palette, `/help all` pour tout) :

  /setup              assistant de démarrage (8 étapes)
  /login  /logout     connexion provider → clé → modèle, ou retrait
  /provider           choisir un provider (menu)
  /model              choisir un modèle (menu)
  /free               modèles gratuits (menu)
  /theme              thèmes de couleurs (menu)
  /sound on|off       sons d'interface (défaut : off)
  /0cl                shell dans le panneau latéral (zer0CL)
  /role               rôles ; /role set <rôle> ouvre un menu
  /route              chaîne de bascule si un modèle échoue
  /think              raisonnement on/off
  /codeexec           shell on/off (F4) — mêmes droits que toi, sans bac à sable
  /readwrite          écriture de fichiers on/off (F3)
  /img <chemin>       joindre une image
  /kb  /memory  /task outils (base locale, mémoire, tâches)
  /telegram           bot à distance on/off
  /help all           la liste complète (26 commandes de plus)
  /quit  /new  /chats session

  Touches : Échap arrêter · F2 palette · F3 écriture · F4 shell · F5 aide
            F6 sessions · F7 relance · F8 0chan · F10 micro · Ctrl+O déplier un outil";

/// Plafond defensif du tampon de streaming. Au-dela, le texte supplementaire
/// n'est plus stocke, mais la perte est signalee dans le fil (jamais en silence).
pub const STREAM_CAP: usize = 1_200_000;

/// Cache des libellés du popup Chats, limité à la **fenêtre visible**.
#[derive(Default)]
pub struct ChatLabelCache {
    /// Identité de la liste + bornes de la fenêtre : invalide le cache dès
    /// qu'on rouvre le popup ou qu'on fait défiler.
    key: Option<(usize, usize, usize, usize)>,
    labels: Vec<String>,
}

pub struct App {
    pub messages: Vec<ChatMessage>,
    pub input: String,
    /// Position du curseur dans `input` (index **en caractères**).
    pub cursor: usize,
    pub should_quit: bool,
    pub streaming: bool,
    pub streaming_text: String,
    /// Vrai quand `STREAM_CAP` a ete atteint pendant le tour courant.
    pub stream_truncated: bool,
    /// Caractères déjà reçus dans `streaming_text`. Évite un
    /// `chars().count()` O(n) à chaque token streamé.
    pub streaming_chars: usize,
    pub reasoning_text: String,
    /// Cache de rendu incremental du stream live.
    stream_cache: StreamCache,
    /// Cache de rendu incremental du raisonnement.
    reason_cache: StreamCache,
    /// Animates the banner (rainbow phase).
    pub anim_phase: u16,
    /// Chat scroll offset from the top, and whether we follow new output.
    pub scroll: u16,
    pub auto_scroll: bool,
    pub max_scroll: u16,
    pub thinking: bool,
    pub max_tokens: u32,
    pub temperature: f32,
    /// Real conversation history (conversation roles only).
    pub conversation: Vec<ChatMessage>,
    /// Display index where transient turn output begins.
    pub display_mark: usize,
    /// System prompt (kept for commands like /compact).
    pub system: String,
    /// Base system prompt without any persona applied.
    pub base_system: String,
    /// Prompt dédié au mode local (court, sans les fonctions cloud).
    pub system_local: String,
    /// Streaming réseau (`/stream off` = réponse en un bloc).
    pub stream_enabled: bool,
    /// Active persona name, if any.
    pub persona: Option<String>,
    pub all_tools: Vec<ToolSpec>,
    pub read_write: bool,
    pub code_exec: bool,
    pub provider_id: String,
    pub provider_name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    /// Endpoint actually used last (after failover), for the status bar.
    pub active_endpoint: String,
    /// Forced role (None = auto-select per message).
    pub forced_role: Option<String>,
    /// Role chosen for the last message.
    pub last_role: String,
    /// Routage par rôle actif (miroir de la config, pour l'affichage).
    pub roles_enabled: bool,
    /// Sélecteur ouvert (`/model` ou `/provider` sans argument).
    pub picker: Option<picker::Picker>,
    /// Assistant de première connexion (écran plein).
    pub wizard: Option<wizard::Wizard>,
    /// Overlay `/provider add` (ajout guidé d'un provider).
    pub provider_add: Option<provider_add::ProviderAdd>,
    /// Saisie masquée (clé API, jeton) : le buffer reste réel, l'affichage non.
    pub secret_mode: bool,
    /// Mod « 0cg » : watchlist crypto (panneau latéral). `None` = jamais ouvert.
    pub cg: Option<crate::fun::cg::Cg>,
    /// Cible à appliquer quand la liste de modèles arrivera (ex. rôle à définir).
    pub pending_picker_target: Option<String>,
    /// Liste de tâches animée : (index du message, tâches chargées).
    pub task_view: Option<(usize, Vec<crate::tasks::Task>)>,
    /// Image en attente, jointe au prochain message envoyé (data URL).
    pub pending_image: Option<String>,
    pub pending_image_name: Option<String>,
    /// Ids de modèles acceptant une image, d'après le catalogue `/models`.
    pub vision_models: Vec<String>,
    /// Zone du fil de conversation (clic droit, molette).
    pub chat_rect: Rect,
    /// Défilement réellement appliqué au fil.
    pub chat_scroll: u16,
    /// Cache de rendu : (index du message, largeur, empreinte) → lignes.
    ///
    /// Sans lui, chaque frame re-découpait et re-parsait **toute** la
    /// conversation (O(conversation) par frame, donc par token). Le cache est
    /// invalidé quand le nombre de messages change.
    pub chat_cache: std::collections::HashMap<(usize, u16, u64), Vec<Line<'static>>>,
    /// Nombre de messages au moment où le cache a été vidé pour la dernière fois.
    pub chat_cache_len: usize,
    /// Cache de rendu des cartes d'outils : (message, largeur, empreinte carte).
    /// Evite de re-rendre toutes les cartes a chaque frame.
    pub card_cache: std::collections::HashMap<(usize, u16, u64), Vec<Line<'static>>>,
    /// Empreintes des messages : (hash, longueur du contenu, déplié).
    /// Évite de re-hacher tout l'historique à chaque frame.
    pub fingerprints: Vec<Option<(u64, usize, bool)>>,
    /// Cache du compteur de caractères de l'historique (`estimate_tokens`).
    /// Clé : (nombre de messages, history_epoch, longueur du dernier message).
    pub tokens_cache: std::cell::Cell<Option<(usize, u64, usize, usize)>>,
    /// Blocs de sortie d'outil rendus : (1ʳᵉ ligne, dernière ligne, index message).
    pub block_ranges: Vec<(u16, u16, usize)>,
    /// Full-screen fun mode (chat by default).
    pub mode: crate::fun::Mode,
    pub radio: crate::fun::radio::Radio,
    pub bintime: crate::fun::bintime::BinTime,
    pub pong: crate::fun::pong::Pong,
    /// Side panel (right of the agent): bintime or radio.
    pub side_mode: Option<crate::fun::Mode>,
    /// Mod `t0p` (moniteur) : créé à la demande (le warmup prend ~250 ms).
    pub top: Option<crate::fun::top::Top>,
    /// Mod `0file` (explorateur) : créé à la demande.
    pub file: Option<crate::fun::file::FileExplorer>,
    /// Mod `zer0CL` (shell) : créé à la demande.
    pub term: Option<crate::fun::term::Term>,
    /// Registry des modules fun dynamiques (chargés depuis .so).
    pub fun_registry: Option<crate::fun::FunRegistry>,
    /// Module fun dynamique actif (nom du module).
    pub active_fun_module: Option<String>,
    /// Menu `/fun` ouvert dans le side-mode (list / reload / open).
    pub fun_menu: bool,
    /// Sélection courante dans le menu `/fun open`.
    pub fun_menu_sel: usize,
    /// Overlay `/zer0build` (aide et gestion des modules).
    pub zer0build_overlay: bool,
    /// Modal de confirmation d'action destructive (brief §9) ouvert.
    pub confirm_mode: bool,
    /// Écrivain de session persistée (None si désactivé).
    pub session_writer: Option<crate::session::TranscriptWriter>,
    /// Métadonnées de la session courante.
    pub session_meta: Option<crate::session::SessionMeta>,
    /// Id du dernier tool call proposé (pour le Finished).
    pub session_last_tool_id: String,
    /// Verrou exclusif de la session courante (brief §9).
    pub session_lock: Option<crate::session::LockGuard>,
    /// Bandeau de reprise à auto-masquer après 5 s (index message + instant).
    pub resume_notice: Option<(usize, std::time::Instant)>,
    /// Dirty flag pour le rendu incrémental (ne dessiner que si changé/animé).
    pub dirty: bool,
    /// Cartes de tool call par index de message (rendu coloré dans le transcript).
    pub card_by_msg: std::collections::HashMap<usize, cards::ToolCard>,
    /// Scroll de la sidebar (indépendant du transcript).
    pub sidebar_scroll: u16,
    /// Scroll max de la sidebar (renvoyé par le rendu).
    pub sidebar_max: u16,
    /// Hauteur de la zone modules (resizer manuel). `None` = occupe tout
    /// l'espace restant sous le Provider.
    pub panel_h: Option<u16>,
    /// Hauteur réellement disponible pour la zone modules au dernier rendu.
    /// Sert de base au resizer.
    pub panel_avail: u16,
    /// L'usage réel a-t-il été loggé pour ce tour ?
    pub usage_logged_turn: bool,
    /// Prix du modèle actif : (prompt, completion) en USD/token.
    pub model_pricing: Option<(f64, f64)>,
    /// Coût réel cumulé de la session (ou estimé si le provider ne publie rien).
    pub session_cost: f64,
    /// Estimation du coût du tour en cours (mise à jour à chaque token).
    pub live_turn_cost: f64,
    /// Estimation des tokens d'entrée au début du tour.
    pub turn_input_tokens: u64,
    /// Génération de l'historique, incrémentée à chaque remplacement complet.
    pub history_epoch: u64,
    /// Génération au début du tour en cours, pour ignorer un TurnComplete périmé.
    pub turn_epoch: u64,
    /// Estimation des tokens des schémas d'outils (ajoutée à l'input).
    pub tools_tokens: usize,
    /// Focus clavier sur la sidebar (Tab) + index du panneau sélectionné.
    pub focus_sidebar: bool,
    pub sidebar_sel: usize,
    /// Zone écran du panneau 0file (molette / clics).
    pub file_rect: Rect,
    /// Zone écran du panneau zer0CL (molette).
    pub term_rect: Rect,
    /// Whether the side panel has keyboard focus.
    pub focus_panel: bool,
    /// Auto-inject relevant knowledge into the prompt.
    pub kb_auto: bool,
    /// Input history (recall with ↑/↓).
    pub history: Vec<String>,
    pub hist_pos: Option<usize>,
    pub hist_draft: String,
    /// Zero-chan (voice assistant).
    pub zc: crate::zerochan::ZeroChan,
    pub btn_0chan: Option<Rect>,
    pub btn_mic: Option<Rect>,
    /// Vote : compteur de stars GitHub observé (None = inconnu).
    pub vote_stars: Option<u64>,
    /// Vote : le compte courant a-t-il starré le dépôt ? (None = inconnu).
    pub vote_starred: Option<bool>,
    /// Zones cliquables des pouces (bas-droite de l'écran principal).
    pub btn_vote_up: Option<Rect>,
    /// Rect du bouton STOP du header (clic souris d'urgence).
    pub btn_stop: Option<Rect>,
    /// Rect du badge think (clic souris).
    pub btn_think: Option<Rect>,
    pub btn_vote_down: Option<Rect>,
    /// Sélection souris (texte affiché à l'écran).
    pub sel_anchor: Option<(u16, u16)>,
    pub sel_head: Option<(u16, u16)>,
    pub screen: Vec<String>,
    /// Si Some, affiche le pop-up d'anciennes conversations avec (liste des fichiers, index sélectionné).
    pub chats_popup: Option<(Vec<std::path::PathBuf>, usize)>,
    /// Cache borné (~20 entrées) des libellés affichés dans le popup Chats.
    pub chats_label_cache: std::cell::RefCell<ChatLabelCache>,
    /// Fenêtre de contexte du modèle actif (tokens).
    pub context_window: u64,
    /// L'utilisateur a forcé le contexte (/ctx) — la sonde ne l'écrase pas.
    pub ctx_manual: bool,
    /// Bot Telegram lancé depuis la TUI (None = arrêté).
    pub tg: Option<crate::telegram::Handle>,
    /// Zone écran du panneau latéral quand un mod est ouvert : c'est de son
    /// bord que part l'onde néon.
    pub panel_rect: Rect,
    /// Dernier événement clavier traité (pour déduplication sur Windows).
    pub last_key_event: Option<(KeyCode, KeyModifiers, std::time::Instant)>,
    /// Animation « baleine deepseek » en cours (None = rien à l'écran).
    pub whale: Option<whale::Whale>,
}

impl App {
    fn settings(&self) -> Settings {
        Settings {
            provider_id: self.provider_id.clone(),
            provider_name: self.provider_name.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
        }
    }

    /// Context d'exécution des outils (`0box`) : réinstallé à chaque changement
    /// de politique d'outils (F3/F4, `/readwrite`, `/codeexec`).
    ///
    /// Sans ça, l'outil `0box` gardait la politique du démarrage : désactiver
    /// `code_exec` après coup ne retirait pas le shell aux sous-agents.
    pub fn refresh_runtime(&self) {
        crate::tools::set_runtime(crate::tools::Runtime {
            settings: self.settings(),
            system: self.system.clone(),
            options: ChatOptions {
                max_tokens: self.max_tokens,
                thinking: self.thinking,
                temperature: self.temperature,
                tools_mode: crate::llm::llama::ToolsMode::Native,
                stream: true,
                local: false,
            },
            all_tools: self.all_tools.clone(),
            read_write: self.read_write,
            code_exec: self.code_exec,
        });
    }

    /// Recharge provider / modèle / clé depuis la config.
    ///
    /// Nécessaire après `/provider add|use|remove` : la TUI gardait sinon des
    /// valeurs périmées (ancien base_url, ancienne clé, ancien modèle) alors que
    /// la config avait changé — divergence classique avec le CLI.
    pub fn reload_settings(&mut self) {
        let s = config::resolve();
        self.provider_id = s.provider_id;
        self.provider_name = s.provider_name;
        self.base_url = s.base_url;
        self.api_key = s.api_key;
        self.model = s.model;
        self.roles_enabled = config::roles_enabled();
    }

    /// Recompute the effective system prompt from base + active persona.
    fn refresh_system(&mut self) {
        let persona = self
            .persona
            .as_ref()
            .and_then(|name| crate::personas::get(name).map(|c| (name.clone(), c)));
        self.system = compose_system(
            &self.base_system,
            persona.as_ref().map(|(n, c)| (n.as_str(), c.as_str())),
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    settings: Settings,
    system: String,
    all_tools: Vec<ToolSpec>,
    options: ChatOptions,
    allow_exec: bool,
    resume: bool,
    resume_messages: Vec<ChatMessage>,
    resume_notice: Option<String>,
) -> Result<()> {
    let system = crate::enrich_system(system);
    let g_initial = config::load_global();
    let theme_warning = match theme::activate(g_initial.theme.as_deref().unwrap_or("ghost")) {
        Ok(_) => None,
        Err(e) => {
            let _ = theme::activate("ghost");
            Some(format!("⚠ thème de couleurs ignoré : {e}"))
        }
    };
    // Panic hook d'abord : toute sortie anormale doit restaurer le terminal.
    crate::platform::install_panic_hook();
    let mut terminal = ratatui::init();
    // Garde-fou : coupe souris/collage/mode brut même si on sort par panic.
    let mut term_guard = crate::platform::TerminalGuard::arm();
    // Console Windows : page de code UTF-8 avant tout rendu, sinon les emoji
    // et les accents sortent en mojibake (page OEM 437/850).
    crate::platform::set_utf8_output();
    // ConPTY/console Windows : QuickEdit gèle la sortie jusqu'à une touche.
    crate::platform::disable_quick_edit();
    // Active les confirmations interactives (brief §9). Sans ça, le moteur
    // refuse toute action destructive (retourne Cancel).
    crate::confirm::attach_ui();
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste
    );

    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    thread::spawn(move || {
        while let Ok(ev) = crossterm::event::read() {
            if input_tx.send(ev).is_err() {
                break;
            }
        }
    });

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiEvent>();
    // Canal UI pour les confirmations (modal) depuis les threads de calcul.
    crate::confirm::attach_ui_with(ui_tx.clone());

    let ctx_override = config::load_global().context_window;
    let ctx_win = ctx_override
        .or_else(|| known_context(&settings.model))
        // Inconnu : on suppose 32 k plutôt que 200 k. Surestimer la fenêtre
        // fait envoyer un historique trop long, que le provider refuse (400).
        .unwrap_or(32_768);

    let mut initial_messages = vec![ChatMessage::notice(
        "Bonjour 👋, je suis Zer0. Comment puis-je t'aider ?",
    )];
    if let Some(warning) = theme_warning {
        initial_messages.push(ChatMessage::notice(warning));
    }

    let mut app = App {
        messages: initial_messages,
        input: String::new(),
        cursor: 0,
        should_quit: false,
        streaming: false,
        streaming_text: String::new(),
        stream_truncated: false,
        streaming_chars: 0,
        reasoning_text: String::new(),
        stream_cache: StreamCache::default(),
        reason_cache: StreamCache::default(),
        anim_phase: 0,
        scroll: 0,
        auto_scroll: true,
        max_scroll: 0,
        conversation: Vec::new(),
        display_mark: 0,
        system: system.clone(),
        base_system: system.clone(),
        system_local: crate::config::local_system_prompt(),
        stream_enabled: crate::config::stream_enabled(),
        persona: None,
        all_tools,
        read_write: true,
        code_exec: allow_exec || g_initial.code_exec,
        provider_id: settings.provider_id,
        provider_name: settings.provider_name,
        base_url: settings.base_url,
        api_key: settings.api_key,
        model: settings.model,
        active_endpoint: String::new(),
        forced_role: None,
        last_role: String::new(),
        roles_enabled: config::roles_enabled(),
        picker: None,
        wizard: None,
        provider_add: None,
        secret_mode: false,
        cg: None,
        pending_picker_target: None,
        task_view: None,
        pending_image: None,
        pending_image_name: None,
        vision_models: Vec::new(),
        chat_rect: Rect::default(),
        chat_scroll: 0,
        block_ranges: Vec::new(),
        chat_cache: std::collections::HashMap::new(),
        chat_cache_len: 0,
        card_cache: std::collections::HashMap::new(),
        fingerprints: Vec::new(),
        tokens_cache: std::cell::Cell::new(None),
        mode: crate::fun::Mode::Chat,
        radio: crate::fun::radio::Radio::new(),
        bintime: crate::fun::bintime::BinTime::new(),
        pong: crate::fun::pong::Pong::new(),
        side_mode: None,
        top: None,
        file: None,
        file_rect: Rect::default(),
        term: None,
        term_rect: Rect::default(),
        fun_registry: crate::fun::FunRegistry::new(None, true).ok(),
        active_fun_module: None,
        fun_menu: false,
        fun_menu_sel: 0,
        zer0build_overlay: false,
        confirm_mode: false,
        session_writer: None,
        session_meta: None,
        session_last_tool_id: String::new(),
        session_lock: None,
        resume_notice: None,
        dirty: true,
        card_by_msg: std::collections::HashMap::new(),
        sidebar_scroll: 0,
        sidebar_max: 0,
        panel_h: None,
        panel_avail: 0,
        usage_logged_turn: false,
        model_pricing: None,
        session_cost: 0.0,
        live_turn_cost: 0.0,
        turn_input_tokens: 0,
        history_epoch: 0,
        turn_epoch: 0,
        tools_tokens: 0,
        focus_sidebar: false,
        sidebar_sel: 0,
        focus_panel: false,
        kb_auto: true,
        history: Vec::new(),
        hist_pos: None,
        hist_draft: String::new(),
        zc: crate::zerochan::ZeroChan::new(),
        btn_0chan: None,
        btn_mic: None,
        vote_stars: None,
        vote_starred: None,
        btn_vote_up: None,
        btn_stop: None,
        btn_think: None,
        btn_vote_down: None,
        sel_anchor: None,
        sel_head: None,
        screen: Vec::new(),
        chats_popup: None,
        chats_label_cache: std::cell::RefCell::new(ChatLabelCache::default()),
        context_window: ctx_win,
        ctx_manual: ctx_override.is_some(),
        tg: None,
        panel_rect: Rect::default(),
        last_key_event: None,
        whale: None,
        thinking: options.thinking || g_initial.thinking,
        max_tokens: options.max_tokens,
        temperature: options.temperature,
    };

    // Contexte runtime pour l'outil `0box` (débat réel lancé par le modèle) :
    // mêmes réglages, mêmes options, mêmes outils que la TUI.
    app.refresh_runtime();

    // Config illisible = clés potentiellement perdues : on le montre une fois.
    if let Some(msg) = config::corruption() {
        app.messages
            .push(ChatMessage::notice(format!("⚠ configuration : {msg}")));
    }

    // Mode local : dire tout de suite ce qui ne s'applique pas.
    if config::resolve().provider_id == "local" {
        let mut msg = String::from("🖥 Mode local — un seul modèle chargé. Non disponible :\n");
        for l in crate::local::limitations() {
            msg.push_str(&format!("  · {l}\n"));
        }
        msg.push_str("  · llama-server est préchargé en arrière-plan (port 8080).");
        app.messages.push(ChatMessage::notice(msg));

        // Préchargement : on paie les ~4 s de démarrage pendant que
        // l'utilisateur lit l'écran, au lieu de les payer au premier message.
        let ui = ui_tx.clone();
        let model = app.model.clone();
        tokio::spawn(async move {
            if crate::local::is_up().await {
                return;
            }
            let _ = ui.send(UiEvent::Info(
                "⏳ mode local : préchargement du modèle…".into(),
            ));
            match crate::local::ensure(Some(&model)).await {
                Ok(msg) => {
                    let _ = ui.send(UiEvent::Info(format!("🖥 {msg}")));
                }
                Err(e) => {
                    let _ = ui.send(UiEvent::Info(format!("⚠ mode local : {e}")));
                }
            }
        });
    }

    // Avis de mise à jour : vérification réseau en arrière-plan, au plus une
    // fois par 24 h, silencieuse en cas d'échec. Aucune action automatique :
    // l'utilisateur décide (`/update`).
    {
        let ui = ui_tx.clone();
        tokio::spawn(async move {
            if let Some(msg) = crate::update::startup_check().await {
                let _ = ui.send(UiEvent::Info(msg));
            }
        });
    }

    // Planificateur : rappelle les tâches arrivées à échéance (une fois par
    // session et par tâche). Aucune exécution automatique : c'est un rappel.
    {
        let ui = ui_tx.clone();
        tokio::spawn(async move {
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                let now = crate::tasks::now_secs();
                for t in crate::tasks::load() {
                    if t.status == crate::tasks::Status::Done {
                        continue;
                    }
                    if let Some(due) = t.due {
                        if due <= now && seen.insert(t.id.clone()) {
                            let _ = ui.send(UiEvent::TaskDue(format!("{} — {}", t.id, t.text)));
                        }
                    }
                }
            }
        });
    }

    // Persona persistée : on la restaure au démarrage (elle l'était pas avant,
    // donc `/whoami` semblait ne pas agir après un relancement).
    if let Some(name) = config::load_global().persona.clone() {
        if crate::personas::get(&name).is_some() {
            app.persona = Some(name.clone());
            app.refresh_system();
            app.messages.push(ChatMessage::notice(format!(
                "🎭 persona restaurée : {name}"
            )));
        }
    }

    // Première connexion (ou assistant interrompu) : on prend l'utilisateur par
    // la main. `--resume`/`--once` ne sont pas concernés (headless).
    {
        let g = config::load_global();
        if !g.setup_done {
            let step = wizard::Step::from_idx(g.setup_step);
            wizard::start(&mut app, &ui_tx, step);
        }
    }

    // Démarrage = NOUVELLE conversation (l'ancienne est archivée → F6).
    // Avec `--resume`, on reprend la conversation active à la place.
    if resume {
        let restored = crate::convo::load_repaired(200);
        if !restored.is_empty() {
            let n = restored.len();
            app.messages = restored.clone();
            app.conversation = restored;
            app.display_mark = app.messages.len();
            app.messages.push(ChatMessage::notice(format!(
                "🗂️ session reprise ({n} messages) — F6 pour les autres"
            )));
        }
    } else {
        let _ = crate::convo::clear();
        app.messages.push(ChatMessage::notice(
            "🗂️ nouvelle conversation (précédente archivée — F6 pour la recharger)",
        ));
    }

    // Reprise d'une session persistée (brief PERSISTANCE.md) : on réaffiche le
    // transcript rejoué (display uniquement — le contexte modèle repart neuf,
    // compromis assumé pour ne pas réinjecter des tool messages orphelins).
    if !resume_messages.is_empty() {
        app.messages = resume_messages;
        app.display_mark = app.messages.len();
        if let Some(notice) = resume_notice {
            app.messages.push(ChatMessage::notice(notice));
            app.resume_notice = Some((app.messages.len() - 1, std::time::Instant::now()));
        }
    }

    // Crée la session persistée (brief PERSISTANCE.md) : dossier + Header +
    // meta.json. Chaque événement du tour est ensuite appendé (apply_ui).
    {
        let workspace = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "~".into());
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        let model = app.active_endpoint.clone();
        match crate::session::create_session(&workspace, "", &user, &model) {
            Ok((id, writer, meta, lock)) => {
                app.session_writer = Some(writer);
                app.session_meta = Some(meta);
                app.session_lock = Some(lock);
                app.messages.push(ChatMessage::notice(format!(
                    "💾 session {id} — transcript persisté (reprise : --continue)"
                )));
                // Purge de rétention en arrière-plan (brief §7.3), non bloquante.
                let cur = id.clone();
                let ui = ui_tx.clone();
                tokio::spawn(async move {
                    let removed = crate::session::purge(&cur, &Default::default());
                    if !removed.is_empty() {
                        let _ = ui.send(UiEvent::Info(format!(
                            "🧹 {} session(s) purgée(s) (rétention)",
                            removed.len()
                        )));
                    }
                });
            }
            Err(e) => {
                app.messages.push(ChatMessage::notice(format!(
                    "⚠ persistance indisponible : {e}"
                )));
            }
        }
    }

    // Estimation des tokens des schémas d'outils (ajoutée à l'input affiché/loggé).
    app.tools_tokens = serde_json::to_string(
        &app.all_tools
            .iter()
            .map(ToolSpec::to_openai)
            .collect::<Vec<_>>(),
    )
    .map(|s| s.chars().count() / 4)
    .unwrap_or(0);

    probe_context(&app, &ui_tx);

    // Vote : au tout premier lancement, on propose de connecter GitHub (une
    // fois) ; ensuite on se contente d'un rappel discret. Sans jeton, le 👍
    // ouvre le navigateur au lieu de poser une vraie star.
    if let Some(msg) = crate::vote::invitation_startup() {
        app.messages.push(ChatMessage::notice(msg));
        crate::vote::note_rappel();
    }

    // Vote : compteur de stars + état du compte (chargé une fois, en tâche de fond).
    {
        let ui = ui_tx.clone();
        tokio::spawn(async move {
            let (stars, starred) = crate::vote::state().await;
            let _ = ui.send(UiEvent::VoteState { stars, starred });
        });
    }

    let result = event_loop(&mut terminal, &mut app, &mut input_rx, &mut ui_rx, &ui_tx).await;

    // Termine proprement la session persistée (Closed + meta atomique).
    if let (Some(mut w), Some(mut meta)) = (app.session_writer.take(), app.session_meta.take()) {
        crate::session::close_session(&mut w, &mut meta, crate::session::EndReason::Clean);
    }

    // Plus de confirmations interactives après la TUI (répond Cancel au pending).
    crate::confirm::detach_ui();
    // Nettoyage unique : le garde-fou est désarmé, il ne fera rien au Drop.
    term_guard.disarm();
    crate::platform::restore_terminal();
    result
}

/// Trace de diagnostic de la boucle TUI. Activée par `ZER0_TUI_TRACE=1`.
/// Écrit dans un fichier (stderr est le terminal, on ne peut pas y écrire).
fn trace(msg: &str) {
    use std::io::Write;
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        std::env::var("ZER0_TUI_TRACE")
            .map(|v| v != "0" && !v.is_empty())
            .unwrap_or(false)
    });
    if !on {
        return;
    }
    let path = std::env::temp_dir().join("zer0-tui-trace.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{:?} {msg}", std::time::SystemTime::now());
    }
}

/// Journal toujours actif des événements lents (> seuil), pour diagnostiquer
/// les gels sans demander de variable d'environnement. Écrit rarement.
fn slow_log(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("zer0-tui-slow.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{:?} {msg}", std::time::SystemTime::now());
    }
}

#[allow(clippy::too_many_arguments)]
async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    input_rx: &mut UnboundedReceiver<Event>,
    ui_rx: &mut UnboundedReceiver<UiEvent>,
    ui_tx: &UnboundedSender<UiEvent>,
) -> Result<()> {
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Repaint de sécurité. Le rendu est piloté par le drapeau `dirty` : si un
    // réveil est manqué (ConPTY Windows peut ne pas rafraîchir l'écran tant
    // qu'aucune touche n'arrive), la TUI reste figée sur l'avant-dernière
    // image alors que l'état final est correct. Ce tick force un `draw` au
    // moins une fois par seconde. `ratatui` ne réécrit que les cellules qui
    // changent : au repos, le coût de sortie est nul.
    let mut safety = tokio::time::interval(Duration::from_millis(1000));
    safety.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Pendant un stream, borner le rendu. Sur Windows/ConPTY, un flux rapide
    // peut saturer le terminal et figer l'affichage jusqu'à une touche. On
    // démarre à 10 fps et on s'adapte : si un draw est lent, on espace encore.
    let mut stream_frame = Duration::from_millis(if cfg!(windows) { 100 } else { 33 });
    let mut last_draw = std::time::Instant::now();
    let mut last_loop = std::time::Instant::now();

    loop {
        let loop_gap = last_loop.elapsed();
        // Au repos, le tick de sécurité réveille la boucle toutes les ~1 s :
        // ce n'est pas un gel. On ne journalise que pendant un stream ou les
        // vraies attentes longues (> 2 s).
        if loop_gap >= Duration::from_millis(500)
            && (app.streaming || loop_gap >= Duration::from_millis(2000))
        {
            slow_log(&format!(
                "loop gap {}ms streaming={} msgs={}",
                loop_gap.as_millis(),
                app.streaming,
                app.messages.len()
            ));
        }
        last_loop = std::time::Instant::now();
        // Coalescence : on applique **tout** ce qui est déjà arrivé avant de
        // dessiner. Sans ça, chaque `UiEvent::Token` déclenchait un rendu complet
        // de la conversation (re-wrap + re-parse markdown de tous les messages),
        // soit O(conversation) par token.
        // Budget borne : la boucle doit ceder la main. Un flux de Tokens peut
        // produire plus vite que la consommation ; sans borne, ce `while` ne
        // se vide jamais et le `select!` en dessous n'est plus atteint. La TUI
        // se fige entierement : plus de clavier, plus de ticker, plus de rendu.
        let coalesce_until = std::time::Instant::now() + Duration::from_millis(4);
        let mut coalesced = 0usize;
        while coalesced < 512 {
            match ui_rx.try_recv() {
                Ok(ev) => {
                    apply_ui(ev, app, ui_tx);
                    coalesced += 1;
                }
                Err(_) => break,
            }
            if std::time::Instant::now() >= coalesce_until {
                break;
            }
        }

        // Rendu incrémental (brief §5) : ne dessine que si l'état a changé
        // (dirty) ou si quelque chose s'anime. Au repos → 0 redraw, CPU ~0.
        let animating = app.streaming
            || app.mode != crate::fun::Mode::Chat
            || app.side_mode.is_some()
            || app.zc.on
            || app.task_view.is_some()
            || app.whale.is_some()
            || !app.code_exec
            || app.resume_notice.is_some();
        if (app.dirty || animating) && (!app.streaming || last_draw.elapsed() >= stream_frame) {
            let t0 = std::time::Instant::now();
            terminal.draw(|f| draw(f, app))?;
            let draw_ms = t0.elapsed().as_millis();
            app.dirty = false;
            last_draw = std::time::Instant::now();
            if draw_ms >= 100 {
                slow_log(&format!(
                    "draw {}ms coalesced={} msgs={} streaming={}",
                    draw_ms,
                    coalesced,
                    app.messages.len(),
                    app.streaming
                ));
            }
            if app.streaming {
                // Backoff adaptatif : un terminal lent reçoit moins de frames.
                if draw_ms >= 50 {
                    stream_frame = (stream_frame * 2).min(Duration::from_millis(250));
                } else if draw_ms <= 10 {
                    stream_frame = (stream_frame / 2).max(Duration::from_millis(33));
                }
            }
            trace(&format!(
                "draw {}ms coalesced={coalesced} animating={animating} msgs={} streaming={}",
                draw_ms,
                app.messages.len(),
                app.streaming
            ));
        }

        trace(&format!(
            "wait dirty={} animating={animating} streaming={}",
            app.dirty, app.streaming
        ));
        tokio::select! {
            maybe = input_rx.recv() => {
                trace("wake:input");
                if let Some(ev) = maybe {
                    let t = std::time::Instant::now();
                    handle_input(ev, app, ui_tx);
                    let ms = t.elapsed().as_millis();
                    if ms >= 50 {
                        slow_log(&format!("input {}ms", ms));
                    }
                }
            }
            maybe = ui_rx.recv() => {
                trace("wake:ui");
                if let Some(ev) = maybe {
                    let t = std::time::Instant::now();
                    apply_ui(ev, app, ui_tx);
                    let ms = t.elapsed().as_millis();
                    if ms >= 50 {
                        slow_log(&format!("apply_ui {}ms streaming={}", ms, app.streaming));
                    }
                }
            }
            _ = safety.tick() => {
                // Repaint de sécurité : force un rendu même si `dirty` est faux.
                // Corrige le gel « il faut appuyer sur une touche pour dégeler ».
                trace("wake:safety");
                app.dirty = true;
            }
            _ = ticker.tick(), if app.streaming
                || app.mode != crate::fun::Mode::Chat
                || app.side_mode.is_some()
                || app.zc.on
                || app.task_view.is_some()
                // Animation « baleine deepseek » en cours.
                || app.whale.is_some()
                // Clignotement de l'avertissement F4 (shell désarmé).
                || !app.code_exec
                // Clignotement F4 pendant une confirmation en attente.
                || app.confirm_mode
                // Bandeau de reprise : garde le ticker actif 5 s pour l'auto-masquer.
                || app.resume_notice.is_some() =>
            {
                app.anim_phase = app.anim_phase.wrapping_add(6);
                // Auto-masquage du bandeau de reprise après 5 s (brief §6.3).
                if let Some((idx, t0)) = app.resume_notice {
                    if t0.elapsed() >= Duration::from_secs(5) {
                        if app.messages.get(idx).map(|m| m.role == "notice").unwrap_or(false) {
                            app.messages.remove(idx);
                            app.chat_cache.clear();
                            app.chat_cache_len = usize::MAX;
                        }
                        app.resume_notice = None;
                    }
                }
                // L'animation de la baleine se termine toute seule : on la retire
                // pour que le ticker (`if … || app.whale.is_some()`) s'arrête.
                if app.whale.as_ref().is_some_and(|w| w.done()) {
                    app.whale = None;
                }
                // Animation des tâches en cours (un pas toutes les ~480 ms).
                if let Some((idx, tasks)) = app.task_view.clone() {
                    let still_there = app
                        .messages
                        .get(idx)
                        .map(|m| {
                            m.role == "notice"
                                && m.content
                                    .as_deref()
                                    .map(|c| c.starts_with("Tâches ("))
                                    .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if still_there {
                        app.messages[idx].content = Some(crate::tasks::format_tasks(
                            &tasks,
                            Some((app.anim_phase / 6) as usize),
                        ));
                        invalidate_fingerprint(app, idx);
                    } else {
                        app.task_view = None;
                    }
                }
                if app.zc.on {
                    app.zc.tick();
                    // Arrêt automatique de l'écoute après MAX_REC_SECS.
                    if let Some(el) = app.zc.rec_elapsed() {
                        if el > crate::zerochan::MAX_REC_SECS {
                            toggle_mic(app, ui_tx);
                        }
                    }
                }
                if app.mode == crate::fun::Mode::Radio
                    || app.side_mode == Some(crate::fun::Mode::Radio)
                {
                    app.radio.tick();
                }
                if app.mode == crate::fun::Mode::BinTime
                    || app.side_mode == Some(crate::fun::Mode::BinTime)
                {
                    app.bintime.tick();
                }
                if app.mode == crate::fun::Mode::Top
                    || app.side_mode == Some(crate::fun::Mode::Top)
                {
                    if let Some(t) = &mut app.top {
                        t.tick();
                    }
                }
                if app.mode == crate::fun::Mode::Cg
                    || app.side_mode == Some(crate::fun::Mode::Cg)
                {
                    tick_cg(app, ui_tx);
                }
                if app.mode == crate::fun::Mode::Pong {
                    app.pong.step();
                }
                // Tick du module fun dynamique actif
                if let Some(module_name) = &app.active_fun_module {
                    if let Some(registry) = &mut app.fun_registry {
                        let mut ctx = zer0fun_api::Context {
                            term_width: app.chat_rect.width,
                            term_height: app.chat_rect.height,
                            ..Default::default()
                        };
                        registry.on_tick(module_name, &mut ctx);
                        if ctx.exit {
                            app.active_fun_module = None;
                        }
                    }
                }
                // Hot-reload : vérifier les mises à jour des modules
                if let Some(registry) = &mut app.fun_registry {
                    let reloaded = registry.check_updates().unwrap_or_default();
                    for name in reloaded {
                        app.messages.push(ChatMessage::notice(format!(
                            "🔄 Module '{}' rechargé",
                            name
                        )));
                    }
                }
            }
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

/// Applique un `UiEvent`. `Voice` a un effet de bord (il envoie le message),
/// d'où ce point d'entrée unique partagé par la boucle et la coalescence.
fn apply_ui(ev: UiEvent, app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    app.dirty = true;
    match ev {
        UiEvent::Voice(t) => {
            app.zc.state = crate::zerochan::State::Idle;
            input_set(app, t);
            send_message(app, ui_tx);
        }
        other => handle_ui(other, app),
    }
}

/// Base system prompt + liste explicite des outils (ce modèle ignore souvent le
/// paramètre `tools` de l'API ; il faut le lui dire dans le prompt). Utile pour
/// les sous-agents qui reçoivent des outils (sinon le modèle « hallucine »).
fn system_with_tools(base: &str, tools: &[ToolSpec]) -> String {
    let mut s = base.to_string();
    if !tools.is_empty() {
        s.push_str(
            "\n\n## Outils disponibles (utilise-les pour AGIR — ne dis jamais « je ne peux pas exécuter » quand un outil le permet)\n",
        );
        for t in tools {
            s.push_str(&format!("- {} : {}\n", t.name, t.description));
        }
    }
    s
}

fn start_turn(app: &mut App, text: String, ui_tx: &UnboundedSender<UiEvent>) {
    // Activité de chat : réarme la veille et relance l'embedder s'il avait été
    // arrêté après inactivité (uniquement s'il a été lancé par zer0).
    crate::local::touch_chat_activity();
    if crate::local::manual_embed_restart() {
        // Linux / faible RAM : pas de relance automatique. On propose une fois.
        if crate::local::take_embed_stopped_notice() {
            app.messages.push(ChatMessage::notice(
                "🧠 Embedder arrêté pour économiser la mémoire. \
                 Tape `/embeddings start` pour le relancer, \
                 ou `/embeddings unset` pour le désactiver.",
            ));
        }
    } else {
        crate::local::spawn_embed_restart_for_chat();
    }
    // Effacer avant de lancer la tâche : Échap immédiatement après l'envoi
    // ne doit pas être effacé au démarrage asynchrone du tour.
    crate::cancel::clear();
    let role = match &app.forced_role {
        Some(r) => r.clone(),
        None => route::auto_role(&text).to_string(),
    };
    app.last_role = role.clone();
    let search_text = text.clone();
    let mut user_msg = ChatMessage::user(text.clone());
    if let Some(img) = app.pending_image.take() {
        user_msg.image = Some(img);
        if let Some(name) = app.pending_image_name.take() {
            app.messages
                .push(ChatMessage::notice(format!("🖼 envoyée : {name}")));
        }
    }
    app.conversation.push(user_msg);
    persist_message(app, "user", &text);
    app.messages.push(ChatMessage::user(text));
    if let Some(m) = app.conversation.last() {
        let _ = crate::convo::append(m);
    }
    let endpoints = route::chain_for_role(&app.settings(), &role);
    let utility = route::chain_for_role(&app.settings(), "utility");
    let target = endpoints
        .first()
        .map(|e| e.label.clone())
        .unwrap_or_else(|| "—".to_string());
    app.messages.push(ChatMessage::notice(if app.roles_enabled {
        format!("🎯 rôle {role} → {target}")
    } else {
        format!("🎯 modèle unique → {target} (bascule désactivée)")
    }));
    app.display_mark = app.messages.len();
    app.streaming = true;
    app.streaming_text.clear();
    app.streaming_chars = 0;
    app.stream_truncated = false;
    app.reasoning_text.clear();
    app.auto_scroll = true;
    app.turn_input_tokens = estimate_tokens(app) as u64;
    app.live_turn_cost = 0.0;
    app.turn_epoch = app.history_epoch;

    let tools: Vec<ToolSpec> = app
        .all_tools
        .iter()
        .filter(|t| {
            (t.name != "text_editor" || app.read_write) && (t.name != "code_exec" || app.code_exec)
        })
        .cloned()
        .collect();
    // Local = chat conversationnel : aucun outil (l'agent outillé est cloud).
    let tools = if app.provider_id == "local" {
        Vec::new()
    } else {
        tools
    };

    // Deux prompts distincts : court pour le local (CPU), complet pour le cloud.
    let system = crate::local::pick_system(&app.provider_id, &app.system, &app.system_local);
    // llama.cpp ≥ 0.6 gère les outils natifs. `ZER0_LOCAL_TOOLS=prompt` force
    // le protocole texte pour un serveur ancien (qui figeait dès 2 outils).
    let local_mode = app.provider_id == "local";
    // Local : raisonnement coupé côté serveur, aucun outil envoyé.
    let options = ChatOptions {
        max_tokens: app.max_tokens,
        thinking: app.thinking,
        temperature: app.temperature,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: app.stream_enabled,
        local: local_mode,
    };
    let messages = app.conversation.clone();
    // Pas de base de connaissances en local : tokens de préfill inutiles.
    let kb_auto = app.kb_auto && !local_mode;
    let ctx_window = app.context_window;
    let settings = app.settings();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Mode local : llama-server doit tourner avant tout appel.
        if settings.provider_id == "local" {
            if crate::cancel::is_cancelled() {
                let _ = ui.send(UiEvent::TurnComplete(messages));
                return;
            }
            let is_up = tokio::select! {
                biased;
                _ = crate::cancel::cancelled() => {
                    let _ = ui.send(UiEvent::TurnComplete(messages));
                    return;
                }
                up = crate::local::is_up() => up,
            };
            if !is_up {
                let _ = ui.send(UiEvent::Info(
                    "⏳ mode local : démarrage de llama-server…".into(),
                ));
            }
            // Le serveur peut continuer à démarrer : ce n'est pas une réponse
            // de l'agent et on ne tue pas un serveur potentiellement partagé.
            let local = tokio::select! {
                biased;
                _ = crate::cancel::cancelled() => {
                    let _ = ui.send(UiEvent::TurnComplete(messages));
                    return;
                }
                result = crate::local::ensure(Some(&settings.model)) => result,
            };
            match local {
                Ok(msg) => {
                    let _ = ui.send(UiEvent::Info(format!("🖥 {msg}")));
                }
                Err(e) => {
                    let _ = ui.send(UiEvent::Error(format!("mode local : {e}")));
                    return;
                }
            }
        }
        let mut system = system;
        // Liste explicite des outils disponibles : ce modèle ignore souvent le
        // paramètre `tools` de l'API, il faut le lui dire dans le prompt.
        if !tools.is_empty() {
            system.push_str(
                "\n\n## Outils disponibles (utilise-les pour AGIR — ne dis jamais « je ne peux pas exécuter » quand un outil le permet)\n",
            );
            for t in &tools {
                system.push_str(&format!("- {} : {}\n", t.name, t.description));
            }
        }
        // Connaissance locale : bloc partagé avec `--once` (`crate::knowledge_block`).
        if kb_auto {
            let knowledge = tokio::select! {
                biased;
                _ = crate::cancel::cancelled() => {
                    let _ = ui.send(UiEvent::TurnComplete(messages));
                    return;
                }
                result = crate::knowledge_block(&search_text) => result,
            };
            if let Some((block, srcs)) = knowledge {
                system.push_str(&block);
                let _ = ui.send(UiEvent::Info(format!(
                    "📚 connaissance injectée : {}",
                    srcs.join(", ")
                )));
            }
        }
        let mut base = messages;
        // Seuil de compaction : 60 % de la fenêtre **réelle** du modèle (min
        // 4 000). Définition unique dans `compact::budget_for`.
        let budget = crate::agent::compact::budget_for(ctx_window);
        if crate::agent::compact::estimate_tokens(&base) >= budget {
            let (b, outcome) = tokio::select! {
                biased;
                _ = crate::cancel::cancelled() => {
                    let _ = ui.send(UiEvent::TurnComplete(base));
                    return;
                }
                result = crate::agent::compact::compact_now(utility, &system, base.clone(), 6) => result,
            };
            if matches!(outcome, crate::agent::compact::CompactOutcome::Compacted) {
                let _ = ui.send(UiEvent::Compacted(b.clone()));
            }
            base = b;
        }
        crate::agent::turn::run_turn_budgeted(
            endpoints,
            system,
            base,
            tools,
            options,
            ui,
            crate::agent::turn::max_iterations(),
            crate::agent::turn::max_tool_calls(),
        )
        .await;
    });
}

fn send_message(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    let text = app.input.trim().to_string();
    if text.is_empty() {
        return;
    }
    app.input.clear();
    app.cursor = 0;

    // Historique d'entrée (↑ le rappelle). On n'y met JAMAIS une commande
    // porteuse de secret (`/provider add … <clé>`, `/login`, `/vault`…) :
    // l'historique est persisté sur disque et relu à la frappe.
    if !contains_secret(&text) && !app.history.last().map(|h| h == &text).unwrap_or(false) {
        app.history.push(text.clone());
    }
    app.hist_pos = None;
    app.hist_draft.clear();

    // Les commandes restent disponibles PENDANT une génération (/stop, /telegram…).
    if text.starts_with('/') {
        handle_command(app, &text, ui_tx);
        return;
    }
    if app.streaming {
        return;
    }

    start_turn(app, text, ui_tx);
}

/// Une commande porte-t-elle un secret qui ne doit pas finir dans l'historique
/// d'entrée (persisté sur disque) ?
///
/// Volontairement large : mieux vaut perdre le rappel ↑ d'une commande que
/// laisser une clé API en clair dans `~/.local/share/zer0gh0st/history`.
fn contains_secret(text: &str) -> bool {
    let t = text.trim();
    if !t.starts_with('/') {
        return false;
    }
    let mut words = t.split_whitespace();
    let cmd = words.next().unwrap_or("");
    match cmd {
        // `/provider add <id> [<base_url>] [<nom>] <clé>` : tout ajout porte
        // une clé, sauf la forme nue qui ouvre l'overlay.
        "/provider" => {
            let sub = words.next().unwrap_or("");
            sub == "add" && words.next().is_some()
        }
        // Commandes dont chaque argument est un secret.
        "/login" | "/vault" | "/remember" => words.next().is_some(),
        _ => false,
    }
}

fn nudge(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    if app.streaming {
        return;
    }
    app.messages
        .push(ChatMessage::notice("👉 Coup de coude (Nudge)"));
    let text = "Continue ton raisonnement ou ton exécution.".to_string();
    start_turn(app, text, ui_tx);
}

/// Échap et /stop demandent le même arrêt coopératif, sans fermer la TUI.
fn request_stop(app: &mut App) {
    if app.streaming {
        if !crate::cancel::is_cancelled() {
            crate::cancel::request();
            app.messages.push(ChatMessage::notice("⏹ arrêt demandé…"));
        }
    } else {
        app.messages
            .push(ChatMessage::notice("Rien à interrompre."));
    }
}

/// Convertit un événement clavier crossterm en événement zer0fun.
fn convert_key_event(k: crossterm::event::KeyEvent) -> zer0fun_api::Event {
    use zer0fun_api::{Event, KeyEvent};

    let key = match k.code {
        KeyCode::Char(c) => {
            // Gérer les modificateurs Ctrl
            if k.modifiers.contains(KeyModifiers::CONTROL) {
                KeyEvent::Ctrl(c)
            } else if k.modifiers.contains(KeyModifiers::ALT) {
                KeyEvent::Alt(c)
            } else {
                // SHIFT n'est PAS traduit en KeyEvent::Shift : crossterm fournit
                // déjà le caractère majuscule dans `c` (Shift+a → 'A'). Émettre
                // Shift('A') faisait perdre toutes les majuscules aux modules.
                KeyEvent::Char(c)
            }
        }
        KeyCode::Esc => KeyEvent::Esc,
        KeyCode::Enter => KeyEvent::Enter,
        KeyCode::Up => KeyEvent::Up,
        KeyCode::Down => KeyEvent::Down,
        KeyCode::Left => KeyEvent::Left,
        KeyCode::Right => KeyEvent::Right,
        KeyCode::Backspace => KeyEvent::Backspace,
        KeyCode::Delete => KeyEvent::Delete,
        KeyCode::Insert => KeyEvent::Insert,
        KeyCode::Home => KeyEvent::Home,
        KeyCode::End => KeyEvent::End,
        KeyCode::PageUp => KeyEvent::PageUp,
        KeyCode::PageDown => KeyEvent::PageDown,
        KeyCode::Tab => KeyEvent::Tab,
        KeyCode::BackTab => KeyEvent::BackTab,
        KeyCode::F(n) => KeyEvent::F(n),
        _ => KeyEvent::Unknown,
    };

    Event::Key(key)
}

fn handle_command(app: &mut App, text: &str, ui_tx: &UnboundedSender<UiEvent>) {
    let mut it = text.split_whitespace();
    let cmd = it.next().unwrap_or("");
    let args: Vec<&str> = it.collect();
    match cmd {
        "/quit" | "/exit" => app.should_quit = true,
        "/clear" => {
            app.messages.clear();
            app.conversation.clear();
            app.display_mark = 0;
            app.streaming_text.clear();
            app.streaming_chars = 0;
            app.stream_truncated = false;
            reset_message_views(app);
            app.history_epoch = app.history_epoch.wrapping_add(1);
        }
        "/yolo" => {
            let on = match args.first().copied() {
                Some("on") => true,
                Some("off") => false,
                None => !crate::confirm::yolo(),
                Some(_) => {
                    app.messages
                        .push(ChatMessage::notice("usage: /yolo [on|off]"));
                    return;
                }
            };
            crate::confirm::set_yolo(on);
            app.messages.push(ChatMessage::notice(if on {
                "⚠ YOLO ON — les confirmations destructives sont contournées pour cette session. /yolo off pour revenir."
            } else {
                "YOLO OFF — les confirmations destructives sont de nouveau demandées."
            }));
        }
        "/new" => {
            app.conversation.clear();
            app.messages.clear();
            app.display_mark = 0;
            app.streaming_text.clear();
            app.streaming_chars = 0;
            app.stream_truncated = false;
            reset_message_views(app);
            app.history_epoch = app.history_epoch.wrapping_add(1);
            let _ = crate::convo::clear();
            app.messages
                .push(ChatMessage::notice("🗂️ nouvelle conversation"));
        }
        "/history" => {
            let c = app.conversation.len();
            let mut s = format!("🗂️ conversation : {c} message(s)\n");
            for m in app.conversation.iter().rev().take(6).rev() {
                let t = m.content.clone().unwrap_or_default().replace('\n', " ");
                s.push_str(&format!(
                    "  [{}] {}\n",
                    m.role,
                    t.chars().take(70).collect::<String>()
                ));
            }
            s.push_str(&format!("\nfichier : {}", crate::convo::path().display()));
            app.messages.push(ChatMessage::notice(s));
        }
        "/think" => {
            app.thinking = !app.thinking;
            let state = if app.thinking {
                "ON (nettement plus lent)"
            } else {
                "OFF"
            };
            app.messages
                .push(ChatMessage::notice(format!("Raisonnement: {state}")));
        }
        "/tools" => {
            let mut s = String::from("Outils:\n");
            for t in &app.all_tools {
                let on = (t.name != "text_editor" || app.read_write)
                    && (t.name != "code_exec" || app.code_exec);
                s.push_str(&format!(
                    "  [{}] {} — {}\n",
                    if on { "on " } else { "off" },
                    t.name,
                    t.description
                ));
            }
            app.messages.push(ChatMessage::notice(s));
        }
        "/provider" => handle_provider(app, &args, ui_tx),
        "/model" => handle_model(app, &args, ui_tx),
        "/route" => handle_route(app, &args, ui_tx),
        "/role" => handle_role(app, &args, ui_tx),
        "/project" => handle_project(app),
        "/memory" => handle_memory(app, &args),
        "/embed" | "/embeddings" => handle_embeddings(app, &args, ui_tx),
        "/img" => handle_img(app, &args),
        "/update" => cmd_update(app, &args, ui_tx),
        "/zer0push" => cmd_zer0push(app, &args, ui_tx),
        "/newbuild" => cmd_newbuild(app, &args, ui_tx),
        "/0do" => cmd_0do(app, &args, ui_tx),
        "/remember" => cmd_remember(&args, ui_tx),
        "/recall" => cmd_recall(&args, ui_tx),
        "/forget" => handle_forget(app, &args),
        "/compact" => cmd_compact(app, ui_tx),
        "/maxit" => cmd_maxit(app, &args),
        "/resume" => cmd_resume(app, &args),
        "/task" => handle_task(app, &args),
        "/work" => cmd_work(app, ui_tx),
        "/ask" => cmd_ask(app, &args, ui_tx),
        "/review" => cmd_review(app, &args, ui_tx),
        "/search" => cmd_search(&args, ui_tx),
        "/stop" => request_stop(app),
        "/context" => handle_context(app),
        "/whoami" => handle_whoami(app, &args),
        "/vault" => handle_vault(app, &args),
        "/pdf" => handle_pdf(app, &args),
        "/jev" => cmd_jev(app, &args, ui_tx),
        "/0box" => cmd_0box(app, &args, ui_tx),
        "/kb" => handle_kb(app, &args, ui_tx),
        "/librarian" => handle_librarian(app, &args),
        "/apis" => handle_apis(app, &args),
        "/radio" => {
            if let Some(t) = &app.term {
                t.stop();
            }
            crate::sound::event(crate::sound::Event::Panel);
            let arg = args.join(" ");
            if !arg.trim().is_empty() {
                app.radio = crate::fun::radio::Radio::new();
                app.radio.open(&arg);
            } else if app.radio.tracks.is_empty() {
                app.radio = crate::fun::radio::Radio::new();
            }
            app.side_mode = Some(crate::fun::Mode::Radio);
            app.focus_panel = false;
        }
        "/bintime" => {
            if let Some(t) = &app.term {
                t.stop();
            }
            crate::sound::event(crate::sound::Event::Panel);
            app.bintime = crate::fun::bintime::BinTime::new();
            app.side_mode = Some(crate::fun::Mode::BinTime);
            app.focus_panel = false;
        }
        "/0cl" => {
            crate::sound::event(crate::sound::Event::Panel);
            if app.term.is_none() {
                app.term = Some(crate::fun::term::Term::new());
            }
            app.side_mode = Some(crate::fun::Mode::Term);
            app.focus_panel = true;
        }
        "/0file" => {
            if let Some(t) = &app.term {
                t.stop();
            }
            crate::sound::event(crate::sound::Event::Panel);
            let arg = args.join(" ");
            app.file = Some(crate::fun::file::FileExplorer::open(&arg));
            app.side_mode = Some(crate::fun::Mode::File);
            app.focus_panel = true;
        }
        "/pong" => {
            app.pong = crate::fun::pong::Pong::new();
            app.mode = crate::fun::Mode::Pong;
        }
        "/fun" => {
            // Trois options :
            //  - `list`  : liste les modules présents ; ouvre le panneau latéral
            //             avec cette liste (le panneau gère aussi la sélection).
            //  - `reload` : recharge les modules (compile les sources si besoin).
            //  - `open`   : liste sélectionnable des modules à ouvrir dans le
            //             side panel (Entrée = ouvrir le module sélectionné).
            // `/fun` seul = ouverture du panneau (identique à `list`).
            match args.first().copied() {
                Some("reload") => {
                    if let Some(registry) = &mut app.fun_registry {
                        match args.get(1).copied() {
                            Some(name) => match registry.reload_module(name) {
                                Ok(()) => {
                                    app.messages.push(ChatMessage::notice(format!(
                                        "✅ Module '{}' rechargé",
                                        name
                                    )));
                                }
                                Err(e) => {
                                    app.messages.push(ChatMessage::notice(format!(
                                        "❌ Échec du rechargement de '{}': {}",
                                        name, e
                                    )));
                                }
                            },
                            None => match registry.load_all() {
                                Ok(()) => {
                                    let count = registry.len();
                                    app.messages.push(ChatMessage::notice(format!(
                                        "✅ {} module(s) rechargé(s)",
                                        count
                                    )));
                                }
                                Err(e) => {
                                    app.messages.push(ChatMessage::notice(format!(
                                        "❌ Échec du rechargement: {}",
                                        e
                                    )));
                                }
                            },
                        }
                    }
                }
                Some("list") | Some("open") | None => {
                    // `/fun`, `/fun list` ou `/fun open` : panneau latéral avec le
                    // menu des modules (list / sélection → Entrée ouvre).
                    app.side_mode = Some(crate::fun::Mode::Fun);
                    app.fun_menu = true;
                    app.fun_menu_sel = 0;
                    app.focus_panel = true;
                }
                Some(_) => {
                    app.messages
                        .push(ChatMessage::notice("Usage: /fun [list|reload|open]"));
                }
            }
        }
        "/panel" => {
            // `/panel` : ouvre / ferme le panneau latéral.
            if app.side_mode.is_some() {
                app.side_mode = None;
                app.active_fun_module = None;
                app.fun_menu = false;
                app.focus_panel = false;
            } else {
                app.side_mode = Some(crate::fun::Mode::Fun);
                app.fun_menu = true;
                app.fun_menu_sel = 0;
                app.focus_panel = true;
            }
        }
        "/zer0build" => {
            app.zer0build_overlay = !app.zer0build_overlay;
        }
        "/models" => cmd_list_models(app, ui_tx, false),
        "/ctx" => handle_ctx(app, &args),
        "/telegram" | "/tg" => handle_telegram(app, &args, ui_tx),
        "/menu" => open_command_palette(app),
        "/readwrite" => {
            match args.first().copied() {
                Some("on") => app.read_write = true,
                Some("off") => app.read_write = false,
                _ => app.read_write = !app.read_write,
            }
            app.refresh_runtime();
            let s = if app.read_write { "ON" } else { "OFF" };
            app.messages
                .push(ChatMessage::notice(format!("Read&Write: {s}")));
        }
        "/codeexec" => {
            app.code_exec = !app.code_exec;
            app.refresh_runtime();
            let s = if app.code_exec { "ON" } else { "OFF" };
            app.messages
                .push(ChatMessage::notice(format!("Code-exec: {s}")));
            if app.code_exec {
                app.messages.push(ChatMessage::notice(
                    "⚠️ shell activé : les commandes s'exécutent SANS validation — tu es \
                     responsable des erreurs.",
                ));
            }
        }
        "/audit" => {
            let n = args
                .first()
                .and_then(|a| a.parse::<usize>().ok())
                .unwrap_or(30);
            let text = crate::commands::audit_tail(n).join("\n");
            app.messages.push(ChatMessage::notice(text));
        }
        "/chats" => open_chats(app),
        "/nudge" => nudge(app, ui_tx),
        "/0chan" => app.zc.toggle_on(),
        "/mic" => toggle_mic(app, ui_tx),
        "/jimmy" => {
            let task = args.join(" ");
            if task.is_empty() {
                app.messages.push(ChatMessage::notice(format!(
                    "🐌 Jimmy : {}",
                    crate::jimmy::reply()
                )));
            } else {
                app.messages.push(ChatMessage::notice(format!(
                    "🐌 Jimmy se gratte la tête… (tâche : « {task} »)"
                )));
                let ui = ui_tx.clone();
                let delay = crate::jimmy::lazy_delay();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    let _ = ui.send(UiEvent::Info(format!(
                        "🐌 Jimmy (après {delay}s) : {}",
                        crate::jimmy::reply()
                    )));
                });
            }
        }
        "/provoke" => {
            // 1er mot = rôle SEULEMENT s'il est connu ; sinon tout est la tâche (rôle auto).
            let joined = args.join(" ");
            let (role, task) = match args.first().copied() {
                Some(r) if route::KNOWN_ROLES.contains(&r) && args.len() > 1 => {
                    (r.to_string(), args[1..].join(" "))
                }
                _ => (route::auto_role(&joined).to_string(), joined),
            };
            if task.trim().is_empty() {
                app.messages
                    .push(ChatMessage::notice("usage: /provoke [rôle] <tâche>"));
            } else {
                let jab = crate::jimmy::reply();
                app.messages.push(ChatMessage::notice(format!(
                    "🐌 Jimmy devait « {task} » → il a répondu : « {jab} »"
                )));
                app.messages
                    .push(ChatMessage::notice(format!("⚡ provocation → rôle {role}")));
                let prompt = format!(
                    "Le cancre Jimmy devait « {task} » et a seulement répondu : « {jab} ». \
                     Une IA compétente ferait mieux. Fais le travail correctement : {task}"
                );
                let endpoints = route::chain_for_role(&app.settings(), &role);
                // Respecte les toggles F3 (Read&Write) et F4 (Code-exec).
                let tools: Vec<ToolSpec> = app
                    .all_tools
                    .iter()
                    .filter(|t| {
                        (t.name != "text_editor" || app.read_write)
                            && (t.name != "code_exec" || app.code_exec)
                    })
                    .cloned()
                    .collect();
                let system = system_with_tools(&app.system, &tools);
                let options = ChatOptions {
                    max_tokens: app.max_tokens,
                    thinking: app.thinking,
                    temperature: app.temperature,
                    tools_mode: crate::llm::llama::ToolsMode::Native,
                    stream: true,
                    local: false,
                };
                let ui = ui_tx.clone();
                tokio::spawn(async move {
                    let res = crate::agent::subagent::run_subagent(
                        endpoints, system, prompt, tools, options, None,
                    )
                    .await;
                    let _ = ui.send(UiEvent::Info(format!("⚡ Zer0 (piqué au vif) :\n{res}")));
                });
            }
        }
        "/quota" => cmd_quota(ui_tx, Some(app.provider_id.clone())),
        "/vote" => {
            let act = args.first().map(|s| s.to_ascii_lowercase());
            match act.as_deref() {
                Some("up") | Some("upvote") | Some("👍") => {
                    vote_click(ui_tx, crate::vote::Action::Up)
                }
                Some("down") | Some("downvote") | Some("👎") => {
                    vote_click(ui_tx, crate::vote::Action::Down)
                }
                Some("login") | Some("connect") => cmd_vote_login(ui_tx),
                Some("status") | Some("info") | None => cmd_vote(ui_tx),
                Some(other) => app.messages.push(ChatMessage::notice(format!(
                    "usage : /vote [up|down|status|login] (reçu : {other})"
                ))),
            }
        }
        "/free" => cmd_pick_free(ui_tx),
        "/select" => {
            let problem = args.join(" ");
            if problem.trim().is_empty() {
                app.messages
                    .push(ChatMessage::notice("usage: /select <problème à résoudre>"));
            } else {
                cmd_select(&problem, ui_tx);
            }
        }
        "/help" if args.first().copied() != Some("all") => {
            app.messages.push(ChatMessage::notice(HELP_SHORT))
        }
        "/system" => {
            let local = args.first().copied() == Some("local");
            let cloud = args.first().copied() == Some("cloud");
            let text = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
            let text = text.trim();
            if local || cloud {
                match text {
                    "" => {
                        let current = if local {
                            &app.system_local
                        } else {
                            &app.base_system
                        };
                        app.messages.push(ChatMessage::notice(format!(
                            "Prompt {} : {} caractères\n{}{}",
                            if local { "local" } else { "cloud" },
                            current.chars().count(),
                            current.chars().take(800).collect::<String>(),
                            if current.chars().count() > 800 {
                                "\n…"
                            } else {
                                ""
                            }
                        )));
                    }
                    "reset" => {
                        let res = if local {
                            crate::config::set_system_prompt_local(None)
                        } else {
                            crate::config::set_system_prompt_cloud(None)
                        };
                        match res {
                            Ok(()) => {
                                if local {
                                    app.system_local = crate::local::system_local();
                                } else {
                                    app.base_system = crate::DEFAULT_SYSTEM.to_string();
                                    app.refresh_system();
                                }
                                app.messages
                                    .push(ChatMessage::notice("Prompt réinitialisé."));
                            }
                            Err(e) => app
                                .messages
                                .push(ChatMessage::notice(format!("Échec: {e}"))),
                        }
                    }
                    _ => {
                        let res = if local {
                            crate::config::set_system_prompt_local(Some(text.to_string()))
                        } else {
                            crate::config::set_system_prompt_cloud(Some(text.to_string()))
                        };
                        match res {
                            Ok(()) => {
                                if local {
                                    app.system_local = text.to_string();
                                } else {
                                    app.base_system = text.to_string();
                                    app.refresh_system();
                                }
                                app.messages.push(ChatMessage::notice(format!(
                                    "Prompt {} mis à jour ({} caractères).",
                                    if local { "local" } else { "cloud" },
                                    text.chars().count()
                                )));
                            }
                            Err(e) => app
                                .messages
                                .push(ChatMessage::notice(format!("Échec: {e}"))),
                        }
                    }
                }
                return;
            }
            let persona = app
                .persona
                .clone()
                .unwrap_or_else(|| "(aucune)".to_string());
            let injected = app
                .persona
                .as_ref()
                .and_then(|n| crate::personas::get(n))
                .map(|c| app.system.contains(&c))
                .unwrap_or(false);
            let preview: String = app.system.chars().take(600).collect();
            app.messages.push(ChatMessage::notice(format!(
                "Prompt système actif : {} ({} caractères)\nPersona : {persona}\n\
                 Texte du persona présent : {injected}\n\
                 Local : {} car. · Cloud : {} car.\n\
                 --- début ---\n{preview}\n…\n\
                 /system local <texte> | /system cloud <texte> | … reset",
                if app.provider_id == "local" {
                    "local"
                } else {
                    "cloud"
                },
                if app.provider_id == "local" {
                    app.system_local.chars().count()
                } else {
                    app.system.chars().count()
                },
                app.system_local.chars().count(),
                app.system.chars().count(),
            )));
        }
        "/stream" => {
            let wanted = match args.first().copied() {
                Some("on") => true,
                Some("off") => false,
                None => !app.stream_enabled,
                Some(other) => {
                    app.messages.push(ChatMessage::notice(format!(
                        "usage: /stream [on|off] (reçu: {other})"
                    )));
                    return;
                }
            };
            app.stream_enabled = wanted;
            let mut g = crate::config::load_global();
            g.stream = Some(wanted);
            match crate::config::save_global(&g) {
                Ok(()) => app.messages.push(ChatMessage::notice(if wanted {
                    "Streaming activé : réponse affichée au fil de l'eau.".to_string()
                } else {
                    "Non-streaming activé : réponse complète en un bloc (utile si le flux local se bloque).".to_string()
                })),
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("Réglage non enregistré: {e}"))),
            }
        }
        "/0cg" | "/cg" => {
            if let Some(t) = &app.term {
                t.stop();
            }
            crate::sound::event(crate::sound::Event::Panel);
            handle_cg(app, &args, ui_tx);
        }
        "/t0p" => {
            if let Some(t) = &app.term {
                t.stop();
            }
            crate::sound::event(crate::sound::Event::Panel);
            // Même panneau latéral que /radio et /bintime.
            if app.top.is_none() {
                app.top = Some(crate::fun::top::Top::new());
            }
            app.side_mode = Some(crate::fun::Mode::Top);
            app.focus_panel = false;
        }
        "/sound" => {
            let wanted = match args.first().copied() {
                Some("on") => true,
                Some("off") => false,
                None => !crate::sound::enabled(),
                Some(other) => {
                    app.messages.push(ChatMessage::notice(format!(
                        "usage: /sound [on|off] (reçu: {other})"
                    )));
                    return;
                }
            };
            // Couper : jouer AVANT d'enregistrer (sinon `event()` est déjà muet).
            if !wanted {
                crate::sound::event(crate::sound::Event::ToggleOff);
            }
            let mut g = config::load_global();
            g.sound = Some(wanted);
            match config::save_global(&g) {
                Ok(()) => {
                    if wanted {
                        crate::sound::event(crate::sound::Event::ToggleOn);
                    }
                    app.messages.push(ChatMessage::notice(if wanted {
                        "Sons activés (pack castle). /sound off pour couper.".to_string()
                    } else {
                        "Sons désactivés.".to_string()
                    }));
                }
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("Réglage non enregistré: {e}"))),
            }
        }
        "/theme" => {
            let requested = text.strip_prefix("/theme").unwrap_or("").trim();
            match parse_theme_cmd(requested) {
                ThemeCmd::Menu => open_theme_menu(app),
                ThemeCmd::Apply(name) => apply_theme(app, &name),
                ThemeCmd::SetDefault(name) => {
                    push_lines(
                        app,
                        crate::commands::set_theme_default(&name),
                        "Thème non changé",
                    );
                    app.chat_cache.clear();
                    app.chat_cache_len = 0;
                }
                ThemeCmd::Reset => {
                    push_lines(app, crate::commands::reset_theme(), "Thème non changé");
                    app.chat_cache.clear();
                    app.chat_cache_len = 0;
                }
            }
        }
        "/setup" => wizard::start(app, ui_tx, wizard::Step::Inference),
        "/login" => wizard::start(app, ui_tx, wizard::Step::Provider),
        "/zer0_mail" | "/mail" => wizard::start(app, ui_tx, wizard::Step::MailHost),
        "/logout" => match crate::commands::provider_remove(&app.provider_id) {
            Ok(lines) => {
                for line in lines {
                    app.messages.push(ChatMessage::notice(line));
                }
                app.reload_settings();
            }
            Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
        },
        "/help" if args.first().copied() == Some("all") => {
            app.messages.push(ChatMessage::notice(
            "Commandes:\n\
             /help                      cette aide\n\
             /tools                     liste des outils\n\
             /menu /chats /nudge /codeexec /readwrite /0chan /mic   (= touches F2/F6/F7/F4/F3/F8/F10)\n\
             /                          palette de commandes (filtre en tapant)\n\
             /jimmy [tâche]             le cancre (répond « je sais pas »)\n\
             /provoke <rôle> <tâche>    Jimmy d'abord, puis provoque le vrai agent\n\
             /think                     active/desactive le raisonnement\n\
             /provider [list|keys|add|use|remove]  (sans arg : sélection)\n\
             /theme [nom [default] | default | list]  thème actif / défaut\n\
             /0cg [add|rm|list|off]  watchlist crypto (panneau latéral)\n\
             /provider add <id> <clé>   dépose la clé sur zer0-gw (sinon local)\n\
             /provider add              assistant : choix du provider + clé (gateway)\n\
             /provider keys             clés détenues par zer0-gw\n\
             /provider use <id>         change de provider\n\
             /model                     modèle actuel + sélection (liste)\n\
             /img <chemin>              joint une image au prochain message (vision)\n\
             /update [check]            met à jour le binaire (Releases GitHub)\n\
             /zer0push [titre] [--base <b>] [--draft] [--commit] [--dry-run]  tests + push + PR (gh)\n\
             /newbuild [--remote <r>] [--branch <b>] [--no-pull] [--no-build] [--dry-run]  pull + build release\n\
             /0do [scan|status|key|power] [args]  mod appareils du réseau (Roku ECP)\n\
             /theme [nom]              menu des thèmes (castle, noir, noir-rouge)\n\
             /sound [on|off]           sons d'interface (défaut : off)\n\
             /0cl                      shell dans le panneau (zer0CL)\n\
             Ctrl+O / clic droit        déplier CE bloc de sortie d'outil\n\
             /model use <id>            change de modèle\n\
             /models [free]             liste les modèles du provider\n\
             /ctx [N|1M|auto]           contexte du modèle (auto/override)\n\
             /telegram [on|off]         bot Telegram à distance (long polling)\n\
             /zer0_mail                 configurer l'email (IMAP/SMTP, persistant)\n\
             /free                      menu des modèles gratuits\n\
             /quota                     usage des modèles (appels, 429, solde de clé)\n\
             /vote [up|down|status]     vote pour zer0gh0st (👍 = une star GitHub)\n\
             /route [list|add|clear]    chaîne de bascule (failover)\n\
             /route auto [n]            remplit la chaîne avec les modèles :free\n\
             /route add <provider>/<model>\n\
             /role [list]               rôles et modèles associés\n\
             /role off|on               off = un seul modèle, sans bascule ; on = routage\n\
             /role set <role> <p>/<m>   associe un modèle à un rôle\n\
             /role force <role>|unforce force un rôle ou repasse en auto\n\
             /project                   config du projet courant\n\
             /memory                    entrées + honnêteté du store\n\
             /embeddings set <p> <m>    embedder de la mémoire sémantique\n\
             /embeddings start|stop     démarre/arrête le serveur local (alias /embed)\n\
             /remember <texte>           sauvegarde en mémoire\n\
             /recall <requête>           recherche en mémoire\n\
             /forget <id>                supprime une entrée\n\
             /compact                    résume l'historique (rôle utility)\n\
             /task [list|add|done|claim|rm|clear] gère les tâches (rm <id>, clear = enlève les [x])\n\
             /work                       exécute la prochaine tâche (sous-agent)\n\
             /ask <role> <question>      sous-agent isolé (sans outils)\n\
             /review <fichier>           relecture par le rôle review + verdict\n\
             /search <requête>           recherche web (DuckDuckGo)\n\
             /stop ou Échap              demande l'arrêt de l'agent en cours\n\
             /context                    état de la conversation\n\
             /whoami [nom|off]           persona (prompt système alternatif, persistée)\n\
             /system                     prompt actif (local/cloud) + persona\n\
             /system local|cloud <texte> prompt dédié (… reset = défaut)\n\
             /stream [on|off]            streaming réseau (off = réponse en bloc)\n\
             /yolo [on|off]              contourne les confirmations destructives (session)\n\
             /t0p                        moniteur système (CPU, RAM, temp, processus)\n\
             /0file [chemin]             explorateur de dossiers (copie du chemin)\n\
             /vault [status|lock]        coffre de clés (setup/unlock en CLI)\n\
             /pdf info|text|merge|split  outils PDF locaux\n\
             /jev <fichier>              score qualité code 0-3 (rôle review)\n\
             /kb [stats|search|ingest|auto|rebuild] base de connaissance (+ injection auto)\n\
             /librarian [stats|search <q>|cache …] Book of Secret Knowledge (900 fiches, MIT)\n\
             /apis [besoin]              catalogue d'APIs publiques (community, daté)\n\
             /radio [dossier|fichier|url] panneau audio à droite (Tab pour focus, s stop)\n\
             /bintime                    panneau horloge binaire (à droite)\n\
             /panel                      ferme le panneau latéral\n\
             /pong                       Pong contre l'agent (plein écran)\n\
             /select <problème>         recommande un modèle :free\n\
             /clear                     efface le chat (affichage + mémoire vive)\n\
             /new                       efface la conversation (fichier inclus)\n\
             /history                   montre la conversation persistée\n\
             /quit                      quitter",
            ));
        }
        other => {
            // Vérifier si c'est un module fun dynamique
            let module_name = other.trim_start_matches('/');
            if let Some(registry) = &mut app.fun_registry {
                // Recharger le module à chaque ouverture : état vierge garanti
                // (vue, ville, données).
                if let Err(e) = registry.reload_module(module_name) {
                    app.messages.push(ChatMessage::notice(format!(
                        "❌ Échec du rechargement du module '{module_name}': {e}"
                    )));
                    return;
                }
                app.active_fun_module = Some(module_name.to_string());
                // Modules fun : toujours en side-mode (panneau à droite, chat
                // visible) — plus d'overlay plein écran.
                app.side_mode = Some(crate::fun::Mode::Fun);
                app.mode = crate::fun::Mode::Chat;
                app.focus_panel = false;
                app.messages.push(ChatMessage::notice(format!(
                    "🎮 Module '{}' activé. [Esc] pour quitter.",
                    module_name
                )));
                return;
            }
            app.messages
                .push(ChatMessage::notice(format!("Commande inconnue: {other}")));
        }
    }
}

fn handle_provider(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        // Sélecteur (spécifique TUI : nécessite un état d'interface).
        None => {
            let gw = config::gateway_enabled();
            let items: Vec<picker::Item> = providers::all()
                .into_iter()
                .map(|p| {
                    let note = if p.free == providers::FreeKind::Local {
                        "local".to_string()
                    } else if gw && !p.custom {
                        "passerelle (clé dans zer0-gw)".to_string()
                    } else if config::key_for(&p).is_some() {
                        "clé locale ✓".to_string()
                    } else {
                        "—".to_string()
                    };
                    picker::Item {
                        id: p.id.clone(),
                        label: format!("{} — {}", p.id, p.name),
                        note,
                        swatches: Vec::new(),
                    }
                })
                .collect();
            app.picker = Some(picker::Picker::new(
                "Providers",
                items,
                picker::Kind::Provider,
            ));
        }
        Some(sub) => {
            // Tout le reste est délégué au noyau : mêmes règles que le CLI.
            let res = match sub {
                "list" => Ok(crate::commands::provider_list()),
                "keys" => Ok(crate::commands::provider_keys()),
                "add" => {
                    // `/provider add` sans argument : overlay guidé.
                    if args.len() == 1 {
                        provider_add::start(app);
                        return;
                    }
                    // /provider add <id> [<base_url>] [<nom>] <clé> [--gw|--local|--force]
                    // Flagles --base-url/--name/--key lèvent l'ambiguïté positionnelle.
                    let mut route = crate::commands::GwRoute::Auto;
                    let mut force = false;
                    let mut base_url: Option<&str> = None;
                    let mut name: Option<&str> = None;
                    let mut key_opt: Option<&str> = None;
                    let mut pos: Vec<&str> = Vec::new();
                    let mut i = 1;
                    while i < args.len() {
                        match args[i] {
                            "--gw" => route = crate::commands::GwRoute::Gw,
                            "--local" => route = crate::commands::GwRoute::Local,
                            "--force" => force = true,
                            "--base-url" => {
                                i += 1;
                                base_url = args.get(i).copied();
                            }
                            "--name" => {
                                i += 1;
                                name = args.get(i).copied();
                            }
                            "--key" => {
                                i += 1;
                                key_opt = args.get(i).copied();
                            }
                            tok => pos.push(tok),
                        }
                        i += 1;
                    }
                    let id = pos.first().copied().unwrap_or("");
                    let mut rest: Vec<&str> = pos.iter().skip(1).copied().collect();
                    if base_url.is_none() {
                        if let Some(p) = rest
                            .iter()
                            .position(|t| t.starts_with("http://") || t.starts_with("https://"))
                        {
                            base_url = Some(rest.remove(p));
                        }
                    }
                    if key_opt.is_none() {
                        if rest.len() >= 2 {
                            name = name.or(Some(rest[0]));
                            key_opt = rest.last().copied();
                        } else if rest.len() == 1 {
                            key_opt = Some(rest[0]);
                        }
                    } else if !rest.is_empty() && name.is_none() {
                        name = Some(rest[0]);
                    }
                    crate::commands::provider_add(crate::commands::ProviderAddArgs {
                        id,
                        base_url,
                        name,
                        key: key_opt,
                        route,
                        force,
                    })
                }
                "add-custom" => crate::commands::provider_add_custom(
                    args.get(1).copied().unwrap_or(""),
                    args.get(2).copied().unwrap_or(""),
                    args.get(3).copied(),
                    args.get(4).copied(),
                ),
                "use" => crate::commands::provider_use(args.get(1).copied().unwrap_or("")),
                "remove" => crate::commands::provider_remove(args.get(1).copied().unwrap_or("")),
                _ => Err(anyhow::anyhow!(
                    "usage: /provider [list|keys|add|add-custom|use|remove]"
                )),
            };
            match res {
                Ok(lines) => {
                    for line in lines {
                        app.messages.push(ChatMessage::notice(line));
                    }
                    // La config a pu changer : on resynchronise l'état de session.
                    if matches!(sub, "add" | "add-custom" | "use" | "remove") {
                        app.reload_settings();
                        if sub == "add" || sub == "use" {
                            probe_context(app, ui_tx);
                        }
                    }
                }
                Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
            }
        }
    }
}
/// Touches quand un sélecteur est ouvert.
fn handle_picker_key(
    key: crossterm::event::KeyEvent,
    app: &mut App,
    ui_tx: &UnboundedSender<UiEvent>,
) {
    match key.code {
        KeyCode::Esc => app.picker = None,
        KeyCode::Up => {
            if let Some(p) = app.picker.as_mut() {
                p.move_sel(-1)
            }
            picker_sound(app);
        }
        KeyCode::Down => {
            if let Some(p) = app.picker.as_mut() {
                p.move_sel(1)
            }
            picker_sound(app);
        }
        KeyCode::PageUp => {
            if let Some(p) = app.picker.as_mut() {
                p.page(-1, 10)
            }
            picker_sound(app);
        }
        KeyCode::PageDown => {
            if let Some(p) = app.picker.as_mut() {
                p.page(1, 10)
            }
            picker_sound(app);
        }
        KeyCode::Backspace => {
            if let Some(p) = app.picker.as_mut() {
                p.pop_char()
            }
        }
        KeyCode::Char(c) => {
            // Palette de commandes : l'espace VALIDE la frappe et ferme la
            // palette. Sans ça, elle avalait la suite et `/whoami zero-vamp`
            // (ou `/task add …`) était impossible à écrire.
            let is_command = app
                .picker
                .as_ref()
                .map(|p| p.kind == picker::Kind::Command)
                .unwrap_or(false);
            if is_command && c == ' ' {
                if let Some(p) = app.picker.take() {
                    let text = palette_text(&p.filter);
                    input_set(app, format!("{text} "));
                }
                return;
            }
            if let Some(p) = app.picker.as_mut() {
                p.push_char(c)
            }
        }
        KeyCode::Enter => {
            let Some(p) = app.picker.take() else { return };
            let Some(item) = p.selected().cloned() else {
                // Aucun résultat : on rend la frappe à la saisie au lieu de
                // l'avaler (et de risquer d'exécuter le premier élément).
                input_set(app, palette_text(&p.filter));
                return;
            };
            match p.kind {
                picker::Kind::Theme => {
                    crate::sound::event(crate::sound::Event::Theme(item.id.clone()))
                }
                _ => crate::sound::event(crate::sound::Event::Select),
            }
            match p.kind {
                picker::Kind::Model => {
                    if let Some(role) = p.target.clone() {
                        // `/role set <rôle>` sans modèle : le menu fournit le modèle.
                        let route = format!("{}/{}", app.provider_id, item.id);
                        match crate::commands::role_set(&role, &route) {
                            Ok(lines) => {
                                for line in lines {
                                    app.messages.push(ChatMessage::notice(line));
                                }
                            }
                            Err(e) => app
                                .messages
                                .push(ChatMessage::notice(format!("Erreur: {e}"))),
                        }
                    } else {
                        set_model(app, &item.id, ui_tx)
                    }
                }
                picker::Kind::Provider => set_provider(app, &item.id, ui_tx),
                picker::Kind::Theme => apply_theme(app, &item.id),
                picker::Kind::Maxit => {
                    if let Ok(n) = item.id.parse::<usize>() {
                        crate::agent::turn::set_max_iterations(n);
                        app.messages.push(ChatMessage::notice(format!(
                            "⚙ maxit = {n} itérations / {n} appels d'outils par tour (session)"
                        )));
                    }
                }
                picker::Kind::Command => {
                    // Une commande finissant par un espace attend un argument :
                    // on l'insère ; les autres s'exécutent.
                    if item.id.ends_with(' ') {
                        input_set(app, item.id.clone());
                    } else {
                        handle_command(app, &item.id, ui_tx);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Lance l'animation « baleine deepseek » quand le modèle actif **devient** un
/// deepseek. Jamais deux fois pour le même modèle, jamais au démarrage, et
/// désactivable par `ZER0_NO_ANIM=1`.
fn whale_on_model_change(app: &mut App, before: &str) {
    if before == app.model || !whale::wanted(&app.model) {
        return;
    }
    if std::env::var("ZER0_NO_ANIM").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0") {
        return;
    }
    app.whale = Some(whale::Whale::new());
}

/// Efface le prix live quand le modèle/provider change : le nouveau prix
/// arrivera par `UiEvent::ModelPricing`.
fn reset_live_cost(app: &mut App) {
    app.model_pricing = None;
    app.live_turn_cost = 0.0;
    app.turn_input_tokens = 0;
}

/// Applique un modèle (refuse les embedders pour le chat).
fn set_model(app: &mut App, m: &str, ui_tx: &UnboundedSender<UiEvent>) {
    let local_mode = app.provider_id == "local";
    let before = app.model.clone();
    if select::is_embedding_or_rerank(m) {
        app.messages.push(ChatMessage::notice(format!(
            "❌ {m} est un modèle d'embedding/rerank — inutilisable en chat \
             (endpoint /embeddings). Modèle inchangé : {}",
            app.model
        )));
        return;
    }
    let mut g = config::load_global();
    g.model = Some(m.to_string());
    let _ = config::save_global(&g);
    app.model = m.to_string();
    reset_live_cost(app);
    if local_mode {
        // Un serveur local ne charge qu'un modèle : il faut le redémarrer.
        let wanted = m.to_string();
        let ui = ui_tx.clone();
        tokio::spawn(async move {
            if let Some(msg) = crate::local::restart_if_owned(&wanted).await {
                let _ = ui.send(UiEvent::Info(msg));
            }
        });
    }
    probe_context(app, ui_tx);
    whale_on_model_change(app, &before);
    app.messages
        .push(ChatMessage::notice(format!("Modèle actif: {m}")));
}

/// Applique un provider (le transport passerelle/direct est recalculé).
fn set_provider(app: &mut App, id: &str, ui_tx: &UnboundedSender<UiEvent>) {
    match providers::find(id) {
        Some(p) => {
            let mut g = config::load_global();
            g.provider = Some(p.id.to_string());
            if let Some(d) = providers::default_model(&p.id) {
                g.model = Some(d.to_string());
            }
            let _ = config::save_global(&g);
            let s = config::resolve();
            app.provider_id = s.provider_id.clone();
            app.provider_name = s.provider_name.clone();
            app.base_url = s.base_url.clone();
            app.api_key = s.api_key.clone();
            let before = app.model.clone();
            app.model = s.model.clone();
            reset_live_cost(app);
            whale_on_model_change(app, &before);
            app.messages
                .push(ChatMessage::notice(format!("Provider actif: {}", p.name)));
            probe_context(app, ui_tx);
        }
        None => app
            .messages
            .push(ChatMessage::notice(format!("Provider inconnu: {id}"))),
    }
}

/// `/update [check]` : met à jour le binaire depuis les Releases GitHub.
fn cmd_update(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let check = matches!(args.first().copied(), Some("check") | Some("--check"));
    app.messages
        .push(ChatMessage::notice("⏳ vérification des mises à jour…"));
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let msg = match crate::update::run(check, false).await {
            Ok(m) => m,
            Err(e) => format!("échec : {e}"),
        };
        let _ = ui.send(UiEvent::Info(format!("⬆ {msg}")));
    });
}

/// `/0do [args]` — lance le mod `mods/zer0do/zer0do` (appareils du réseau).
///
/// Le mod est un script **externe** : le noyau ne parle aucun protocole de
/// téléviseur. Il est exécuté via le shell de la plateforme (comme `code_exec`),
/// avec l'environnement nettoyé des secrets, et son action est journalisée dans
/// l'audit — c'est le seul endroit où l'agent peut agir hors du dépôt.
fn cmd_0do(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let script = crate::mods::project_root().join("mods/zer0do/zer0do");
    if !script.is_file() {
        app.messages.push(ChatMessage::notice(format!(
            "❌ mod zer0do absent : {} — voir mods/README.md",
            script.display()
        )));
        return;
    }
    let shown = if args.is_empty() {
        "scan".to_string()
    } else {
        args.join(" ")
    };
    app.messages
        .push(ChatMessage::notice(format!("⏳ 0do {shown} …")));

    // Le script est appelé via le shell de la plateforme (`bash` sous Unix), et
    // ses arguments lui sont passés tels quels, sans passer par une chaîne
    // interprétée : pas d'injection possible depuis un identifiant d'appareil.
    let mut line = String::from("'");
    line.push_str(&script.to_string_lossy().replace('\'', "'\\''"));
    line.push('\'');
    for a in args {
        line.push(' ');
        line.push('\'');
        line.push_str(&a.replace('\'', "'\\''"));
        line.push('\'');
    }
    let audit_args = shown.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let mut cmd = tokio::process::Command::from(crate::platform::shell_command(&line));
        match tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output()).await {
            Ok(Ok(out)) => {
                let mut text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
                let err = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
                if !err.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&err);
                }
                if text.is_empty() {
                    text = format!("(aucune sortie, code {:?})", out.status.code());
                }
                // Trace : l'action est relisible après coup (`zer0 audit`).
                let first = text.lines().next().unwrap_or("").to_string();
                crate::audit::record("0do", &audit_args, &first);
                let _ = ui.send(UiEvent::Info(text));
            }
            Ok(Err(e)) => {
                let _ = ui.send(UiEvent::Info(format!("❌ 0do : {e}")));
            }
            Err(_) => {
                let _ = ui.send(UiEvent::Info(
                    "⏱ 0do interrompu après 120 s (scan trop lent ?)".to_string(),
                ));
            }
        }
    });
}

/// `/newbuild` : `git pull` puis `cargo build --release --features gateway`.
/// Le travail est long : il part dans une tâche, le rapport revient en
/// `UiEvent::Info`. Aucune action destructive : jamais de `--force`.
fn cmd_newbuild(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let opts = match crate::newbuild::parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            app.messages.push(ChatMessage::notice(format!("{e}")));
            return;
        }
    };
    app.messages.push(ChatMessage::notice(if opts.dry_run {
        "🧪 newbuild (dry-run) : plan seulement…"
    } else {
        "🔨 newbuild : pull → build release…"
    }));
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let report = tokio::task::spawn_blocking(move || crate::newbuild::run(&opts))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("tâche interrompue : {e}")));
        let text = match report {
            Ok(r) => {
                let mut s = r.lines.join("\n");
                s.push_str(if r.ok {
                    "\n✅ terminé"
                } else {
                    "\n❌ arrêté (voir ci-dessus)"
                });
                s
            }
            Err(e) => format!("❌ newbuild : {e}"),
        };
        let _ = ui.send(UiEvent::Info(text));
    });
}

/// `/zer0push` : tests → push → pull request (`gh`).
/// Le travail est long (cargo test) : il part dans une tâche, le rapport revient
/// en `UiEvent::Info`. Aucune action destructive : jamais de `--force`.
fn cmd_zer0push(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let opts = match crate::zer0push::parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            app.messages.push(ChatMessage::notice(format!("{e}")));
            return;
        }
    };
    app.messages.push(ChatMessage::notice(if opts.dry_run {
        "🧪 zer0push (dry-run) : plan seulement…"
    } else {
        "🚀 zer0push : tests → push → PR…"
    }));
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let report = tokio::task::spawn_blocking(move || crate::zer0push::run(&opts))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("tâche interrompue : {e}")));
        let text = match report {
            Ok(r) => {
                let mut s = r.lines.join("\n");
                s.push_str(if r.ok {
                    "\n✅ terminé"
                } else {
                    "\n❌ arrêté (voir ci-dessus)"
                });
                s
            }
            Err(e) => format!("❌ zer0push : {e}"),
        };
        let _ = ui.send(UiEvent::Info(text));
    });
}

/// `/img <chemin>` : joint une image (PNG/JPEG/WebP/GIF) au **prochain** message.
/// Nécessite un modèle multimodal (vision) ; avertit honnêtement sinon.
fn handle_img(app: &mut App, args: &[&str]) {
    match args.first().copied() {
        None | Some("show") => match &app.pending_image_name {
            Some(n) => app.messages.push(ChatMessage::notice(format!(
                "🖼 en attente : {n} — jointe au prochain message · /img clear"
            ))),
            None => app.messages.push(ChatMessage::notice(
                "usage: /img <chemin>  (jointe au prochain message) · /img clear",
            )),
        },
        Some("clear") | Some("off") => {
            app.pending_image = None;
            app.pending_image_name = None;
            app.messages.push(ChatMessage::notice("Image retirée."));
        }
        Some(path) => {
            let (data_url, size) = match crate::platform::image_data_url(path) {
                Ok(v) => v,
                Err(e) => {
                    app.messages.push(ChatMessage::notice(e));
                    return;
                }
            };
            app.pending_image = Some(data_url);
            app.pending_image_name = Some(format!("{path} ({:.0} Kio)", size as f64 / 1024.0));

            // Garde-fou : le modèle actif accepte-t-il les images ?
            let note = if app.vision_models.iter().any(|id| id == &app.model) {
                format!("✓ {} accepte les images (catalogue)", app.model)
            } else if !app.vision_models.is_empty() {
                format!(
                    "⚠ {} n'accepte PAS les images d'après le catalogue — choisis un modèle 🖼 avec /model",
                    app.model
                )
            } else if select::supports_images_by_name(&app.model) {
                format!("~ {} : nom suggérant un modèle multimodal", app.model)
            } else {
                format!(
                    "⚠ {} : le nom ne suggère pas un modèle multimodal — l'envoi peut échouer (le provider le dira)",
                    app.model
                )
            };
            app.messages.push(ChatMessage::notice(format!(
                "🖼 image attachée (prochain message) : {path}\n{note}"
            )));
        }
    }
}

/// Ouvre la palette de commandes (filtrable) depuis l'arbre du menu cliquable.
/// Texte à réinjecter dans la saisie quand on quitte la palette de commandes.
/// (pur : testable sans interface)
fn palette_text(filter: &str) -> String {
    let f = filter.trim();
    if f.is_empty() {
        "/".to_string()
    } else {
        format!("/{f}")
    }
}

fn open_command_palette(app: &mut App) {
    let items: Vec<picker::Item> = menu::flat_commands()
        .into_iter()
        .map(|(code, label)| picker::Item {
            id: code.clone(),
            label: code,
            note: label,
            swatches: Vec::new(),
        })
        .collect();
    app.picker = Some(picker::Picker::new(
        "Commandes",
        items,
        picker::Kind::Command,
    ));
}

/// Construit les entrées du menu de thèmes (avec aperçus de couleurs).
fn theme_items(active: theme::Theme) -> Vec<picker::Item> {
    let defaut = crate::commands::theme_default();
    theme::ALL
        .iter()
        .map(|item| {
            let mut marks = String::new();
            if item.id == active.id {
                marks.push_str(" · actif");
            }
            if defaut.as_deref() == Some(item.id) {
                marks.push_str(" · défaut");
            }
            let current = marks;
            picker::Item {
                id: item.id.to_string(),
                label: item.label.to_string(),
                note: format!("{}{current}", item.description),
                swatches: vec![
                    item.background,
                    item.accent,
                    item.text,
                    item.code,
                    item.tool,
                ],
            }
        })
        .collect()
}

/// Aperçu sonore du picker : le son du thème survolé, sinon un tick.
fn picker_sound(app: &App) {
    let Some(p) = app.picker.as_ref() else {
        return;
    };
    match p.kind {
        picker::Kind::Theme => {
            if let Some(it) = p.selected() {
                crate::sound::event(crate::sound::Event::Theme(it.id.clone()));
            }
        }
        _ => crate::sound::event(crate::sound::Event::Tick),
    }
}

/// Ouvre le menu de sélection des thèmes de couleurs.
fn open_theme_menu(app: &mut App) {
    let active = theme::active();
    let mut theme_picker = picker::Picker::new(
        "Thèmes de couleurs",
        theme_items(active),
        picker::Kind::Theme,
    );
    if let Some(index) = theme::ALL.iter().position(|item| item.id == active.id) {
        theme_picker.sel = index;
    }
    app.picker = Some(theme_picker);
}

/// Applique un thème immédiatement et le persiste dans la configuration.
/// Ce que `/theme <args>` doit faire (pur : testable sans config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeCmd {
    /// Ouvrir le menu des thèmes.
    Menu,
    /// Appliquer (et persister comme thème actif).
    Apply(String),
    /// Appliquer **et** mémoriser comme défaut.
    SetDefault(String),
    /// Revenir au thème par défaut.
    Reset,
}

/// `/theme` → menu · `/theme ghost` → appliquer · `/theme ghost default` →
/// défaut · `/theme default` (ou `reset`) → revenir au défaut.
pub fn parse_theme_cmd(args: &str) -> ThemeCmd {
    let mut it = args.split_whitespace();
    match (it.next(), it.next()) {
        (None, _) | (Some("list"), _) => ThemeCmd::Menu,
        (Some("default" | "reset"), None) => ThemeCmd::Reset,
        (Some(name), Some("default" | "set" | "defaut")) => ThemeCmd::SetDefault(name.to_string()),
        (Some(name), _) => ThemeCmd::Apply(name.to_string()),
    }
}

/// Pousse les lignes d'un changement de thème (ou l'erreur, préfixée).
fn push_lines(app: &mut App, res: anyhow::Result<Vec<String>>, prefix: &str) {
    match res {
        Ok(lines) => {
            // Signature sonore du thème (si les sons sont activés).
            crate::sound::event(crate::sound::Event::Theme(theme::active().id.to_string()));
            for line in lines {
                app.messages.push(ChatMessage::notice(line));
            }
        }
        Err(e) => app
            .messages
            .push(ChatMessage::notice(format!("{prefix} : {e}"))),
    }
}

/// `/0cg` — watchlist crypto dans le panneau latéral (API publique, sans clé).
///
/// Sans argument : ouvrir/fermer le panneau. `add`/`rm` modifient la liste
/// **persistée** (`config.toml`, `cg_coins`), dans l'ordre choisi par
/// l'utilisateur — aucune liste par défaut n'est imposée.
fn handle_cg(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let sub = args.first().copied().unwrap_or("");
    let res: anyhow::Result<Vec<String>> = match sub {
        "" | "on" | "show" => {
            if app.cg.is_none() {
                app.cg = Some(crate::fun::cg::Cg::new(crate::commands::cg_coins()));
            }
            app.side_mode = Some(crate::fun::Mode::Cg);
            app.focus_panel = false;
            tick_cg(app, ui_tx);
            Ok(vec![format!(
                "0cg — watchlist ({} actif(s)) · `/0cg add <id|symbole>`",
                crate::commands::cg_coins().len()
            )])
        }
        "off" | "close" => {
            app.side_mode = None;
            app.focus_panel = false;
            Ok(vec!["0cg fermé".to_string()])
        }
        "add" => crate::commands::cg_add(&args[1..]),
        "rm" | "remove" | "del" => crate::commands::cg_rm(&args[1..]),
        "list" => Ok(crate::commands::cg_list()),
        other => Err(anyhow::anyhow!(
            "usage : /0cg [add <id|symbole>… | rm <id|symbole>… | list | off] (reçu : {other})"
        )),
    };
    match res {
        Ok(lines) => {
            // La liste a pu changer : le panneau vivant suit la config.
            let coins = crate::commands::cg_coins();
            match &mut app.cg {
                Some(c) => {
                    c.coins = coins;
                    c.reload();
                }
                None => app.cg = Some(crate::fun::cg::Cg::new(coins)),
            }
            for line in lines {
                app.messages.push(ChatMessage::notice(line));
            }
        }
        Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
    }
}

/// Lance la requête si elle est due (intervalle + pas déjà en vol).
fn tick_cg(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    let Some(cg) = &mut app.cg else {
        return;
    };
    if !cg.due() {
        return;
    }
    cg.loading = true;
    let coins = cg.coins.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let url = crate::fun::cg::markets_url(&coins, "usd");
        let ev = match crate::http_client::HTTP_CLIENT
            .get(&url)
            .header("accept", "application/json")
            // Sans agent, l'API répond 403 (Cloudflare) : le panneau restait
            // vide avec « HTTP 403 » pour seule explication.
            .header("user-agent", crate::fun::cg::USER_AGENT)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => UiEvent::CgQuotes(crate::fun::cg::parse_markets(&v)),
                Err(e) => UiEvent::CgError(format!("réponse illisible : {e}")),
            },
            Ok(r) => UiEvent::CgError(format!("HTTP {}", r.status())),
            Err(e) => UiEvent::CgError(format!("réseau : {e}")),
        };
        let _ = ui.send(ev);
    });
}

fn apply_theme(app: &mut App, name: &str) {
    push_lines(app, crate::commands::set_theme(name), "Thème non changé");
    // Les lignes de conversation sont en cache avec leurs styles.
    app.chat_cache.clear();
    app.chat_cache_len = 0;
}

/// Récupère la liste des modèles du provider actif puis ouvre le sélecteur.
/// `/free` : menu des modèles gratuits du provider (au lieu d'une liste texte).
fn cmd_pick_free(ui_tx: &UnboundedSender<UiEvent>) {
    let settings = config::resolve();
    let Some(provider) = providers::find(&settings.provider_id) else {
        return;
    };
    let key = settings.api_key.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        match models::list(&http_client::HTTP_CLIENT, &provider, key.as_deref()).await {
            Ok(list) => {
                let free: Vec<_> = list.into_iter().filter(models::is_free).collect();
                let _ = ui.send(UiEvent::FreeModels(free));
            }
            Err(e) => {
                let _ = ui.send(UiEvent::Info(format!("Erreur modèles :free : {e}")));
            }
        }
    });
}

fn cmd_pick_model(app: &mut App, ui_tx: &UnboundedSender<UiEvent>, target: Option<String>) {
    app.pending_picker_target = target;
    let settings = config::resolve();
    let Some(provider) = providers::find(&settings.provider_id) else {
        return;
    };
    let key = settings.api_key.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        match models::list(&http_client::HTTP_CLIENT, &provider, key.as_deref()).await {
            Ok(list) => {
                let _ = ui.send(UiEvent::ModelList(list));
            }
            Err(e) => {
                let _ = ui.send(UiEvent::Info(format!(
                    "Erreur modèles {}: {e}",
                    provider.name
                )));
            }
        }
    });
}

fn handle_model(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let model = match args.first().copied() {
        Some("use") | Some("set") => args.get(1).copied(),
        None => {
            app.messages.push(ChatMessage::notice(format!(
                "Modèle actuel: {} — sélection ci-dessous",
                app.model
            )));
            cmd_pick_model(app, ui_tx, None);
            return;
        }
        Some(m) => Some(m),
    };
    match model {
        Some(m) => {
            // Même contrôle et même persistance que `zer0 model use <id>`.
            match crate::commands::set_model(m) {
                Ok(lines) => {
                    let before = app.model.clone();
                    app.model = m.to_string();
                    reset_live_cost(app);
                    whale_on_model_change(app, &before);
                    probe_context(app, ui_tx);
                    for line in lines {
                        app.messages.push(ChatMessage::notice(line));
                    }
                }
                Err(e) => app.messages.push(ChatMessage::notice(format!("❌ {e}"))),
            }
        }
        None => {
            // Sans identifiant : menu sélectionnable (plus de saisie à l'aveugle).
            cmd_pick_model(app, ui_tx, None);
            app.messages
                .push(ChatMessage::notice("Choisis un modèle dans la liste."));
        }
    }
}

fn handle_role(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        None | Some("list") => {
            let auto = match &app.forced_role {
                Some(r) => format!("forcé: {r}"),
                None if app.last_role.is_empty() => "auto".to_string(),
                None => format!("auto (dernier: {})", app.last_role),
            };
            let etat = if app.roles_enabled {
                "actifs"
            } else {
                "désactivés — /role on pour réactiver"
            };
            let mut s = format!("Rôles ({etat} · {auto}):\n");
            for (role, route) in crate::commands::roles_snapshot() {
                let used = if app.forced_role.as_deref() == Some(role) {
                    "*"
                } else {
                    " "
                };
                s.push_str(&format!(
                    " {used} {role:<10} {}\n",
                    route.unwrap_or_else(|| "—".to_string())
                ));
            }
            s.push_str(
                "\n/role on|off · /role set <role> <p>/<m> · /role force <role> · \
                 /role unforce · /role auto [provider] · /role unset <role>",
            );
            app.messages.push(ChatMessage::notice(s));
        }
        Some("set") => {
            let role = args.get(1).copied().unwrap_or("");
            let route_s = args.get(2).copied().unwrap_or("");
            if role.is_empty() {
                app.messages.push(ChatMessage::notice(
                    "usage: /role set <role>  (sans modèle : un menu s'ouvre)",
                ));
            } else if route_s.is_empty() {
                // Menu sélectionnable : plus besoin de connaître la syntaxe
                // `provider/model` pour associer un modèle à un rôle.
                cmd_pick_model(app, ui_tx, Some(role.to_string()));
                app.messages.push(ChatMessage::notice(format!(
                    "Choisis le modèle du rôle `{role}`."
                )));
            } else {
                match crate::commands::role_set(role, route_s) {
                    Ok(lines) => {
                        for line in lines {
                            app.messages.push(ChatMessage::notice(line));
                        }
                    }
                    Err(e) => app
                        .messages
                        .push(ChatMessage::notice(format!("Erreur: {e}"))),
                }
            }
        }
        Some("unset") => match crate::commands::role_unset(args.get(1).copied().unwrap_or("")) {
            Ok(lines) => {
                for line in lines {
                    app.messages.push(ChatMessage::notice(line));
                }
            }
            Err(e) => app
                .messages
                .push(ChatMessage::notice(format!("Erreur: {e}"))),
        },
        Some("off") | Some("on") => {
            let on = args[0] == "on";
            match crate::commands::set_roles(on) {
                Ok(lines) => {
                    app.roles_enabled = on;
                    if !on {
                        app.forced_role = None;
                    }
                    for line in lines {
                        app.messages.push(ChatMessage::notice(line));
                    }
                }
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("Erreur: {e}"))),
            }
        }
        // Forcer un rôle est un état de session (pas de config) : TUI seulement.
        Some("use") | Some("force") => {
            let role = args.get(1).copied().unwrap_or("");
            if route::KNOWN_ROLES.contains(&role) {
                if !app.roles_enabled {
                    let _ = crate::commands::set_roles(true);
                    app.roles_enabled = true;
                }
                app.forced_role = Some(role.to_string());
                app.messages
                    .push(ChatMessage::notice(format!("Rôle forcé: {role}")));
            } else {
                app.messages.push(ChatMessage::notice(format!(
                    "Rôle inconnu: {role} — connus : {}",
                    route::KNOWN_ROLES.join(", ")
                )));
            }
        }
        Some("unforce") => {
            app.forced_role = None;
            app.messages
                .push(ChatMessage::notice("Rôle forcé retiré (routage auto)."));
        }
        Some("auto") => {
            let (provider, _) = crate::commands::parse_auto_args(&args[1.min(args.len())..]);
            let ui = ui_tx.clone();
            tokio::spawn(async move {
                let msg = match crate::commands::role_auto(&provider).await {
                    Ok(lines) => lines.join("\n"),
                    Err(e) => format!("Erreur auto: {e}"),
                };
                let _ = ui.send(UiEvent::Info(msg));
            });
        }
        _ => app.messages.push(ChatMessage::notice(
            "usage: /role [list|on|off|set <role> <p>/<m>|force <role>|unforce|auto [provider]|unset <role>]",
        )),
    }
}
fn cmd_resume(app: &mut App, args: &[&str]) {
    if app.streaming {
        app.messages.push(ChatMessage::notice(
            "Attends la fin de la réponse pour changer de session.",
        ));
        return;
    }
    let prefix = args.join(" ");
    let resolved: Result<String, Vec<String>> = if prefix.is_empty() {
        crate::session::find_latest_id().ok_or_else(Vec::new)
    } else {
        crate::session::find_by_prefix(&prefix)
    };
    match resolved {
        Ok(id) => match crate::session::load_and_replay(&id) {
            Ok(r) => {
                let msgs: Vec<ChatMessage> = r
                    .state
                    .messages
                    .iter()
                    .map(|(role, content)| match role.as_str() {
                        "user" => ChatMessage::user(content.clone()),
                        "assistant" => ChatMessage::assistant(content.clone(), vec![]),
                        _ => ChatMessage::notice(content.clone()),
                    })
                    .collect();
                let n = msgs.len();
                app.messages = msgs;
                // Restaure le cout cumule et les metadonnees de la session
                // reprise, sinon le montant "session" repart de zero.
                if let Some(meta) = r.meta.clone() {
                    app.session_cost = meta.cost_usd;
                    app.session_meta = Some(meta);
                }
                app.display_mark = app.messages.len();
                app.auto_scroll = true;
                reset_message_views(app);
                app.history_epoch = app.history_epoch.wrapping_add(1);
                let reason = if r.truncated {
                    "⚠ session non terminée proprement"
                } else {
                    "⛨ session reprise"
                };
                app.messages.push(ChatMessage::notice(format!(
                    "{reason} — {id} · {n} message(s) · {} outil(s)",
                    r.state.tool_status.len()
                )));
                app.resume_notice = Some((app.messages.len() - 1, std::time::Instant::now()));
            }
            Err(e) => app.messages.push(ChatMessage::notice(format!(
                "session '{id}' illisible : {e}"
            ))),
        },
        Err(cands) if cands.is_empty() => app
            .messages
            .push(ChatMessage::notice("aucune session persistée à reprendre")),
        Err(cands) => app.messages.push(ChatMessage::notice(format!(
            "préfixe ambigu : {}",
            cands.join(", ")
        ))),
    }
}

/// `/maxit` : nombre maximum d'itérations par tour (menu de configuration).
fn cmd_maxit(app: &mut App, args: &[&str]) {
    if let Some(n) = args.first().and_then(|s| s.parse::<usize>().ok()) {
        let n = n.clamp(1, 128);
        crate::agent::turn::set_max_iterations(n);
        app.messages.push(ChatMessage::notice(format!(
            "⚙ maxit = {n} itérations / {n} appels d'outils par tour (session)"
        )));
        return;
    }
    // Menu : valeurs prédéfinies (+ défaut).
    let presets = [4usize, 8, 12, 16, 24, 32, 48];
    let items: Vec<picker::Item> = presets
        .iter()
        .map(|n| {
            let cur = crate::agent::turn::max_iterations();
            let note = if *n == cur { "courant" } else { "" };
            picker::Item {
                label: n.to_string(),
                note: note.to_string(),
                id: n.to_string(),
                swatches: Vec::new(),
            }
        })
        .collect();
    app.picker = Some(picker::Picker::new(
        "Max itérations par tour",
        items,
        picker::Kind::Maxit,
    ));
}

fn cmd_compact(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    if app.streaming {
        app.messages.push(ChatMessage::notice(
            "Attends la fin de la réponse pour compacter.",
        ));
        return;
    }
    let utility = route::chain_for_role(&app.settings(), "utility");
    let system = app.system.clone();
    let messages = app.conversation.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let (base, outcome) =
            crate::agent::compact::compact_now(utility, &system, messages, 2).await;
        match outcome {
            crate::agent::compact::CompactOutcome::Compacted => {
                let _ = ui.send(UiEvent::Compacted(base));
            }
            other => {
                let _ = ui.send(UiEvent::Info(other.message()));
            }
        }
    });
}

fn handle_task(app: &mut App, args: &[&str]) {
    // Même parseur et même exécution que `zer0 task …`.
    let cmd = match crate::commands::parse_task(args) {
        Ok(c) => c,
        Err(e) => {
            app.messages.push(ChatMessage::notice(format!("{e}")));
            return;
        }
    };
    // Liste : vue animée (le marqueur « en cours » cycle). Les tâches sont
    // chargées une fois et re-rendues à chaque frame — pas d'I/O par tick.
    if matches!(cmd, crate::commands::TaskCmd::List) {
        let tasks = crate::tasks::load();
        let text = crate::tasks::format_tasks(&tasks, Some(0));
        app.messages.push(ChatMessage::notice(text));
        app.task_view = Some((app.messages.len() - 1, tasks));
        return;
    }
    // Toute autre opération invalide la vue animée (statuts changés).
    app.task_view = None;
    match crate::commands::task(cmd) {
        Ok(lines) => {
            let text = lines.join("\n");
            if !text.trim().is_empty() {
                app.messages.push(ChatMessage::notice(text));
            }
        }
        Err(e) => app
            .messages
            .push(ChatMessage::notice(format!("Erreur: {e}"))),
    }
}
fn cmd_ask(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let role = args.first().copied().unwrap_or("");
    let question = args.get(1..).map(|s| s.join(" ")).unwrap_or_default();
    if role.is_empty() || question.trim().is_empty() {
        app.messages
            .push(ChatMessage::notice("usage: /ask <role> <question>"));
        return;
    }
    let endpoints = route::chain_for_role(&app.settings(), role);
    let system = app.system.clone();
    let options = ChatOptions {
        max_tokens: app.max_tokens,
        thinking: app.thinking,
        temperature: app.temperature,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };
    let ui = ui_tx.clone();
    let role_s = role.to_string();
    tokio::spawn(async move {
        let res = crate::agent::subagent::run_subagent(
            endpoints,
            system,
            question,
            Vec::new(),
            options,
            None,
        )
        .await;
        let _ = ui.send(UiEvent::Info(format!("🤖 [{role_s}] {res}")));
    });
}

fn cmd_review(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let path = args.first().copied().unwrap_or("");
    if path.is_empty() {
        app.messages
            .push(ChatMessage::notice("usage: /review <fichier>"));
        return;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            app.messages
                .push(ChatMessage::notice(format!("Erreur de lecture: {e}")));
            return;
        }
    };
    let excerpt = if content.len() > 20_000 {
        &content[..20_000]
    } else {
        &content
    };
    let task = format!(
        "Relis le fichier `{path}`. Donne un verdict clair. Termine par \
         'VERDICT: OK' ou 'VERDICT: PROBLEMES' puis la liste courte des problèmes. \
         Ne réécris pas le fichier.\n\n{excerpt}"
    );
    let endpoints = route::chain_for_role(&app.settings(), "review");
    let system = app.system.clone();
    let options = ChatOptions {
        max_tokens: app.max_tokens,
        thinking: app.thinking,
        temperature: app.temperature,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };
    let ui = ui_tx.clone();
    let path_s = path.to_string();
    tokio::spawn(async move {
        let res = crate::agent::subagent::run_subagent(
            endpoints,
            system,
            task,
            Vec::new(),
            options,
            None,
        )
        .await;
        let _ = ui.send(UiEvent::Info(format!("🔍 [review {path_s}]\n{res}")));
    });
}

fn cmd_work(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    let Some(task) = crate::tasks::next_pending() else {
        app.messages.push(ChatMessage::notice(
            "Aucune tâche en attente (`/task add …`)",
        ));
        return;
    };
    let _ = crate::tasks::set_status(&task.id, crate::tasks::Status::Claimed);
    // Rôle de la tâche ; sinon on l'auto-détecte depuis le texte (comme un message).
    let role = task
        .role
        .clone()
        .unwrap_or_else(|| route::auto_role(&task.text).to_string());
    let endpoints = route::chain_for_role(&app.settings(), &role);
    let tools: Vec<ToolSpec> = app
        .all_tools
        .iter()
        .filter(|t| {
            (t.name != "text_editor" || app.read_write) && (t.name != "code_exec" || app.code_exec)
        })
        .cloned()
        .collect();
    let system = system_with_tools(&app.system, &tools);
    let options = ChatOptions {
        max_tokens: app.max_tokens,
        thinking: app.thinking,
        temperature: app.temperature,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };
    let ui = ui_tx.clone();
    let id = task.id.clone();
    let text = task.text.clone();
    app.messages.push(ChatMessage::notice(format!(
        "🛠 tâche {id} [{role}] en cours…"
    )));
    tokio::spawn(async move {
        let res =
            crate::agent::subagent::run_subagent(endpoints, system, text, tools, options, None)
                .await;
        match crate::tasks::set_status(&id, crate::tasks::Status::Done) {
            Ok(crate::tasks::Update::Ok(_)) => {
                let _ = ui.send(UiEvent::Info(format!("🛠 [{id}] fait\n{res}")));
            }
            Ok(crate::tasks::Update::Refused(missing)) => {
                let mut m = format!(
                    "⚠ [{id}] NON marquée faite — livrable(s) en défaut (porte d'honnêteté) :\n"
                );
                for (p, why) in &missing {
                    m.push_str(&format!("  ✗ {p} ({why})\n"));
                }
                m.push_str(&format!("\nrésultat du sous-agent :\n{res}"));
                let _ = ui.send(UiEvent::Info(m));
            }
            _ => {
                let _ = ui.send(UiEvent::Info(format!("🛠 [{id}] (statut inchangé)\n{res}")));
            }
        }
    });
}

fn cmd_search(args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let q = args.join(" ");
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Même implémentation que `zer0 search …`.
        let msg = match crate::commands::search(&q, 5).await {
            Ok(lines) => lines.join("\n"),
            Err(e) => format!("Erreur recherche : {e}"),
        };
        let _ = ui.send(UiEvent::Info(msg));
    });
}
fn handle_context(app: &mut App) {
    let n = app.conversation.len();
    let chars: usize = app
        .conversation
        .iter()
        .filter_map(|m| m.content.as_ref())
        .map(|c| c.chars().count())
        .sum();
    let tokens = chars / 4;
    // Même règle que `start_turn` : définition unique dans `compact::budget_for`.
    let budget = crate::agent::compact::budget_for(app.context_window);
    let pct = if app.context_window > 0 {
        (tokens as f64 / app.context_window as f64 * 100.0).round() as u64
    } else {
        0
    };
    let s = format!(
        "Contexte :\n  messages : {n}\n  fenêtre du modèle : {} tokens\n\
         historique estimé : ~{tokens} tokens ({pct} % de la fenêtre)\n\
         prompt système : ~1 000 tokens (fixe : base + persona + environnement + outils)\n\
         compaction auto à : {budget} tokens\n\
         rôle : {}\n  endpoint : {}\n  think : {}\n\
         commandes : /context · /clear · /compact · /ctx <N>",
        app.context_window,
        app.forced_role
            .clone()
            .unwrap_or_else(|| format!("auto/{}", app.last_role)),
        if app.active_endpoint.is_empty() {
            format!("{} · {}", app.provider_name, app.model)
        } else {
            app.active_endpoint.clone()
        },
        if app.thinking { "on" } else { "off" }
    );
    app.messages.push(ChatMessage::notice(s));
}

fn handle_whoami(app: &mut App, args: &[&str]) {
    match args.first().copied() {
        // L'activation d'une persona est un état de session : TUI seulement.
        None | Some("list") => {
            let cur = app
                .persona
                .clone()
                .unwrap_or_else(|| "(aucune)".to_string());
            let mut lines = vec![format!("Persona actuelle : {cur}")];
            lines.extend(crate::commands::persona_list());
            lines.push("whoami <nom>  ·  whoami off  ·  whoami add <nom> <fichier>".to_string());
            app.messages.push(ChatMessage::notice(lines.join("\n")));
        }
        Some("off") | Some("none") => {
            app.persona = None;
            app.refresh_system();
            let mut g = config::load_global();
            g.persona = None;
            let _ = config::save_global(&g);
            app.messages.push(ChatMessage::notice("Persona retirée."));
        }
        Some(name) => match crate::personas::get(name) {
            Some(_) => {
                app.persona = Some(name.to_string());
                app.refresh_system();
                let mut g = config::load_global();
                g.persona = Some(name.to_string());
                let _ = config::save_global(&g);
                app.messages.push(ChatMessage::notice(format!(
                    "Persona '{name}' activée (persistante). /system pour vérifier."
                )));
            }
            None => app.messages.push(ChatMessage::notice(format!(
                "Persona '{name}' introuvable — whoami list"
            ))),
        },
    }
}
fn handle_vault(app: &mut App, args: &[&str]) {
    // `setup`/`unlock`/`reset` demandent une passphrase : CLI uniquement.
    let lines = match args.first().copied() {
        None | Some("status") => {
            let mut l = crate::commands::vault_status();
            l.push(String::new());
            l.push("vault lock · setup/unlock/reset via `zer0 vault …` (CLI)".to_string());
            l
        }
        Some("lock") => crate::commands::vault_lock(),
        _ => vec!["usage: /vault [status|lock]".to_string()],
    };
    app.messages.push(ChatMessage::notice(lines.join("\n")));
}
fn handle_pdf(app: &mut App, args: &[&str]) {
    // Même parseur que `zer0 pdf …`.
    match crate::commands::parse_pdf_args(args).and_then(crate::commands::pdf) {
        Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
        Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
    }
}
fn cmd_jev(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let path = args.first().copied().unwrap_or("");
    if path.is_empty() {
        app.messages
            .push(ChatMessage::notice("usage: /jev <fichier>"));
        return;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            app.messages
                .push(ChatMessage::notice(format!("Erreur de lecture: {e}")));
            return;
        }
    };
    let endpoints = route::chain_for_role(&app.settings(), "review");
    let system = app.system.clone();
    let options = ChatOptions {
        max_tokens: 512,
        thinking: false,
        temperature: 0.2,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };
    let ui = ui_tx.clone();
    let path_s = path.to_string();
    let nchars = content.chars().count();
    app.messages.push(ChatMessage::notice(format!(
        "📊 jev : {path_s} ({nchars} caractères) → analyse du code complet…"
    )));
    tokio::spawn(async move {
        let res =
            crate::agent::subagent::run_jev(endpoints, system, &path_s, &content, options, None)
                .await;
        let _ = ui.send(UiEvent::Info(format!("📊 [jev {path_s}]\n{res}")));
    });
}

pub fn cmd_0box(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let mut args_iter = args.iter().peekable();

    // Handle subcommands
    if let Some(first) = args_iter.peek() {
        match **first {
            "fallback" => {
                handle_0box_fallback(app, &args_iter.skip(1).cloned().collect::<Vec<_>>(), ui_tx);
                return;
            }
            "help" => {
                show_0box_help(app);
                return;
            }
            _ => {}
        }
    }

    if app.streaming {
        app.messages.push(ChatMessage::notice(
            "Un tour est déjà en cours ; utilise Échap ou /stop avant de lancer un débat.",
        ));
        return;
    }

    let topic = args.to_vec().join(" ");
    if topic.trim().is_empty() {
        app.messages.push(ChatMessage::notice("usage: /0box <sujet> [--perspectives main,code,reasoning]\n       /0box fallback <add|remove|list> <provider/model>\n       /0box help"));
        return;
    }

    // Parse optional --perspectives flag
    // Default order: code → reasoning → main (main always last for synthesis+execution)
    let mut perspectives: Vec<String> = vec![
        "code".to_string(),
        "reasoning".to_string(),
        "main".to_string(),
    ];
    let topic_parts: Vec<&str> = topic.split_whitespace().collect();
    let mut topic_words = Vec::new();
    let mut i = 0;
    while i < topic_parts.len() {
        if topic_parts[i] == "--perspectives" && i + 1 < topic_parts.len() {
            perspectives = topic_parts[i + 1]
                .split(',')
                .map(|s| s.trim().to_string())
                .collect();
            i += 2;
        } else {
            topic_words.push(topic_parts[i]);
            i += 1;
        }
    }
    let topic = topic_words.join(" ");

    // Launch sequential debate as a background task
    let app_settings = app.settings();
    let system = app.system.clone();
    let options = ChatOptions {
        max_tokens: app.max_tokens,
        thinking: app.thinking,
        temperature: app.temperature,
        tools_mode: crate::llm::llama::ToolsMode::Native,
        stream: true,
        local: false,
    };
    let read_write = app.read_write;
    let code_exec = app.code_exec;
    let all_tools = app.all_tools.clone();
    let ui = ui_tx.clone();
    let topic_owned = topic.clone();
    let perspectives_owned = perspectives.clone();

    app.messages.push(ChatMessage::notice(format!(
        "[0box] 🎭 DÉBAT SÉQUENTIEL sur '{}' — perspectives: {} — en cours…",
        topic,
        perspectives.join(", ")
    )));
    // B5 : sans `streaming = true`, `/stop` répondait « Rien à interrompre. »
    // alors qu'un débat de plusieurs minutes tournait.
    crate::cancel::clear();
    app.streaming = true;
    app.streaming_text.clear();
    app.streaming_chars = 0;
    app.stream_truncated = false;
    app.auto_scroll = true;

    tokio::spawn(async move {
        run_0box_debate(
            topic_owned,
            perspectives_owned,
            DebateSetup {
                settings: app_settings,
                system,
                options,
                read_write,
                code_exec,
                all_tools,
                ui,
            },
        )
        .await;
    });
}

/// Contexte d'un débat 0box (regroupé : la fonction principale dépassait la
/// limite d'arguments de clippy, et 9 paramètres ne se lisent pas).
pub struct DebateSetup {
    pub settings: crate::config::Settings,
    pub system: String,
    pub options: ChatOptions,
    pub read_write: bool,
    pub code_exec: bool,
    pub all_tools: Vec<crate::tools::ToolSpec>,
    pub ui: UnboundedSender<UiEvent>,
}

/// Tour de débat : qui parle, à quoi, vers quels endpoints.
struct DebateTurn<'a> {
    role: &'a str,
    role_label: &'a str,
    prompt: &'a str,
    endpoints: &'a [crate::route::Endpoint],
}

/// Lance un vrai débat séquentiel : chaque modèle reçoit la conversation complète
/// et répond à son tour. Le dernier (MAIN) synthétise et peut exécuter.
/// Publique : également appelée par le CLI headless (`zer0 0box <sujet>`).
pub async fn run_0box_debate(topic: String, perspectives: Vec<String>, setup: DebateSetup) {
    let DebateSetup {
        settings: app_settings,
        system,
        options,
        read_write,
        code_exec,
        all_tools,
        ui,
    } = setup;
    // Le drapeau est préparé par l'appelant de premier niveau ; un débat
    // imbriqué ne doit jamais effacer un arrêt demandé au tour parent.
    // Build tools available (respect F3/F4)
    let tools: Vec<crate::tools::ToolSpec> = all_tools
        .iter()
        .filter(|t| (t.name != "text_editor" || read_write) && (t.name != "code_exec" || code_exec))
        .cloned()
        .collect();

    // Un débat/une question ne doit PAS ouvrir les outils d'écriture : sinon
    // MAIN crée des tâches et des fichiers pour un test, puis rend une réponse
    // vide (constaté). Seule une demande explicite de livrable les ouvre.
    let actionable = crate::debate::topic_wants_actions(&topic);
    const WRITE_TOOLS: [&str; 5] = [
        "task_add",
        "task_update",
        "task_delete",
        "text_editor",
        "code_exec",
    ];
    let main_tools: Vec<crate::tools::ToolSpec> = if actionable {
        tools.clone()
    } else {
        tools
            .iter()
            .filter(|t| !WRITE_TOOLS.contains(&t.name))
            .cloned()
            .collect()
    };

    // Ensure MAIN is always last for synthesis + execution
    let mut debate_perspectives = perspectives.clone();
    if let Some(pos) = debate_perspectives.iter().position(|r| r == "main") {
        let main_role = debate_perspectives.remove(pos);
        debate_perspectives.push(main_role);
    } else {
        // If no main role specified, add it at the end
        debate_perspectives.push("main".to_string());
    }

    // Debug: log the actual perspectives order being used
    let _ = ui.send(UiEvent::Info(format!(
        "[0box] Perspectives: {} (F3={} F4={})",
        debate_perspectives.join(" -> "),
        if read_write { "ON" } else { "OFF" },
        if code_exec { "ON" } else { "OFF" }
    )));

    // Conversation partagée entre tous les participants
    let mut conversation: Vec<ChatMessage> = Vec::new();

    // Prompt initial système pour le débat
    let mut debate_system = format!(
        "{}\n\n## RÈGLES DU DÉBAT 0BOX\n\nTu participes à un débat structuré entre plusieurs perspectives IA.\nChaque participant parle À SON TOUR, reçoit l'historique complet, et doit :\n1. RÉPONDRE aux arguments précédents (accord/désaccord/nuance)\n2. APPORTER sa perspective unique\n3. UTILISER les outils si nécessaire (web_search, knowledge_search, etc.)\n4. RESTER CONSTRUCTIF — l'objectif est une solution concrète finale.\n\nLe DERNIER participant (MAIN) doit SYNTHÉTISER et PROPOSER UN PLAN D'ACTION EXÉCUTABLE.\nSi des outils sont nécessaires pour valider (code, fichiers, recherche), UTILISE-LES.",
        system
    );
    // Liste explicite des outils : ce modèle ignore souvent le paramètre `tools` de l'API,
    // il faut les lui nommer dans le prompt (même pattern que start_turn).
    if !tools.is_empty() {
        debate_system.push_str(
            "\n\n## Outils disponibles (utilise-les pour AGIR — ne dis jamais « je ne peux pas exécuter » quand un outil le permet)\n",
        );
        for t in &tools {
            debate_system.push_str(&format!("- {} : {}\n", t.name, t.description));
        }
    }

    // MAIN : prompt distinct. La synthèse est le livrable ; les outils
    // d'écriture ne sont ouverts que si le sujet le demande explicitement.
    let mut main_system = format!(
        "{}\n\n## RÈGLES DU DÉBAT 0BOX — MAIN\n\
         Tu es MAIN, dernier tour du débat. Ton livrable principal est une synthèse en texte : \
         décision, raisons, points d'accord/désaccord, prochaines étapes (5 à 10 lignes).\n\
         Tu ne remplaces pas la synthèse par un fichier ni par des appels d'outils : le lecteur \
         lit ta réponse dans le débat.\n",
        system
    );
    if actionable {
        main_system.push_str(
            "\nLe sujet demande un livrable concret : tu peux exécuter, mais commence par la \
             synthèse, puis agis. Ne crée une tâche que si le sujet demande un suivi de travail.\n",
        );
    } else {
        main_system.push_str(
            "\nLe sujet est une question ou un débat : n'écris AUCUN fichier, ne crée AUCUNE tâche, \
             n'exécute AUCUNE commande. Réponds en texte. Les outils de lecture restent permis si \
             une vérification est nécessaire.\n",
        );
    }
    if !main_tools.is_empty() {
        main_system.push_str("\n## Outils réellement disponibles pour MAIN\n");
        for t in &main_tools {
            main_system.push_str(&format!("- {} : {}\n", t.name, t.description));
        }
    } else {
        main_system.push_str("\nAucun outil n'est disponible pour ce tour : réponds en texte.\n");
    }

    // Tour 1 : Premier participant (pas d'historique de débat)
    let total_turns = debate_perspectives.len();
    let mut done_turns = 0usize;
    let mut cancelled = false;
    for (turn_idx, role) in debate_perspectives.iter().enumerate() {
        // B5 : sans ce test, un débat de plusieurs minutes ne pouvait pas être
        // arrêté — `/stop` posait le drapeau, personne ne le lisait.
        if crate::cancel::is_cancelled() {
            cancelled = true;
            break;
        }
        let is_last = turn_idx == debate_perspectives.len() - 1;
        let role_label = if is_last {
            if actionable {
                "MAIN (synthèse + action)"
            } else {
                "MAIN (synthèse)"
            }
        } else {
            role
        };

        // Build prompt for this turn
        let prompt = if turn_idx == 0 {
            format!(
                "=== DÉBAT 0BOX — TOUR 1/{} ===\nSUJET : {}\nTA PERSPECTIVE : {}\n\nTu OUVRES le débat. Donne ton analyse initiale, tes arguments clés, et tes questions aux autres perspectives.\nSois concret, structuré, et utilise les outils si tu as besoin de données.",
                debate_perspectives.len(),
                topic,
                role
            )
        } else if is_last {
            // MAIN : la synthèse d'abord. Actions seulement si le sujet le demande.
            let history = format_conversation(&conversation);
            let instruction = if actionable {
                "Le sujet demande un livrable : 1) écris la synthèse (décision, raisons, étapes), \
                 2) puis exécute ce qui est demandé (fichiers/commandes), 3) crée des tâches \
                 uniquement si un suivi est utile. Ta réponse doit contenir la synthèse, pas \
                 seulement des appels d'outils."
            } else {
                "Le sujet est une question ou un débat : réponds en TEXTE, sans créer de fichier, \
                 sans créer de tâche, sans exécuter de commande. Ta réponse est la synthèse : \
                 décision/verdict, raisons, nuances, prochaines étapes (5 à 10 lignes)."
            };
            format!(
                "=== DÉBAT 0BOX — TOUR {}/{} (MAIN — SYNTHÈSE) ===\nSUJET : {}\nHISTORIQUE DU DÉBAT :\n{}\n\nINSTRUCTION POUR MAIN :\n{}\n\nRéponds maintenant : commence par la synthèse, en clair.",
                turn_idx + 1,
                debate_perspectives.len(),
                topic,
                history,
                instruction
            )
        } else {
            // Participants intermédiaires : réagissent au débat
            let history = format_conversation(&conversation);
            format!(
                "=== DÉBAT 0BOX — TOUR {}/{} ===\nSUJET : {}\nTA PERSPECTIVE : {}\nHISTORIQUE DU DÉBAT :\n{}\n\nRÉPONDS MAINTENANT :\n- Quels arguments précèdents VALIDES/INVALIDES ?\n- Quelle perspective UNIQUE apportes-tu ?\n- Quelles QUESTIONS aux autres ?\n- Utilise les outils si tu as besoin de preuves/données.",
                turn_idx + 1,
                debate_perspectives.len(),
                topic,
                role,
                history
            )
        };

        // Endpoint pour ce rôle
        let endpoints = crate::route::chain_for_0box_role(&app_settings, role);

        // Annonce du tour
        let _ = ui.send(UiEvent::Info(format!(
            "🎭 [0box:{}] Tour {}/{} — parole à {}",
            role,
            turn_idx + 1,
            debate_perspectives.len(),
            role_label
        )));

        // Exécute le tour avec validation et retry si échec
        let (turn_system, turn_tools): (&str, &[crate::tools::ToolSpec]) = if is_last {
            (&main_system, &main_tools)
        } else {
            (&debate_system, &tools)
        };
        let (speaker, response) = run_0box_turn_with_retry(
            DebateTurn {
                role,
                role_label,
                prompt: &prompt,
                endpoints: &endpoints,
            },
            turn_system,
            turn_tools,
            &options,
            &ui,
            3, // max retries per turn
        )
        .await;

        // Un tour interrompu n'est PAS une réponse de la perspective : ne pas
        // l'ajouter à la conversation ni l'afficher comme un « 📝 [code]: ».
        if crate::cancel::is_cancelled() {
            cancelled = true;
            break;
        }

        // Ajoute à la conversation partagée
        conversation.push(ChatMessage::assistant(
            format!("[{}]: {}", speaker, response),
            vec![],
        ));

        // Affiche dans l'UI
        let _ = ui.send(UiEvent::Info(format!("📝 [{}]:\n{}", speaker, response)));

        done_turns += 1;

        // Petite pause entre les tours.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // Fin du débat — le message doit dire la VÉRITÉ : un débat interrompu au
    // tour 1/3 n'a pas produit de synthèse, et l'annoncer « terminé » était un
    // mensonge (B5).
    let _ = ui.send(UiEvent::Info(debate_end_message(
        cancelled,
        done_turns,
        total_turns,
    )));
    let _ = ui.send(UiEvent::DebateEnd { cancelled });
}

/// Message de fin de débat 0box, honnête sur l'interruption.
///
/// `done_turns` = nombre de tours réellement terminés, `total_turns` = nombre
/// de perspectives prévues. Extrait en fonction pure pour être testable.
fn debate_end_message(cancelled: bool, done_turns: usize, total_turns: usize) -> String {
    if cancelled {
        format!(
            "⏹ [0box] Débat interrompu par Échap ou /stop après {done_turns}/{total_turns} tour(s) — pas de synthèse complète."
        )
    } else {
        format!(
            "✅ [0box] Débat terminé ({done_turns}/{total_turns} tours) — synthèse et plan d'action ci-dessus."
        )
    }
}

/// Exécute un tour du débat 0box avec retry automatique et validation de la réponse.
/// Retourne (speaker, response) garanti valide (non vide, non erreur).
async fn run_0box_turn_with_retry(
    turn: DebateTurn<'_>,
    debate_system: &str,
    tools: &[crate::tools::ToolSpec],
    options: &ChatOptions,
    ui: &UnboundedSender<UiEvent>,
    max_retries: u32,
) -> (String, String) {
    let DebateTurn {
        role,
        role_label,
        prompt,
        endpoints,
    } = turn;
    let mut last_error = String::new();

    for attempt in 0..=max_retries {
        // B5 : ne pas relancer un tour complet (plusieurs minutes) après `/stop`.
        if crate::cancel::is_cancelled() {
            return (role.to_string(), "⏹ interrompu par /stop".to_string());
        }
        if attempt > 0 {
            let _ = ui.send(UiEvent::Info(format!(
                "🔄 [0box:{}] Retry {}/{} — nouvelle tentative…",
                role, attempt, max_retries
            )));
        }

        // Channel pour événements du sous-agent
        let (evt_tx, mut evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::agent::subagent::SubAgentEvent>();

        // Lance le sous-agent
        let system_clone = debate_system.to_string();
        let tools_clone = tools.to_vec();
        let options_clone = options.clone();
        let endpoints_clone = endpoints.to_vec();
        let prompt_clone = prompt.to_string();
        let role_owned = role.to_string();

        // Actions du tour (accumulées pour l'historique du débat : sans ça, les
        // perspectives suivantes ne voient NI les tâches créées NI les fichiers
        // écrits — MAIN recréait en double des tâches déjà posées par « code »).
        let actions: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        let subagent_handle = tokio::spawn(async move {
            // Budget élargi pour les tours de débat : MAIN doit vérifier + créer +
            // marquer un plan multi-étapes — le budget par défaut (8/24) ne laisse
            // même pas place aux `task_update` après vérification (constat run 3).
            // Toujours borné : jamais illimité (principe d'endiguement).
            let res = crate::agent::subagent::run_subagent_budgeted(
                endpoints_clone,
                system_clone,
                prompt_clone,
                tools_clone,
                options_clone,
                Some(evt_tx),
                20,
                64,
            )
            .await;
            (role_owned, res)
        });

        // Forward événements en temps réel
        let ui_evt = ui.clone();
        let role_label_owned = role_label.to_string();
        let acts_fwd = actions.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(evt) = evt_rx.recv().await {
                match evt {
                    crate::agent::subagent::SubAgentEvent::Fallback { from, to, reason } => {
                        let _ = ui_evt.send(UiEvent::Info(format!(
                            "{} ⚡ Bascule: {} → {} ({})",
                            role_label_owned, from, to, reason
                        )));
                    }
                    crate::agent::subagent::SubAgentEvent::ToolCall { name, args } => {
                        // Résumé compact (jamais le contenu brut tronqué à 100 chars,
                        // qui donnait l'impression d'un flux coupé en plein file_text).
                        let short = summarize_tool_call(&name, &args);
                        if let Ok(mut a) = acts_fwd.lock() {
                            a.push(format!("{} {}", name, short));
                        }
                        let _ = ui_evt.send(UiEvent::Info(format!(
                            "{} ⚙ {} {}",
                            role_label_owned, name, short
                        )));
                    }
                    crate::agent::subagent::SubAgentEvent::ToolResult { name, result } => {
                        let first: String = result
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .chars()
                            .take(120)
                            .collect();
                        let _ = ui_evt.send(UiEvent::Info(format!(
                            "{} ✓ {} → {}",
                            role_label_owned, name, first
                        )));
                    }
                    crate::agent::subagent::SubAgentEvent::Error(e) => {
                        let _ = ui_evt.send(UiEvent::Info(format!("{} ⚠ {}", role_label_owned, e)));
                    }
                    crate::agent::subagent::SubAgentEvent::Info(info) => {
                        let _ =
                            ui_evt.send(UiEvent::Info(format!("{} ℹ {}", role_label_owned, info)));
                    }
                }
            }
        });

        // Attend la fin du tour ET le drainage des événements
        let (speaker, response) = match subagent_handle.await {
            Ok((s, r)) => (s, r),
            Err(e) => {
                last_error = format!("Join error: {e}");
                continue; // retry
            }
        };
        let _ = forwarder.await;

        // Réponse enrichie des actions du tour — les perspectives suivantes (et MAIN
        // en particulier) doivent voir les tâches créées et fichiers écrits, sinon
        // elles recréent en double ce qui existe déjà (constat runs 1–2).
        let mut full = response.clone();
        let n_actions = actions.lock().map(|a| a.len()).unwrap_or(0);
        if n_actions > 0 {
            if let Ok(acts) = actions.lock() {
                let shown: Vec<String> = acts.iter().take(20).cloned().collect();
                let more = acts.len().saturating_sub(20);
                let suffix = if more > 0 {
                    format!(" (+{more} autres)")
                } else {
                    String::new()
                };
                full = format!(
                    "{full}\n\n[Actions de ce tour : {}{suffix}]",
                    shown.join(" ; ")
                );
            }
        }

        // VALIDATION — sur la réponse ORIGINALE (les actions comptent comme travail).
        let response_trimmed = response.trim();
        if response_trimmed.is_empty() && n_actions == 0 {
            last_error = "Réponse vide".to_string();
            let _ = ui.send(UiEvent::Info(format!(
                "⚠ [0box:{}] Réponse vide, retry…",
                role
            )));
            continue;
        }
        if response_trimmed.starts_with("⚠") || response_trimmed.starts_with("Erreur") {
            // Arrêt d'endiguement (boucle détectée, budget dépassé) : ce n'est PAS un
            // échec modèle — le travail accompli est réel. Le retry redémarrerait le
            // tour ENTIER pour rien (15 min perdues, run 4). On garde le tour tel quel.
            if response_trimmed.contains("boucle détectée")
                || response_trimmed.contains("budget d'appels d'outils dépassé")
            {
                let _ = ui.send(UiEvent::Info(format!(
                    "🛑 [0box:{}] Tour arrêté par l'endiguement — travail conservé (pas de retry)",
                    role
                )));
                return (speaker, full);
            }
            last_error = format!("Réponse d'erreur: {response_trimmed}");
            let _ = ui.send(UiEvent::Info(format!(
                "⚠ [0box:{}] Erreur détectée, retry…",
                role
            )));
            continue;
        }
        if response_trimmed.chars().count() < 10 && n_actions == 0 {
            last_error = "Réponse trop courte".to_string();
            let _ = ui.send(UiEvent::Info(format!(
                "⚠ [0box:{}] Réponse trop courte (<10 chars), retry…",
                role
            )));
            continue;
        }

        // Succès : réponse valide
        return (speaker, full);
    }

    // Tous les retries échoués
    let error_msg = format!(
        "[{}]: ÉCHEC après {} tentatives — {}. Le débat continue avec ce constat.",
        role,
        max_retries + 1,
        last_error
    );
    let _ = ui.send(UiEvent::Info(format!("❌ [0box:{}] {}", role, error_msg)));
    (role.to_string(), error_msg)
}

fn format_conversation(conversation: &[ChatMessage]) -> String {
    if conversation.is_empty() {
        return "(début du débat)".to_string();
    }
    conversation
        .iter()
        .map(|m| {
            if let Some(content) = &m.content {
                // Extrait le speaker si format [speaker]: content
                if let Some(rest) = content.strip_prefix('[') {
                    if let Some(end) = rest.find(']') {
                        let speaker = &rest[..end];
                        let text = &rest[end + 2..];
                        return format!(
                            "  🎭 {}: {}",
                            speaker,
                            text.chars().take(800).collect::<String>()
                        );
                    }
                }
                format!("  💬 {}", content.chars().take(800).collect::<String>())
            } else {
                String::new()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn handle_0box_fallback(app: &mut App, args: &[&str], _ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        Some("list") => {
            let g = crate::config::load_global();
            let fallbacks = g.zero_box_fallbacks.unwrap_or_default();
            if fallbacks.is_empty() {
                app.messages.push(ChatMessage::notice("[0box] Aucun modèle de fallback configuré. Utilise la chaîne de bascule standard (rôles + routes)."));
            } else {
                let mut s = String::from("[0box] Modèles de fallback configurés:\n");
                for fb in &fallbacks {
                    s.push_str(&format!("  - {}\n", fb));
                }
                s.push_str(
                    "\nCes modèles sont ajoutés EN PREMIER dans la chaîne pour les agents 0box.",
                );
                app.messages.push(ChatMessage::notice(s));
            }
        }
        Some("add") => {
            if args.len() < 2 {
                app.messages.push(ChatMessage::notice(
                    "usage: /0box fallback add <provider/model>",
                ));
                return;
            }
            let route = args[1];
            if crate::route::parse_route(route).is_none() {
                app.messages.push(ChatMessage::notice(format!(
                    "Route invalide: {}. Format: provider/model",
                    route
                )));
                return;
            }
            let mut g = crate::config::load_global();
            let fallbacks = g.zero_box_fallbacks.get_or_insert_with(Vec::new);
            if !fallbacks.contains(&route.to_string()) {
                fallbacks.push(route.to_string());
                if let Err(e) = crate::config::save_global(&g) {
                    app.messages
                        .push(ChatMessage::notice(format!("Erreur: {e}")));
                } else {
                    app.messages.push(ChatMessage::notice(format!(
                        "[0box] Fallback ajouté: {route}"
                    )));
                }
            } else {
                app.messages
                    .push(ChatMessage::notice(format!("[0box] Déjà présent: {route}")));
            }
        }
        Some("remove") => {
            if args.len() < 2 {
                app.messages.push(ChatMessage::notice(
                    "usage: /0box fallback remove <provider/model>",
                ));
                return;
            }
            let route = args[1];
            let mut g = crate::config::load_global();
            if let Some(fallbacks) = &mut g.zero_box_fallbacks {
                fallbacks.retain(|r| r != route);
                if let Err(e) = crate::config::save_global(&g) {
                    app.messages
                        .push(ChatMessage::notice(format!("Erreur: {e}")));
                } else {
                    app.messages.push(ChatMessage::notice(format!(
                        "[0box] Fallback supprimé: {route}"
                    )));
                }
            }
        }
        _ => {
            app.messages.push(ChatMessage::notice(
                "usage: /0box fallback <add|remove|list> <provider/model>",
            ));
        }
    }
}

fn show_0box_help(app: &mut App) {
    app.messages.push(ChatMessage::notice(
        String::from("[0box] Brainstorm multi-perspectives\n\n")
            + "Usage:\n"
            + "  /0box <sujet> [--perspectives main,code,reasoning]  Lance un brainstorm\n"
            + "  /0box fallback list                                  Liste les fallbacks 0box\n"
            + "  /0box fallback add <provider/model>                  Ajoute un fallback 0box\n"
            + "  /0box fallback remove <provider/model>               Retire un fallback 0box\n"
            + "  /0box help                                           Cette aide\n\n"
            + "Exemples:\n"
            + "  /0box comment optimiser mon build Rust --perspectives code,reasoning,fast\n"
            + "  /0box fallback add openrouter/qwen/qwen-2.5-72b:free\n"
            + "  /0box fallback add google/gemini-1.5-flash\n"
            + "\n"
            + "Le système utilise la chaîne de bascule standard (rôle → routes globales).\n"
            + "Les fallbacks 0box s'ajoutent EN TÊTE de chaîne pour les agents 0box uniquement.",
    ));
}

/// `/apis [besoin]` : catalogue d'APIs publiques (source community, datée).
fn handle_apis(app: &mut App, args: &[&str]) {
    // `/apis <besoin> [keyless]` ou `/apis` (stats).
    let mut words: Vec<&str> = args.to_vec();
    let keyless = words.iter().any(|w| w.eq_ignore_ascii_case("keyless"));
    words.retain(|w| !w.eq_ignore_ascii_case("keyless"));
    let q = words.join(" ");
    let res = if q.trim().is_empty() {
        crate::commands::apis_stats()
    } else {
        crate::commands::apis_search(&q, crate::commands::APIS_DEFAULT_K, keyless)
    };
    match res {
        Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
        Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
    }
}
/// `/librarian [stats|search <q>|cache [stats|list|clear|forget <q>]]`.
fn handle_librarian(app: &mut App, args: &[&str]) {
    match crate::commands::librarian(args) {
        Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
        Err(e) => app
            .messages
            .push(ChatMessage::notice(format!("Erreur: {e}"))),
    }
}

fn handle_kb(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        None | Some("stats") => match crate::commands::kb_stats() {
            Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
            Err(e) => app
                .messages
                .push(ChatMessage::notice(format!("Erreur: {e}"))),
        },
        Some("search") => {
            let q = args.get(1..).map(|s| s.join(" ")).unwrap_or_default();
            let ui = ui_tx.clone();
            tokio::spawn(async move {
                let msg = match crate::commands::kb_search(&q, 5).await {
                    Ok(lines) => lines.join("\n"),
                    Err(e) => format!("{e}"),
                };
                let _ = ui.send(UiEvent::Info(msg));
            });
        }
        Some("ingest") => {
            // `--embed` est reconnu ici aussi (le CLI l'avait, la TUI l'ignorait).
            let embed = args.contains(&"--embed");
            let dir = args
                .get(1)
                .filter(|a| **a != "--embed")
                .map(std::path::PathBuf::from);
            let ui = ui_tx.clone();
            tokio::spawn(async move {
                // Un message par palier de 20 % : informer sans inonder le fil
                // (une ingestion de 250 chunks dure des dizaines de minutes).
                let notify = ui.clone();
                let show = move |p: crate::knowledge::IngestProgress| {
                    // Un message par palier de 20 % (l'appelant reçoit chaque
                    // chunk : c'est ici qu'on choisit de ne pas inonder le fil).
                    if p.pct().is_multiple_of(20) {
                        let _ = notify.send(UiEvent::Info(format!(
                            "⏳ {}",
                            crate::knowledge::progress_text(p)
                        )));
                    }
                };
                let msg = match crate::commands::kb_ingest_with(dir, embed, &show).await {
                    Ok(lines) => lines.join("\n"),
                    Err(e) => format!("Erreur ingest : {e}"),
                };
                let _ = ui.send(UiEvent::Info(msg));
            });
        }
        Some("log") => {
            let n = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(15);
            app.messages
                .push(ChatMessage::notice(crate::commands::kb_log(n).join("\n")));
        }
        // État de session (pas de config) : TUI uniquement.
        Some("auto") => {
            app.kb_auto = !app.kb_auto;
            let state = if app.kb_auto { "ON" } else { "OFF" };
            app.messages.push(ChatMessage::notice(format!(
                "Injection connaissance : {state}"
            )));
        }
        Some("purge") => match crate::commands::kb_purge() {
            Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
            Err(e) => app
                .messages
                .push(ChatMessage::notice(format!("Erreur: {e}"))),
        },
        Some("cache") => {
            let action = args.get(1).copied();
            match crate::commands::kb_cache(action) {
                Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("Erreur: {e}"))),
            }
        }
        Some("drop") => {
            let motif = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
            match crate::commands::kb_drop(&motif) {
                Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("{e}"))),
            }
        }
        Some("rebuild") => match crate::commands::kb_rebuild() {
            Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
            Err(e) => app
                .messages
                .push(ChatMessage::notice(format!("Erreur: {e}"))),
        },
        _ => app.messages.push(ChatMessage::notice(
            "usage: /kb [stats|search <q>|ingest [dir] [--embed]|auto|log [n]|rebuild|purge|drop <motif>|cache [stats|purge|<Mio>]]",
        )),
    }
}
/// `/embeddings [show|status|start|stop|set <provider> <model>|unset]`.
/// Un modèle d'embedding ne sert QUE pour la mémoire/RAG (pas de chat).
fn handle_embeddings(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        Some("start") | Some("on") => {
            app.messages
                .push(ChatMessage::notice("⏳ démarrage de l'embedder…"));
            let ui = ui_tx.clone();
            tokio::spawn(async move {
                match crate::local::ensure_embed(None).await {
                    Ok(msg) => {
                        let _ = ui.send(UiEvent::Info(format!("🧠 {msg}")));
                    }
                    Err(e) => {
                        let _ = ui.send(UiEvent::Error(format!("embedder : {e}")));
                    }
                }
            });
            return;
        }
        Some("stop") => {
            let stopped = crate::local::stop_embed_if_owned();
            app.messages.push(ChatMessage::notice(if stopped {
                "🧠 Embedder arrêté.".to_string()
            } else {
                "Aucun serveur d'embedding lancé par zer0 à arrêter.".to_string()
            }));
            return;
        }
        _ => {}
    }
    let res = match args.first().copied() {
        None | Some("show") | Some("status") => Ok(crate::commands::embeddings_show()),
        Some("set") => crate::commands::embeddings_set(
            args.get(1).copied().unwrap_or(""),
            args.get(2).copied().unwrap_or(""),
        ),
        Some("unset") | Some("clear") | Some("off") => crate::commands::embeddings_unset(),
        _ => Err(anyhow::anyhow!(
            "usage: /embeddings [show|status|start|stop|set <provider> <model>|unset]\n       \
             local (hors ligne, sans clé) : /embeddings set local-embed bge-m3-q8_0\n       \
             le GGUF se récupère par `zer0 kb embed fetch`"
        )),
    };
    match res {
        Ok(lines) => app.messages.push(ChatMessage::notice(lines.join("\n"))),
        Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
    }
}
fn handle_memory(app: &mut App, args: &[&str]) {
    // Même source que `zer0 memory list|stats`.
    let lines = match args.first().copied() {
        Some("stats") => crate::commands::memory_stats(),
        Some("list") | None => crate::commands::memory_list(20),
        Some(other) => vec![format!("usage: /memory [list|stats] (reçu : `{other}`)")],
    };
    app.messages.push(ChatMessage::notice(lines.join("\n")));
}
fn handle_forget(app: &mut App, args: &[&str]) {
    match crate::commands::memory_forget(args.first().copied().unwrap_or("")) {
        Ok(lines) => {
            for line in lines {
                app.messages.push(ChatMessage::notice(line));
            }
        }
        Err(e) => app.messages.push(ChatMessage::notice(format!("{e}"))),
    }
}
fn cmd_remember(args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let text = args.join(" ");
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Même chemin que `zer0 memory save`.
        let msg = match crate::commands::memory_save(&text, None).await {
            Ok(lines) => lines.join("\n"),
            Err(e) => format!("Erreur mémoire: {e}"),
        };
        let _ = ui.send(UiEvent::Info(msg));
    });
}
fn cmd_recall(args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    let q = args.join(" ");
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Même chemin que `zer0 memory search`.
        let msg = match crate::commands::memory_search(&q, 5).await {
            Ok(lines) => lines.join("\n"),
            Err(e) => format!("Erreur mémoire: {e}"),
        };
        let _ = ui.send(UiEvent::Info(msg));
    });
}
fn handle_project(app: &mut App) {
    let p = config::load_project();
    let mut s = format!("Projet: {}\n", config::project_path().display());
    s.push_str(&format!(
        "  provider : {}\n",
        p.provider.unwrap_or_else(|| "(global)".into())
    ));
    s.push_str(&format!(
        "  model    : {}\n",
        p.model.unwrap_or_else(|| "(global)".into())
    ));
    s.push_str(&format!(
        "  routes   : {}\n",
        if p.routes.is_empty() {
            "(aucune)".to_string()
        } else {
            p.routes.join(", ")
        }
    ));
    if !p.roles.is_empty() {
        let roles = p
            .roles
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        s.push_str(&format!("  roles    : {roles}\n"));
    }
    if p.system_prompt.is_some() || p.prompt_file.is_some() {
        s.push_str("  prompt   : override projet\n");
    }
    app.messages.push(ChatMessage::notice(s));
}

fn handle_route(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        None | Some("list") => {
            let mut lines = crate::commands::route_lines(&app.settings());
            lines.push(String::new());
            lines.push(
                "route add <provider>/<model>  ·  route auto [provider] [n]  ·  route clear"
                    .to_string(),
            );
            app.messages.push(ChatMessage::notice(lines.join("\n")));
        }
        Some("add") => {
            let r = args.get(1).copied().unwrap_or("");
            match crate::commands::route_add(r) {
                Ok(lines) => {
                    for line in lines {
                        app.messages.push(ChatMessage::notice(line));
                    }
                }
                Err(e) => app
                    .messages
                    .push(ChatMessage::notice(format!("Erreur: {e}"))),
            }
        }
        Some("clear") => match crate::commands::route_clear() {
            Ok(lines) => {
                for line in lines {
                    app.messages.push(ChatMessage::notice(line));
                }
            }
            Err(e) => app
                .messages
                .push(ChatMessage::notice(format!("Erreur: {e}"))),
        },
        Some("auto") => {
            let (provider, n) = crate::commands::parse_auto_args(&args[1.min(args.len())..]);
            let ui = ui_tx.clone();
            tokio::spawn(async move {
                let msg = match crate::commands::route_auto(&provider, n).await {
                    Ok(lines) => lines.join("\n"),
                    Err(e) => format!("Erreur auto: {e}"),
                };
                let _ = ui.send(UiEvent::Info(msg));
            });
        }
        _ => app.messages.push(ChatMessage::notice(
            "usage: /route [list|add <provider>/<model>|auto [provider] [n]|clear]",
        )),
    }
}
/// `/quota` : usage observé + solde de la clé quand le provider le publie
/// (OpenRouter `/auth/key` ; Cline ne publie rien). Le fetch live est async.
fn cmd_quota(ui_tx: &UnboundedSender<UiEvent>, provider: Option<String>) {
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Même rapport que `zer0 quota` (y compris l'absence de solde publié).
        let msg = match crate::commands::quota_report(provider.as_deref()).await {
            Ok(lines) => lines.join("\n"),
            Err(e) => format!("Erreur quota : {e}"),
        };
        let _ = ui.send(UiEvent::Info(msg));
    });
}
/// Clic sur 👍 / 👎 : un upvote = une star GitHub (via l'API si un jeton est
/// présent, sinon la page du dépôt s'ouvre dans le navigateur).
fn vote_click(ui_tx: &UnboundedSender<UiEvent>, action: crate::vote::Action) {
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let msg = crate::vote::act(action).await;
        let _ = ui.send(UiEvent::Info(msg));
        // Le navigateur a pu rendre le mode « souris » à la console : on le
        // réarme, sinon plus aucun clic n'atteindrait le TUI (menu compris).
        crate::platform::restore_mouse_capture();
        // Rafraîchit le compteur et l'état du compte après le vote.
        let (stars, starred) = crate::vote::state().await;
        let _ = ui.send(UiEvent::VoteState { stars, starred });
    });
}

/// `/vote` : état des lieux (compteur, star du compte, URL).
fn cmd_vote(ui_tx: &UnboundedSender<UiEvent>) {
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        let mut s = crate::vote::status().await;
        s.push_str("\\n\\n👍 = star · 👎 = retrait de la star (clic ou /vote up|down)");
        let _ = ui.send(UiEvent::Info(s));
    });
}

/// `/vote login` : connexion GitHub par device flow (une seule fois).
///
/// Le jeton est rangé **chiffré** dans le coffre. Deux précautions :
/// - la passphrase du coffre doit être connue (`ZER0_VAULT_PASSPHRASE`) : on ne
///   peut pas lire le clavier depuis la TUI (mode raw) ;
/// - si l'écriture échoue, le jeton **n'est pas perdu** : on le propose dans le
///   presse-papier et on dit comment le stocker, plutôt que de demander à
///   l'utilisateur de recommencer la connexion.
fn cmd_vote_login(ui_tx: &UnboundedSender<UiEvent>) {
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Sans passphrase connue, on ne peut pas ecrire le coffre chiffre
        // (et on ne peut pas lire le clavier depuis la TUI : mode raw).
        let pass_env = std::env::var("ZER0_VAULT_PASSPHRASE").unwrap_or_default();
        if pass_env.is_empty() && !crate::vault::is_unlocked() {
            let _ = ui.send(UiEvent::Info(format!(
                "Pas de coffre disponible : la connexion GitHub ne peut pas etre stockee.\n\nLance `{cmd} vault setup` puis `{cmd} vote login` dans un terminal normal :\nle jeton sera range chiffre, et les votes deviendront automatiques.",
                cmd = crate::vote::self_cmd(),
            )));
            return;
        }

        let res = crate::vote::device_login(|code, url| {
            let _ = ui.send(UiEvent::Info(format!(
                "Connexion GitHub : ouvre {url} et saisis le code {code} - puis valide."
            )));
        })
        .await;

        match res {
            Ok(creds) => match crate::vault::put("github", &creds.access) {
                Ok(()) => {
                    // App à jetons expirables : on conserve aussi le refresh
                    // token (chiffré) → le vote reste automatique après 8 h.
                    // **Opt-in** : sans refresh token, rien ne change.
                    let mut msg = String::from(
                        "Jeton GitHub enregistre (chiffre dans le coffre) : le vote est desormais automatique (pouce haut = une star).",
                    );
                    if let Some(rt) = &creds.refresh {
                        if crate::vault::put("github_refresh", rt).is_ok() {
                            msg.push_str("\nRenouvellement automatique activé (jeton expirable).");
                        }
                    }
                    let _ = ui.send(UiEvent::Info(msg));
                }
                Err(e) => {
                    // Le jeton est bon mais non stocke : on ne le perd pas.
                    crate::clipboard::copy(&creds.access);
                    let _ = ui.send(UiEvent::Info(format!(
                        "Jeton obtenu mais non stocke dans le coffre : {e}\n\nIl est copie dans le presse-papier : colle-le dans\n\
{cfg}  →  [keys]  github = \"…\"\n\
(ou relance `{cmd} vote login` dans un terminal normal).",
                        cfg = crate::config::global_path().display(),
                        cmd = crate::vote::self_cmd(),
                    )));
                }
            },
            Err(e) => {
                let _ = ui.send(UiEvent::Info(format!("Connexion GitHub : {e}")));
            }
        }
    });
}

fn cmd_list_models(app: &App, ui_tx: &UnboundedSender<UiEvent>, free_only: bool) {
    let Some(provider) = providers::find(&app.provider_id) else {
        return;
    };
    let key = app.api_key.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        match models::list(&http_client::HTTP_CLIENT, &provider, key.as_deref()).await {
            Ok(mut list) => {
                if free_only {
                    list.retain(models::is_free);
                }
                let mut s = String::new();
                s.push_str(&format!(
                    "{} modèle(s){} chez {}\n",
                    list.len(),
                    if free_only { " :free" } else { "" },
                    provider.name
                ));
                for m in list.iter().take(80) {
                    // Usage observé cette session (429, appels ok) — rien d'observé ⇒ rien d'affiché.
                    let badge = crate::quota::badge(&format!("{}/{}", provider.id, m.id))
                        .unwrap_or_default();
                    s.push_str(&format!(
                        "  {}{}{}\n",
                        m.id,
                        badge,
                        m.context_length
                            .map(|c| format!("  (ctx {c})"))
                            .unwrap_or_default()
                    ));
                }
                if list.is_empty() {
                    s = format!(
                        "Aucun modèle pour {}. Clé API requise ? (/provider add {})",
                        provider.name, provider.id
                    );
                }
                let _ = ui.send(UiEvent::Info(s));
            }
            Err(e) => {
                let _ = ui.send(UiEvent::Info(format!(
                    "Erreur modèles {}: {e}",
                    provider.name
                )));
            }
        }
    });
}

fn cmd_select(problem: &str, ui_tx: &UnboundedSender<UiEvent>) {
    let problem = problem.to_string();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        // Même implémentation que `zer0 select …` (top 8, même avertissement).
        let msg = match crate::commands::select_models(&problem, 8).await {
            Ok(lines) => lines.join("\n"),
            Err(e) => format!("Erreur: {e}"),
        };
        let _ = ui.send(UiEvent::Info(msg));
    });
}
/// Ouvre le popup Chats en invalidant le cache de libellés.
fn open_chats(app: &mut App) {
    app.chats_label_cache.borrow_mut().key = None;
    app.chats_popup = Some((scan_chats(), 0));
}

/// Liste les fichiers de conversation (active + archives), plus récents d'abord.
fn scan_chats() -> Vec<std::path::PathBuf> {
    let dir = config::data_dir();
    // On lit les métadonnées **une seule fois** par fichier et on trie sur la
    // valeur déjà lue. Avant, le comparateur appelait `metadata()` deux fois
    // par comparaison : ~25 000 `stat` et > 1 s pour 1 000 sessions.
    let mut files: Vec<(std::path::PathBuf, Option<std::time::SystemTime>)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(Result::ok) {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("conversation") && name.ends_with(".jsonl") {
                files.push((entry.path(), meta.modified().ok()));
            }
        }
    }
    files.sort_by_key(|(_, mtime)| std::cmp::Reverse(*mtime));
    files.into_iter().map(|(p, _)| p).collect()
}

/// Touches du pop-up Chats. Retourne `true` s'il faut le fermer.
fn handle_chats_key(app: &mut App, code: KeyCode) -> bool {
    let len = app.chats_popup.as_ref().map(|(f, _)| f.len()).unwrap_or(0);
    match code {
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some((_, s)) = app.chats_popup.as_mut() {
                *s = s.saturating_sub(1);
            }
            false
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some((_, s)) = app.chats_popup.as_mut() {
                *s = (*s + 1).min(len.saturating_sub(1));
            }
            false
        }
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(6) => true,
        KeyCode::Enter => {
            let pick = app
                .chats_popup
                .as_ref()
                .and_then(|(f, s)| f.get(*s).cloned());
            if let Some(path) = pick {
                load_chat_session(app, &path);
            }
            true
        }
        _ => false,
    }
}

/// Charge une session depuis un fichier et la rend active (archive l'actuelle).
fn load_chat_session(app: &mut App, path: &std::path::Path) {
    let active = crate::convo::path();
    if path != active.as_path() {
        // Tester la vacuité par la taille : l'ancienne version parsait **tout**
        // l'historique actif (`convo::load(0)`) juste pour savoir s'il était vide.
        let non_empty = std::fs::metadata(&active)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if non_empty {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let archive = active.with_file_name(format!("conversation_{now}.jsonl"));
            let _ = std::fs::rename(&active, &archive);
        }
        let _ = std::fs::copy(path, &active);
    }
    // Réparation : une session archivée peut avoir été coupée au milieu d'un
    // échange d'outils ; la renvoyer telle quelle produit un 400 chez le provider.
    let loaded = crate::convo::repair(crate::convo::load_from_path(&active, 0));
    let conv: Vec<ChatMessage> = loaded
        .iter()
        .filter(|m| m.role != "notice")
        .cloned()
        .collect();
    app.conversation = conv;
    app.messages = loaded;
    app.display_mark = app.messages.len();
    reset_message_views(app);
    app.history_epoch = app.history_epoch.wrapping_add(1);
    app.scroll = 0;
    app.auto_scroll = true;
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    app.messages
        .push(ChatMessage::notice(format!("📝 session chargée : {name}")));
}

/// Gère une touche du menu `/fun` (list / reload / open) ouvert en side-mode.
/// Retourne `true` si la touche a été consommée.
fn fun_menu_key(app: &mut App, code: KeyCode) -> bool {
    let count = app.fun_registry.as_ref().map(|r| r.len()).unwrap_or(0);
    match code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.fun_menu = false;
            app.side_mode = None;
            app.focus_panel = false;
            true
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if count > 0 {
                app.fun_menu_sel = app.fun_menu_sel.saturating_sub(1).min(count - 1);
            }
            true
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if count > 0 {
                app.fun_menu_sel = (app.fun_menu_sel + 1).min(count - 1);
            }
            true
        }
        KeyCode::Char('r') => {
            if let Some(registry) = &mut app.fun_registry {
                match registry.load_all() {
                    Ok(()) => {
                        let n = registry.len();
                        app.messages.push(ChatMessage::notice(format!(
                            "✅ {} module(s) rechargé(s)",
                            n
                        )));
                    }
                    Err(e) => {
                        app.messages.push(ChatMessage::notice(format!(
                            "❌ Échec du rechargement: {}",
                            e
                        )));
                    }
                }
            }
            true
        }
        KeyCode::Enter => {
            let name = app
                .fun_registry
                .as_ref()
                .and_then(|r| r.list_meta().get(app.fun_menu_sel).map(|m| m.name.clone()));
            if let Some(name) = name {
                if let Some(registry) = app.fun_registry.as_mut() {
                    if let Err(e) = registry.reload_module(&name) {
                        app.messages.push(ChatMessage::notice(format!(
                            "❌ Échec du rechargement du module '{}': {e}",
                            name
                        )));
                        return true;
                    }
                }
                app.active_fun_module = Some(name);
                app.fun_menu = false;
            }
            true
        }
        _ => false,
    }
}

fn handle_input(ev: Event, app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    app.dirty = true;
    // ========== FILTRE RELEASE (Windows/ConPTY : chaque touche = Press + Release) ==========
    // Sans ce filtre, le sélecteur/palette traite le Release comme une 2e frappe
    // (le filtre Press du dispatch principal ne couvre pas ce chemin) → « 0 » devient « 00 ».
    if let Event::Key(k) = &ev {
        if k.kind == KeyEventKind::Release {
            return;
        }
    }
    // ========================================================================================

    // ========== DÉDUPLICATION GLOBALE (doublons de Press, ex. ConPTY) ==========
    if let Event::Key(k) = &ev {
        // On ne déduplique que les Press (Repeat = auto-repeat légitime)
        if k.kind == KeyEventKind::Press {
            let now = std::time::Instant::now();
            let code = k.code;
            let mods = k.modifiers;

            // Doublon = même touche, mêmes modifs, < 50 ms. **Windows
            // uniquement** : c'est ConPTY qui rejoue des `Press`. Ailleurs,
            // deux frappes légitimes de la même touche arrivent souvent en
            // moins de 50 ms (frappe rapide, `tmux send-keys`, script, presse-
            // papier) et étaient perdues — « deepseek » devenait « depsek »,
            // « allé » devenait « alé ».
            // En saisie de chat (aucun modal), les caractères ne sont jamais
            // dédupliqués : deux lettres identiques tapées vite sont légitimes
            // (« llama » → « lama », « deepseek » → « depsek »). La dédup reste
            // active pour les modaux (picker/wizard) et les touches spéciales.
            let char_in_chat = matches!(code, KeyCode::Char(_))
                && app.picker.is_none()
                && app.wizard.is_none()
                && app.provider_add.is_none();
            if cfg!(windows) && !char_in_chat {
                if let Some((last_code, last_mods, last_time)) = app.last_key_event {
                    if last_code == code
                        && last_mods == mods
                        && now.duration_since(last_time).as_millis() < 50
                    {
                        // Un doublon ConPTY ne change pas l'état de l'interface.
                        // Deux Échap successifs, eux, peuvent fermer deux vues
                        // différentes : il faut laisser passer le second.
                        let closes_view = code == KeyCode::Esc
                            && (app.picker.is_some()
                                || app.wizard.is_some()
                                || app.chats_popup.is_some()
                                || app.task_view.is_some()
                                || app.side_mode.is_some());
                        if !closes_view {
                            return; // Ignorer le doublon
                        }
                    }
                }
            }
            app.last_key_event = Some((code, mods, now));
        }
    }
    // ================================================================================

    // Assistant ouvert : il capte tout (clavier + collage), y compris le collage
    // des clés API (le presse-papier est indispensable pour une clé).
    if app.wizard.is_some() {
        match ev {
            Event::Key(k) => wizard::handle_key(k, app, ui_tx),
            Event::Paste(text)
                if app
                    .wizard
                    .as_ref()
                    .map(|w| w.step.needs_text())
                    .unwrap_or(false) =>
            {
                input_insert_str(app, &text);
            }
            _ => {}
        }
        return;
    }

    // Overlay `/provider add` : capte tout (clavier + collage de la clé).
    if app.provider_add.is_some() {
        match ev {
            Event::Key(k) => provider_add::handle_key(k, app, ui_tx),
            Event::Paste(text)
                if app
                    .provider_add
                    .as_ref()
                    .map(|o| o.step.needs_text())
                    .unwrap_or(false) =>
            {
                input_insert_str(app, &text);
            }
            _ => {}
        }
        return;
    }

    // Sélecteur ouvert : il capte tout le clavier.
    if let Event::Key(key) = ev {
        if app.picker.is_some() {
            handle_picker_key(key, app, ui_tx);
            return;
        }
    }
    // Collage (bracketed paste) : insérer tel quel, sans déclencher d'envoi.
    if let Event::Paste(s) = &ev {
        input_insert_str(app, s);
        return;
    }
    // Clics souris sur les boutons de vote.
    if let Event::Mouse(me) = ev {
        use crossterm::event::{MouseButton, MouseEventKind};
        let inside = |r: Option<Rect>| {
            r.map(|r| {
                me.column >= r.x
                    && me.column < r.x + r.width
                    && me.row >= r.y
                    && me.row < r.y + r.height
            })
            .unwrap_or(false)
        };
        // Bouton STOP d'urgence : clic gauche → interrompt l'agent.
        if matches!(me.kind, MouseEventKind::Down(MouseButton::Left)) && inside(app.btn_stop) {
            request_stop(app);
            return;
        }
        // Badge think : clic → bascule le mode réflexion (propagé au prochain tour).
        if matches!(me.kind, MouseEventKind::Down(MouseButton::Left)) && inside(app.btn_think) {
            app.thinking = !app.thinking;
            let state = if app.thinking { "ON" } else { "OFF" };
            app.messages
                .push(ChatMessage::notice(format!("🧠 think: {state}")));
            return;
        }
        match me.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // Les boutons de vote passent avant la sélection de texte :
                // un clic dessus ne doit pas « dessiner » une zone.
                if inside(app.btn_vote_up) {
                    vote_click(ui_tx, crate::vote::Action::Up);
                } else if inside(app.btn_vote_down) {
                    vote_click(ui_tx, crate::vote::Action::Down);
                } else if inside(Some(app.chat_rect)) {
                    // Sélection de texte : uniquement dans la zone chat.
                    // Un clic dans le side-panel ne doit pas démarrer de sélection.
                    app.sel_anchor = Some((me.column, me.row));
                    app.sel_head = Some((me.column, me.row));
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if app.sel_anchor.is_some() {
                    // Clampe la tête de sélection au chat : glisser vers le
                    // side-panel ne doit pas inclure son texte.
                    let r = app.chat_rect;
                    let x = me.column.clamp(r.x, r.x + r.width.saturating_sub(1));
                    let y = me.row.clamp(r.y, r.y + r.height.saturating_sub(1));
                    app.sel_head = Some((x, y));
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if app.sel_anchor.is_some() {
                    copy_selection(app);
                }
            }
            MouseEventKind::ScrollDown => {
                if app.sidebar_max > 0 && inside(Some(app.panel_rect)) {
                    app.sidebar_scroll = (app.sidebar_scroll + 3).min(app.sidebar_max);
                    return;
                }
                if app.side_mode == Some(crate::fun::Mode::File) && inside(Some(app.file_rect)) {
                    if let Some(fe) = &mut app.file {
                        fe.move_down();
                    }
                    return;
                }
                if app.side_mode == Some(crate::fun::Mode::Term) && inside(Some(app.term_rect)) {
                    if let Some(t) = &mut app.term {
                        t.scroll_down(3);
                    }
                    return;
                }
                if let Some(p) = app.picker.as_mut() {
                    p.move_sel(1);
                } else {
                    let (s, auto) = wheel_scroll(app.scroll, app.max_scroll, false);
                    app.scroll = s;
                    app.auto_scroll = auto;
                }
            }
            MouseEventKind::ScrollUp => {
                if app.sidebar_max > 0 && inside(Some(app.panel_rect)) {
                    app.sidebar_scroll = app.sidebar_scroll.saturating_sub(3);
                    return;
                }
                if app.side_mode == Some(crate::fun::Mode::File) && inside(Some(app.file_rect)) {
                    if let Some(fe) = &mut app.file {
                        fe.move_up();
                    }
                    return;
                }
                if app.side_mode == Some(crate::fun::Mode::Term) && inside(Some(app.term_rect)) {
                    if let Some(t) = &mut app.term {
                        t.scroll_up(3);
                    }
                    return;
                }
                if let Some(p) = app.picker.as_mut() {
                    p.move_sel(-1);
                } else {
                    let (s, auto) = wheel_scroll(app.scroll, app.max_scroll, true);
                    app.scroll = s;
                    app.auto_scroll = auto;
                }
            }
            // Clic droit sur une sortie d'outil : déplier/replier CE bloc.
            MouseEventKind::Down(MouseButton::Right) => {
                let r = app.chat_rect;
                if me.column >= r.x
                    && me.column < r.x + r.width
                    && me.row >= r.y
                    && me.row < r.y + r.height
                {
                    let line = app.chat_scroll.saturating_add(me.row.saturating_sub(r.y));
                    if let Some(idx) = block_at(&app.block_ranges, line) {
                        app.messages[idx].expanded = !app.messages[idx].expanded;
                    }
                }
            }
            _ => {}
        }
        return;
    }
    // Collage (bracketed paste) destiné au module fun actif : il doit le recevoir
    // AVANT le chat, sinon on ne peut pas coller une URL dans un module.
    if let Event::Paste(text) = &ev {
        if let Some(module_name) = app.active_fun_module.clone() {
            if let Some(registry) = &mut app.fun_registry {
                let mut ctx = zer0fun_api::Context {
                    term_width: app.chat_rect.width,
                    term_height: app.chat_rect.height,
                    ..Default::default()
                };
                let fun_event = zer0fun_api::Event::Paste(text.clone());
                let consumed = registry.on_event(&module_name, &fun_event, &mut ctx);
                if ctx.exit {
                    app.active_fun_module = None;
                    app.mode = crate::fun::Mode::Chat;
                }
                if consumed {
                    return;
                }
            }
        }
    }

    if let Event::Key(k) = ev {
        if k.kind != KeyEventKind::Press {
            return;
        }
        // Resizer de la zone modules : Ctrl+↑ agrandit, Ctrl+↓ réduit,
        // Ctrl+0 rend toute la place. Placé ici, avant tout bloc qui capte les
        // touches, pour qu'il marche avec un module ouvert, un menu, un overlay
        // ou le focus panel.
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            match k.code {
                KeyCode::Up => {
                    let cur = app.panel_h.unwrap_or(app.panel_avail);
                    app.panel_h = Some(cur.saturating_add(PANEL_H_STEP));
                    return;
                }
                KeyCode::Down => {
                    let cur = app.panel_h.unwrap_or(app.panel_avail);
                    app.panel_h = Some(cur.saturating_sub(PANEL_H_STEP).max(PANEL_H_MIN));
                    return;
                }
                KeyCode::Char('0') => {
                    app.panel_h = None;
                    return;
                }
                _ => {}
            }
        }
        // Modal de confirmation (brief §7.1 / §9) : seules y/n/d/Échap/Ctrl+C
        // passent, le scroll est bloqué, le reste est ignoré.
        if app.confirm_mode {
            match k.code {
                KeyCode::Char('y') => {
                    crate::confirm::respond(crate::confirm::Decision::Confirm);
                    app.confirm_mode = false;
                }
                KeyCode::Char('d') => {
                    crate::confirm::respond(crate::confirm::Decision::DryRun);
                    app.confirm_mode = false;
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    crate::confirm::respond(crate::confirm::Decision::Cancel);
                    app.confirm_mode = false;
                }
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    // Ctrl+C annule la confirmation, ne quitte pas.
                    crate::confirm::respond(crate::confirm::Decision::Cancel);
                    app.confirm_mode = false;
                }
                _ => {}
            }
            return;
        }
        // Focus sidebar (Tab) : navigation clavier dans les panneaux.
        if app.focus_sidebar {
            // Index 0 = Provider (zone fixe), puis zer0chan, puis radio.
            let max_sel = 1 + app.zc.on as usize + app.radio.now.is_some() as usize;
            // 0 = Provider, 1 = zer0chan (si actif), puis la carte module.
            match k.code {
                KeyCode::Tab | KeyCode::Esc => {
                    app.focus_sidebar = false;
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.sidebar_sel = app.sidebar_sel.saturating_sub(1);
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.sidebar_sel = (app.sidebar_sel + 1).min(max_sel);
                    return;
                }
                KeyCode::Enter => {
                    // Entrée sur le Provider (index 0) ouvre le menu déroulant.
                    if app.sidebar_sel == 0 {
                        cmd_pick_model(app, ui_tx, None);
                    }
                    return;
                }
                _ => {}
            }
        }
        // Ctrl+C quitte TOUJOURS (même menu/panneau/pop-up ouverts).
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            app.should_quit = true;
            return;
        }
        // Fun modes take over input.
        // Vérifier d'abord les modules dynamiques (même en mode Chat) :
        // un module actif (plein écran ou side-mode) reçoit l'input.
        if let Some(module_name) = app.active_fun_module.clone() {
            if !app.fun_menu {
                if let Some(registry) = &mut app.fun_registry {
                    // Convertir l'événement crossterm en événement zer0fun
                    let fun_event = convert_key_event(k);
                    let mut ctx = zer0fun_api::Context {
                        term_width: app.chat_rect.width,
                        term_height: app.chat_rect.height,
                        ..Default::default()
                    };

                    let consumed = registry.on_event(&module_name, &fun_event, &mut ctx);

                    if ctx.exit {
                        app.active_fun_module = None;
                        app.mode = crate::fun::Mode::Chat;
                        app.side_mode = None;
                        app.focus_panel = false;
                        // Décharger le module : son état (vue, ville, données)
                        // est remis à zéro au prochain montage.
                        if let Some(registry) = &mut app.fun_registry {
                            let _ = registry.unload_module(&module_name);
                        }
                    }

                    if consumed {
                        return;
                    }
                    // En side-mode, le module est « au clavier » : pas de repli
                    // dans le chat (c'est le module qui décide de la touche).
                    if app.side_mode == Some(crate::fun::Mode::Fun) {
                        return;
                    }
                }
            }
        }

        // Menu `/fun` ouvert dans le side-mode (mode Chat) : il gère l'input.
        if app.side_mode == Some(crate::fun::Mode::Fun) && app.fun_menu && fun_menu_key(app, k.code)
        {
            return;
        }

        if app.mode != crate::fun::Mode::Chat {
            match app.mode {
                crate::fun::Mode::Radio => match k.code {
                    KeyCode::Up | KeyCode::Char('k') => app.radio.prev(),
                    KeyCode::Down | KeyCode::Char('j') => app.radio.next(),
                    KeyCode::Enter => app.radio.play_selected(),
                    KeyCode::Char('n') => app.radio.next_play(),
                    KeyCode::Char('p') => app.radio.prev_play(),
                    KeyCode::Char('s') => app.radio.stop(),
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.radio.stop();
                        app.mode = crate::fun::Mode::Chat;
                    }
                    _ => {}
                },
                crate::fun::Mode::BinTime => {
                    if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
                crate::fun::Mode::Cg => {
                    if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
                crate::fun::Mode::Top => {
                    if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                        app.side_mode = None;
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
                crate::fun::Mode::File => {
                    if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                        app.side_mode = None;
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
                crate::fun::Mode::Term => {
                    if matches!(k.code, KeyCode::Esc) {
                        app.side_mode = None;
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
                crate::fun::Mode::Pong => match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => app.mode = crate::fun::Mode::Chat,
                    KeyCode::Char('r') => app.pong.restart(),
                    KeyCode::Up | KeyCode::Char('w') => app.pong.set_dir(-1),
                    KeyCode::Down | KeyCode::Char('s') => app.pong.set_dir(1),
                    _ => {}
                },
                crate::fun::Mode::Chat => {}
                crate::fun::Mode::Fun => {
                    // Menu `/fun` dans le panneau latéral.
                    if app.fun_menu {
                        if fun_menu_key(app, k.code) {
                            return;
                        }
                    } else if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                        app.side_mode = None;
                        app.active_fun_module = None;
                        app.mode = crate::fun::Mode::Chat;
                    }
                }
            }
            return;
        }
        // Pop-up « Chats » (F6) : capture les touches tant qu'il est ouvert.
        if app.chats_popup.is_some() {
            if handle_chats_key(app, k.code) {
                app.chats_popup = None;
            }
            return;
        }
        // Overlay `/zer0build` : capture les touches tant qu'il est ouvert.
        if app.zer0build_overlay {
            match k.code {
                KeyCode::Esc => {
                    app.zer0build_overlay = false;
                }
                KeyCode::Char('r') => {
                    if let Some(registry) = &mut app.fun_registry {
                        let _ = registry.load_all();
                    }
                }
                _ => {}
            }
            return;
        }
        // Side panel focus (right pane). On ne consomme QUE ses touches : toute
        // autre touche (F3–F10, etc.) relâche le focus et retombe dans la saisie.
        if app.side_mode.is_some() && app.focus_panel {
            let is_radio = app.side_mode == Some(crate::fun::Mode::Radio);
            let is_file = app.side_mode == Some(crate::fun::Mode::File);
            let is_term = app.side_mode == Some(crate::fun::Mode::Term);
            match k.code {
                // Le resizer (Ctrl+↑/↓/0) est traité plus haut, avant ce bloc.
                KeyCode::Tab => {
                    app.focus_panel = false;
                    return;
                }
                KeyCode::Esc => {
                    app.radio.stop();
                    if let Some(t) = &app.term {
                        t.stop();
                    }
                    app.side_mode = None;
                    app.focus_panel = false;
                    return;
                }
                // `q` ferme les panneaux sauf le shell, où c'est une lettre.
                KeyCode::Char('q') if !is_term => {
                    app.radio.stop();
                    app.side_mode = None;
                    app.focus_panel = false;
                    return;
                }
                KeyCode::Char(c) if is_term => {
                    if let Some(t) = &mut app.term {
                        t.push_char(c);
                    }
                    return;
                }
                KeyCode::Backspace if is_term => {
                    if let Some(t) = &mut app.term {
                        t.backspace();
                    }
                    return;
                }
                KeyCode::Enter if is_term => {
                    if let Some(t) = &mut app.term {
                        t.run();
                    }
                    return;
                }
                KeyCode::Up if is_term => {
                    if let Some(t) = &mut app.term {
                        t.history_prev();
                    }
                    return;
                }
                KeyCode::Down if is_term => {
                    if let Some(t) = &mut app.term {
                        t.history_next();
                    }
                    return;
                }
                KeyCode::PageUp if is_term => {
                    if let Some(t) = &mut app.term {
                        t.scroll_up(10);
                    }
                    return;
                }
                KeyCode::PageDown if is_term => {
                    if let Some(t) = &mut app.term {
                        t.scroll_down(10);
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.move_up();
                    }
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.move_down();
                    }
                    return;
                }
                KeyCode::Enter if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.enter();
                    }
                    return;
                }
                KeyCode::Left | KeyCode::Backspace if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.parent();
                    }
                    return;
                }
                KeyCode::Char('c') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.copy_path();
                    }
                    return;
                }
                KeyCode::Char('.') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.toggle_hidden();
                    }
                    return;
                }
                KeyCode::Char('r') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.refresh();
                    }
                    return;
                }
                KeyCode::PageDown if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.page(true);
                    }
                    return;
                }
                KeyCode::PageUp if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.page(false);
                    }
                    return;
                }
                KeyCode::Home if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.go_top();
                    }
                    return;
                }
                KeyCode::End if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.go_bottom();
                    }
                    return;
                }
                KeyCode::Char('g') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.go_top();
                    }
                    return;
                }
                KeyCode::Char('G') if is_file => {
                    if let Some(fe) = &mut app.file {
                        fe.go_bottom();
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') if is_radio => {
                    app.radio.prev();
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') if is_radio => {
                    app.radio.next();
                    return;
                }
                KeyCode::Enter if is_radio => {
                    app.radio.play_selected();
                    return;
                }
                KeyCode::Char('n') if is_radio => {
                    app.radio.next_play();
                    return;
                }
                KeyCode::Char('p') if is_radio => {
                    app.radio.prev_play();
                    return;
                }
                KeyCode::Char('s') if is_radio => {
                    app.radio.stop();
                    return;
                }
                // Touche non gérée : on quitte le focus et on continue plus bas.
                _ => app.focus_panel = false,
            }
        }
        // Tab moves focus to the side panel (when one is open).
        if app.side_mode.is_some() && k.code == KeyCode::Tab {
            app.focus_panel = true;
            return;
        }
        // Toute frappe efface la sélection souris.
        app.sel_anchor = None;
        app.sel_head = None;
        match k.code {
            // Copier le dernier message assistant (Ctrl+Shift+C)
            KeyCode::Char('c')
                if k.modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                copy_last_assistant(app);
            }
            // Coller depuis le presse-papier (Ctrl+V)
            KeyCode::Char('v')
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                // Un module fun actif reçoit le collage (il a son propre champ).
                if let Some(module_name) = app.active_fun_module.clone() {
                    if let Some(registry) = &mut app.fun_registry {
                        if let Some(text) = crate::clipboard::paste() {
                            if !text.trim().is_empty() {
                                let mut ctx = zer0fun_api::Context {
                                    term_width: app.chat_rect.width,
                                    term_height: app.chat_rect.height,
                                    ..Default::default()
                                };
                                let ev = zer0fun_api::Event::Paste(text);
                                let consumed = registry.on_event(&module_name, &ev, &mut ctx);
                                if ctx.exit {
                                    app.active_fun_module = None;
                                    app.mode = crate::fun::Mode::Chat;
                                }
                                if consumed {
                                    return;
                                }
                            }
                        }
                    }
                }
                match crate::clipboard::paste() {
                    Some(text) if !text.trim().is_empty() => {
                        input_insert_str(app, &text);
                    }
                    Some(_) => {
                        app.messages
                            .push(ChatMessage::notice("⚠ presse-papier vide"));
                    }
                    None => {
                        app.messages.push(ChatMessage::notice(
                            "⚠ presse-papier inaccessible (PowerShell requis sur Windows)",
                        ));
                    }
                }
            }
            // Coller depuis le presse-papier (Ctrl+Shift+V) - alias
            KeyCode::Char('v')
                if k.modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                match crate::clipboard::paste() {
                    Some(text) if !text.trim().is_empty() => {
                        input_insert_str(app, &text);
                    }
                    Some(_) => {
                        app.messages
                            .push(ChatMessage::notice("⚠ presse-papier vide"));
                    }
                    None => {
                        app.messages.push(ChatMessage::notice(
                            "⚠ presse-papier inaccessible (PowerShell requis sur Windows — essayez Ctrl+V du terminal)"
                        ));
                    }
                }
            }
            // Ctrl+C simple = quitter (comportement actuel)
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                app.should_quit = true
            }
            KeyCode::Esc => request_stop(app),
            KeyCode::Enter => send_message(app, ui_tx),
            KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
            KeyCode::Right => {
                app.cursor = (app.cursor + 1).min(app.input.chars().count());
            }
            KeyCode::Delete => input_delete(app),
            KeyCode::Backspace => input_backspace(app),
            KeyCode::Char('o') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                toggle_last_tool_block(app);
            }
            KeyCode::Char('a') if k.modifiers.contains(KeyModifiers::CONTROL) => app.cursor = 0,
            KeyCode::Char('e') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                app.cursor = app.input.chars().count();
            }
            KeyCode::Char(ch) => {
                // `/` en début de saisie ouvre la palette de commandes filtrante.
                if ch == '/' && app.picker.is_none() && app.input.trim().is_empty() {
                    open_command_palette(app);
                } else {
                    input_insert(app, ch);
                }
            }
            KeyCode::F(2) => {
                // Plus de menu permanent : F2 ouvre la palette de commandes.
                open_command_palette(app);
            }
            KeyCode::F(3) => {
                app.read_write = !app.read_write;
                app.refresh_runtime();
                let state = if app.read_write { "ON" } else { "OFF" };
                app.messages
                    .push(ChatMessage::notice(format!("Read&Write: {state}")));
            }
            KeyCode::F(4) => {
                app.code_exec = !app.code_exec;
                app.refresh_runtime();
                let state = if app.code_exec { "ON" } else { "OFF" };
                app.messages
                    .push(ChatMessage::notice(format!("Code-exec: {state}")));
                if app.code_exec {
                    app.messages.push(ChatMessage::notice(
                        "⚠️ shell activé : les commandes s'exécutent SANS validation — tu es \
                         responsable des erreurs (ex. `rm -rf` sur tes photos).",
                    ));
                }
            }
            KeyCode::F(5) => handle_command(app, "/help", ui_tx),
            KeyCode::F(8) => app.zc.toggle_on(),
            KeyCode::F(10) => toggle_mic(app, ui_tx),
            KeyCode::F(6) => open_chats(app),
            KeyCode::F(7) => nudge(app, ui_tx),
            KeyCode::Up => history_up(app),
            KeyCode::Down => history_down(app),
            KeyCode::Tab => {
                // Tab : bascule le focus input ↔ sidebar (si sidebar visible).
                if app.side_mode.is_none() && app.active_fun_module.is_none() {
                    app.focus_sidebar = !app.focus_sidebar;
                    app.sidebar_sel = 0;
                }
            }
            KeyCode::F(11) => {
                // F11 : bascule le mode réflexion (propagé au prochain tour).
                app.thinking = !app.thinking;
                let state = if app.thinking { "ON" } else { "OFF" };
                app.messages
                    .push(ChatMessage::notice(format!("🧠 think: {state}")));
            }
            KeyCode::PageUp => {
                app.auto_scroll = false;
                app.scroll = app.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                app.scroll = (app.scroll + 10).min(app.max_scroll);
                if app.scroll >= app.max_scroll {
                    app.auto_scroll = true;
                }
            }
            KeyCode::Home => {
                app.auto_scroll = false;
                app.scroll = 0;
            }
            KeyCode::End => {
                app.auto_scroll = true;
            }
            _ => {}
        }
    }
}

fn handle_ui(ev: UiEvent, app: &mut App) {
    match ev {
        UiEvent::CgQuotes(qs) => {
            if let Some(c) = &mut app.cg {
                c.apply(qs);
            }
        }
        UiEvent::CgError(e) => {
            if let Some(c) = &mut app.cg {
                c.fail(e);
            }
        }
        UiEvent::Token(t) => {
            if app.zc.on {
                app.zc.state = crate::zerochan::State::Speaking;
            }
            // Defensive cap; the client already bounds the stream.
            if app.streaming_text.len() < STREAM_CAP {
                app.streaming_text.push_str(&t);
                app.streaming_chars += t.chars().count();
            } else if !app.stream_truncated {
                // Ne jamais jeter du texte en silence : la perte doit se voir.
                app.stream_truncated = true;
                app.streaming_text
                    .push_str("\n[stream tronque : plafond de 1,2 M caracteres atteint]");
            }
            if let Some((prompt_price, completion_price)) = app.model_pricing {
                let output_tokens = (app.streaming_chars / 4) as f64;
                app.live_turn_cost =
                    app.turn_input_tokens as f64 * prompt_price + output_tokens * completion_price;
            }
        }
        UiEvent::Reasoning(t) => {
            if app.reasoning_text.len() < 400_000 {
                app.reasoning_text.push_str(&t);
            }
        }
        UiEvent::WizardModels(list) => {
            wizard::on_models(app, list);
        }
        UiEvent::FreeModels(list) => {
            let items: Vec<picker::Item> = list
                .into_iter()
                .map(|m| picker::Item {
                    id: m.id.clone(),
                    label: m.id,
                    note: m
                        .context_length
                        .map(|c| format!("ctx {c}"))
                        .unwrap_or_default(),
                    swatches: Vec::new(),
                })
                .collect();
            if items.is_empty() {
                app.messages
                    .push(ChatMessage::notice("Aucun modèle :free pour ce provider."));
            } else {
                let target = app.pending_picker_target.take();
                let mut p = picker::Picker::new("Modèles :free", items, picker::Kind::Model);
                p.target = target;
                app.picker = Some(p);
            }
        }
        UiEvent::ModelList(list) => {
            // Retient qui accepte les images (garde-fou de /img)…
            app.vision_models = list
                .iter()
                .filter(|m| {
                    m.architecture
                        .as_ref()
                        .and_then(|a| a.input_modalities.as_ref())
                        .map(|v| v.iter().any(|x| x.contains("image")))
                        .unwrap_or(false)
                })
                .map(|m| m.id.clone())
                .collect();
            // … puis ouvre le sélecteur.
            let items: Vec<picker::Item> = list
                .into_iter()
                .map(|m| {
                    let vis = app.vision_models.iter().any(|v| v == &m.id);
                    let mut note = String::new();
                    if vis {
                        note.push_str("🖼 images");
                    }
                    if let Some(c) = m.context_length {
                        if !note.is_empty() {
                            note.push_str(" · ");
                        }
                        note.push_str(&format!("ctx {c}"));
                    }
                    picker::Item {
                        label: m.id.clone(),
                        note,
                        id: m.id,
                        swatches: Vec::new(),
                    }
                })
                .collect();
            app.picker = Some(picker::Picker::new("Modèles", items, picker::Kind::Model));
        }
        UiEvent::Active(label) => app.active_endpoint = label,
        UiEvent::ToolCall { name, args } => {
            persist_tool_proposed(app, &name, &args);
            let idx = app.messages.len();
            app.messages.push(ChatMessage::notice(cards::card_notice(
                &name,
                &args,
                risk::ToolCallStatus::Running,
            )));
            // Carte colorée associée à ce message (rendu dans draw_chat).
            let risk_level = risk::RiskLevel::classify(&name, &args);
            let verb = match risk_level {
                risk::RiskLevel::ReadOnly => "Lire",
                risk::RiskLevel::Write => "Modifier",
                risk::RiskLevel::Delete => "Supprimer",
                risk::RiskLevel::Network => "Réseau",
                risk::RiskLevel::Shell => "Shell",
            };
            let mut card = cards::ToolCard::new(
                format!("m{idx}"),
                verb,
                summarize_tool_call(&name, &args),
                risk_level,
            );
            card.status = risk::ToolCallStatus::Running;
            app.card_by_msg.insert(idx, card);
        }
        UiEvent::ConfirmRequest { .. } => {
            // Le pending est déjà stocké dans `confirm::PENDING` par le moteur.
            // On bascule l'UI en mode confirmation : le modal est dessiné par
            // `draw`, et les touches y/n/d/Échap sont routées dans `handle_input`.
            app.confirm_mode = true;
            app.focus_panel = false;
        }
        UiEvent::ModelPricing { prompt, completion } => {
            app.model_pricing = Some((prompt, completion));
            if app.streaming {
                let output_tokens = (app.streaming_chars / 4) as f64;
                app.live_turn_cost =
                    app.turn_input_tokens as f64 * prompt + output_tokens * completion;
            }
        }
        UiEvent::Usage {
            input,
            output,
            cached,
            cost,
        } => {
            let model = if app.active_endpoint.is_empty() {
                app.model.clone()
            } else {
                app.active_endpoint.clone()
            };
            crate::session::log_usage(&model, input, output, cost);
            app.usage_logged_turn = true;
            app.session_cost += cost;
            // Persiste le total : sans cela, `--continue` repartait de zero et
            // le montant "session" ne cumulait plus d'une session a l'autre.
            persist_session_cost(app, cost);
            app.live_turn_cost = 0.0;
            app.messages.push(ChatMessage::notice(format!(
                "🪙 usage · in {input} · out {output} · cache {cached} · ${cost:.4} (session ${:.4})",
                app.session_cost
            )));
        }
        UiEvent::ToolResult(r) => {
            let first = r.lines().next().unwrap_or("").to_string();
            // Passe la dernière carte « ◐ en cours » à « ● terminé ».
            if let Some(idx) = app.messages.iter().rposition(|m| {
                m.role == "notice"
                    && m.content
                        .as_deref()
                        .map(|c| c.contains("◐ en cours"))
                        .unwrap_or(false)
            }) {
                if let Some(c) = app.messages[idx].content.as_mut() {
                    *c = c.replace("◐ en cours", "● terminé");
                }
                invalidate_fingerprint(app, idx);
            }
            app.messages
                .push(ChatMessage::notice(format!("● → {first}")));
            persist_tool_finished(app, &first);
            // Passe la carte colorée la plus récente à « terminé » et invalide le cache.
            let running_key = app
                .card_by_msg
                .iter()
                .filter(|(_, c)| matches!(c.status, risk::ToolCallStatus::Running))
                .map(|(k, _)| *k)
                .max();
            if let Some(k) = running_key {
                if let Some(c) = app.card_by_msg.get_mut(&k) {
                    c.status = risk::ToolCallStatus::Done { ms: 0 };
                }
                app.chat_cache.clear();
                app.card_cache.clear();
                app.chat_cache_len = usize::MAX;
            }
        }
        UiEvent::TurnComplete(full) => {
            crate::sound::event(crate::sound::Event::Done);
            // Persiste la réponse assistant. Le tampon d'affichage est le seul
            // tampon du tour : on le transfère au lieu d'en maintenir un second.
            let mut assistant_text = std::mem::take(&mut app.streaming_text);
            // Le tampon d'affichage peut etre vide (plafond atteint, tour
            // interrompu, ou `Error` juste avant). On retombe sur le dernier
            // message assistant de `full`, source de verite du tour.
            if assistant_text.trim().is_empty() {
                if let Some(last) = full.iter().rev().find(|m| m.role == "assistant") {
                    if let Some(c) = last.content.as_deref() {
                        assistant_text = c.to_string();
                    }
                }
            }
            if assistant_text.trim().is_empty() {
                // Toujours vide : le dire, plutot que de perdre le tour en silence.
                app.messages.push(ChatMessage::notice(
                    "⚠ reponse du modele vide (aucun contenu recu) — tour non persiste",
                ));
            }
            persist_message(app, "assistant", &assistant_text);
            let base = app.conversation.len();
            let compacted_during_turn = app.history_epoch != app.turn_epoch;
            if !compacted_during_turn {
                // Les cartes d'outils sont indexées par position dans
                // `app.messages`. Le `truncate` supprime ce qui a été poussé
                // pendant le tour. On sépare les cartes à conserver (avant la
                // nouvelle base) de celles du tour, réinsérées après.
                let new_base = app.display_mark;
                let mut kept_cards: Vec<(usize, cards::ToolCard)> = Vec::new();
                let mut remapped: std::collections::HashMap<usize, cards::ToolCard> =
                    std::collections::HashMap::new();
                for (k, card) in app.card_by_msg.drain() {
                    if k >= new_base {
                        kept_cards.push((k, card));
                    } else {
                        remapped.insert(k, card);
                    }
                }
                kept_cards.sort_by_key(|(k, _)| *k);
                app.messages.truncate(new_base);
                for (_, card) in kept_cards {
                    let idx = app.messages.len();
                    app.messages
                        .push(ChatMessage::notice(cards::card_notice_text(&card)));
                    remapped.insert(idx, card);
                }
                app.card_by_msg = remapped;
            } else {
                // Compaction pendant le tour : les positions changent. On vide
                // les cartes pour éviter des clés périmées.
                app.card_by_msg.clear();
            }
            for m in full.iter().skip(base) {
                app.messages.push(m.clone());
                let _ = crate::convo::append(m);
            }
            app.conversation = full;
            app.turn_epoch = app.history_epoch;
            // Les messages affichés viennent d'être remplacés : les empreintes
            // indexées par position ne sont plus fiables.
            app.fingerprints.clear();
            // Log d'usage : réel si le provider l'a fourni (UiEvent::Usage),
            // sinon estimation (fallback) — une seule fois par tour.
            if !app.usage_logged_turn {
                let model = if app.active_endpoint.is_empty() {
                    app.model.clone()
                } else {
                    app.active_endpoint.clone()
                };
                let input_tokens = app.turn_input_tokens;
                let output_tokens = (assistant_text.chars().count() / 4) as u64;
                let cost = app
                    .model_pricing
                    .map(|(prompt, completion)| {
                        input_tokens as f64 * prompt + output_tokens as f64 * completion
                    })
                    .unwrap_or(0.0);
                app.session_cost += cost;
                persist_session_cost(app, cost);
                crate::session::log_usage(&model, input_tokens, output_tokens, cost);
            }
            app.usage_logged_turn = false;
            app.live_turn_cost = 0.0;
            app.turn_input_tokens = 0;
            if crate::cancel::is_cancelled() {
                app.messages.push(ChatMessage::notice(
                    "⏹ agent interrompu. Les actions déjà effectuées ne sont pas annulées.",
                ));
            }
            app.streaming = false;
            app.streaming_text.clear();
            app.streaming_chars = 0;
            app.stream_truncated = false;
            app.reasoning_text.clear();
            // Le tour est fini : on recolle en bas pour que la réponse finale
            // (souvent poussée hors écran par les cartes d'outils) soit visible.
            app.auto_scroll = true;
            if app.zc.on {
                app.zc.state = crate::zerochan::State::Idle;
            }
        }
        UiEvent::Compacted(msgs) => {
            let n = msgs.len();
            // La version compactée doit survivre au redémarrage : sinon elle
            // n'existait qu'en mémoire et `--resume` rechargeait tout l'historique.
            if let Err(e) = crate::convo::rewrite(&msgs) {
                app.messages.push(ChatMessage::notice(format!(
                    "⚠ compaction non persistée : {e}"
                )));
            }
            app.conversation = msgs.clone();
            app.messages = msgs;
            app.messages.insert(
                0,
                ChatMessage::notice(format!("📝 historique compacté → {n} message(s)")),
            );
            reset_message_views(app);
            app.history_epoch = app.history_epoch.wrapping_add(1);
            app.display_mark = app.messages.len();
            app.auto_scroll = true;
        }
        UiEvent::Error(e) => {
            crate::sound::event(crate::sound::Event::Error);
            app.messages.truncate(app.display_mark);
            app.messages
                .push(ChatMessage::notice(format!("⚠ erreur: {e}")));
            app.streaming = false;
            app.streaming_text.clear();
            app.streaming_chars = 0;
            app.stream_truncated = false;
            app.reasoning_text.clear();
        }
        UiEvent::Info(t) => app.messages.push(ChatMessage::notice(t)),
        UiEvent::VoteState { stars, starred } => {
            app.vote_stars = stars;
            app.vote_starred = starred;
        }
        UiEvent::Voice(_) => {}
        UiEvent::TaskDue(t) => app
            .messages
            .push(ChatMessage::notice(format!("⏰ échéance : {t}"))),
        UiEvent::ContextWindow(c) => {
            if !app.ctx_manual {
                app.context_window = c;
            }
        }
        UiEvent::DebateEnd { cancelled } => {
            // B5 : sans ça, `app.streaming` restait faux pendant tout le débat
            // (`/stop` répondait « Rien à interrompre. ») et le restait après.
            app.streaming = false;
            app.streaming_text.clear();
            app.streaming_chars = 0;
            app.stream_truncated = false;
            if cancelled {
                crate::sound::event(crate::sound::Event::Error);
            }
        }
        UiEvent::TelegramShutdown => {
            if let Some(h) = app.tg.take() {
                h.stop();
            }
            app.messages.push(ChatMessage::notice(
                "🤖 Telegram: OFF (demandé depuis le bot)",
            ));
        }
    }
}

// ---------------------------------------------------------------- rendering

/// Cellules d'où part l'onde néon : juste au-dessus et juste au-dessous du
/// bord gauche du panneau latéral. (Avant : la « poignée » d'un menu disparu ;
/// `Rect::default()` faisait donc partir l'onde du coin haut-gauche.)
#[allow(dead_code)]
fn wave_sources(panel: Rect) -> [(u16, u16); 2] {
    if panel.width == 0 || panel.height == 0 {
        return [(0, 0), (0, 0)];
    }
    [
        (panel.x, panel.y.saturating_sub(1)),
        (panel.x, panel.y + panel.height),
    ]
}

/// Construit les infos du panneau contexte depuis l'état de l'app.
/// Persiste un tool call proposé + démarré (brief PERSISTANCE.md §10.2).
fn persist_tool_proposed(app: &mut App, name: &str, args: &str) {
    let id = {
        let meta = app.session_meta.as_mut();
        match meta {
            Some(m) => {
                let id = format!("tc{}", m.tool_call_count);
                m.tool_call_count += 1;
                id
            }
            None => return,
        }
    };
    app.session_last_tool_id = id.clone();
    let risk = risk::RiskLevel::classify(name, args);
    let ts = crate::session::now_rfc3339();
    if let Some(w) = app.session_writer.as_mut() {
        let _ = w.append(&crate::session::SessionEvent::ToolCallProposed {
            ts: ts.clone(),
            id: id.clone(),
            verb: name.to_string(),
            target: cards::card_notice(name, args, risk::ToolCallStatus::Pending),
            risk: format!("{risk:?}"),
            args_preview: vec![args.to_string()],
            scope: None,
            cwd: None,
        });
        let _ = w.append(&crate::session::SessionEvent::ToolCallStarted { ts, id });
    }
    if let Some(m) = app.session_meta.as_mut() {
        m.updated_at = crate::session::now_rfc3339();
    }
    if let Some(meta) = app.session_meta.clone() {
        crate::session::save_meta(&meta);
    }
}

/// Persiste la fin d'un tool call.
fn persist_tool_finished(app: &mut App, first_line: &str) {
    if app.session_last_tool_id.is_empty() {
        return;
    }
    let ts = crate::session::now_rfc3339();
    if let Some(w) = app.session_writer.as_mut() {
        let _ = w.append(&crate::session::SessionEvent::ToolCallFinished {
            ts,
            id: app.session_last_tool_id.clone(),
            outcome: crate::session::ToolOutcome::Done,
            duration_ms: 0,
            stdout_tail: Some(crate::session::redact(first_line)),
            stderr_tail: None,
        });
    }
    app.session_last_tool_id.clear();
    if let Some(m) = app.session_meta.as_mut() {
        m.updated_at = crate::session::now_rfc3339();
    }
    if let Some(meta) = app.session_meta.clone() {
        crate::session::save_meta(&meta);
    }
}

/// Persiste un message (user/assistant) et met à jour le compteur.
/// Ecrit le cout cumule dans `meta.json` (best-effort).
///
/// Sans cet appel, `session_cost` vit uniquement en memoire : a la reprise
/// (`--continue`) le total repartait de zero et le montant de session ne
/// cumulait plus.
fn persist_session_cost(app: &mut App, delta: f64) {
    if delta <= 0.0 {
        return;
    }
    if let Some(m) = app.session_meta.as_mut() {
        m.cost_usd += delta;
        m.updated_at = crate::session::now_rfc3339();
        let meta = m.clone();
        crate::session::save_meta(&meta);
    }
}

fn persist_message(app: &mut App, role: &str, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let ts = crate::session::now_rfc3339();
    if let Some(w) = app.session_writer.as_mut() {
        let _ = w.append(&crate::session::SessionEvent::Message {
            ts,
            role: role.to_string(),
            content: crate::session::redact(content),
        });
    }
    if let Some(m) = app.session_meta.as_mut() {
        m.message_count += 1;
        m.updated_at = crate::session::now_rfc3339();
    }
    if let Some(meta) = app.session_meta.clone() {
        crate::session::save_meta(&meta);
    }
}

/// Hauteur du panneau Contexte (2 bordures + 8 lignes de contenu).
const CTX_H: u16 = 10;

/// Hauteur minimale de la zone modules (resizer).
const PANEL_H_MIN: u16 = 6;

/// Pas du resizer, en lignes.
const PANEL_H_STEP: u16 = 2;

fn build_context_info(app: &App) -> context_panel::ContextInfo {
    use context_panel::{ContextInfo, Policy};
    let workspace = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "~".into());
    ContextInfo {
        session_id: String::new(),
        workspace,
        branch: String::new(),
        model: app.active_endpoint.clone(),
        safe_mode: !app.code_exec,
        read: Policy::Allow,
        write: if app.code_exec {
            Policy::Ask
        } else {
            Policy::Deny
        },
        shell: if app.code_exec {
            Policy::Ask
        } else {
            Policy::Deny
        },
        // Le réseau n'est pas refusé : `caps.http.get` passe et `caps.http.post`
        // demande confirmation. `Ask` reflète cette politique réelle.
        network: if app.code_exec {
            Policy::Ask
        } else {
            Policy::Deny
        },
        touched_files: Vec::new(),
        snapshot_available: true,
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    // Le fond est posé avant tous les widgets : les thèmes noirs restent noirs
    // même si le terminal utilise un fond clair par défaut.
    f.render_widget(
        Block::default().style(Style::default().bg(theme::background())),
        area,
    );

    // Assistant de première connexion : plein écran, avant tout le reste.
    if app.wizard.is_some() {
        wizard::draw(f, area, app);
        return;
    }

    // Overlay `/provider add` : plein écran lui aussi.
    if app.provider_add.is_some() {
        provider_add::draw(f, area, app);
        return;
    }

    // Overlay `/zer0build` : plein écran.
    if app.zer0build_overlay {
        draw_zer0build_overlay(f, area, app);
        return;
    }

    // Layout global unifié : chat à gauche (tout l'espace restant) + sidebar
    // à droite (largeur fixe). La sidebar = Contexte (haut) + module/cards (bas).
    // Aucun module ne reçoit jamais la Rect plein écran.
    if area.width >= 50 {
        // Largeur sidebar dynamique : 38 col si large, 30 si < 90, 25 si < 70.
        // On garde toujours au moins ~20 col pour le chat.
        let sidebar_w = if area.width < 70 {
            25u16
        } else if area.width < 90 {
            30u16
        } else {
            38u16
        };
        let sidebar_w = sidebar_w.min(area.width.saturating_sub(20).max(20));
        let main = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Length(sidebar_w)])
            .split(area);
        // La zone zer0chan n'existe que si zer0chan est actif (F8). Sinon elle
        // vaut 0 : le module récupère la place.
        let zc_h = if app.zc.on { sidebar::ZC_H } else { 0 };
        let side = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(CTX_H),
                Constraint::Length(sidebar::PROVIDER_H),
                Constraint::Length(zc_h),
                Constraint::Min(0),
            ])
            .split(main[1]);

        // 1) Chat toujours à gauche.
        draw_agent(f, main[0], app);

        // 2) Contexte toujours en haut de la sidebar.
        let ctx = build_context_info(app);
        context_panel::draw(f, side[0], &ctx);

        // 2b) Provider toujours visible, même quand un module occupe le bas.
        let provider = if app.active_endpoint.is_empty() {
            format!("{} · {}", app.provider_name, app.model)
        } else {
            app.active_endpoint.clone()
        };
        let total_cost = app.session_cost + app.live_turn_cost;
        let cost_label = if app.model_pricing.is_some() || app.session_cost > 0.0 {
            format!("~${total_cost:.4}")
        } else {
            "~$--".to_string()
        };
        let live_tokens = estimate_tokens(app) + app.streaming_chars / 4;
        let side_info = sidebar::SidebarInfo {
            provider,
            provider_usage: format!("{live_tokens} tok · {cost_label} session"),
            zc_on: app.zc.on,
            zc_state: app.zc.state.label().to_string(),
            radio: app.radio.now.clone(),
        };
        let focus = if app.focus_sidebar {
            Some(app.sidebar_sel)
        } else {
            None
        };
        f.render_widget(
            Paragraph::new(sidebar::provider_card(
                &side_info,
                side[1].width,
                focus == Some(0),
            )),
            side[1],
        );
        if zc_h > 0 {
            f.render_widget(
                Paragraph::new(sidebar::zc_card(
                    &side_info,
                    side[2].width,
                    focus == Some(1),
                )),
                side[2],
            );
        }
        app.panel_avail = side[3].height;

        // 3) Zone modules : module actif (via app.side_mode), sinon Pong
        // (app.mode), sinon les cartes zer0chan/radio.
        // Resizer manuel : `panel_h` borne la hauteur. Le reste est laissé vide
        // en dessous, pour que le Provider et le Contexte ne bougent jamais.
        let mut panel_area = side[3];
        if let Some(h) = app.panel_h {
            panel_area.height = h.clamp(PANEL_H_MIN, side[3].height);
        }
        use crate::fun::Mode;
        match app.side_mode {
            Some(
                m @ (Mode::Radio
                | Mode::BinTime
                | Mode::Top
                | Mode::File
                | Mode::Cg
                | Mode::Term
                | Mode::Fun),
            ) => draw_panel(f, panel_area, app, m),
            _ => {
                if app.mode == Mode::Pong {
                    app.pong.draw(f, panel_area);
                } else {
                    app.sidebar_max =
                        sidebar::draw_bottom(f, panel_area, &side_info, app.sidebar_scroll, focus);
                }
            }
        }
        app.panel_rect = main[1];
    } else {
        // Terminal étroit : repli (chat + module plein écran).
        draw_agent(f, area, app);
        app.panel_rect = Rect::default();
    }
    draw_chats_popup(f, area, app);
    finalize_buffer(f, app);

    // Animation « baleine deepseek » : par-dessus le chat, sous les overlays
    // interactifs (picker), et **hors** de la capture de sélection (`screen`).
    if let Some(w) = &app.whale {
        whale::draw(f, area, w);
    }

    // Sélecteur (/model, /provider) par-dessus tout le reste.
    if let Some(p) = &app.picker {
        picker::draw(f, area, p);
    }

    // Modal de confirmation d'action destructive, par-dessus tout (brief §9).
    if app.confirm_mode {
        draw_confirm_modal(f, area, app);
    }
}

/// Dessine le modal de confirmation (brief §9).
fn draw_confirm_modal(f: &mut Frame, area: Rect, _app: &App) {
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

    let Some(p) = crate::confirm::view() else {
        return;
    };
    let accent = p.risk.accent();

    let rect = confirm_modal_rect(area);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    f.render_widget(ratatui::widgets::Clear, rect);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(ratatui::symbols::border::ROUNDED)
        .border_style(Style::default().fg(accent))
        .style(Style::default().bg(risk::palette::PANEL));
    f.render_widget(block, rect);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!(
            " ⛨ Confirmation requise — action destructive [{}] ",
            p.risk.label()
        ),
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("Commande : ", Style::default().fg(risk::palette::MUTED)),
        Span::styled(
            format!("{} {}", p.tool, p.args),
            Style::default().fg(risk::palette::TEXT),
        ),
    ]));
    if let Some(scope) = &p.scope {
        lines.push(Line::from(Span::styled(
            format!("Portée : {scope}"),
            Style::default().fg(risk::palette::MUTED),
        )));
    }
    if let Some(cwd) = &p.cwd {
        lines.push(Line::from(Span::styled(
            format!("cwd : {cwd}"),
            Style::default().fg(risk::palette::MUTED),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Action irréversible. Rien ne s'exécute sans votre accord.",
        Style::default().fg(risk::palette::RED),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            " Dry-run (d) ",
            Style::default()
                .fg(Color::Rgb(255, 255, 255))
                .bg(Color::Rgb(31, 111, 235)),
        ),
        Span::raw("  "),
        Span::styled(" Annuler (n) ", Style::default().fg(risk::palette::TEXT)),
        Span::raw("  "),
        Span::styled(
            " Confirmer (y) ",
            Style::default()
                .fg(Color::Rgb(255, 255, 255))
                .bg(Color::Rgb(35, 134, 54)),
        ),
        Span::raw("  Échap = annuler"),
    ]));

    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Rectangle du modal, toujours strictement contenu dans `area`.
fn confirm_modal_rect(area: Rect) -> Rect {
    if area.width < 2 || area.height < 2 {
        return Rect {
            x: area.x,
            y: area.y,
            width: 0,
            height: 0,
        };
    }
    let desired_w = area.width.saturating_sub(area.width / 4);
    let max_w = area.width.saturating_sub(2).max(1);
    let w = desired_w.clamp(1, max_w);
    let max_h = area.height.saturating_sub(2).max(1);
    let h = 14u16.min(max_h).max(1);
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}

/// Dessine l'overlay `/zer0build`.
fn draw_zer0build_overlay(f: &mut Frame, area: Rect, app: &App) {
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

    // Effacer l'écran
    f.render_widget(ratatui::widgets::Clear, area);

    // Titre
    let title = " zer0build — Gestion des modules fun ";
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::accent()));

    let inner = block.inner(area);
    f.render_widget(block, area);

    // Contenu
    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            "📦 PROCÉDURE COMPLÈTE",
            Style::default()
                .fg(theme::accent())
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  1. Créer un module :"),
        Line::from(Span::styled(
            "     zer0build new <nom> --template <basic|game|visual|tool|network>",
            Style::default().fg(ratatui::style::Color::Gray),
        )),
        Line::from(""),
        Line::from("  2. Compiler :"),
        Line::from(Span::styled(
            "     cd <nom> && zer0build build --release",
            Style::default().fg(ratatui::style::Color::Gray),
        )),
        Line::from(""),
        Line::from("  3. Installer :"),
        Line::from(Span::styled(
            "     zer0build install [--force]",
            Style::default().fg(ratatui::style::Color::Gray),
        )),
        Line::from(""),
        Line::from("  4. Utiliser dans zer0gh0st :"),
        Line::from(Span::styled(
            "     /<nom>",
            Style::default().fg(ratatui::style::Color::Gray),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "🔧 COMMANDES ZER0BUILD",
            Style::default()
                .fg(theme::accent())
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  new <nom> [--template T] [--description D] [--author A]"),
        Line::from("    Crée un nouveau projet de module"),
        Line::from(""),
        Line::from("  build [--target T] [--all] [--release]"),
        Line::from("    Compile le module (natif ou cross-compile)"),
        Line::from(""),
        Line::from("  install [--force] [--target-dir D]"),
        Line::from("    Installe le module dans zer0gh0st"),
        Line::from(""),
        Line::from("  list [--target-dir D]"),
        Line::from("    Liste les modules installés"),
        Line::from(""),
        Line::from("  remove <nom> [--target-dir D]"),
        Line::from("    Supprime un module installé"),
        Line::from(""),
        Line::from("  ai <prompt> [--name N] [--model M] [--api-key K]"),
        Line::from("    Génère un module via IA (OpenRouter)"),
        Line::from(""),
        Line::from("  sign <path> [--key K]"),
        Line::from("    Signe un module compilé"),
        Line::from(""),
        Line::from("  verify <path> [--pubkey P]"),
        Line::from("    Vérifie la signature d'un module"),
        Line::from(""),
        Line::from(Span::styled(
            "📂 MODULES INSTALLÉS",
            Style::default()
                .fg(theme::accent())
                .add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::from(""),
    ];

    if let Some(registry) = &app.fun_registry {
        let modules = registry.list_meta();
        if modules.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (aucun module installé)",
                Style::default().fg(ratatui::style::Color::Gray),
            )));
        } else {
            for meta in modules {
                lines.push(Line::from(format!(
                    "  {} v{} — {}",
                    meta.name, meta.version, meta.description
                )));
                lines.push(Line::from(Span::styled(
                    format!(
                        "    catégorie: {:?} | permissions: {:?}",
                        meta.category, meta.permissions
                    ),
                    ratatui::style::Color::Gray,
                )));
                lines.push(Line::from(""));
            }
        }
        lines.push(Line::from(format!(
            "  Répertoire: {}",
            registry.modules_dir.display()
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "  (registry non initialisé)",
            Style::default().fg(ratatui::style::Color::Gray),
        )));
    }

    lines.push(Line::from(""));

    // Section 4: Commandes zer0gh0st
    lines.push(Line::from(Span::styled(
        "🎮 COMMANDES ZER0GH0ST",
        Style::default()
            .fg(theme::accent())
            .add_modifier(ratatui::style::Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(
        "  /fun list              Liste les modules chargés (panneau latéral)",
    ));
    lines.push(Line::from(
        "  /fun reload [nom]      Recharge un module ou tous",
    ));
    lines.push(Line::from(
        "  /fun open              Sélectionne un module à ouvrir (panneau)",
    ));
    lines.push(Line::from(
        "  /<nom>                 Active un module (ex: /pomodoro)",
    ));
    lines.push(Line::from(
        "  /zer0build             Ouvre/ferme cet overlay",
    ));
    lines.push(Line::from(""));

    // Footer
    lines.push(Line::from(Span::styled(
        "[Esc] Fermer  [r] Recharger les modules",
        Style::default().fg(ratatui::style::Color::Gray),
    )));

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: true })
        .scroll((0, 0));

    f.render_widget(paragraph, inner);
}

/// Dessine le menu `/fun` dans le panneau latéral (list / open / reload).
fn draw_fun_menu(f: &mut Frame, area: Rect, app: &App) {
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Paragraph};

    f.render_widget(ratatui::widgets::Clear, area);

    let block = Block::default()
        .title(" fun — modules ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::accent()));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "Modules fun dynamiques",
        Style::default()
            .fg(theme::accent())
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));

    let metas = app
        .fun_registry
        .as_ref()
        .map(|r| r.list_meta())
        .unwrap_or_default();

    if metas.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (aucun module installé)",
            Style::default().fg(ratatui::style::Color::Gray),
        )));
    } else {
        for (i, meta) in metas.iter().enumerate() {
            let selected = i == app.fun_menu_sel;
            let marker = if selected { "▶ " } else { "  " };
            let style = if selected {
                Style::default()
                    .fg(theme::selection_fg())
                    .bg(theme::selection_bg())
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::text())
            };
            lines.push(Line::from(Span::styled(
                format!("{marker}{} v{}", meta.name, meta.version),
                style,
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "↑↓ sélectionner · Entrée ouvrir",
        Style::default().fg(ratatui::style::Color::Gray),
    )));
    lines.push(Line::from(Span::styled(
        "r recharger · Esc fermer",
        Style::default().fg(ratatui::style::Color::Gray),
    )));

    f.render_widget(Paragraph::new(lines), inner);
}

/// Dessine un module fun dynamique.
fn draw_fun_module(f: &mut Frame, area: Rect, registry: &crate::fun::FunRegistry, name: &str) {
    f.render_widget(ratatui::widgets::Clear, area);

    // Créer un buffer zer0fun
    let mut buf = zer0fun_api::Buffer::new(area.width, area.height);

    // Convertir la zone ratatui en Rect zer0fun
    let fun_area = zer0fun_api::Rect::new(0, 0, area.width, area.height);

    // Dessiner le module
    registry.draw(name, &fun_area, &mut buf);

    // Convertir le buffer zer0fun en rendu ratatui
    let ratatui_buf = f.buffer_mut();
    for y in 0..area.height {
        for x in 0..area.width {
            if let Some(cell) = buf.get(x, y) {
                let pos = ratatui_buf.cell_mut((area.x + x, area.y + y));
                if let Some(pos) = pos {
                    pos.set_symbol(&cell.symbol);
                    let mut style = ratatui::style::Style::default();
                    if let Some(fg) = cell.style.fg {
                        style = style.fg(convert_color(fg));
                    }
                    if let Some(bg) = cell.style.bg {
                        style = style.bg(convert_color(bg));
                    }
                    if cell.style.bold {
                        style = style.add_modifier(ratatui::style::Modifier::BOLD);
                    }
                    if cell.style.italic {
                        style = style.add_modifier(ratatui::style::Modifier::ITALIC);
                    }
                    if cell.style.underline {
                        style = style.add_modifier(ratatui::style::Modifier::UNDERLINED);
                    }
                    if cell.style.reversed {
                        style = style.add_modifier(ratatui::style::Modifier::REVERSED);
                    }
                    pos.set_style(style);
                }
            }
        }
    }
}

/// Convertit une couleur zer0fun en couleur ratatui.
fn convert_color(c: zer0fun_api::Color) -> ratatui::style::Color {
    match c {
        zer0fun_api::Color::Black => ratatui::style::Color::Black,
        zer0fun_api::Color::Red => ratatui::style::Color::Red,
        zer0fun_api::Color::Green => ratatui::style::Color::Green,
        zer0fun_api::Color::Yellow => ratatui::style::Color::Yellow,
        zer0fun_api::Color::Blue => ratatui::style::Color::Blue,
        zer0fun_api::Color::Magenta => ratatui::style::Color::Magenta,
        zer0fun_api::Color::Cyan => ratatui::style::Color::Cyan,
        zer0fun_api::Color::White => ratatui::style::Color::White,
        zer0fun_api::Color::Gray => ratatui::style::Color::Gray,
        zer0fun_api::Color::DarkGray => ratatui::style::Color::DarkGray,
        zer0fun_api::Color::LightRed => ratatui::style::Color::LightRed,
        zer0fun_api::Color::LightGreen => ratatui::style::Color::LightGreen,
        zer0fun_api::Color::LightYellow => ratatui::style::Color::LightYellow,
        zer0fun_api::Color::LightBlue => ratatui::style::Color::LightBlue,
        zer0fun_api::Color::LightMagenta => ratatui::style::Color::LightMagenta,
        zer0fun_api::Color::LightCyan => ratatui::style::Color::LightCyan,
        zer0fun_api::Color::Rgb(r, g, b) => ratatui::style::Color::Rgb(r, g, b),
        zer0fun_api::Color::Indexed(i) => ratatui::style::Color::Indexed(i),
    }
}

/// Capture le texte affiché (pour la sélection) et surligne la sélection.
fn finalize_buffer(f: &mut Frame, app: &mut App) {
    let buf = f.buffer_mut();
    // capture le texte affiché (pour la sélection)
    let mut rows = Vec::with_capacity(buf.area.height as usize);
    for y in 0..buf.area.height {
        let mut s = String::new();
        for x in 0..buf.area.width {
            s.push_str(buf[(x, y)].symbol());
        }
        rows.push(s);
    }
    app.screen = rows;
    // surligne la sélection (linéaire, pas rectangulaire : voir selection_text)
    // Bornée au chat : le side-panel n'est jamais surligné ni copié.
    if let (Some(a), Some(h)) = (app.sel_anchor, app.sel_head) {
        if a != h {
            let r = app.chat_rect;
            let ((x0, y0), (x1, y1)) = sel_normalized(a, h);
            let sel = theme::selection_bg();
            for y in y0..=y1 {
                let (rx0, rx1) = sel_row_bounds(y, (x0, y0), (x1, y1), buf.area.width);
                for x in rx0..=rx1 {
                    if x < buf.area.width && y < buf.area.height && r.contains((x, y).into()) {
                        let st = buf[(x, y)].style();
                        buf[(x, y)].set_style(st.bg(sel));
                    }
                }
            }
        }
    }
}

fn draw_panel(f: &mut Frame, area: Rect, app: &mut App, mode: crate::fun::Mode) {
    match mode {
        crate::fun::Mode::BinTime => app.bintime.draw(f, area),
        crate::fun::Mode::Radio => app.radio.draw(f, area),
        crate::fun::Mode::Top => {
            if let Some(t) = &app.top {
                t.draw(f, area);
            }
        }
        crate::fun::Mode::File => {
            app.file_rect = area;
            if let Some(fe) = &mut app.file {
                fe.draw(f, area);
            }
        }
        crate::fun::Mode::Term => {
            app.term_rect = area;
            if let Some(t) = &mut app.term {
                t.draw(f, area);
            }
        }
        crate::fun::Mode::Cg => {
            if let Some(c) = &app.cg {
                c.draw(f, area);
            }
        }
        crate::fun::Mode::Fun => {
            if app.fun_menu {
                draw_fun_menu(f, area, app);
            } else if let Some(module_name) = &app.active_fun_module {
                if let Some(registry) = &app.fun_registry {
                    draw_fun_module(f, area, registry, module_name);
                }
            }
        }
        _ => {}
    }
}

fn centered_rect(pct_x: u16, pct_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(vert[1])[1]
}

/// Convertit un timestamp Unix (UTC) en `YYYY-MM-DD HH:MM`.
fn fmt_time(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi) = (rem / 3600, (rem % 3600) / 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

/// Pop-up de gestion des sessions (F6).
/// Libellé affiché pour une session dans le popup Chats.
fn chat_label(p: &std::path::Path) -> String {
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    if name == "conversation.jsonl" {
        "● Session active".to_string()
    } else {
        let ts = name
            .trim_start_matches("conversation_")
            .trim_end_matches(".jsonl");
        match ts.parse::<u64>() {
            Ok(t) => format!("🕒 {}", fmt_time(t)),
            Err(_) => format!("📁 {ts}"),
        }
    }
}

/// Fenêtre visible du popup Chats : ne rend que les lignes affichables.
fn chat_window(total: usize, selected: usize, height: usize) -> (usize, usize) {
    if total == 0 || height == 0 {
        return (0, 0);
    }
    let selected = selected.min(total - 1);
    let start = if total <= height {
        0
    } else {
        selected.saturating_sub(height / 2).min(total - height)
    };
    (start, (start + height).min(total))
}

fn draw_chats_popup(f: &mut Frame, area: Rect, app: &App) {
    let Some((files, selected)) = &app.chats_popup else {
        return;
    };
    let rect = centered_rect(66, 60, area);
    f.render_widget(ratatui::widgets::Clear, rect);
    let mut lines: Vec<Line> = Vec::new();
    if files.is_empty() {
        lines.push(Line::from(Span::styled(
            "Aucune session enregistrée",
            Style::default().fg(theme::dim()),
        )));
    } else {
        // Ne rendre que la fenêtre visible : l'ancienne version construisait
        // une ligne par session à chaque frame, même hors écran.
        let inner_h = rect.height.saturating_sub(2) as usize;
        let (start, end) = chat_window(files.len(), *selected, inner_h);
        let key = (files.as_ptr() as usize, files.len(), start, end);
        let mut cache = app.chats_label_cache.borrow_mut();
        if cache.key != Some(key) {
            cache.labels.clear();
            cache.labels.reserve(end - start);
            for p in files.iter().skip(start).take(end - start) {
                cache.labels.push(chat_label(p));
            }
            cache.key = Some(key);
        }
        for (offset, label) in cache.labels.iter().enumerate() {
            let i = start + offset;
            let style = if i == *selected {
                Style::default()
                    .fg(theme::selection_fg())
                    .bg(theme::selection_bg())
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::text())
            };
            let marker = if i == *selected { "▶ " } else { "  " };
            lines.push(Line::from(Span::styled(format!("{marker}{label}"), style)));
        }
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Chats — ↑↓ naviguer · Entrée charger · Esc fermer ")
        .style(
            Style::default()
                .bg(theme::popup_bg())
                .fg(theme::highlight()),
        );
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_agent(f: &mut Frame, area: Rect, app: &mut App) {
    let input_h = input_height(app, area.width);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),       // header (ligne + bordure arc-en-ciel)
            Constraint::Length(1),       // sous-titre (workspace/branche + compteurs)
            Constraint::Min(3),          // chat / transcript
            Constraint::Length(input_h), // input (règles haut/bas)
            Constraint::Length(1),       // footer
        ])
        .split(area);

    // Header épuré + sous-titre (maquette).
    let info = build_header_info(app);
    let hit = header::draw(f, chunks[0], &info);
    app.btn_stop = hit.stop;
    app.btn_think = hit.think;
    header::draw_sub(f, chunks[1], &info);

    // Thème `paper` : le chat vit dans un champ de plan (cadre gradué + trame),
    // donc inséré d'une cellule. Les autres thèmes n'y touchent pas.
    if blueprint::active() {
        blueprint::draw(f, chunks[2], " № 0042 · PLAN DE COUPE ");
        let inner = blueprint::inner(chunks[2]);
        draw_chat(f, inner, app);
    } else {
        draw_chat(f, chunks[2], app);
    }

    // 0chan et micro vivent dans le side-panel : plus de boutons ici.
    draw_input(f, chunks[3], app);
    app.btn_0chan = None;
    app.btn_mic = None;
    draw_footer(f, chunks[4], app);
}

/// Construit les infos du header depuis l'état de l'app.
fn build_header_info(app: &App) -> header::HeaderInfo {
    let session_id = app
        .session_meta
        .as_ref()
        .map(|m| m.id.clone())
        .unwrap_or_default();
    let tool_calls = app
        .session_meta
        .as_ref()
        .map(|m| m.tool_call_count)
        .unwrap_or(0);
    let workspace = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "~".into());
    let module = app.active_fun_module.clone().or_else(|| {
        if app.mode == crate::fun::Mode::Radio || app.side_mode == Some(crate::fun::Mode::Radio) {
            Some("radio".to_string())
        } else {
            None
        }
    });
    let mic_on = matches!(app.zc.state, crate::zerochan::State::Listening);
    header::HeaderInfo {
        session_id,
        safe_mode: !app.code_exec && !crate::confirm::yolo(),
        yolo: crate::confirm::yolo(),
        zc_on: app.zc.on,
        mic_on,
        think: app.thinking,
        working: app.streaming,
        led_step: (app.anim_phase as usize / 37) % 6,
        radio_on: app.mode == crate::fun::Mode::Radio
            || app.side_mode == Some(crate::fun::Mode::Radio),
        module,
        tool_calls,
        approved: tool_calls,
        errors: 0,
        workspace,
        branch: String::new(),
        rainbow: rainbow::color(app.anim_phase as u32, app.streaming),
    }
}

#[allow(dead_code)]
fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    let tokens = estimate_tokens(app);
    // Bordure de header animée (brief §13) : arc-en-ciel si l'agent travaille
    // (streaming), neutre au repos. `anim_phase` avance au ticker.
    let working = app.streaming;
    let bar_color = rainbow::color(app.anim_phase as u32, working);
    let line = Line::from(vec![
        Span::styled("███", Style::default().fg(bar_color)),
        Span::raw(" "),
        Span::styled(
            format!("ctx {} · {tokens} tok", ctx_label(app)),
            Style::default().fg(theme::dim()),
        ),
        Span::raw("  ·······  "),
        Span::styled(
            match crate::mods::project_config_dir() {
                Some(d) => format!(
                    "O {}",
                    d.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                None => "O No project".to_string(),
            },
            Style::default().fg(theme::dim()),
        ),
        Span::raw("   "),
        Span::styled(
            format!("think:{}", if app.thinking { "on" } else { "off" }),
            Style::default().fg(if app.thinking {
                theme::accent()
            } else {
                theme::dim()
            }),
        ),
        Span::raw("   "),
        Span::styled(
            format!(
                "role:{}",
                if app.roles_enabled {
                    app.forced_role.clone().unwrap_or_else(|| {
                        if app.last_role.is_empty() {
                            "auto".to_string()
                        } else {
                            format!("auto/{}", app.last_role)
                        }
                    })
                } else {
                    "off".to_string()
                }
            ),
            Style::default().fg(if app.roles_enabled {
                theme::warning()
            } else {
                theme::dim()
            }),
        ),
        Span::raw("   "),
        Span::styled(
            if app.active_endpoint.is_empty() {
                format!("{} · {}", app.provider_name, app.model)
            } else {
                app.active_endpoint.clone()
            },
            Style::default().fg(theme::highlight()),
        ),
        Span::raw("  "),
        Span::styled("●", Style::default().fg(theme::success())),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

#[allow(dead_code)]
fn draw_location(f: &mut Frame, area: Rect) {
    let local = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let project = crate::mods::project_root().display().to_string();
    let line = Line::from(vec![
        Span::styled("Local ", Style::default().fg(theme::dim())),
        Span::styled(local, Style::default().fg(theme::text())),
        Span::raw("   |   "),
        Span::styled("Projet ", Style::default().fg(theme::dim())),
        Span::styled(project, Style::default().fg(theme::text())),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

// `contains_key`/`insert` : l'API `entry` forcerait a deplacer le gros bloc de
// rendu dans une closure et a perdre la distinction hit/miss lisible. Le cout
// est nul (un lookup par message, pas par ligne).
#[allow(clippy::map_entry)]
fn draw_chat(f: &mut Frame, area: Rect, app: &mut App) {
    let t_draw = std::time::Instant::now();
    let mut cache_hits = 0usize;
    let mut cache_misses = 0usize;
    let w = area.width as usize;
    let width = area.width;

    // Invalidation du cache de messages (inchange).
    let n_msgs = app.messages.len();
    if app.chat_cache_len != n_msgs && n_msgs <= app.chat_cache_len {
        app.chat_cache.clear();
    }
    app.chat_cache_len = n_msgs;
    if app.chat_cache.len() > 4 * n_msgs + 64 {
        app.chat_cache.clear();
    }
    if app.fingerprints.len() != app.messages.len() {
        app.fingerprints.clear();
    }

    // Passe 1 : s'assurer que chaque message est rendu (cache) et compter ses
    // lignes. Aucune ligne n'est clonee ici : cout O(nb messages), pas O(lignes).
    if app.card_cache.len() > 4 * app.card_by_msg.len() + 64 {
        app.card_cache.clear();
    }
    let mut counts: Vec<usize> = Vec::with_capacity(n_msgs);
    let mut is_block: Vec<bool> = Vec::with_capacity(n_msgs);
    let mut is_card: Vec<bool> = Vec::with_capacity(n_msgs);
    let mut keys: Vec<Option<(usize, u16, u64)>> = Vec::with_capacity(n_msgs);
    {
        let App {
            messages,
            chat_cache,
            card_cache,
            card_by_msg,
            fingerprints,
            ..
        } = app;
        for (mi, m) in messages.iter().enumerate() {
            if let Some(card) = card_by_msg.get(&mi) {
                let key = (mi, width, card_fingerprint(card));
                let c = if let Some(v) = card_cache.get(&key) {
                    v.len()
                } else {
                    let v = cards::render_card_lines(card, width);
                    let n = v.len();
                    card_cache.insert(key, v);
                    n
                };
                counts.push(c);
                is_block.push(true);
                is_card.push(true);
                keys.push(Some(key));
                continue;
            }
            let text: &str = m.content.as_deref().unwrap_or("");
            let key = (mi, width, fingerprint_cached(fingerprints, mi, m));
            if !chat_cache.contains_key(&key) {
                cache_misses += 1;
                let mut buf: Vec<Line<'static>> = Vec::new();
                if m.role == "tool" {
                    let total = text.lines().count();
                    if m.expanded {
                        let capped: String = text.lines().take(200).collect::<Vec<_>>().join("\n");
                        push_message(&mut buf, &m.role, &capped, w);
                        if total > 200 {
                            push_message(&mut buf, "notice", "   … (tronqué à 200 lignes)", w);
                        }
                    } else {
                        let preview: String = text.lines().take(3).collect::<Vec<_>>().join("\n");
                        push_message(&mut buf, &m.role, &preview, w);
                        if total > 3 {
                            let more = total - 3;
                            let text = if theme::active().id == "paper" {
                                format!("   ▚▚▚ {more} ligne(s) — clic droit ou Ctrl+O")
                            } else {
                                format!("   … {more} ligne(s) de plus — clic droit ou Ctrl+O")
                            };
                            push_message(&mut buf, "notice", &text, w);
                        }
                    }
                } else {
                    push_message(&mut buf, &m.role, text, w);
                }
                chat_cache.insert(key, buf);
            } else {
                cache_hits += 1;
            }
            let c = chat_cache.get(&key).map(|v| v.len()).unwrap_or(0);
            counts.push(c);
            is_block.push(m.role == "tool");
            is_card.push(false);
            keys.push(Some(key));
        }
    }

    // Rendu du stream (borne) : calcule avant le total pour la fenetre.
    let mut stream_lines: Vec<Line<'static>> = Vec::new();
    if app.streaming {
        if !app.reasoning_text.is_empty() {
            let r = render_stream_cached(
                &mut app.reason_cache,
                " \u{00b7}\u{00b7}\u{00b7} ",
                theme::dim(),
                &app.reasoning_text,
                w,
                true,
            );
            stream_lines.extend(r);
        }
        let full = app.streaming_text.as_str();
        if full.is_empty() {
            push_block(
                &mut stream_lines,
                " \u{1f5b3} ",
                theme::accent(),
                "\u{2026}",
                w,
                None,
                false,
            );
        } else {
            let r = render_stream_cached(
                &mut app.stream_cache,
                " \u{1f5b3} ",
                theme::accent(),
                full,
                w,
                false,
            );
            stream_lines.extend(r);
        }
    } else {
        app.stream_cache.active = false;
        app.reason_cache.active = false;
    }

    // Total = ligne d'entete + messages + stream. Seule la fenetre visible est
    // rendue : cout par frame borne par la hauteur du chat, pas par l'historique.
    let msg_lines: usize = counts.iter().sum();
    let total_lines = 1 + msg_lines + stream_lines.len();
    let inner_h = area.height as usize;
    let max_scroll = total_lines.saturating_sub(inner_h).min(u16::MAX as usize) as u16;
    app.max_scroll = max_scroll;
    let scroll = if app.auto_scroll {
        max_scroll
    } else {
        app.scroll.min(max_scroll)
    };
    app.scroll = scroll;
    app.chat_rect = area;
    app.chat_scroll = scroll;

    let view_start = scroll as usize;
    let view_end = (view_start + inner_h).min(total_lines);

    // Passe 2 : cloner UNIQUEMENT les lignes visibles.
    let mut visible: Vec<Line<'static>> = Vec::with_capacity(inner_h + 2);
    {
        let App {
            chat_cache,
            card_cache,
            block_ranges,
            ..
        } = app;
        block_ranges.clear();
        if view_start == 0 && view_end > view_start {
            visible.push(Line::from(""));
        }
        let mut abs = 1usize;
        for (mi, &c) in counts.iter().enumerate() {
            let seg_start = abs;
            let seg_end = abs + c;
            if c > 0 && seg_end > view_start && seg_start < view_end {
                let from = view_start.max(seg_start) - seg_start;
                let to = view_end.min(seg_end) - seg_start;
                if is_block[mi] {
                    block_ranges.push((
                        seg_start.min(u16::MAX as usize) as u16,
                        seg_end.saturating_sub(1).min(u16::MAX as usize) as u16,
                        mi,
                    ));
                }
                if let Some(key) = keys[mi] {
                    let cached = if is_card[mi] {
                        card_cache.get(&key)
                    } else {
                        chat_cache.get(&key)
                    };
                    if let Some(v) = cached {
                        visible.extend(v[from..to].iter().cloned());
                    }
                }
            }
            abs = seg_end;
        }
    }
    let stream_start = 1 + msg_lines;
    if !stream_lines.is_empty()
        && stream_start < view_end
        && stream_start + stream_lines.len() > view_start
    {
        let from = view_start.max(stream_start) - stream_start;
        let to = view_end.min(stream_start + stream_lines.len()) - stream_start;
        visible.extend(stream_lines[from..to].iter().cloned());
    }

    let n_visible = visible.len();
    let paragraph = Paragraph::new(visible).scroll((0, 0));
    f.render_widget(paragraph, area);

    let ms = t_draw.elapsed().as_millis();
    if ms >= 30 {
        slow_log(&format!(
            "draw_chat {}ms visible={} total={} hits={} misses={} msgs={} streaming={}",
            ms,
            n_visible,
            total_lines,
            cache_hits,
            cache_misses,
            app.messages.len(),
            app.streaming
        ));
    }
}

/// Empreinte courte d'un message : invalide le cache si le contenu ou l'état
/// déplié change. FNV-1a, O(n) mais bien moins cher que re-découper le texte.
/// Empreinte d'une carte d'outil : invalide son cache de rendu si un champ
/// change (statut, apercu, portee...). FNV-1a, sans allocation.
fn card_fingerprint(c: &cards::ToolCard) -> u64 {
    fn mix(h: &mut u64, b: u8) {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
    fn mix_str(h: &mut u64, s: &str) {
        for &b in s.as_bytes() {
            mix(h, b);
        }
        mix(h, 0xff);
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    mix_str(&mut h, &c.id);
    mix_str(&mut h, &c.verb);
    mix_str(&mut h, &c.target);
    mix(
        &mut h,
        match c.risk {
            risk::RiskLevel::ReadOnly => 0,
            risk::RiskLevel::Write => 1,
            risk::RiskLevel::Delete => 2,
            risk::RiskLevel::Network => 3,
            risk::RiskLevel::Shell => 4,
        },
    );
    match &c.status {
        risk::ToolCallStatus::Pending => mix(&mut h, 10),
        risk::ToolCallStatus::AwaitingConfirmation => mix(&mut h, 11),
        risk::ToolCallStatus::Running => mix(&mut h, 12),
        risk::ToolCallStatus::Done { ms } => {
            mix(&mut h, 13);
            for b in ms.to_le_bytes() {
                mix(&mut h, b);
            }
        }
        risk::ToolCallStatus::Failed(m) => {
            mix(&mut h, 14);
            mix_str(&mut h, m);
        }
        risk::ToolCallStatus::Blocked(m) => {
            mix(&mut h, 15);
            mix_str(&mut h, m);
        }
    }
    match &c.scope {
        Some(x) => {
            mix(&mut h, 20);
            mix_str(&mut h, x);
        }
        None => mix(&mut h, 21),
    }
    match &c.cwd {
        Some(x) => {
            mix(&mut h, 30);
            mix_str(&mut h, x);
        }
        None => mix(&mut h, 31),
    }
    for p in &c.preview {
        mix_str(&mut h, p);
    }
    h
}

fn fingerprint(m: &ChatMessage) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    };
    for b in m.role.as_bytes() {
        mix(*b);
    }
    mix(m.expanded as u8);
    if let Some(c) = &m.content {
        for b in c.as_bytes() {
            mix(*b);
        }
    }
    h
}

/// Empreinte d'un message, calculée une seule fois tant que le contenu et
/// l'état déplié ne changent pas.
fn fingerprint_cached(
    cache: &mut Vec<Option<(u64, usize, bool)>>,
    idx: usize,
    m: &ChatMessage,
) -> u64 {
    let len = m.content.as_ref().map_or(0, |c| c.len());
    if idx >= cache.len() {
        cache.resize(idx + 1, None);
    }
    if let Some((hash, cached_len, cached_expanded)) = cache[idx] {
        if cached_len == len && cached_expanded == m.expanded {
            return hash;
        }
    }
    let hash = fingerprint(m);
    cache[idx] = Some((hash, len, m.expanded));
    hash
}

/// Invalide l'empreinte d'un message modifié en place **à longueur constante**
/// (animation des tâches, passage « en cours » → « terminé »).
fn invalidate_fingerprint(app: &mut App, idx: usize) {
    if let Some(slot) = app.fingerprints.get_mut(idx) {
        *slot = None;
    }
}

/// Index du message dépliable dont le bloc occupe `line` dans le fil.
fn block_at(ranges: &[(u16, u16, usize)], line: u16) -> Option<usize> {
    ranges
        .iter()
        .find(|(a, b, _)| line >= *a && line <= *b)
        .map(|(_, _, i)| *i)
}

/// Ctrl+O : déplie/replie le **dernier** bloc de sortie d'outil.
// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "x86_64"))]
fn toggle_last_tool_block(app: &mut App) {
    if let Some(i) = app.messages.iter().rposition(|m| m.role == "tool") {
        app.messages[i].expanded = !app.messages[i].expanded;
    }
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn toggle_last_tool_block_0ass_asm(app: &mut App) {
    core::arch::naked_asm!(
        "	movq	648(%rcx), %rax",
        "	testq	%rax, %rax",
        "	je	_0ass_toggle_last_tool_block_0ass_asm_BB613_6",
        "	movq	640(%rcx), %rcx",
        "	shlq	$7, %rax",
        "	jmp	_0ass_toggle_last_tool_block_0ass_asm_BB613_2",
        "	.p2align	4",
        "_0ass_toggle_last_tool_block_0ass_asm_BB613_4:",
        "	addq	$-128, %rax",
        "	je	_0ass_toggle_last_tool_block_0ass_asm_BB613_6",
        "_0ass_toggle_last_tool_block_0ass_asm_BB613_2:",
        "	cmpq	$4, -112(%rcx,%rax)",
        "	jne	_0ass_toggle_last_tool_block_0ass_asm_BB613_4",
        "	movq	-120(%rcx,%rax), %rdx",
        "	cmpl	$1819242356, (%rdx)",
        "	jne	_0ass_toggle_last_tool_block_0ass_asm_BB613_4",
        "	xorb	$1, -8(%rcx,%rax)",
        "_0ass_toggle_last_tool_block_0ass_asm_BB613_6:",
        "	retq",
        options(att_syntax),
    );
}

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
fn toggle_last_tool_block(app: &mut App) {
    toggle_last_tool_block_0ass_asm(app)
}

/// Résumé compact (une ligne) d'un appel d'outil : on n'affiche **jamais** tout
/// le contenu envoyé (ex. un fichier Python entier dans `text_editor`).
pub(crate) fn summarize_tool_call(name: &str, args: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or(serde_json::Value::Null);
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let one = |s: &str| -> String {
        let l = s.lines().next().unwrap_or("").trim();
        if l.chars().count() > 100 {
            l.chars().take(99).collect::<String>() + "…"
        } else {
            l.to_string()
        }
    };
    match name {
        "text_editor" => {
            let cmd = one(&get("command"));
            let path = one(&get("path"));
            let lines = v
                .get("file_text")
                .and_then(|x| x.as_str())
                .map(|t| t.lines().count())
                .unwrap_or(0);
            let extra = if lines > 0 {
                format!(" ({lines} lignes)")
            } else {
                String::new()
            };
            format!("{cmd} {path}{extra}").trim_end().to_string()
        }
        "code_exec" => {
            // Une commande multi-lignes (heredoc, script) : la première ligne
            // seule ne dit rien. On résume la forme réelle de la commande.
            let cmd = get("command");
            let n = cmd.lines().filter(|l| !l.trim().is_empty()).count();
            let first = one(&cmd);
            if n > 1 {
                format!("{first}  (+{} ligne(s))", n - 1)
            } else {
                first
            }
        }
        "web_search" | "knowledge_search" | "search" => one(&get("query")),
        _ => {
            if let Some(o) = v.as_object() {
                for k in o.keys() {
                    let s = get(k);
                    if !s.is_empty() {
                        return format!("{k}={}", one(&s));
                    }
                }
            }
            one(args)
        }
    }
}

fn push_message(lines: &mut Vec<Line<'static>>, role: &str, text: &str, w: usize) {
    // Fond coloré par nature (maquette) : user=bleu, tool succès=vert,
    // tool erreur=rouge, assistant=neutre.
    const USER_BG: Color = Color::Rgb(30, 50, 80);
    const OK_BG: Color = Color::Rgb(20, 40, 25);
    const ERR_BG: Color = Color::Rgb(50, 20, 20);
    match role {
        "user" => push_block(
            lines,
            " 👤 ",
            theme::accent(),
            text,
            w,
            Some(USER_BG),
            false,
        ),
        "assistant" => push_block(lines, " 🖳 ", theme::accent(), text, w, None, false),
        "tool" => {
            let bg = if tool_is_error(text) { ERR_BG } else { OK_BG };
            push_block(lines, " ⚙ ", theme::tool(), text, w, Some(bg), true);
        }
        "system" => push_block(lines, " ⚙ ", theme::dim(), text, w, None, true),
        _ => push_block(lines, " · ", theme::dim(), text, w, None, true),
    }
}

/// Heuristique : la sortie d'un outil est-elle en échec ?
fn tool_is_error(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("error")
        || t.contains("stderr")
        || t.contains("failed")
        || t.contains("not found")
        || t.contains("introuvable")
        || t.contains("échec")
        || t.contains("exit code: 1")
        || t.contains("exit code: 2")
        || t.contains("exit status: 1")
        || text.starts_with('✗')
        || text.starts_with('⚠')
}

/// Rend un message : marqueur coloré + texte, avec fond optionnel (bloc) et
/// coloration légère (`code` et **gras**). Les blocs ``` sont affichés en surbrillance.
fn push_block(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    pcolor: Color,
    text: &str,
    w: usize,
    bg: Option<Color>,
    dim_text: bool,
) {
    push_block_state(lines, prefix, pcolor, text, w, bg, dim_text, true, None);
    lines.push(Line::from(""));
}

/// `push_block` sans la ligne vide finale, avec etat de fence reporte.
/// Rend `(first, fence)` : permet de rendre un texte en plusieurs morceaux
/// sans re-decouper le prefixe deja rendu.
#[allow(clippy::too_many_arguments)]
fn push_block_state(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    pcolor: Color,
    text: &str,
    w: usize,
    bg: Option<Color>,
    dim_text: bool,
    mut first: bool,
    mut fence: Option<String>,
) -> (bool, Option<String>) {
    let indent = text_width(prefix);
    let fill = |n: usize| {
        let s = Style::default();
        Span::styled(
            " ".repeat(n),
            match bg {
                Some(b) => s.bg(b),
                None => s,
            },
        )
    };
    for seg in wrap_text(text, w.saturating_sub(indent).max(1)) {
        if let Some(lang) = seg.trim_start().strip_prefix("```") {
            fence = if fence.is_some() {
                None
            } else {
                Some(lang.trim().to_ascii_lowercase())
            };
            continue;
        }
        let in_code = fence.is_some();
        let is_diff = fence.as_deref() == Some("diff");
        let mut spans: Vec<Span> = Vec::new();
        let pstyle = {
            let s = Style::default().fg(pcolor).add_modifier(Modifier::BOLD);
            match bg {
                Some(b) => s.bg(b),
                None => s,
            }
        };
        if first {
            spans.push(Span::styled(prefix.to_string(), pstyle));
            first = false;
        } else {
            spans.push(fill(indent));
        }
        let base = {
            let fg = if is_diff {
                // Un diff se lit par son préfixe : c'est tout l'intérêt.
                match seg.chars().next() {
                    Some('+') => theme::success(),
                    Some('-') => theme::danger(),
                    Some('@') => theme::highlight(),
                    _ => theme::dim(),
                }
            } else if in_code {
                theme::code()
            } else if dim_text {
                theme::dim()
            } else {
                theme::text()
            };
            let s = Style::default().fg(fg);
            // `@@ -a,n +b,m @@` en gras : c'est l'ancre du hunk.
            let s = if is_diff && seg.starts_with("@@") {
                s.add_modifier(Modifier::BOLD)
            } else {
                s
            };
            match bg {
                Some(b) => s.bg(b),
                None => s,
            }
        };
        let mut used = indent;
        // Titres markdown : `### Titre` → titre gras, dièses retirés.
        let trimmed = seg.trim_start();
        let level = if in_code {
            0
        } else {
            trimmed.chars().take_while(|c| *c == '#').count()
        };
        if level > 0 && trimmed.chars().nth(level) == Some(' ') {
            let body = trimmed[level..].trim_start().to_string();
            used += crate::tui::text_width(&body);
            spans.push(Span::styled(
                body,
                Style::default()
                    .fg(theme::highlight())
                    .add_modifier(Modifier::BOLD),
            ));
        } else if in_code {
            used += text_width(&seg);
            spans.push(Span::styled(seg, base));
        } else {
            // Puces, citations, tableaux, liens markdown.
            let seg = if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
            {
                format!("• {rest}")
            } else if let Some(rest) = trimmed.strip_prefix("> ") {
                format!("│ {rest}")
            } else {
                expand_links(&seg)
            };
            let sp = inline_spans(&seg, base);
            for s in &sp {
                used += text_width(&s.content);
            }
            spans.extend(sp);
        }
        if bg.is_some() && used < w {
            spans.push(fill(w - used));
        }
        lines.push(Line::from(spans));
    }
    (first, fence)
}

/// `[texte](url)` → `texte (url)` : lisible sans rendu riche.
pub fn expand_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close) = s[i + 1..].find(']') {
                let close = i + 1 + close;
                if s[close + 1..].starts_with('(') {
                    if let Some(end) = s[close + 2..].find(')') {
                        let url = &s[close + 2..close + 2 + end];
                        out.push_str(&s[i + 1..close]);
                        out.push_str(" (");
                        out.push_str(url);
                        out.push(')');
                        i = close + 2 + end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Découpe `\`code\`` et `**gras**` en spans stylés.
fn inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut code = false;
    let mut bold = false;
    let mut it = text.chars().peekable();
    let styled = |buf: &str, code: bool, bold: bool| {
        let mut s = base;
        if code {
            s = s.fg(theme::code());
        }
        if bold {
            s = s.add_modifier(Modifier::BOLD);
        }
        Span::styled(buf.to_string(), s)
    };
    while let Some(c) = it.next() {
        if c == '`' {
            if !buf.is_empty() {
                out.push(styled(&std::mem::take(&mut buf), code, bold));
            }
            code = !code;
        } else if c == '*' && it.peek() == Some(&'*') {
            it.next();
            if !buf.is_empty() {
                out.push(styled(&std::mem::take(&mut buf), code, bold));
            }
            bold = !bold;
        } else {
            buf.push(c);
        }
    }
    if !buf.is_empty() {
        out.push(styled(&buf, code, bold));
    }
    out
}

/// Découpe `s` en lignes de largeur `w` (par caractères) et renvoie la position
/// `(ligne, colonne)` du curseur (index en caractères).
fn wrap_with_cursor(s: &str, w: usize, cursor: usize) -> (Vec<String>, usize, usize) {
    let w = w.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut col = 0usize;
    let mut idx = 0usize;
    let (mut crow, mut ccol) = (0usize, 0usize);
    for ch in s.chars() {
        if idx == cursor {
            crow = lines.len();
            ccol = col;
        }
        if ch == '\n' {
            lines.push(std::mem::take(&mut cur));
            col = 0;
        } else {
            if col >= w {
                lines.push(std::mem::take(&mut cur));
                col = 0;
            }
            cur.push(ch);
            col += 1;
        }
        idx += 1;
    }
    if idx == cursor {
        crow = lines.len();
        ccol = col;
    }
    lines.push(cur);
    (lines, crow, ccol)
}

fn draw_input(f: &mut Frame, area: Rect, app: &App) {
    // Saisie simple : juste `❯ texte` (aucun cadre ni règle).
    let prompt = "❯ ";
    let pad = prompt.chars().count();
    let inner_w = (area.width as usize).saturating_sub(pad).max(1);
    let shown: String = if app.secret_mode {
        "●".repeat(app.input.chars().count())
    } else {
        app.input.clone()
    };
    let (text_lines, crow, ccol) = wrap_with_cursor(&shown, inner_w, app.cursor);
    let max_lines = area.height.max(1) as usize;
    // Défilement : garder le curseur visible.
    let mut start = text_lines.len().saturating_sub(max_lines);
    if crow < start {
        start = crow;
    }
    if crow >= start + max_lines {
        start = crow + 1 - max_lines;
    }
    let base = Style::default()
        .fg(theme::accent())
        .add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line> = Vec::new();
    for (i, seg) in text_lines.iter().enumerate().skip(start).take(max_lines) {
        if start == 0 && i == 0 {
            if shown.is_empty() && !app.secret_mode {
                // Barre de chat : placeholder pâle quand l'input est vide.
                lines.push(Line::from(vec![
                    Span::styled(prompt, base),
                    Span::styled(
                        "Décris une action, ou tape / pour les commandes",
                        Style::default().fg(theme::dim()),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(prompt, base),
                    Span::styled(seg.clone(), Style::default().fg(theme::text())),
                ]));
            }
        } else {
            lines.push(Line::from(Span::styled(
                format!("{}{}", " ".repeat(pad), seg),
                Style::default().fg(theme::text()),
            )));
        }
    }
    f.render_widget(Paragraph::new(lines), area);

    // Le curseur reste visible pendant une generation : l'utilisateur doit
    // pouvoir ecrire et voir ou il en est sans attendre la fin du tour.
    if area.height > 0 {
        let row = crow.saturating_sub(start) as u16;
        let x = (area.x + pad as u16 + ccol as u16).min(area.x + area.width.saturating_sub(1));
        let y = area.y + row;
        f.set_cursor_position(Position::new(x, y));
    }
}

/// Index d'octet correspondant à un index de caractères.
fn byte_at(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Défilement à la molette : renvoie `(offset, auto_scroll)`.
/// 3 lignes par cran ; revenir tout en bas réactive le suivi automatique.
fn wheel_scroll(scroll: u16, max: u16, up: bool) -> (u16, bool) {
    if up {
        (scroll.saturating_sub(3), false)
    } else {
        let s = (scroll + 3).min(max);
        (s, s >= max)
    }
}

fn input_set(app: &mut App, s: String) {
    app.cursor = s.chars().count();
    app.input = s;
}

fn input_insert(app: &mut App, ch: char) {
    let b = byte_at(&app.input, app.cursor);
    app.input.insert(b, ch);
    app.cursor += 1;
}

fn input_insert_str(app: &mut App, s: &str) {
    let b = byte_at(&app.input, app.cursor);
    app.input.insert_str(b, s);
    app.cursor += s.chars().count();
}

fn input_backspace(app: &mut App) {
    if app.cursor == 0 {
        return;
    }
    let b0 = byte_at(&app.input, app.cursor - 1);
    let b1 = byte_at(&app.input, app.cursor);
    app.input.replace_range(b0..b1, "");
    app.cursor -= 1;
}

fn input_delete(app: &mut App) {
    if app.cursor >= app.input.chars().count() {
        return;
    }
    let b0 = byte_at(&app.input, app.cursor);
    let b1 = byte_at(&app.input, app.cursor + 1);
    app.input.replace_range(b0..b1, "");
}

#[allow(dead_code)]
fn ctx_label(app: &App) -> String {
    let t = estimate_tokens(app);
    // Division entière = « 0 % » sous 10 000 tokens sur une fenêtre de 1 M.
    let pct = (t as f64 * 100.0 / app.context_window.max(1) as f64).clamp(0.0, 100.0);
    let pct = if pct < 10.0 {
        format!("{pct:.1}")
    } else {
        format!("{pct:.0}")
    };
    format!("{pct}%/{} ", ctx_window_label(app.context_window))
        .trim_end()
        .to_string()
}

fn ctx_window_label(c: u64) -> String {
    if c >= 1_000_000 {
        format!("{:.1}M", c as f64 / 1_000_000.0)
    } else if c >= 1_000 {
        format!("{}k", c / 1000)
    } else {
        c.to_string()
    }
}

/// Contexte connu pour les modèles dont le provider ne le rapporte pas.
/// Fenêtre de contexte connue pour un modèle (table statique).
///
/// `pub` : le bot Telegram en a besoin pour son seuil de compaction (B6).
pub fn known_context(model: &str) -> Option<u64> {
    let m = model.to_ascii_lowercase();
    let has = |s: &str| m.contains(s);
    if has("kimi-k3") || has("kimi-k2") || has("kimi-latest") {
        return Some(1_000_000);
    }
    if has("gemini") {
        return Some(1_000_000);
    }
    if has("claude") {
        return Some(200_000);
    }
    if has("gpt-4.1") || has("gpt-4o") || has("o3") || has("o4") {
        return Some(128_000);
    }
    if has("qwen3") || has("deepseek") || has("mistral-large") {
        return Some(128_000);
    }
    None
}

fn parse_ctx(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(x) = s.strip_suffix('m') {
        return x.parse::<f64>().ok().map(|v| (v * 1_000_000.0) as u64);
    }
    if let Some(x) = s.strip_suffix('k') {
        return x.parse::<f64>().ok().map(|v| (v * 1000.0) as u64);
    }
    s.parse::<u64>().ok()
}

fn handle_telegram(app: &mut App, args: &[&str], ui_tx: &UnboundedSender<UiEvent>) {
    match args.first().copied() {
        Some("on") | Some("start") => {
            if app.tg.is_some() {
                app.messages
                    .push(ChatMessage::notice("🤖 Telegram: déjà actif"));
            } else {
                match crate::telegram::spawn(None, Vec::new(), Some(ui_tx.clone())) {
                    Ok(h) => {
                        app.tg = Some(h);
                        app.messages.push(ChatMessage::notice(
                            "🤖 Telegram: ON — envoie /start au bot",
                        ));
                    }
                    Err(e) => app
                        .messages
                        .push(ChatMessage::notice(format!("🤖 Telegram: {e}"))),
                }
            }
        }
        Some("off") | Some("stop") => {
            if let Some(h) = app.tg.take() {
                h.stop();
                app.messages.push(ChatMessage::notice("🤖 Telegram: OFF"));
            } else {
                app.messages
                    .push(ChatMessage::notice("🤖 Telegram: déjà inactif"));
            }
        }
        _ => {
            let state = if app.tg.is_some() { "ON" } else { "off" };
            app.messages.push(ChatMessage::notice(format!(
                "🤖 Telegram: {state} — /telegram on|off"
            )));
        }
    }
}

fn handle_ctx(app: &mut App, args: &[&str]) {
    match args.first().copied() {
        None => app.messages.push(ChatMessage::notice(format!(
            "ctx: {} ({} tokens) — /ctx 1M | 200k | 128000 | auto",
            ctx_window_label(app.context_window),
            app.context_window
        ))),
        Some("auto") => {
            let mut g = config::load_global();
            g.context_window = None;
            let _ = config::save_global(&g);
            app.ctx_manual = false;
            app.context_window = known_context(&app.model).unwrap_or(200_000);
            app.messages.push(ChatMessage::notice(format!(
                "ctx: auto → {}",
                ctx_window_label(app.context_window)
            )));
        }
        Some(s) => match parse_ctx(s) {
            Some(n) => {
                let mut g = config::load_global();
                g.context_window = Some(n);
                let _ = config::save_global(&g);
                app.ctx_manual = true;
                app.context_window = n;
                app.messages
                    .push(ChatMessage::notice(format!("ctx: {n} tokens")));
            }
            None => app
                .messages
                .push(ChatMessage::notice("usage: /ctx <tokens|200k|1M|auto>")),
        },
    }
}

/// Interroge le provider pour la fenêtre de contexte du modèle actif.
pub(super) fn probe_context(app: &App, ui_tx: &UnboundedSender<UiEvent>) {
    let Some(provider) = providers::find(&app.provider_id) else {
        return;
    };
    let model = app.model.clone();
    let key = app.api_key.clone();
    let ui = ui_tx.clone();
    tokio::spawn(async move {
        if let Ok(list) = models::list(&http_client::HTTP_CLIENT, &provider, key.as_deref()).await {
            if let Some(m) = list.iter().find(|m| m.id == model) {
                if let Some(c) = m.context_length {
                    let _ = ui.send(UiEvent::ContextWindow(c));
                }
                if let Some((prompt, completion)) = m.pricing_per_token() {
                    let _ = ui.send(UiEvent::ModelPricing { prompt, completion });
                }
            }
        }
    });
}

/// Hauteur nécessaire pour la zone de saisie (1..=8 lignes + règles haut/bas).
fn input_height(app: &App, width: u16) -> u16 {
    // Saisie simple : `❯ ` puis le texte, 1..=8 lignes (pas de cadre).
    let inner_w = width.saturating_sub(2).max(1) as usize;
    wrap_text(&app.input, inner_w).len().clamp(1, 8) as u16
}

/// Ancre/curseur normalisés en ordre de lecture (ligne, puis colonne),
/// quelle que soit la direction du glisser (bas→haut, droite→gauche…).
fn sel_normalized(a: (u16, u16), h: (u16, u16)) -> ((u16, u16), (u16, u16)) {
    if (a.1, a.0) <= (h.1, h.0) {
        (a, h)
    } else {
        (h, a)
    }
}

/// Colonnes [début, fin] incluses de la ligne `y` dans une sélection linéaire
/// de `(x0,y0)` à `(x1,y1)`, sur une ligne de `width` colonnes :
/// 1ʳᵉ ligne = x0→fin, dernière = début→x1, intermédiaires = entières.
fn sel_row_bounds(y: u16, start: (u16, u16), end: (u16, u16), width: u16) -> (u16, u16) {
    let last = width.saturating_sub(1);
    match (y == start.1, y == end.1) {
        (true, true) => (start.0.min(last), end.0.min(last)),
        (true, false) => (start.0.min(last), last),
        (false, true) => (0, end.0.min(last)),
        (false, false) => (0, last),
    }
}

/// Texte d'une sélection linéaire sur les lignes capturées `screen`.
/// (Avant : rectangle x0..=x1 × y0..=y1 — il fallait « dessiner un carré »
/// et chaque ligne comprenait les colonnes hors propos.)
fn selection_text(screen: &[String], a: (u16, u16), h: (u16, u16)) -> String {
    if a == h {
        return String::new(); // simple clic, pas de glisser : rien à copier
    }
    let ((x0, y0), (x1, y1)) = sel_normalized(a, h);
    let mut text = String::new();
    for y in y0..=y1 {
        if let Some(row) = screen.get(y as usize) {
            let chars: Vec<char> = row.chars().collect();
            let width = chars.len() as u16;
            let (rx0, rx1) = sel_row_bounds(y, (x0, y0), (x1, y1), width);
            let mut line = String::new();
            for x in rx0..=rx1 {
                if let Some(c) = chars.get(x as usize) {
                    line.push(*c);
                }
            }
            text.push_str(line.trim_end());
            if y < y1 {
                text.push('\n');
            }
        }
    }
    text.trim().to_string()
}

fn copy_selection(app: &mut App) {
    if let (Some(a), Some(h)) = (app.sel_anchor, app.sel_head) {
        // Découpe chaque ligne à la largeur du chat : le side-panel (à droite)
        // ne doit jamais être copié, même si la sélection le traverse.
        let r = app.chat_rect;
        let x_end = r.x.saturating_add(r.width);
        let clipped: Vec<String> = app
            .screen
            .iter()
            .map(|row| {
                let chars: Vec<char> = row.chars().collect();
                let from = (r.x as usize).min(chars.len());
                let to = (x_end as usize).min(chars.len());
                chars[from..to].iter().collect()
            })
            .collect();
        let a = (a.0.saturating_sub(r.x), a.1);
        let h = (h.0.saturating_sub(r.x), h.1);
        let text = selection_text(&clipped, a, h);
        if !text.is_empty() {
            crate::clipboard::copy(&text);
            app.messages.push(ChatMessage::notice(format!(
                "📋 sélection copiée ({} caractères)",
                text.chars().count()
            )));
        }
    }
    app.sel_anchor = None;
    app.sel_head = None;
}

/// Copie le contenu propre d'un message par index (sans UI chrome)
fn copy_message_content(app: &mut App, msg_idx: usize) {
    if let Some(msg) = app.messages.get(msg_idx) {
        if let Some(content) = &msg.content {
            if !content.trim().is_empty() {
                crate::clipboard::copy(content);
                let role_label = match msg.role.as_str() {
                    "assistant" => "assistant",
                    "user" => "utilisateur",
                    "tool" => "outil",
                    _ => &msg.role,
                };
                app.messages.push(ChatMessage::notice(format!(
                    "📋 message {role_label} copié ({} caractères)",
                    content.chars().count()
                )));
            }
        }
    }
}

/// Copie le dernier message assistant (raccourci Ctrl+Shift+C)
fn copy_last_assistant(app: &mut App) {
    if let Some(idx) = app.messages.iter().rposition(|m| m.role == "assistant") {
        copy_message_content(app, idx);
    }
}

fn toggle_mic(app: &mut App, ui_tx: &UnboundedSender<UiEvent>) {
    if !app.zc.on {
        app.zc.toggle_on();
    }
    if app.zc.is_recording() {
        app.zc.stop_rec();
        app.zc.state = crate::zerochan::State::Thinking;
        app.messages.push(ChatMessage::notice("🎤 transcription…"));
        let path = crate::zerochan::rec_path();
        let ui = ui_tx.clone();
        tokio::spawn(async move {
            match crate::zerochan::transcribe(&path).await {
                Ok(t) if !t.trim().is_empty() => {
                    let _ = ui.send(UiEvent::Voice(t));
                }
                Ok(_) => {
                    let _ = ui.send(UiEvent::Info("zero-chan : (rien entendu)".into()));
                }
                Err(e) => {
                    let _ = ui.send(UiEvent::Info(format!("zero-chan STT : {e}")));
                }
            }
        });
    } else if app.zc.start_rec() {
        app.messages.push(ChatMessage::notice(format!(
            "🎤 écoute… (re-clic ou {} s pour arrêter)",
            crate::zerochan::MAX_REC_SECS as u32
        )));
    } else {
        let detail = app.zc.last.clone();
        let message = if detail.trim().is_empty() {
            "zero-chan : micro indisponible".to_string()
        } else {
            format!("zero-chan : micro indisponible — {detail}")
        };
        app.messages.push(ChatMessage::notice(message));
    }
}

fn history_up(app: &mut App) {
    if app.history.is_empty() {
        return;
    }
    match app.hist_pos {
        None => {
            app.hist_draft = app.input.clone();
            app.hist_pos = Some(app.history.len() - 1);
        }
        Some(0) => {}
        Some(i) => app.hist_pos = Some(i - 1),
    }
    if let Some(i) = app.hist_pos {
        input_set(app, app.history[i].clone());
    }
}

fn history_down(app: &mut App) {
    match app.hist_pos {
        None => {}
        Some(i) if i + 1 < app.history.len() => {
            app.hist_pos = Some(i + 1);
            input_set(app, app.history[i + 1].clone());
        }
        Some(_) => {
            app.hist_pos = None;
            input_set(app, app.hist_draft.clone());
        }
    }
}

fn draw_footer(f: &mut Frame, area: Rect, app: &mut App) {
    // Barre de commandes (bas) : raccourcis clavier + boutons de vote à droite.
    // Fond sombre, touche en surbrillance (effet touche de clavier).
    let bg_dark = theme::background();
    let key = Style::default().fg(theme::accent()).bg(bg_dark);
    let txt = Style::default().fg(theme::dim()).bg(bg_dark);

    // F3 Read/Write : vert si écriture active, gris sinon.
    let f3 = if app.read_write {
        Style::default()
            .fg(theme::success())
            .bg(bg_dark)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::dim()).bg(bg_dark)
    };
    // F4 Code-exec : gris si désarmé ; vert si actif+sûr ; clignote rouge si
    // actif mais confirmation en attente (non sécurisée).
    let f4 = if !app.code_exec {
        Style::default().fg(theme::dim()).bg(bg_dark)
    } else if app.confirm_mode {
        let on = (app.anim_phase / 30).is_multiple_of(2);
        Style::default()
            .fg(if on { theme::danger() } else { theme::dim() })
            .bg(bg_dark)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme::success())
            .bg(bg_dark)
            .add_modifier(Modifier::BOLD)
    };

    let spans: Vec<Span> = vec![
        Span::styled(" F6 ", key),
        Span::styled(" chats ", txt),
        Span::styled(" F7 ", key),
        Span::styled(" poke ", txt),
        Span::styled(" ÉCHAP ", key),
        Span::styled(" stop ", txt),
        Span::styled(" ^C ", key),
        Span::styled(" quit ", txt),
        Span::styled(" F3 ", f3),
        Span::styled(" read/write ", txt),
        Span::styled(" F4 ", f4),
        Span::styled(" code-exec ", txt),
        Span::styled(" F5 ", key),
        Span::styled(" aide ", txt),
    ];

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(crate::vote::WIDTH)])
        .split(area);
    f.render_widget(Paragraph::new(Line::from(spans)), cols[0]);
    let (up, down) = crate::vote::draw(f, cols[1], app.vote_stars, app.vote_starred);
    app.btn_vote_up = up;
    app.btn_vote_down = down;
}

#[allow(dead_code)]
fn draw_footer_legacy(f: &mut Frame, area: Rect, app: &mut App) {
    let key = Style::default().fg(theme::chip_fg()).bg(theme::highlight());
    let txt = Style::default().fg(theme::dim());
    // État visible : `code_exec` lance de vraies commandes, l'écran doit dire
    // s'il est armé (c'était le trou de sécurité de l'audit).
    let rw = if app.read_write {
        Style::default().fg(theme::chip_fg()).bg(theme::warning())
    } else {
        txt
    };
    let exec = if app.code_exec {
        Style::default().fg(Color::Black).bg(theme::success())
    } else {
        // Désarmé : clignote jaune/rouge (~2 Hz) pour que ça se voie.
        let warn = (app.anim_phase / 30).is_multiple_of(2);
        Style::default().fg(theme::chip_fg()).bg(if warn {
            theme::warning()
        } else {
            theme::danger()
        })
    };
    let mut spans: Vec<Span> = Vec::new();
    // Cartouche de plan (thème paper) : la signature visuelle du thème, en tête
    // du pied de page. Les autres thèmes gardent le pied de page inchangé.
    if theme::active().id == "paper" {
        spans.push(Span::styled(
            " ⟐ PLAN ",
            Style::default().fg(theme::accent()),
        ));
        spans.push(Span::styled("ÉCH. 1:1 ", txt));
        spans.push(Span::styled("│ ", Style::default().fg(theme::border())));
    }
    spans.extend(vec![
        Span::styled(" F6 ", key),
        Span::styled(" Chats  ", txt),
        Span::styled(" F7 ", key),
        Span::styled(" Nudge  ", txt),
        Span::styled(" Esc ", key),
        Span::styled(" Stop  ", txt),
        Span::styled(" Ctrl+C ", key),
        Span::styled(" Exit  ", txt),
        Span::styled(" F3 ", key),
        Span::styled(" Read&Write  ", rw),
        Span::styled(" F4 ", key),
        Span::styled(" Code-exec  ", exec),
        Span::styled(" F5 ", key),
        Span::styled(" Aide  ", txt),
        Span::styled(" F10 ", key),
        Span::styled(" Mic  ", txt),
        Span::styled(" Ctrl+O ", key),
        Span::styled(" détail ", txt),
    ]);
    // Le vote (👍/👎) occupe la droite du pied de page : c'est le bas-droite
    // de l'écran principal. Les raccourcis gardent la place restante.
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(crate::vote::WIDTH)])
        .split(area);
    f.render_widget(Paragraph::new(Line::from(spans)), cols[0]);
    let (up, down) = crate::vote::draw(f, cols[1], app.vote_stars, app.vote_starred);
    app.btn_vote_up = up;
    app.btn_vote_down = down;
}

/// Invalide les vues indexées par position quand l'historique est remplacé.
fn reset_message_views(app: &mut App) {
    app.chat_cache.clear();
    app.card_cache.clear();
    app.chat_cache_len = usize::MAX;
    app.fingerprints.clear();
    app.card_by_msg.clear();
    app.block_ranges.clear();
}

#[allow(dead_code)]
fn estimate_tokens(app: &App) -> usize {
    // Le calcul parcourt tout l'historique : il est fait plusieurs fois par
    // frame (sidebar, statut). On mémorise le total de caractères jusqu'à ce
    // que l'historique change (nombre de messages, epoch ou dernier message).
    let last_len = app
        .messages
        .last()
        .and_then(|m| m.content.as_ref())
        .map_or(0, |c| c.len());
    let key = (app.messages.len(), app.history_epoch, last_len);
    let msgs = match app.tokens_cache.get() {
        Some((len, epoch, last, chars)) if (len, epoch, last) == key => chars,
        _ => {
            let chars: usize = app
                .messages
                .iter()
                .filter_map(|m| m.content.as_ref())
                .map(|c| c.chars().count())
                .sum();
            app.tokens_cache.set(Some((key.0, key.1, key.2, chars)));
            chars
        }
    };
    // Inclut le prompt système + les schémas d'outils (sinon l'input est sous-compté).
    let sys: usize = app.system.chars().count();
    (sys + msgs) / 4 + app.tools_tokens
}

/// Nombre maximal de lignes gardees dans le cache de rendu live.
/// Borne le cout du clone par frame et la taille du `Paragraph`.
const STREAM_LIVE_LINES: usize = 512;

/// Taille maximale de la queue (derniere ligne non terminee) rendue par frame.
const STREAM_TAIL_MAX: usize = 8 * 1024;

/// Empreinte FNV-1a des 64 premiers octets : detecte un remplacement du texte.
fn fp_head(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes().iter().take(64) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Cache de rendu incremental d'un texte qui ne fait que s'allonger.
///
/// Invariant : `lines` est le rendu de `text[..consumed]`, et `consumed` tombe
/// toujours sur une frontiere de ligne (`\n`). `wrap_text` decoupe ligne par
/// ligne, donc ce prefixe est independant du suffixe : on peut le reutiliser.
#[derive(Default)]
struct StreamCache {
    consumed: usize,
    head_fp: u64,
    lines: Vec<Line<'static>>,
    fence: Option<String>,
    first: bool,
    width: usize,
    prefix: String,
    dim_text: bool,
    /// Faux entre deux tours : force un re-rendu au prochain stream (version).
    active: bool,
}

/// Rend `text` en reutilisant le prefixe deja rendu dans `cache`.
fn render_stream_cached(
    cache: &mut StreamCache,
    prefix: &str,
    pcolor: Color,
    text: &str,
    w: usize,
    dim_text: bool,
) -> Vec<Line<'static>> {
    let head = fp_head(text);
    let stale = !cache.active
        || cache.consumed > text.len()
        || cache.width != w
        || cache.dim_text != dim_text
        || cache.prefix != prefix
        || (cache.consumed > 0 && cache.head_fp != head);
    if stale {
        cache.lines.clear();
        cache.consumed = 0;
        cache.fence = None;
        cache.first = true;
        cache.width = w;
        cache.dim_text = dim_text;
        cache.prefix.clear();
        cache.prefix.push_str(prefix);
        cache.head_fp = head;
        cache.active = true;
    }
    // Frontiere sure : dernier `\n` du texte non encore rendu.
    let safe = match text[cache.consumed..].rfind('\n') {
        Some(i) => cache.consumed + i + 1,
        None => cache.consumed,
    };
    if safe > cache.consumed {
        // Champs sortis avant l'emprunt mutable de `cache.lines`.
        let first = cache.first;
        let fence = cache.fence.take();
        let from = cache.consumed;
        // `safe` est *apres* le dernier `\n`. On retire ce `\n` final du
        // morceau rendu : sinon `wrap_text` (qui fait `split('\n')`) ajoute une
        // ligne vide parasite avant le segment en cours.
        let (first, fence) = push_block_state(
            &mut cache.lines,
            prefix,
            pcolor,
            &text[from..safe - 1],
            w,
            None,
            dim_text,
            first,
            fence,
        );
        cache.first = first;
        cache.fence = fence;
        cache.consumed = safe;
        if cache.lines.len() > STREAM_LIVE_LINES {
            let drop = cache.lines.len() - STREAM_LIVE_LINES;
            cache.lines.drain(..drop);
        }
    }
    let mut out = cache.lines.clone();
    // Le dernier segment (apres le dernier `\n`) est instable : il grandit a
    // chaque token. On le rend toujours, meme vide, pour egaler un rendu
    // complet (un `\n` final produit une derniere ligne vide).
    let tail = &text[cache.consumed..];
    let tail = if tail.len() > STREAM_TAIL_MAX {
        text_tail(tail, STREAM_TAIL_MAX)
    } else {
        tail
    };
    push_block_state(
        &mut out,
        prefix,
        pcolor,
        tail,
        w,
        None,
        dim_text,
        cache.first,
        cache.fence.clone(),
    );
    out
}

/// Dernier segment UTF-8 de `s` ne dépassant pas `max` octets.
fn text_tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Largeur en colonnes d'un texte (emoji = 2, combinants = 0).
fn text_width(s: &str) -> usize {
    // Fast-path : ASCII imprimable = 1 colonne par octet. On exclut les
    // contrôles (tabulation, etc.) dont la largeur Unicode n'est pas 1.
    if s.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
        return s.len();
    }
    use unicode_width::UnicodeWidthChar;
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Coupe un mot trop long pour la largeur, sans dépasser.
fn hard_wrap(word: &str, width: usize) -> Vec<String> {
    if width > 0 && word.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
        let mut out = Vec::with_capacity(word.len().div_ceil(width));
        let mut start = 0usize;
        while start < word.len() {
            let end = (start + width).min(word.len());
            out.push(word[start..end].to_string());
            start = end;
        }
        return out;
    }
    use unicode_width::UnicodeWidthChar;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0;
    for ch in word.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(ch);
        w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Découpe en lignes de largeur donnée, **aux espaces** quand c'est possible.
fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in s.split('\n') {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        // Cas dominant : la ligne tient telle quelle. On évite toute la
        // mécanique de tokens et les deux allocations par ligne.
        if text_width(raw) <= width {
            out.push(raw.trim_end().to_string());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for tok in raw.split_inclusive(' ') {
            let tw = text_width(tok);
            if cur_w + tw > width && cur_w > 0 {
                push_trimmed(&mut out, &mut cur);
                cur_w = 0;
            }
            if tw > width && cur.is_empty() {
                let mut parts = hard_wrap(tok, width);
                if let Some(last) = parts.pop() {
                    out.extend(parts);
                    cur_w = text_width(&last);
                    cur = last;
                }
            } else {
                cur.push_str(tok);
                cur_w += tw;
            }
        }
        push_trimmed(&mut out, &mut cur);
    }
    out
}

#[inline]
fn push_trimmed(out: &mut Vec<String>, cur: &mut String) {
    let end = cur.trim_end().len();
    cur.truncate(end);
    out.push(std::mem::take(cur));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_on_spaces() {
        let src = "Le manque est architectural, pas cosmétique.";
        let lines = wrap_text(src, 20);
        assert!(lines.iter().all(|l| text_width(l) <= 20), "{lines:?}");
        // Aucun mot coupé : recoller les lignes rend le texte d'origine.
        assert_eq!(lines.join(" "), src, "{lines:?}");
    }

    #[test]
    fn wrap_counts_emoji_as_two_columns() {
        let lines = wrap_text("### 🔴 4. Lecture de fichier non paginée", 20);
        assert!(
            lines.iter().all(|l| text_width(l) <= 20),
            "débordement: {lines:?}"
        );
    }

    #[test]
    fn expand_links_keeps_text_and_url() {
        assert_eq!(
            expand_links("voir [docs](https://x.y/z) ici"),
            "voir docs (https://x.y/z) ici"
        );
        assert_eq!(expand_links("pas de lien [x] ici"), "pas de lien [x] ici");
    }

    #[test]
    fn wrap_hard_splits_a_word_longer_than_width() {
        let lines = wrap_text("aaaaaaaaaaaaaaaaaaaaaa", 8);
        assert!(lines.iter().all(|l| text_width(l) <= 8));
        assert!(lines.len() >= 3);
    }

    /// App minimal pour les tests headless (rendu + clics).
    fn test_app() -> App {
        App {
            messages: vec![],
            input: String::new(),
            cursor: 0,
            should_quit: false,
            streaming: false,
            streaming_text: String::new(),
            stream_truncated: false,
            streaming_chars: 0,
            reasoning_text: String::new(),
            stream_cache: StreamCache::default(),
            reason_cache: StreamCache::default(),
            anim_phase: 0,
            scroll: 0,
            auto_scroll: false,
            max_scroll: 0,
            thinking: false,
            max_tokens: 0,
            temperature: 0.0,
            conversation: vec![],
            display_mark: 0,
            system: String::new(),
            base_system: String::new(),
            system_local: String::new(),
            stream_enabled: true,
            persona: None,
            all_tools: vec![],
            read_write: false,
            code_exec: false,
            provider_id: "local".into(),
            provider_name: "local".into(),
            base_url: String::new(),
            api_key: None,
            model: String::new(),
            active_endpoint: String::new(),
            forced_role: None,
            last_role: String::new(),
            roles_enabled: true,
            picker: None,
            wizard: None,
            provider_add: None,
            secret_mode: false,
            cg: None,
            pending_picker_target: None,
            task_view: None,
            pending_image: None,
            pending_image_name: None,
            vision_models: vec![],
            chat_rect: Rect::default(),
            chat_scroll: 0,
            block_ranges: vec![],
            chat_cache: std::collections::HashMap::new(),
            chat_cache_len: 0,
            card_cache: std::collections::HashMap::new(),
            fingerprints: Vec::new(),
            mode: crate::fun::Mode::Chat,
            radio: crate::fun::radio::Radio::new(),
            bintime: crate::fun::bintime::BinTime::new(),
            pong: crate::fun::pong::Pong::new(),
            side_mode: None,
            top: None,
            file: None,
            file_rect: Rect::default(),
            term: None,
            term_rect: Rect::default(),
            focus_panel: false,
            kb_auto: false,
            history: vec![],
            hist_pos: None,
            hist_draft: String::new(),
            zc: crate::zerochan::ZeroChan::new(),
            btn_0chan: None,
            btn_mic: None,
            vote_stars: None,
            vote_starred: None,
            btn_vote_up: None,
            btn_stop: None,
            btn_think: None,
            btn_vote_down: None,
            sel_anchor: None,
            sel_head: None,
            screen: vec![],
            chats_popup: None,
            chats_label_cache: std::cell::RefCell::new(ChatLabelCache::default()),
            context_window: 0,
            ctx_manual: false,
            tg: None,
            panel_rect: Rect::default(),
            last_key_event: None,
            whale: None,
            fun_registry: None,
            active_fun_module: None,
            fun_menu: false,
            fun_menu_sel: 0,
            zer0build_overlay: false,
            confirm_mode: false,
            session_writer: None,
            session_meta: None,
            session_last_tool_id: String::new(),
            session_lock: None,
            resume_notice: None,
            dirty: true,
            card_by_msg: std::collections::HashMap::new(),
            sidebar_scroll: 0,
            sidebar_max: 0,
            panel_h: None,
            panel_avail: 0,
            usage_logged_turn: false,
            model_pricing: None,
            session_cost: 0.0,
            live_turn_cost: 0.0,
            turn_input_tokens: 0,
            history_epoch: 0,
            turn_epoch: 0,
            tools_tokens: 0,
            focus_sidebar: false,
            sidebar_sel: 0,
            tokens_cache: std::cell::Cell::new(None),
        }
    }

    /// Régression : le menu ET les boutons de vote doivent rester cliquables.
    ///
    /// Le clic sur le menu ne doit pas être traité comme une sélection de texte,
    /// et le clic sur un pouce non plus. Avant, un clic upvote ouvrait un
    /// navigateur via un process enfant qui héritait de la console : la capture
    /// souris était perdue et AUCUN clic n'atteignait plus le TUI (menu
    /// compris). D'où `platform::open()` sans héritage de console et
    /// `platform::restore_mouse_capture()`.
    /// L'étape « Clé API » affichait un champ vide donc invisible : on ne
    /// savait pas où coller la clé. Le placeholder doit être rendu.
    #[test]
    fn wizard_api_key_step_shows_a_visible_field() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        wizard::start(&mut app, &tx, wizard::Step::ApiKey);
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let buf = term.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("Clé API"), "titre absent: {text}");
        assert!(
            text.contains("colle le mot de passe") || text.contains("colle ta clé"),
            "champ de saisie invisible: {text}"
        );
        assert!(
            text.contains("Tape ou colle la clé"),
            "pied de page inadapté: {text}"
        );
    }

    #[tokio::test]
    async fn clicks_on_vote_do_not_select_text() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let up = app.btn_vote_up.expect("pas de zone upvote");
        let down = app.btn_vote_down.expect("pas de zone downvote");
        assert!(up.x > 60, "upvote pas à droite : {up:?}");
        assert!(down.x > up.x, "downvote pas après upvote");
        handle_input(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: up.x,
                row: up.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
            &tx,
        );
        assert!(
            app.sel_anchor.is_none(),
            "le clic sur l'upvote a été traité comme une sélection de texte"
        );
    }

    #[test]
    fn fast_repeated_keys_are_not_dropped() {
        // Régression : la déduplication des `Press` (< 50 ms) perdait la moitié
        // des lettres doublées (« deepseek » → « depsek », « llama » → « lama »).
        // Les caractères saisis dans la barre de chat ne sont plus dédupliqués.
        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        for ch in "deepseek".chars() {
            handle_input(
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )),
                &mut app,
                &tx,
            );
        }
        assert_eq!(app.input, "deepseek");

        app.input.clear();
        app.cursor = 0;
        for ch in "llama".chars() {
            handle_input(
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )),
                &mut app,
                &tx,
            );
        }
        assert_eq!(app.input, "llama");
    }

    #[test]
    fn tool_diffs_are_coloured_by_prefix() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let diff = "Remplacement effectué dans src/x.rs (+1 / -1)\n\
                    ```diff\n\
                    @@ -1,3 +1,3 @@\n   un();\n-  deux();\n+  deux_modified();\n   trois();\n\
                    ```";
        let mut app = test_app();
        app.messages.push(crate::agent::history::ChatMessage {
            role: "tool".into(),
            content: Some(diff.into()),
            tool_calls: None,
            tool_call_id: None,
            image: None,
            expanded: true,
        });
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();

        // On cherche la cellule du préfixe `+` / `-` et sa couleur.
        let mut plus = None;
        let mut minus = None;
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            if row.contains("+  deux_modified") {
                plus = Some(x_of(&buf, y, '+'));
            }
            if row.contains("-  deux") {
                minus = Some(x_of(&buf, y, '-'));
            }
        }
        let plus = plus.expect("ligne ajoutée absente du rendu");
        let minus = minus.expect("ligne retirée absente du rendu");
        assert_eq!(
            buf[(plus.0, plus.1)].fg,
            theme::success(),
            "la ligne `+` doit être en vert"
        );
        assert_eq!(
            buf[(minus.0, minus.1)].fg,
            theme::danger(),
            "la ligne `-` doit être en rouge"
        );
    }

    /// Vérification visuelle (ignorée en CI) : imprime le rendu d'un diff.
    #[test]
    #[ignore]
    fn dump_tool_diff() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let diff = "Remplacement effectué dans src/agent/turn.rs (+4 / -2) (36.2 Ko, 1096 lignes) (sauvegarde : turn.rs.zer0.bak)\n\
```diff\n\
@@ -58,8 +58,10 @@\n   options: ChatOptions,\n   ui: UnboundedSender<UiEvent>,\n ) {\n\
-      crate::cancel::clear();\n-      run_turn_budgeted(\n\
+      // B5 : le drapeau n'est remis à zéro QUE pour un tour de haut niveau.\n\
+      // Les sous-agents 0box ne l'effacent plus.\n\
+      crate::cancel::clear();\n+      run_turn_budgeted(\n   endpoints, system\n}\n```";
        let mut app = test_app();
        app.messages.push(crate::agent::history::ChatMessage {
            role: "tool".into(),
            content: Some(diff.into()),
            tool_calls: None,
            tool_call_id: None,
            image: None,
            expanded: true,
        });
        let mut term = Terminal::new(TestBackend::new(96, 26)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            if !row.trim().is_empty() {
                println!("{row}");
            }
        }
    }

    /// Colonne de la première occurrence de `ch` sur la ligne `y`.
    fn x_of(buf: &ratatui::buffer::Buffer, y: u16, ch: char) -> (u16, u16) {
        for x in 0..buf.area.width {
            if buf[(x, y)].symbol().contains(ch) {
                return (x, y);
            }
        }
        (0, y)
    }

    #[test]
    fn theme_arguments_are_parsed_without_touching_the_config() {
        assert_eq!(parse_theme_cmd(""), ThemeCmd::Menu);
        assert_eq!(parse_theme_cmd("list"), ThemeCmd::Menu);
        assert_eq!(parse_theme_cmd("ghost"), ThemeCmd::Apply("ghost".into()));
        assert_eq!(
            parse_theme_cmd("paper default"),
            ThemeCmd::SetDefault("paper".into())
        );
        assert_eq!(
            parse_theme_cmd("castle set"),
            ThemeCmd::SetDefault("castle".into())
        );
        // `/theme default` (sans nom) = revenir au défaut, pas l'appliquer.
        assert_eq!(parse_theme_cmd("default"), ThemeCmd::Reset);
        assert_eq!(parse_theme_cmd("reset"), ThemeCmd::Reset);
    }

    #[test]
    fn whale_triggers_on_a_deepseek_model_change() {
        let mut app = test_app();
        app.model = "openai/gpt-4o".into();
        whale_on_model_change(&mut app, "openai/gpt-4o-mini");
        assert!(app.whale.is_none(), "gpt ne doit rien déclencher");

        app.model = "deepseek/deepseek-chat".into();
        whale_on_model_change(&mut app, "openai/gpt-4o");
        assert!(app.whale.is_some(), "deepseek doit déclencher l'animation");

        // Même modèle re-sélectionné : pas de rejeu.
        app.whale = None;
        whale_on_model_change(&mut app, "deepseek/deepseek-chat");
        assert!(app.whale.is_none(), "pas de rejeu pour le même modèle");
    }

    #[test]
    fn whale_overlay_is_painted_by_the_full_draw() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        // 55 % de la durée : l'apex, donc la baleine hors de l'eau.
        app.whale = Some(whale::Whale::from_start(
            std::time::Instant::now() - whale::DURATION.mul_f32(0.55),
        ));
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("deepseek"), "titre de l'overlay absent");
        assert!(
            text.contains('▀') || text.contains('▄') || text.contains('█'),
            "baleine absente du rendu"
        );
    }

    /// Régression : un menu `/fun` ouvert (side-mode, aucun module actif) doit
    /// s'afficher. Avant le fix, le bloc side-mode ignorait `Mode::Fun` quand
    /// aucun module n'était actif → l'écran se vidait au lieu d'afficher le menu.
    #[test]
    fn fun_menu_draws_in_side_mode_when_no_module_is_active() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        app.side_mode = Some(crate::fun::Mode::Fun);
        app.fun_menu = true;
        app.focus_panel = true;
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(
            text.contains("Modules fun dynamiques"),
            "menu /fun absent du rendu: {text}"
        );
    }

    #[test]
    fn pageup_disables_auto_scroll() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        app.max_scroll = 100;
        app.scroll = 50;
        app.auto_scroll = true;
        app.chat_rect = Rect::new(0, 0, 80, 20);
        let ev = Event::Key(KeyEvent {
            code: KeyCode::PageUp,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        handle_input(ev, &mut app, &tx);
        assert!(!app.auto_scroll, "PageUp désactive l'auto-scroll");
        assert!(app.scroll < 50, "PageUp remonte de 10 lignes");
    }

    #[test]
    fn selection_is_linear_not_a_rectangle() {
        // Écran : 3 lignes de 10 colonnes.
        let scr: Vec<String> = vec![
            "0123456789".into(),
            "abcdefghij".into(),
            "ABCDEFGHIJ".into(),
        ];
        // De (8,0) à (2,2) : avant, le rectangle x=2..=8 × y=0..=2 donnait
        // « 23456789\ncdefghi\nCDEFGHI ». En linéaire : fin de la 1ʳᵉ ligne,
        // ligne du milieu entière, début de la dernière.
        assert_eq!(selection_text(&scr, (8, 0), (2, 2)), "89\nabcdefghij\nABC");
        // Même sélection, glissée en sens inverse (bas→haut, droite→gauche).
        assert_eq!(selection_text(&scr, (2, 2), (8, 0)), "89\nabcdefghij\nABC");
        // Une seule ligne : seulement le segment, pas la ligne entière.
        assert_eq!(selection_text(&scr, (3, 1), (6, 1)), "defg");
        // Simple clic sans glisser : rien (avant : 1 caractère copié).
        assert_eq!(selection_text(&scr, (4, 1), (4, 1)), "");
    }

    /// B5 : le message de fin de débat doit dire la vérité sur une interruption.
    #[test]
    fn debate_end_message_is_honest_about_interruption() {
        let stopped = debate_end_message(true, 1, 3);
        assert!(stopped.contains("interrompu"), "{stopped}");
        assert!(stopped.contains("1/3"), "{stopped}");
        assert!(!stopped.contains("✅"), "{stopped}");
        assert!(!stopped.contains("terminé"), "{stopped}");

        let done = debate_end_message(false, 3, 3);
        assert!(done.contains("terminé"), "{done}");
        assert!(done.contains("3/3"), "{done}");
        assert!(!done.contains("interrompu"), "{done}");
    }

    /// B5 : `/stop` pendant un débat doit être ACCEPTÉ (avant, `streaming`
    /// restait faux et `/stop` répondait « Rien à interrompre. »).
    #[tokio::test]
    async fn stop_is_accepted_while_a_debate_runs() {
        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::cancel::clear();

        // Avant le débat : rien à interrompre, et le drapeau ne bouge pas.
        handle_command(&mut app, "/stop", &tx);
        assert!(!crate::cancel::is_cancelled(), "drapeau posé sans débat");

        // Pendant le débat : `cmd_0box` doit armer `streaming`.
        cmd_0box(&mut app, &["sujet de test"], &tx);
        assert!(
            app.streaming,
            "cmd_0box n'arme pas `streaming` : /stop répondra « Rien à interrompre. »"
        );
        handle_input(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )),
            &mut app,
            &tx,
        );
        assert!(
            crate::cancel::is_cancelled(),
            "Échap ignoré alors qu'un débat tourne"
        );
        assert!(!app.should_quit, "Échap ne doit pas quitter l'application");

        // Fin de débat : la TUI doit se débloquer.
        handle_ui(UiEvent::DebateEnd { cancelled: true }, &mut app);
        assert!(!app.streaming, "streaming non remis à false après le débat");
        crate::cancel::clear();
    }

    #[test]
    fn escape_closes_views_and_quit_still_exits() {
        let mut app = test_app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let esc = || {
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            ))
        };
        handle_input(esc(), &mut app, &tx);
        assert!(!app.should_quit);
        assert!(app
            .messages
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("Rien"));

        open_command_palette(&mut app);
        assert!(app.picker.is_some());
        handle_input(esc(), &mut app, &tx);
        assert!(app.picker.is_none());
        assert!(!app.should_quit);

        app.chats_popup = Some((vec![], 0));
        handle_input(esc(), &mut app, &tx);
        assert!(app.chats_popup.is_none());
        assert!(!app.should_quit);

        app.side_mode = Some(crate::fun::Mode::BinTime);
        app.focus_panel = true;
        handle_input(esc(), &mut app, &tx);
        assert!(app.side_mode.is_none());
        assert!(!app.should_quit);

        handle_command(&mut app, "/quit", &tx);
        assert!(app.should_quit);
    }

    #[test]
    fn parse_ctx_units() {
        assert_eq!(parse_ctx("1M"), Some(1_000_000));
        assert_eq!(parse_ctx("1.5M"), Some(1_500_000));
        assert_eq!(parse_ctx("200k"), Some(200_000));
        assert_eq!(parse_ctx(" 128000 "), Some(128_000));
        assert_eq!(parse_ctx("abc"), None);
    }

    #[test]
    fn known_context_models() {
        assert_eq!(known_context("moonshotai/kimi-k3"), Some(1_000_000));
        assert_eq!(known_context("gemini-3.5-flash-lite"), Some(1_000_000));
        assert_eq!(known_context("claude-3-opus"), Some(200_000));
        assert_eq!(known_context("gpt-4o-mini"), Some(128_000));
        assert_eq!(known_context("qwen3-coder"), Some(128_000));
        assert_eq!(known_context("some-unknown-model"), None);
    }

    #[test]
    fn ctx_window_format() {
        assert_eq!(ctx_window_label(1_000_000), "1.0M");
        assert_eq!(ctx_window_label(2_000_000), "2.0M");
        assert_eq!(ctx_window_label(200_000), "200k");
        assert_eq!(ctx_window_label(128_000), "128k");
        assert_eq!(ctx_window_label(500), "500");
    }

    #[test]
    fn compose_system_appends_the_persona() {
        assert_eq!(compose_system("BASE", None), "BASE");
        let with = compose_system("BASE", Some(("zero-vamp", "Tu es un vampire.")));
        assert!(with.starts_with("BASE"));
        assert!(with.contains("## Persona : zero-vamp"));
        assert!(with.contains("Tu es un vampire."));
    }

    #[test]
    fn palette_commit_keeps_the_typed_text() {
        assert_eq!(palette_text("whoami"), "/whoami");
        assert_eq!(palette_text("  whoami  "), "/whoami");
        assert_eq!(palette_text(""), "/");
    }

    #[test]
    fn theme_menu_lists_every_palette_with_previews() {
        let items = theme_items(theme::ALL[0]);
        assert_eq!(items.len(), theme::ALL.len());
        assert!(items.iter().any(|item| item.id == "noir-rouge"));
        assert!(items.iter().all(|item| item.swatches.len() >= 5));
        assert!(items
            .iter()
            .find(|item| item.id == "ghost")
            .unwrap()
            .note
            .contains("actif"));
    }

    #[test]
    fn wrap_text_behavior() {
        assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_text("ab\ncd", 10), vec!["ab", "cd"]);
        assert_eq!(wrap_text("héllo", 2).len(), 3); // comptage par caractères
    }

    #[test]
    fn fmt_time_epochs() {
        assert_eq!(fmt_time(0), "1970-01-01 00:00");
        assert_eq!(fmt_time(1_000_000_000), "2001-09-09 01:46");
    }

    #[test]
    fn wrap_cursor_positions() {
        let (l, r, c) = wrap_with_cursor("abcdef", 3, 4);
        assert_eq!(l, vec!["abc", "def"]);
        assert_eq!((r, c), (1, 1));
        let (_, r, c) = wrap_with_cursor("abc", 3, 3);
        assert_eq!((r, c), (0, 3));
        let (_, r, c) = wrap_with_cursor("a\nb", 10, 0);
        assert_eq!((r, c), (0, 0));
    }

    #[test]
    fn wheel_up_stops_auto_scroll_and_clamps() {
        assert_eq!(super::wheel_scroll(10, 50, true), (7, false));
        assert_eq!(super::wheel_scroll(2, 50, true), (0, false));
    }

    #[test]
    fn wheel_down_clamps_and_reactivates_follow_at_bottom() {
        assert_eq!(super::wheel_scroll(10, 50, false), (13, false));
        assert_eq!(super::wheel_scroll(49, 50, false), (50, true));
        assert_eq!(super::wheel_scroll(50, 50, false), (50, true));
    }

    #[test]
    fn tool_call_summary_hides_full_file_content() {
        let args = serde_json::json!({
            "command": "create",
            "path": "/tmp/x.py",
            "file_text": "ligne1\nligne2\nligne3\nligne4"
        })
        .to_string();
        let s = super::summarize_tool_call("text_editor", &args);
        assert!(s.contains("create"));
        assert!(s.contains("/tmp/x.py"));
        assert!(s.contains("4 lignes"));
        assert!(
            !s.contains("ligne1"),
            "le contenu ne doit pas apparaître : {s}"
        );
    }

    #[test]
    fn tool_call_summary_keeps_only_the_first_line() {
        let args = serde_json::json!({ "command": "python3 - <<'EOF'\nprint(1)\nEOF" }).to_string();
        // Une commande multi-lignes garde sa première ligne ET le compte des
        // lignes restantes : la première ligne seule ne dit rien d'un heredoc.
        assert_eq!(
            super::summarize_tool_call("code_exec", &args),
            "python3 - <<'EOF'  (+2 ligne(s))"
        );
    }

    #[test]
    fn tool_call_summary_truncates_long_lines() {
        let args = serde_json::json!({ "query": "x".repeat(300) }).to_string();
        let s = super::summarize_tool_call("web_search", &args);
        assert!(
            s.chars().count() <= 101,
            "trop long : {}",
            s.chars().count()
        );
    }

    #[test]
    fn block_at_maps_a_line_to_its_message() {
        let ranges = [(10u16, 14u16, 3usize), (20, 25, 7)];
        assert_eq!(super::block_at(&ranges, 10), Some(3));
        assert_eq!(super::block_at(&ranges, 12), Some(3));
        assert_eq!(super::block_at(&ranges, 15), None);
        assert_eq!(super::block_at(&ranges, 22), Some(7));
        assert_eq!(super::block_at(&[], 0), None);
    }

    #[test]
    fn confirm_modal_rect_stays_inside_area() {
        for (w, h) in [(2u16, 2u16), (4, 3), (10, 5), (40, 14), (120, 40)] {
            let area = Rect::new(5, 7, w, h);
            let r = super::confirm_modal_rect(area);
            assert!(r.width <= area.width, "{w}x{h}: {r:?}");
            assert!(r.height <= area.height, "{w}x{h}: {r:?}");
            assert!(r.x >= area.x && r.x + r.width <= area.x + area.width);
            assert!(r.y >= area.y && r.y + r.height <= area.y + area.height);
            assert!(r.width > 0 && r.height > 0);
        }
    }

    #[test]
    fn reset_message_views_clears_indexed_views() {
        let mut app = test_app();
        app.chat_cache.insert((0, 10, 0), Vec::new());
        app.block_ranges.push((0, 1, 0));
        app.card_by_msg.insert(
            0,
            cards::ToolCard::new("m0", "Lire", "x", risk::RiskLevel::ReadOnly),
        );
        super::reset_message_views(&mut app);
        assert!(app.chat_cache.is_empty());
        assert!(app.block_ranges.is_empty());
        assert!(app.card_by_msg.is_empty());
        assert_eq!(app.chat_cache_len, usize::MAX);
    }

    #[test]
    fn live_cost_updates_during_streaming_and_usage() {
        let mut app = test_app();
        app.model_pricing = Some((0.000001, 0.000002));
        app.turn_input_tokens = 1_000;
        app.streaming = true;

        super::handle_ui(UiEvent::Token("abcd".into()), &mut app);
        assert_eq!(app.streaming_chars, 4);
        assert_eq!(app.streaming_text, "abcd");
        // 1 000 tokens d'entrée + 1 token de sortie estimé.
        assert!((app.live_turn_cost - 0.001002).abs() < 1e-9);

        super::handle_ui(
            UiEvent::Usage {
                input: 1_000,
                output: 1,
                cached: 0,
                cost: 0.0011,
            },
            &mut app,
        );
        assert!((app.session_cost - 0.0011).abs() < 1e-9);
        assert_eq!(app.live_turn_cost, 0.0);
        assert!(app.usage_logged_turn);
    }

    /// Bug corrige : `session_cost` doit se cumuler dans `meta.json`, sinon
    /// la reprise repart de zero et le montant "session" ne cumule plus.
    #[test]
    fn usage_cost_is_persisted_to_session_meta() {
        let mut app = test_app();
        let mut meta = crate::session::SessionMeta {
            schema_version: 1,
            id: "sess_test_cost".into(),
            created_at: "t".into(),
            updated_at: "t".into(),
            ended_at: None,
            end_reason: crate::session::EndReason::Clean,
            workspace: "w".into(),
            branch: String::new(),
            user: "u".into(),
            safe_mode: false,
            model: "m".into(),
            tool_call_count: 0,
            message_count: 0,
            bytes_transcript: 0,
            cost_usd: 0.0,
            tags: vec![],
        };
        super::persist_session_cost(&mut app, 0.5);
        // Pas de meta attachee : appels sans effet, pas de panique.
        assert_eq!(app.session_cost, 0.0);

        app.session_meta = Some(meta.clone());
        super::persist_session_cost(&mut app, 0.25);
        meta = app.session_meta.clone().unwrap();
        assert!((meta.cost_usd - 0.25).abs() < 1e-12);

        super::persist_session_cost(&mut app, 0.25);
        meta = app.session_meta.clone().unwrap();
        assert!(
            (meta.cost_usd - 0.5).abs() < 1e-12,
            "le cout doit s'accumuler, pas s'ecraser : {}",
            meta.cost_usd
        );

        // Un delta nul ou negatif ne doit rien changer.
        super::persist_session_cost(&mut app, 0.0);
        meta = app.session_meta.clone().unwrap();
        assert!((meta.cost_usd - 0.5).abs() < 1e-12);
    }

    /// Bug corrige : au-dela de `STREAM_CAP`, le texte n'est plus stocke mais
    /// la troncature doit etre SIGNALEE, jamais silencieuse.
    #[test]
    fn overflow_past_stream_cap_is_not_silent() {
        let mut app = test_app();
        app.model_pricing = Some((0.0, 0.0));
        app.streaming_text = "a".repeat(super::STREAM_CAP);
        super::handle_ui(UiEvent::Token("cache".into()), &mut app);
        assert!(app.stream_truncated, "le drapeau de troncature doit lever");
        assert!(
            app.streaming_text.contains("stream tronque"),
            "la perte doit etre visible dans le texte"
        );
        // Un second depassement n'ajoute pas une deuxieme marque.
        let before = app.streaming_text.len();
        super::handle_ui(UiEvent::Token("encore".into()), &mut app);
        assert_eq!(app.streaming_text.len(), before);
    }

    /// Bug corrige : un tour dont le tampon est vide ne doit pas produire une
    /// carte `assistant` muette — on retombe sur `full`.
    #[test]
    fn empty_stream_falls_back_to_full_history() {
        let mut app = test_app();
        app.streaming = true;
        app.streaming_text.clear();
        let full = vec![crate::agent::history::ChatMessage::assistant(
            "texte venu de full".to_string(),
            vec![],
        )];
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        super::apply_ui(UiEvent::TurnComplete(full), &mut app, &tx);
        let assistant = app
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .expect("un message assistant doit etre present");
        assert_eq!(
            assistant.content.as_deref(),
            Some("texte venu de full"),
            "le tampon vide doit etre rattrape par `full`"
        );
    }

    #[test]
    fn streaming_chars_matches_unicode_text() {
        let mut app = test_app();
        app.model_pricing = Some((0.0, 0.0));
        for part in ["aé", "🦀", "xyz"] {
            super::handle_ui(UiEvent::Token(part.into()), &mut app);
        }
        assert_eq!(app.streaming_chars, app.streaming_text.chars().count());
        assert_eq!(app.streaming_chars, 6);
    }

    #[test]
    fn error_clears_streaming_text_and_counter() {
        let mut app = test_app();
        app.model_pricing = Some((0.0, 0.0));
        super::handle_ui(UiEvent::Token("abc".into()), &mut app);
        assert_eq!(app.streaming_chars, 3);
        super::handle_ui(UiEvent::Error("boom".into()), &mut app);
        assert!(app.streaming_text.is_empty());
        assert_eq!(app.streaming_chars, 0);
    }

    #[test]
    fn fingerprint_cache_tracks_expanded_and_needs_invalidation_on_same_len() {
        let mut cache = Vec::new();
        let m = ChatMessage::user("abcd");
        let h1 = super::fingerprint_cached(&mut cache, 0, &m);
        assert_eq!(h1, super::fingerprint_cached(&mut cache, 0, &m));

        let mut expanded = m.clone();
        expanded.expanded = true;
        let h2 = super::fingerprint_cached(&mut cache, 0, &expanded);
        assert_ne!(h1, h2);

        // Même longueur, contenu différent : sans invalidation explicite, le
        // cache ne peut pas le détecter (même état `expanded`).
        let mut same_len = ChatMessage::user("abce");
        same_len.expanded = true;
        let h3 = super::fingerprint_cached(&mut cache, 0, &same_len);
        assert_eq!(h3, h2);
        cache[0] = None;
        let h4 = super::fingerprint_cached(&mut cache, 0, &same_len);
        assert_ne!(h3, h4);
    }

    #[test]
    #[ignore]
    fn bench_wrap_text() {
        use std::hint::black_box;
        use std::time::Instant;

        let text = "ligne de texte normale avec des mots et du code x = 42;\n".repeat(400);
        let unicode = "ligne accentuée avec des mots et des emojis 🦀✨ répétés\n".repeat(400);
        for (name, s) in [("ascii", &text), ("unicode", &unicode)] {
            let t = Instant::now();
            let mut sink = 0usize;
            for _ in 0..2_000 {
                sink += super::wrap_text(black_box(s), 80).len();
            }
            eprintln!(
                "wrap_text {name}: {:?} for 2000 iterations ({} bytes, sink={sink})",
                t.elapsed(),
                s.len()
            );
        }
    }

    #[test]
    fn chat_window_garde_la_selection_visible() {
        assert_eq!(super::chat_window(0, 0, 20), (0, 0));
        assert_eq!(super::chat_window(10, 5, 20), (0, 10));

        let (s, e) = super::chat_window(1000, 500, 20);
        assert!(s <= 500 && 500 < e);
        assert_eq!(e - s, 20);

        let (s, e) = super::chat_window(1000, 999, 20);
        assert_eq!(e, 1000);
        assert_eq!(e - s, 20);

        assert_eq!(super::chat_window(1000, 0, 20), (0, 20));
    }

    #[test]
    fn chat_label_identifies_active_and_archives() {
        use std::path::Path;
        assert_eq!(
            super::chat_label(Path::new("conversation.jsonl")),
            "● Session active"
        );
        assert!(super::chat_label(Path::new("conversation_1700000000.jsonl")).starts_with('🕒'));
        assert!(super::chat_label(Path::new("conversation_abc.jsonl")).starts_with('📁'));
    }

    /// Texte de chaque ligne : la mise en forme (couleurs) ne doit pas masquer
    /// une difference de decoupage.
    fn line_texts(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// Rend un texte en une passe : reference du test differentiel.
    fn render_one_shot(text: &str, prefix: &str, w: usize, dim: bool) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        push_block_state(
            &mut out,
            prefix,
            theme::accent(),
            text,
            w,
            None,
            dim,
            true,
            None,
        );
        out
    }

    /// Corpus 24.8 (verification) : le rendu incremental doit egaler, ligne
    /// pour ligne, un rendu complet du meme buffer, pour toute croissance.
    #[test]
    fn incremental_stream_render_matches_one_shot() {
        let prefix = " \u{1f5b3} ";
        let w = 34;
        let full = "# Titre\nligne avec **gras**, `code` et un [lien](https://x.y)\n\
                    ```diff\n+ ajout\n- retrait\n```\nfin sans retour final";
        let mut cache = StreamCache::default();
        let mut text = String::new();
        for ch in full.chars() {
            text.push(ch);
            let got = render_stream_cached(&mut cache, prefix, theme::accent(), &text, w, false);
            let want = render_one_shot(&text, prefix, w, false);
            assert_eq!(
                line_texts(&got),
                line_texts(&want),
                "divergence a {} octets",
                text.len()
            );
        }
    }

    /// Corpus 19.163/166 (cle versionnee) : entre deux tours, le cache doit
    /// repartir de zero meme si les 64 premiers octets sont identiques.
    #[test]
    fn idle_resets_the_stream_cache_even_with_the_same_head() {
        let prefix = " \u{1f5b3} ";
        let w = 40;
        let mut cache = StreamCache::default();
        let shared = "IDENTIQUE\n".repeat(10); // 100 octets communs
        let first = format!("{shared}premier tour A\n");
        let _ = render_stream_cached(&mut cache, prefix, theme::accent(), &first, w, false);
        assert_eq!(fp_head(&first), fp_head(&format!("{shared}autre")));

        // Fin de tour : draw_chat marque le cache inactif.
        cache.active = false;

        let second = format!("{shared}second tour B different\n");
        let got = render_stream_cached(&mut cache, prefix, theme::accent(), &second, w, false);
        let want = render_one_shot(&second, prefix, w, false);
        assert_eq!(
            line_texts(&got),
            line_texts(&want),
            "le cache a reutilise le prefixe d'un tour precedent"
        );
    }

    /// Corpus 19.164 / 24.7 (borne + fenetre) : au-dela de STREAM_LIVE_LINES,
    /// la fenetre gardee doit etre exactement la queue d'un rendu complet.
    #[test]
    fn stream_window_keeps_the_same_tail_as_a_full_render() {
        let prefix = " \u{1f5b3} ";
        let w = 60;
        let mut cache = StreamCache::default();
        let mut text = String::new();
        for i in 0..(STREAM_LIVE_LINES + 120) {
            text.push_str(&format!("ligne {i}\n"));
        }
        let got = line_texts(&render_stream_cached(
            &mut cache,
            prefix,
            theme::accent(),
            &text,
            w,
            false,
        ));
        let want = line_texts(&render_one_shot(&text, prefix, w, false));
        // +1 : le segment final (vide ici, le texte finit par `\n`).
        assert!(got.len() <= STREAM_LIVE_LINES + 1);
        assert_eq!(got.as_slice(), &want[want.len() - got.len()..]);
    }

    /// Mesure le coût de `draw` sur un historique long.
    /// Lancer : `cargo test --release bench_draw_chat -- --nocapture`
    #[test]
    fn bench_draw_chat() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;

        let mut app = test_app();
        // 250 messages d'environ 200 caractères, mélange user/assistant/tool.
        for i in 0..250 {
            let body = format!(
                "Message {i}. {}",
                "Le cache incrémental évite de re-rendre tout l'historique. ".repeat(3)
            );
            let m = match i % 3 {
                0 => ChatMessage::user(body),
                1 => ChatMessage::assistant(body, vec![]),
                _ => ChatMessage::tool_result(format!("call_{i}"), body),
            };
            app.messages.push(m);
        }

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        // Warmup : la premiere frame paie les caches a froid (corpus 24.8).
        term.draw(|f| draw(f, &mut app)).unwrap();

        // Passe A : historique figé. Après la 1re frame, tout doit venir du cache.
        let mut a = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            term.draw(|f| draw(f, &mut app)).unwrap();
            a.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        let misses = app.chat_cache.len();

        // Passe B : un message ajouté par frame (simule le stream).
        let mut b = Vec::new();
        for i in 0..20 {
            app.messages.push(ChatMessage::user(format!("live {i}")));
            let t = Instant::now();
            term.draw(|f| draw(f, &mut app)).unwrap();
            b.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        let stat = |v: &[f64]| {
            let mut s = v.to_vec();
            s.sort_by(|x, y| x.partial_cmp(y).unwrap());
            let n = s.len().max(1) as f64;
            let mean = s.iter().sum::<f64>() / n;
            let sd = (s.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
            (s[0], s[s.len() / 2], s[s.len() - 1], sd)
        };
        let (a0, am, a9, asd) = stat(&a);
        let (b0, bm, b9, bsd) = stat(&b);
        println!(
            "BENCH fige  : min {a0:.1} | med {am:.1} | max {a9:.1} | sd {asd:.1} ms | entrees cache {misses}"
        );
        println!("BENCH stream: min {b0:.1} | med {bm:.1} | max {b9:.1} | sd {bsd:.1} ms");

        // Passe C : le cas réel du log — streaming actif, texte live volumineux.
        app.streaming = true;
        app.streaming_text = "ligne de réponse en cours de génération\n".repeat(30_000);
        app.reasoning_text = "réflexion interne\n".repeat(10_000);
        // La 1re frame rend le buffer complet une fois (cout unique) : on la
        // mesure a part, puis on mesure le regime etabli (cache chaud).
        let t_first = Instant::now();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let first_ms = t_first.elapsed().as_secs_f64() * 1000.0;
        let mut c = Vec::new();
        for i in 0..20 {
            app.streaming_text.push_str(&format!("token {i}\n"));
            let t = Instant::now();
            term.draw(|f| draw(f, &mut app)).unwrap();
            c.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        let (c0, cm, c9, csd) = stat(&c);
        println!(
            "BENCH live  : min {c0:.1} | med {cm:.1} | max {c9:.1} | sd {csd:.1} ms | 1re frame {first_ms:.1} ms | texte {} o",
            app.streaming_text.len()
        );
        println!("BENCH msgs  : {}", app.messages.len());

        // Garde-fou : le cache doit couvrir l'historique figé.
        assert!(misses > 0, "cache vide : l'invalidation ne fonctionne pas");
    }

    /// Texte de l'ecran (toutes les cellules), pour les tests de rendu.
    fn buffer_text(term: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    /// Virtualisation : seule la fenetre visible est rendue. En bas, le dernier
    /// message et le bloc outil sont visibles ; en haut, le premier l'est.
    #[test]
    fn virtual_chat_renders_only_the_visible_window() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        for i in 0..300 {
            let body = format!("MARQUEUR{i:03} {}", "ligne de contenu repetee ".repeat(3));
            app.messages.push(ChatMessage::user(body));
        }
        let tool_idx = app.messages.len();
        app.messages.push(ChatMessage::tool_result(
            "call_x".to_string(),
            "SORTIE_OUTIL\nligne2\nligne3\nligne4\nligne5".to_string(),
        ));

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // Bas (auto-scroll) : derniers messages + bloc outil visibles.
        app.auto_scroll = true;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(&term);
        assert!(
            text.contains("MARQUEUR299"),
            "dernier message absent: {text}"
        );
        assert!(
            !text.contains("MARQUEUR000"),
            "le premier ne doit pas etre visible"
        );
        assert!(app.max_scroll > 0, "historique long: scroll attendu");
        assert!(
            app.block_ranges.iter().any(|(_, _, i)| *i == tool_idx),
            "le bloc outil visible doit rester cliquable"
        );

        // Haut : premier message visible, dernier absent.
        app.auto_scroll = false;
        app.scroll = 0;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let text = buffer_text(&term);
        assert!(
            text.contains("MARQUEUR000"),
            "premier message absent: {text}"
        );
        assert!(
            !text.contains("MARQUEUR299"),
            "le dernier ne doit pas etre visible"
        );
    }

    /// Mesure un `draw` realiste en streaming : historique long + gros buffer
    /// live. Sert a isoler le cout du cache de stream dans draw_chat.
    /// Lancer : `cargo test --release bench_stream_draw -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_stream_draw() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;

        let mut app = test_app();
        for i in 0..300 {
            app.messages.push(ChatMessage::user(format!(
                "Message {i} {}",
                "contenu de test repete. ".repeat(4)
            )));
        }
        app.streaming = true;
        app.streaming_text = "ligne de reponse en cours de generation\n".repeat(30_000);
        app.reasoning_text = "reflexion interne\n".repeat(10_000);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let mut v = Vec::new();
        for i in 0..30 {
            app.streaming_text.push_str(&format!("token {i}\n"));
            let t = Instant::now();
            term.draw(|f| draw(f, &mut app)).unwrap();
            v.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "STREAMDRAW p50 {:.2} ms | max {:.2} ms | live {} o",
            v[v.len() / 2],
            v[v.len() - 1],
            app.streaming_text.len()
        );
    }

    /// Mesure la scalabilite de `draw` en fonction du nombre de cartes d'outils
    /// (historique fige). Sert a prouver le cout de re-rendu des cartes.
    /// Lancer : `cargo test --release bench_cards_scaling -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_cards_scaling() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;

        for n in [100usize, 500, 2_000] {
            let mut app = test_app();
            for i in 0..n {
                app.messages.push(ChatMessage::tool_result(
                    format!("c{i}"),
                    format!("sortie {i}\n+ ligne ajoutee\n- ligne retiree"),
                ));
                let mut card = cards::ToolCard::new(
                    format!("m{i}"),
                    "Modifier",
                    format!("src/fichier_{i}.rs"),
                    risk::RiskLevel::Write,
                );
                card.status = risk::ToolCallStatus::Running;
                card.preview = vec!["+ ajout".to_string(), "- retrait".to_string()];
                app.card_by_msg.insert(i, card);
            }
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let mut v = Vec::new();
            for _ in 0..15 {
                let t = Instant::now();
                term.draw(|f| draw(f, &mut app)).unwrap();
                v.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "CARDS n={n:>4}: p50 {:.2} ms | max {:.2} ms",
                v[v.len() / 2],
                v[v.len() - 1]
            );
        }
    }

    /// Mesure la scalabilite de `draw` en fonction du nombre de messages
    /// (historique fige). Sert a prouver le cout O(historique) avant/apres la
    /// virtualisation. Lancer :
    /// `cargo test --release bench_history_scaling -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_history_scaling() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;

        for n in [200usize, 1_000, 3_000] {
            let mut app = test_app();
            for i in 0..n {
                let body = format!(
                    "Message {i}. {}",
                    "contenu de test repete pour remplir la ligne. ".repeat(2)
                );
                app.messages.push(ChatMessage::user(body));
            }
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            // Warmup : rend et cache tout l'historique une fois.
            term.draw(|f| draw(f, &mut app)).unwrap();
            let mut v = Vec::new();
            for _ in 0..15 {
                let t = Instant::now();
                term.draw(|f| draw(f, &mut app)).unwrap();
                v.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "HIST n={n:>4}: p50 {:.2} ms | max {:.2} ms | msgs={}",
                v[v.len() / 2],
                v[v.len() - 1],
                app.messages.len()
            );
        }
    }

    /// Bench EQUITABLE avant/apres : croissance reelle du stream (0 -> ~1,29 Mo)
    /// au fil des frames. Compare le rendu COMPLET a chaque frame (ancien) au
    /// rendu incremental (nouveau), avec le meme historique et le meme widget.
    /// Lancer : `cargo test --release fair_stream_bench -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn fair_stream_bench() {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::Paragraph;
        use ratatui::Terminal;
        use std::time::Instant;

        let w = 120usize;
        let dim = false;
        let prefix = " \u{1f5b3} ";
        let pcolor = theme::accent();

        // Historique fixe, identique pour les deux chemins (200 messages).
        let mut history: Vec<Line<'static>> = Vec::new();
        for i in 0..200 {
            let body = format!(
                "Message {i}. {}",
                "Le cache increment evite de re-rendre tout l'historique. ".repeat(2)
            );
            let role = match i % 3 {
                0 => "user",
                1 => "assistant",
                _ => "tool",
            };
            push_message(&mut history, role, &body, w);
        }

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut cache = StreamCache::default();
        let mut text = String::new();

        let total_lines = 30_000usize; // ~1,29 Mo a ~43 octets/ligne
        let frames = 500usize;
        let per_frame = total_lines / frames;

        let mut old = Vec::with_capacity(frames);
        let mut new = Vec::with_capacity(frames);

        for f in 0..frames {
            for k in 0..per_frame {
                let idx = f * per_frame + k;
                text.push_str(&format!("ligne {idx} de reponse en cours de generation\n"));
            }

            // Ancien comportement : re-rendu COMPLET du buffer a chaque frame.
            let t = Instant::now();
            term.draw(|fr| {
                let mut lines = history.clone();
                push_block_state(&mut lines, prefix, pcolor, &text, w, None, dim, true, None);
                lines.push(Line::from(""));
                let scroll = lines.len().saturating_sub(40) as u16;
                fr.render_widget(Paragraph::new(lines).scroll((scroll, 0)), fr.area());
            })
            .unwrap();
            old.push(t.elapsed().as_secs_f64() * 1000.0);

            // Nouveau comportement : rendu incremental ancre sur le buffer complet.
            let t = Instant::now();
            term.draw(|fr| {
                let mut lines = history.clone();
                let r = render_stream_cached(&mut cache, prefix, pcolor, &text, w, dim);
                lines.extend(r);
                let scroll = lines.len().saturating_sub(40) as u16;
                fr.render_widget(Paragraph::new(lines).scroll((scroll, 0)), fr.area());
            })
            .unwrap();
            new.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        let stat = |v: &[f64]| {
            let mut s = v.to_vec();
            s.sort_by(|x, y| x.partial_cmp(y).unwrap());
            let total: f64 = s.iter().sum();
            let pct = |p: f64| s[((s.len() as f64 * p) as usize).min(s.len() - 1)];
            (total, s[0], pct(0.50), pct(0.99), s[s.len() - 1])
        };
        let (ot, of, o50, o99, om) = stat(&old);
        let (nt, nf, n50, n99, nm) = stat(&new);
        println!(
            "FAIR old : total {ot:.0} ms | 1re {of:.2} | p50 {o50:.2} | p99 {o99:.2} | max {om:.2}"
        );
        println!(
            "FAIR new : total {nt:.0} ms | 1re {nf:.2} | p50 {n50:.2} | p99 {n99:.2} | max {nm:.2}"
        );
        println!(
            "FAIR gain: total x{:.1} | p50 x{:.1} | p99 x{:.1} | {} lignes, {} o",
            ot / nt.max(0.001),
            o50 / n50.max(0.001),
            o99 / n99.max(0.001),
            text.lines().count(),
            text.len()
        );
        assert!(
            nt < ot,
            "le rendu incremental doit couter moins que le complet"
        );
    }
}
