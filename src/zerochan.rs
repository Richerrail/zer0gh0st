//! Zero-chan — assistante vocale intégrée à la TUI de l'agent.
//!
//! Choix de conception : **pas de boîte chat ni de barre dédiées**. Zero-chan
//! réutilise la chat et l'input de l'agent. Il n'ajoute qu'un petit bloc d'état
//! (à droite du banner) et deux boutons (à droite de la barre de saisie).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Off,
    Idle,
    Listening,
    Thinking,
    Speaking,
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            State::Off => "off",
            State::Idle => "en veille",
            State::Listening => "écoute…",
            State::Thinking => "réfléchit…",
            State::Speaking => "parle…",
        }
    }
}

pub fn rec_path() -> PathBuf {
    std::env::temp_dir().join("zer0_chan_mic.wav")
}

fn has(cmd: &str) -> bool {
    crate::platform::has(cmd)
}

/// Commande d'enregistrement WAV mono 16 kHz, selon l'écosystème audio dispo :
/// PipeWire (`pw-record`) → PulseAudio (`parecord`) → ALSA (`arecord`) → SoX.
///
/// Windows : `sox_ng` est préféré à l'ancien `sox`. Le paquet WinGet
/// `sox_ng.sox_ng` sait réellement ouvrir le périphérique d'enregistrement
/// Windows, alors que SoX 14.4 peut répondre « no default audio device ».
fn recorder(path: &Path) -> Option<(Command, &'static str)> {
    if has("pw-record") {
        let mut c = Command::new("pw-record");
        c.args(["--format", "s16", "--rate", "16000", "--channels", "1"])
            .arg(path);
        return Some((c, "pw-record"));
    }
    if has("parecord") {
        let mut c = Command::new("parecord");
        c.args([
            "--format=s16le",
            "--rate=16000",
            "--channels=1",
            "--file-format=wav",
        ])
        .arg(path);
        return Some((c, "parecord"));
    }
    if has("arecord") {
        let mut c = Command::new("arecord");
        c.args(["-f", "S16_LE", "-r", "16000", "-c", "1"]).arg(path);
        return Some((c, "arecord"));
    }

    #[cfg(windows)]
    if has("sox_ng") {
        return Some((sox_recorder("sox_ng", path), "sox_ng"));
    }

    // macOS / Windows (et Linux sans PipeWire/PulseAudio) : SoX.
    if has("sox") {
        return Some((sox_recorder("sox", path), "sox"));
    }
    None
}

/// Commande SoX commune à `sox` et `sox_ng`.
fn sox_recorder(exe: &str, path: &Path) -> Command {
    let mut c = Command::new(exe);
    c.args([
        "-d",
        "-r",
        "16000",
        "-c",
        "1",
        "-b",
        "16",
        "-e",
        "signed-integer",
        "-t",
        "wav",
    ])
    .arg(path);
    c
}

/// Message d'installation adapté à la plateforme.
fn recorder_hint() -> &'static str {
    if cfg!(windows) {
        "installer SoX_ng (`winget install sox_ng.sox_ng`), puis redémarrer le terminal"
    } else {
        "installer pipewire / pulseaudio-utils / alsa-utils (ou sox)"
    }
}

/// Lit une sortie d'erreur d'un enregistreur sans la laisser polluer le TUI.
fn stderr_text(mut stderr: Option<ChildStderr>) -> String {
    let Some(mut stderr) = stderr.take() else {
        return String::new();
    };
    let mut s = String::new();
    let _ = stderr.read_to_string(&mut s);
    s.trim().chars().take(400).collect()
}

/// Drains `stderr` **pendant** l'enregistrement, dans un thread.
///
/// Sans ça, le tube (64 Ko) peut se remplir si l'enregistreur écrit beaucoup :
/// le processus se bloque, l'enregistrement s'arrête sans le dire. Le thread
/// se termine à la fermeture du tube (processus tué), et `stop_rec` récupère le
/// texte avec `join`.
fn drain_stderr(stderr: Option<ChildStderr>) -> Option<std::thread::JoinHandle<String>> {
    stderr.map(|mut e| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = e.read_to_string(&mut s);
            s
        })
    })
}

/// Répare les tailles RIFF/data d'un WAV interrompu brutalement.
///
/// Windows ne permet pas d'envoyer SIGINT comme Unix. L'arrêt du processus
/// SoX termine donc le fichier avant sa finalisation : les tailles RIFF et data
/// restent provisionales, alors que les échantillons PCM sont présents. On
/// recalcule ces deux tailles à partir de la longueur réelle du fichier.
fn repair_wav(path: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    let mut bytes = std::fs::read(path)?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "enregistrement WAV absent ou invalide",
        ));
    }

    let mut pos = 12usize;
    let mut data_pos = None;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        if chunk_id == b"data" {
            data_pos = Some((pos, chunk_size));
            break;
        }
        let payload = pos + 8;
        let Some(next) = payload
            .checked_add(chunk_size)
            .and_then(|n| n.checked_add(chunk_size & 1))
        else {
            break;
        };
        if next <= pos || next > bytes.len() {
            break;
        }
        pos = next;
    }

    let (data_pos, declared) = data_pos
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "chunk WAV « data » introuvable"))?;
    let payload = data_pos + 8;
    let available = bytes.len().saturating_sub(payload);
    // Fichier déjà cohérent (SoX l'a finalisé sous Unix) : ne rien réécrire.
    if declared == available {
        return Ok(());
    }
    // Taille manifestement provisoire ? Sinon ce sont des chunks annexes
    // (`LIST`, `INFO`…) qui suivent `data` : la taille déclarée est fiable.
    let provisional = declared == 0 || declared > available || declared % 2 != 0;
    if !provisional {
        return Ok(());
    }
    let mut data_len = available;
    // Un échantillon PCM 16 bits fait 2 octets : ignore un éventuel octet
    // partial écrit juste avant l'arrêt du processus.
    data_len -= data_len % 2;
    let riff_len = bytes.len() - 8;
    if riff_len > u32::MAX as usize || data_len > u32::MAX as usize {
        return Err(Error::new(ErrorKind::InvalidData, "WAV trop volumineux"));
    }

    bytes[4..8].copy_from_slice(&(riff_len as u32).to_le_bytes());
    bytes[data_pos + 4..data_pos + 8].copy_from_slice(&(data_len as u32).to_le_bytes());
    std::fs::write(path, bytes)
}

pub struct ZeroChan {
    pub on: bool,
    pub state: State,
    pub frame: u32,
    pub last: String,
    rec: Option<Child>,
    rec_stderr: Option<std::thread::JoinHandle<String>>,
    rec_started: Option<std::time::Instant>,
}

/// Durée d'écoute maximale avant arrêt automatique (secondes).
pub const MAX_REC_SECS: f32 = 6.0;

impl Default for ZeroChan {
    fn default() -> Self {
        Self::new()
    }
}

impl ZeroChan {
    pub fn new() -> Self {
        ZeroChan {
            on: false,
            state: State::Off,
            frame: 0,
            last: String::new(),
            rec: None,
            rec_stderr: None,
            rec_started: None,
        }
    }

    pub fn toggle_on(&mut self) {
        self.on = !self.on;
        if self.on {
            self.state = State::Idle;
            self.last = "zero-chan activé".into();
        } else {
            self.stop_rec();
            self.state = State::Off;
        }
    }

    /// Démarre l'écoute micro. Retourne true si l'enregistrement a commencé.
    pub fn start_rec(&mut self) -> bool {
        if !self.on || self.rec.is_some() {
            return false;
        }
        let path = rec_path();
        // Ne jamais réutiliser un ancien WAV si le nouvel enregistrement échoue.
        let _ = std::fs::remove_file(&path);

        let Some((mut cmd, label)) = recorder(&path) else {
            self.last = format!("aucun enregistreur : {}", recorder_hint());
            return false;
        };
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                self.last = format!("{label} : impossible de démarrer le micro ({e})");
                return false;
            }
        };

        // Certains enregistreurs échouent immédiatement (micro absent, privacy
        // Windows, périphérique déjà utilisé). On laisse un court délai, puis on
        // remonte leur erreur au lieu d'afficher un vague « indisponible ».
        std::thread::sleep(std::time::Duration::from_millis(120));
        if let Ok(Some(status)) = child.try_wait() {
            let detail = stderr_text(child.stderr.take());
            self.last = if detail.is_empty() {
                format!("{label} : micro indisponible (code {status})")
            } else {
                format!("{label} : micro indisponible — {detail}")
            };
            return false;
        }

        self.rec_stderr = drain_stderr(child.stderr.take());
        self.rec = Some(child);
        self.rec_started = Some(std::time::Instant::now());
        self.state = State::Listening;
        self.last = "écoute du micro…".into();
        true
    }

    /// Arrête l'enregistrement, attend la fermeture du processus et répare le
    /// WAV si Windows a interrompu SoX avant sa finalisation.
    pub fn stop_rec(&mut self) {
        self.rec_started = None;
        if let Some(mut c) = self.rec.take() {
            // SIGINT = finalise proprement le WAV (Unix). Windows : kill direct,
            // puis `repair_wav` recalcule les tailles du RIFF.
            #[cfg(unix)]
            {
                let pid = c.id();
                let _ = Command::new("kill")
                    .arg("-INT")
                    .arg(pid.to_string())
                    .status();
            }
            #[cfg(not(unix))]
            {
                let _ = c.kill();
            }
            for _ in 0..20 {
                if let Ok(Some(_)) = c.try_wait() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            let _ = c.kill();
            let _ = c.wait();
        }

        let detail = self
            .rec_stderr
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
            .trim()
            .chars()
            .take(400)
            .collect::<String>();
        let path = rec_path();
        if !path.exists() {
            self.last = if detail.is_empty() {
                "micro indisponible : aucun fichier audio produit".into()
            } else {
                format!("micro indisponible — {detail}")
            };
            return;
        }
        if let Err(e) = repair_wav(&path) {
            self.last = if detail.is_empty() {
                format!("enregistrement WAV invalide : {e}")
            } else {
                format!("enregistrement WAV invalide : {e} — {detail}")
            };
        }
    }

    /// Durée d'écoute écoulée (secondes), si enregistrement en cours.
    pub fn rec_elapsed(&self) -> Option<f32> {
        self.rec_started.map(|t| t.elapsed().as_secs_f32())
    }

    pub fn is_recording(&self) -> bool {
        self.rec.is_some()
    }

    pub fn tick(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    /// Visage animé style kawaii : `◕` + bouche variable + clins d'œil.
    fn face(&self) -> String {
        let f = self.frame;
        let mouth = match self.state {
            State::Speaking => ["o", "O", "‿", "_"][((f / 3) % 4) as usize],
            State::Listening => {
                if (f / 6).is_multiple_of(2) {
                    "o"
                } else {
                    "‿"
                }
            }
            State::Thinking => {
                if (f / 10).is_multiple_of(3) {
                    "~"
                } else {
                    "_"
                }
            }
            State::Idle => {
                if (f / 22).is_multiple_of(4) {
                    "_"
                } else {
                    "‿"
                }
            }
            State::Off => "_",
        };
        // clin d'œil / clignement occasionnel
        let left = if (f / 33).is_multiple_of(11) {
            "-"
        } else {
            "◕"
        };
        let right = if (f / 24).is_multiple_of(8) {
            "¬"
        } else {
            "◕"
        };
        format!("({left}{mouth}{right})")
    }

    /// Couleur de l'état courant (bloc, ligne compacte, boutons).
    pub fn state_color(&self) -> ratatui::style::Color {
        match self.state {
            State::Off => theme::dim(),
            State::Idle => theme::accent(),
            State::Listening => theme::danger(),
            State::Thinking => theme::warning(),
            State::Speaking => theme::success(),
        }
    }

    /// `(-_-) en veille` : version d'une ligne, pour les terminaux étroits.
    pub fn compact_status(&self) -> String {
        format!("{} {}", self.face(), self.state.label())
    }

    /// Petit bloc d'état (à droite du banner).
    pub fn draw(&self, f: &mut Frame, area: Rect) {
        let color = self.state_color();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(color))
            .title(" ZERO-CHAN ");
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height < 2 {
            return;
        }

        // visualiseur animé (petites barres)
        let bars = inner.width.saturating_sub(2) as usize / 2;
        let mut vis: Vec<Span> = Vec::new();
        for i in 0..bars {
            let h = match self.state {
                State::Off => 0,
                State::Idle => ((self.frame as i64 + i as i64 * 3) % 8 == 0) as usize,
                _ => (((self.frame as f32 * 0.6 + i as f32 * 0.9).sin().abs()) * 3.0) as usize,
            };
            let ch = [" ", "▁", "▃", "▅", "▇"][h.min(4)];
            vis.push(Span::styled(ch, Style::default().fg(color)));
            vis.push(Span::raw(" "));
        }
        let mut lines = vec![
            Line::from(vec![
                Span::styled(format!("{}  ", self.face()), Style::default().fg(color)),
                Span::styled(self.state.label(), Style::default().fg(color)),
            ]),
            Line::from(vis),
        ];
        if !self.last.is_empty() {
            let t: String = self
                .last
                .chars()
                .take(inner.width.saturating_sub(2) as usize)
                .collect();
            lines.push(Line::from(Span::styled(
                t,
                Style::default().fg(theme::dim()),
            )));
        }
        f.render_widget(Paragraph::new(lines), inner);
    }
}

/// Transcrit un WAV via `faster_whisper` (Python, déjà installé).
pub async fn transcribe(path: &PathBuf) -> anyhow::Result<String> {
    let code = "import sys\n\
        from faster_whisper import WhisperModel\n\
        m = WhisperModel('base', device='cpu', compute_type='int8')\n\
        segs, _ = m.transcribe(sys.argv[1], language='fr')\n\
        print(''.join(s.text for s in segs).strip())\n";
    let out = tokio::process::Command::new(crate::platform::python())
        .arg("-c")
        .arg(code)
        .arg(path)
        .output()
        .await?;
    if !out.status.success() {
        let err: String = String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(300)
            .collect();
        return Err(anyhow::anyhow!(
            "Échec STT (faster-whisper). Interpréteur : `{}`.\n\
             Installe-le : `pip install \"faster-whisper\" \"av<16\"` (dans un venv, puis \
             `ZER0_PYTHON=/chemin/venv/bin/python`).\nDétail : {err}",
            crate::platform::python()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// État de Zero-chan sur une seule ligne, aligné à droite (terminaux étroits,
/// mod ouvert) : pas d'encadré, mais l'information reste visible.
pub fn draw_inline(f: &mut Frame, area: Rect, zc: &ZeroChan) {
    if area.width < 8 || area.height == 0 {
        return;
    }
    let text = zc.compact_status();
    // Troncature sûre : on ne coupe jamais un caractère multi-octets.
    let mut text = text;
    crate::util::truncate_utf8(&mut text, area.width.saturating_sub(2) as usize);
    let line = Line::from(Span::styled(
        text,
        Style::default()
            .fg(zc.state_color())
            .add_modifier(Modifier::BOLD),
    ));
    f.render_widget(Paragraph::new(line).alignment(Alignment::Right), area);
}

/// Deux boutons à droite de la barre de saisie : 0chan et micro.
/// Retourne leurs rectangles (pour la détection de clic).
pub fn draw_buttons(f: &mut Frame, area: Rect, zc: &ZeroChan) -> (Option<Rect>, Option<Rect>) {
    // Petit encadré compact :
    //   ┌ 0chan/mic ┐
    //   │ off / off │
    //   └───────────┘
    if area.width < 13 || area.height == 0 {
        return (None, None);
    }
    // Zone trop basse pour le cadre 3 lignes : version compacte sur 1 ligne.
    // Sans ça, le bloc débordait vers le haut et s'écrivait dans le chat.
    if area.height < 3 {
        let border = if zc.on { theme::accent() } else { theme::dim() };
        let on_color = if zc.on {
            theme::success()
        } else {
            theme::dim()
        };
        let mic_color = if zc.is_recording() {
            theme::danger()
        } else if zc.on {
            theme::highlight()
        } else {
            theme::dim()
        };
        let mic = if zc.is_recording() {
            "REC"
        } else if zc.on {
            "on"
        } else {
            "off"
        };
        let line = Line::from(vec![
            Span::styled("0chan ", Style::default().fg(border)),
            Span::styled(
                if zc.on { "on" } else { "off" },
                Style::default().fg(on_color),
            ),
            Span::styled(" · mic ", Style::default().fg(border)),
            Span::styled(mic, Style::default().fg(mic_color)),
        ]);
        f.render_widget(Paragraph::new(line), area);
        let r1 = Rect {
            x: area.x,
            y: area.y,
            width: 6.min(area.width),
            height: 1,
        };
        let r2 = Rect {
            x: area.x + 9.min(area.width.saturating_sub(1)),
            y: area.y,
            width: area.width.saturating_sub(9),
            height: 1,
        };
        return (Some(r1), Some(r2));
    }
    let border = if zc.on { theme::accent() } else { theme::dim() };
    let dim = Style::default().fg(border);
    let on_color = if zc.on {
        theme::success()
    } else {
        theme::dim()
    };
    let mic_color = if zc.is_recording() {
        theme::danger()
    } else if zc.on {
        theme::highlight()
    } else {
        theme::dim()
    };
    let s0 = format!("{:<3}", if zc.on { "on" } else { "off" });
    let s1 = format!(
        "{:<3}",
        if zc.is_recording() {
            "REC"
        } else if zc.on {
            "on"
        } else {
            "off"
        }
    );

    let title = " 0chan/mic ";
    let top = Line::from(vec![
        Span::styled("┌", dim),
        Span::styled(
            title,
            Style::default().fg(border).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "─".repeat(area.width as usize - 2 - title.chars().count()),
            dim,
        ),
        Span::styled("┐", dim),
    ]);
    let mid = Line::from(vec![
        Span::styled("│ ", dim),
        Span::styled(s0, Style::default().fg(on_color)),
        Span::styled(" / ", dim),
        Span::styled(s1, Style::default().fg(mic_color)),
        Span::styled(" │", dim),
    ]);
    let bottom = Line::from(vec![
        Span::styled("└", dim),
        Span::styled("─".repeat(area.width as usize - 2), dim),
        Span::styled("┘", dim),
    ]);
    let block_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 3,
    };
    f.render_widget(Paragraph::new(vec![top, mid, bottom]), block_area);

    // Régions cliquables : « off » (0chan) à gauche, « off » (mic) à droite.
    let r1 = Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: 3,
        height: 1,
    };
    let r2 = Rect {
        x: area.x + 8,
        y: area.y + 1,
        width: 3,
        height: 1,
    };
    (Some(r1), Some(r2))
}

/// Zone du bloc d'état à droite du banner (largeur fixe).
/// Où loger l'état de Zero-chan selon la largeur disponible.
///
/// Le banner fait ~59 colonnes (art) et le bloc encadré 26 : sous ~92 colonnes,
/// les deux ne tiennent plus côte à côte — c'est le cas dès qu'un mod est ouvert,
/// puisque le chat ne garde alors que 56 % de la largeur. Auparavant le bloc
/// disparaissait purement et simplement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Bloc encadré à droite du banner.
    Boxed(Rect),
    /// Une ligne discrète alignée à droite, sur la ligne de la tagline.
    Inline(Rect),
    /// Rien : pas la place.
    None,
}

/// Hauteur du banner (5 lignes d'art + la tagline).
pub const BANNER_ROWS: u16 = 6;
/// Largeur du bloc encadré.
pub const BOX_WIDTH: u16 = 26;
/// Sous cette largeur, plus rien : même la ligne compacte serait tronquée.
pub const MIN_INLINE_WIDTH: u16 = 34;

pub fn block_layout(banner_area: Rect, on: bool) -> (Rect, Placement) {
    if !on || banner_area.width < MIN_INLINE_WIDTH || banner_area.height == 0 {
        return (banner_area, Placement::None);
    }
    if banner_area.width >= 92 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(66), Constraint::Length(BOX_WIDTH)])
            .split(banner_area);
        return (cols[0], Placement::Boxed(cols[1]));
    }
    // Étroitis : on garde le banner entier et on écrit l'état sur sa dernière
    // ligne (la tagline), aligné à droite. Visible, sans encadré.
    let row = Rect {
        x: banner_area.x,
        y: banner_area.y + banner_area.height.saturating_sub(1),
        width: banner_area.width,
        height: 1,
    };
    (banner_area, Placement::Inline(row))
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn rect(w: u16) -> Rect {
        Rect {
            x: 0,
            y: 1,
            width: w,
            height: BANNER_ROWS,
        }
    }

    #[test]
    fn wide_banner_gets_the_boxed_block() {
        let (banner, placement) = block_layout(rect(120), true);
        match placement {
            Placement::Boxed(r) => {
                assert_eq!(r.width, BOX_WIDTH);
                assert_eq!(
                    banner.width + r.width,
                    120,
                    "les zones doivent se partager la largeur"
                );
            }
            other => panic!("attendu Boxed, reçu {other:?}"),
        }
    }

    #[test]
    fn narrow_banner_keeps_an_inline_status() {
        // 66 colonnes : c'est la colonne du chat quand un mod est ouvert sur un
        // terminal de 120 (56 %). Avant, Zero-chan disparaissait entièrement.
        let (banner, placement) = block_layout(rect(66), true);
        match placement {
            Placement::Inline(r) => {
                assert_eq!(r.height, 1);
                assert_eq!(r.width, 66);
                assert_eq!(
                    r.y,
                    1 + BANNER_ROWS - 1,
                    "l'état va sur la ligne de la tagline"
                );
                assert_eq!(banner.width, 66, "le banner garde toute la largeur");
            }
            other => panic!("attendu Inline, reçu {other:?}"),
        }
    }

    #[test]
    fn tiny_banner_has_no_zero_chan() {
        assert!(matches!(block_layout(rect(30), true).1, Placement::None));
        // Et désactivée : rien, même en large.
        assert!(matches!(block_layout(rect(200), false).1, Placement::None));
    }

    #[test]
    fn compact_status_is_short_and_says_the_state() {
        let zc = ZeroChan::new();
        let s = zc.compact_status();
        assert!(s.contains("en veille") || s.contains("off"), "{s}");
        assert!(
            s.chars().count() <= 24,
            "trop long pour une ligne étroite : {s}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_wav(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("zer0-{name}-{nanos}.wav"))
    }

    #[test]
    fn repair_wav_fixes_truncated_riff_sizes() {
        let path = temp_wav("repair-wav");
        let mut wav = vec![0u8; 44];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        wav[12..16].copy_from_slice(b"fmt ");
        wav[16..20].copy_from_slice(&16u32.to_le_bytes());
        wav[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
        wav[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
        wav[24..28].copy_from_slice(&16_000u32.to_le_bytes());
        wav[28..32].copy_from_slice(&32_000u32.to_le_bytes());
        wav[32..34].copy_from_slice(&2u16.to_le_bytes());
        wav[34..36].copy_from_slice(&16u16.to_le_bytes());
        wav[36..40].copy_from_slice(b"data");
        // SoX interrompu brutalement : tailles encore provisoires.
        wav[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        wav[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        wav.extend_from_slice(&[0u8; 100]); // 50 échantillons PCM 16 bits
        std::fs::write(&path, &wav).unwrap();

        repair_wav(&path).unwrap();
        let fixed = std::fs::read(&path).unwrap();
        assert_eq!(u32::from_le_bytes(fixed[4..8].try_into().unwrap()), 136);
        assert_eq!(u32::from_le_bytes(fixed[40..44].try_into().unwrap()), 100);

        let wave = std::fs::File::open(&path).unwrap();
        let mut reader = std::io::BufReader::new(wave);
        let mut header = [0u8; 44];
        std::io::Read::read_exact(&mut reader, &mut header).unwrap();
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(&header[36..40], b"data");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn repair_wav_leaves_a_coherent_file_untouched() {
        let path = temp_wav("coherent");
        let mut wav = vec![0u8; 44];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        wav[12..16].copy_from_slice(b"fmt ");
        wav[16..20].copy_from_slice(&16u32.to_le_bytes());
        wav[36..40].copy_from_slice(b"data");
        wav.extend_from_slice(&[1u8; 100]);
        // tailles exactes, comme les écrit SoX à la finalisation
        let riff_size = (wav.len() - 8) as u32;
        let data_size = (wav.len() - 44) as u32;
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
        wav[40..44].copy_from_slice(&data_size.to_le_bytes());
        std::fs::write(&path, &wav).unwrap();

        let before = std::fs::read(&path).unwrap();
        repair_wav(&path).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "fichier modifié inutilement"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn repair_wav_rejects_non_wav() {
        let path = temp_wav("not-wav");
        std::fs::write(&path, b"not a wav file").unwrap();
        assert!(repair_wav(&path).is_err());
        let _ = std::fs::remove_file(path);
    }
}
