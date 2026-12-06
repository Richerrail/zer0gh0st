//! Invariant de confirmation pour les actions destructives (brief §3.2 & §9).
//!
//! Un tool call `RiskLevel::Delete | Shell` ne peut pas passer en `Running`
//! sans confirmation explicite. Le moteur (turn.rs) appelle
//! [`request`] avant d'exécuter ; la TUI affiche un modal et répond via
//! [`respond`].
//!
//! Conception anti-blocage : si aucune UI n'est attachée (mode headless
//! `--once`, CLI), [`request`] retourne immédiatement `Cancel` — on n'attend
//! jamais une réponse qui ne viendra pas.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use tokio::sync::oneshot;

use crate::tui::risk::RiskLevel;

/// Décision de l'utilisateur face à une confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Exécuter normalement.
    Confirm,
    /// Annuler (ne pas exécuter).
    Cancel,
    /// Dry-run : ne pas exécuter, mais rapporter ce qui aurait été fait.
    DryRun,
}

/// Demande de confirmation en attente, avec le canal de réponse.
pub struct Pending {
    pub tool: String,
    pub args: String,
    pub risk: RiskLevel,
    pub scope: Option<String>,
    pub cwd: Option<String>,
    resp: Option<oneshot::Sender<Decision>>,
}

impl Pending {
    /// Répond à la demande (consomme le pending).
    pub fn answer(mut self, d: Decision) {
        if let Some(tx) = self.resp.take() {
            let _ = tx.send(d);
        }
    }
}

static UI_ATTACHED: AtomicBool = AtomicBool::new(false);
/// Bascule `/yolo` : contourne les confirmations destructives pour la session.
static YOLO: AtomicBool = AtomicBool::new(false);
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
/// Canal UI global (pour notifier un modal depuis un thread de calcul).
static UI_TX: Mutex<Option<tokio::sync::mpsc::UnboundedSender<crate::event::UiEvent>>> =
    Mutex::new(None);

/// Sérialise les tests qui touchent l'état global (uniquement en `cfg(test)`).
#[cfg(test)]
pub fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// La TUI appelle ceci au démarrage : autorise les confirmations interactives.
pub fn attach_ui() {
    UI_ATTACHED.store(true, Ordering::SeqCst);
}

/// Idem, avec le canal UI (permet à un thread de calcul de notifier le modal).
pub fn attach_ui_with(tx: tokio::sync::mpsc::UnboundedSender<crate::event::UiEvent>) {
    UI_ATTACHED.store(true, Ordering::SeqCst);
    *UI_TX.lock().unwrap() = Some(tx);
}

/// Notifie la TUI d'une demande de confirmation (depuis n'importe quel thread).
pub fn notify(tool: &str, args: &str, risk: RiskLevel) {
    if let Some(tx) = UI_TX.lock().unwrap().as_ref() {
        let _ = tx.send(crate::event::UiEvent::ConfirmRequest {
            tool: tool.to_string(),
            args: args.to_string(),
            risk,
        });
    }
}
/// À l'arrêt de la TUI : plus de confirmation interactive.
pub fn detach_ui() {
    UI_ATTACHED.store(false, Ordering::SeqCst);
    set_yolo(false);
    // Répond Cancel à toute demande en attente (évite un blocage au shutdown).
    if let Some(p) = PENDING.lock().unwrap().take() {
        p.answer(Decision::Cancel);
    }
}

pub fn ui_attached() -> bool {
    UI_ATTACHED.load(Ordering::SeqCst)
}

/// Active/désactive le contournement des confirmations destructives.
pub fn set_yolo(on: bool) {
    YOLO.store(on, Ordering::SeqCst);
}

pub fn yolo() -> bool {
    YOLO.load(Ordering::SeqCst)
}

/// Demande une confirmation. Ne bloque jamais sans UI (retourne `Cancel`).
pub async fn request(
    tool: &str,
    args: &str,
    risk: RiskLevel,
    scope: Option<String>,
    cwd: Option<String>,
) -> Decision {
    if !ui_attached() {
        return Decision::Cancel;
    }
    if yolo() {
        return Decision::Confirm;
    }
    let (tx, rx) = oneshot::channel();
    {
        let mut slot = PENDING.lock().unwrap();
        *slot = Some(Pending {
            tool: tool.to_string(),
            args: args.to_string(),
            risk,
            scope,
            cwd,
            resp: Some(tx),
        });
    }
    // Prévient la TUI seulement maintenant : une réponse est réellement
    // attendue. En mode /yolo on est déjà sorti plus haut, donc pas de modal.
    notify(tool, args, risk);
    // L'UI est notifiée via le UiEvent::ConfirmRequest envoyé ci-dessus.
    // On attend la réponse, ou l'annulation du tour.
    tokio::select! {
        biased;
        _ = crate::cancel::cancelled() => Decision::Cancel,
        d = rx => d.unwrap_or(Decision::Cancel),
    }
}

/// Consomme le pending et y répond.
pub fn respond(d: Decision) -> bool {
    if let Some(p) = PENDING.lock().unwrap().take() {
        p.answer(d);
        true
    } else {
        false
    }
}

/// Snapshot du pending pour l'UI (clone des champs affichables).
#[derive(Debug, Clone)]
pub struct PendingView {
    pub tool: String,
    pub args: String,
    pub risk: RiskLevel,
    pub scope: Option<String>,
    pub cwd: Option<String>,
}

pub fn view() -> Option<PendingView> {
    PENDING.lock().unwrap().as_ref().map(|p| PendingView {
        tool: p.tool.clone(),
        args: p.args.clone(),
        risk: p.risk,
        scope: p.scope.clone(),
        cwd: p.cwd.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_without_ui_returns_cancel() {
        // Sérialise avec les autres tests de ce module (état global).
        let _g = crate::confirm::test_lock();
        detach_ui();
        // Pas d'UI attachée → ne doit jamais bloquer.
        let d = tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                request("code_exec", "rm -rf x", RiskLevel::Shell, None, None),
            )
            .await
            .expect("request a bloqué sans UI")
        });
        assert_eq!(d, Decision::Cancel);
    }

    #[test]
    fn yolo_auto_confirms_destructive_requests() {
        let _g = crate::confirm::test_lock();
        attach_ui();
        set_yolo(true);
        let d = tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                request("code_exec", "rm -rf x", RiskLevel::Shell, None, None),
            )
            .await
            .expect("request a bloqué malgré yolo")
        });
        assert_eq!(d, Decision::Confirm);
        set_yolo(false);
        detach_ui();
    }

    #[test]
    fn yolo_does_not_notify_modal() {
        let _g = crate::confirm::test_lock();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        attach_ui_with(tx);
        set_yolo(true);
        let d = tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                request("code_exec", "rm -rf x", RiskLevel::Shell, None, None),
            )
            .await
            .expect("request a bloqué malgré yolo")
        });
        assert_eq!(d, Decision::Confirm);
        assert!(
            rx.try_recv().is_err(),
            "aucun modal ne doit être envoyé quand /yolo confirme déjà"
        );
        set_yolo(false);
        detach_ui();
    }

    #[test]
    fn non_yolo_notifies_modal() {
        let _g = crate::confirm::test_lock();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        attach_ui_with(tx);
        set_yolo(false);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let handle = rt
            .spawn(async { request("code_exec", "rm -rf x", RiskLevel::Shell, None, None).await });
        let event = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("aucun modal reçu")
                .expect("canal fermé")
        });
        assert!(matches!(
            event,
            crate::event::UiEvent::ConfirmRequest { .. }
        ));
        assert!(respond(Decision::Confirm));
        let d = rt.block_on(async { handle.await.unwrap() });
        assert_eq!(d, Decision::Confirm);
        detach_ui();
    }

    #[test]
    fn respond_without_pending_is_false() {
        let _g = crate::confirm::test_lock();
        // Consomme un éventuel pending laissé par un autre test.
        let _ = PENDING.lock().unwrap().take();
        assert!(!respond(Decision::Confirm));
    }

    #[test]
    fn ui_round_trip_confirm() {
        let _g = crate::confirm::test_lock();
        attach_ui();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let handle = rt
            .spawn(async { request("code_exec", "rm -rf x", RiskLevel::Shell, None, None).await });
        rt.block_on(async {
            for _ in 0..100 {
                if view().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert!(view().is_some());
        assert!(respond(Decision::Confirm));
        let d = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                .await
                .expect("round-trip a bloqué")
                .unwrap()
        });
        assert_eq!(d, Decision::Confirm);
        detach_ui();
    }
}
