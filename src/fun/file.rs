//! Mod « 0file » : explorateur de dossiers rétro (lecture + navigation +
//! copie du chemin). Aucune écriture, aucune exécution.
//!
//! Style : phosphore vert / ambre, bordure double, comme un terminal des
//! années 80. Les dossiers sont `▸`, les fichiers `·`, la sélection est un
//! bloc inversé.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

const PHOSPHOR: Color = Color::Rgb(0, 255, 154);
const AMBER: Color = Color::Rgb(255, 176, 0);
const DIM: Color = Color::Rgb(86, 140, 110);
const DARK: Color = Color::Rgb(6, 18, 10);

/// Une ligne de la liste (`..` inclus).
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub up: bool,
}

/// Listing de dossier mémorisé, avec la `mtime` observée à la construction.
struct CacheEntry {
    cwd: PathBuf,
    show_hidden: bool,
    dir_mtime: Option<std::time::SystemTime>,
    entries: Vec<Entry>,
    last_used: u64,
}

/// Plafonds du cache : bornés pour ne pas devenir gourmand en mémoire.
const CACHE_MAX_DIRS: usize = 8;
const CACHE_MAX_ENTRIES: usize = 50_000;

pub struct FileExplorer {
    pub cwd: PathBuf,
    entries: Vec<Entry>,
    sel: usize,
    scroll: usize,
    rows: usize,
    show_hidden: bool,
    status: Option<(String, Instant, bool)>,
    /// Cache LRU borné des dossiers visités.
    cache: Vec<CacheEntry>,
    cache_used: u64,
    /// Dossier et option auxquels appartiennent `entries` (vide au départ).
    entries_cwd: PathBuf,
    entries_hidden: bool,
    entries_mtime: Option<std::time::SystemTime>,
}

/// `mtime` d'un dossier, utilisée pour invalider le cache de listing.
fn dir_mtime(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Lit les métadonnées de plusieurs entrées en parallèle.
///
/// Sous Windows, un `stat` coûte cher (mesuré ~40 µs) : pour un dossier de
/// plusieurs milliers d'entrées, la collecte séquentielle domine le chargement.
/// On lit par tranches, en conservant l'ordre d'origine.
fn metadata_entries(raw: &[(String, PathBuf)]) -> Vec<Option<(bool, u64)>> {
    const MIN_PARALLEL: usize = 256;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let mut metas: Vec<Option<(bool, u64)>> = vec![None; raw.len()];
    if raw.len() < MIN_PARALLEL || workers <= 1 {
        for (slot, (_, p)) in metas.iter_mut().zip(raw) {
            *slot = std::fs::metadata(p).ok().map(|m| (m.is_dir(), m.len()));
        }
        return metas;
    }
    let per = raw.len().div_ceil(workers);
    std::thread::scope(|scope| {
        for (out, part) in metas.chunks_mut(per).zip(raw.chunks(per)) {
            scope.spawn(move || {
                for (slot, (_, p)) in out.iter_mut().zip(part) {
                    *slot = std::fs::metadata(p).ok().map(|m| (m.is_dir(), m.len()));
                }
            });
        }
    });
    metas
}

/// Tri de l'explorateur, avec la clé minuscule **précalculée**.
///
/// L'ancien comparateur appelait `name.to_lowercase()` deux fois par
/// comparaison, soit O(n log n) allocations. Ici : une seule par entrée.
fn sort_entries(entries: Vec<Entry>) -> Vec<Entry> {
    let mut keyed: Vec<(String, Entry)> = entries
        .into_iter()
        .map(|e| (e.name.to_lowercase(), e))
        .collect();
    keyed.sort_by(|a, b| {
        b.1.up
            .cmp(&a.1.up)
            .then_with(|| b.1.is_dir.cmp(&a.1.is_dir))
            .then_with(|| a.0.cmp(&b.0))
    });
    keyed.into_iter().map(|(_, e)| e).collect()
}

impl FileExplorer {
    /// Ouvre un dossier, ou le dossier parent d'un fichier (et le sélectionne).
    pub fn open(arg: &str) -> Self {
        let arg = expand_tilde(arg.trim());
        let path = if arg.is_empty() {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        } else {
            PathBuf::from(&arg)
        };
        let (cwd, wanted) = if path.is_file() {
            (
                path.parent().map(Path::to_path_buf).unwrap_or(path.clone()),
                path.file_name().map(|n| n.to_string_lossy().to_string()),
            )
        } else if path.is_dir() {
            (path, None)
        } else {
            (
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                None,
            )
        };
        let mut fe = Self {
            cwd,
            entries: Vec::new(),
            sel: 0,
            scroll: 0,
            rows: 10,
            show_hidden: false,
            status: None,
            cache: Vec::new(),
            cache_used: 0,
            entries_cwd: PathBuf::new(),
            entries_hidden: false,
            entries_mtime: None,
        };
        fe.load();
        if let Some(name) = wanted {
            if let Some(i) = fe.entries.iter().position(|e| e.name == name) {
                fe.sel = i;
            }
        }
        fe
    }

    fn load(&mut self) {
        self.load_inner(false);
    }

    fn load_inner(&mut self, force: bool) {
        // 1) Mémorise le listing courant (sauf refresh forcé du même dossier).
        if !(force && self.cwd == self.entries_cwd && self.show_hidden == self.entries_hidden) {
            self.stash_current();
        }
        if force {
            self.cache
                .retain(|c| !(c.cwd == self.cwd && c.show_hidden == self.show_hidden));
        }
        let target_mtime = dir_mtime(&self.cwd);

        // 2) Cache hit : dossier et mtime inchangés.
        if !force {
            if let Some(pos) = self.cache.iter().position(|c| {
                c.cwd == self.cwd
                    && c.show_hidden == self.show_hidden
                    && c.dir_mtime == target_mtime
            }) {
                let mut e = self.cache.remove(pos);
                self.cache_used += 1;
                e.last_used = self.cache_used;
                self.entries = e.entries;
                self.entries_cwd = self.cwd.clone();
                self.entries_hidden = self.show_hidden;
                self.entries_mtime = e.dir_mtime;
                self.sel = self.sel.min(self.entries.len().saturating_sub(1));
                self.clamp_scroll();
                return;
            }
        }

        // 3) Miss : lecture + métadonnées + tri.
        let mut out = Vec::new();
        if let Some(parent) = self.cwd.parent() {
            out.push(Entry {
                name: "..".into(),
                path: parent.to_path_buf(),
                is_dir: true,
                size: 0,
                up: true,
            });
        }
        let mut raw: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.cwd) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !self.show_hidden && name.starts_with('.') {
                    continue;
                }
                raw.push((name, e.path()));
            }
        }
        let metas = metadata_entries(&raw);
        out.reserve(raw.len());
        for ((name, path), meta) in raw.into_iter().zip(metas) {
            let (is_dir, size) = meta.unwrap_or((false, 0));
            out.push(Entry {
                name,
                path,
                is_dir,
                size,
                up: false,
            });
        }
        self.entries = sort_entries(out);
        self.entries_cwd = self.cwd.clone();
        self.entries_hidden = self.show_hidden;
        self.entries_mtime = target_mtime;
        self.sel = self.sel.min(self.entries.len().saturating_sub(1));
        self.clamp_scroll();
    }

    /// Déplace le listing courant dans le cache, sans cloner les entrées.
    fn stash_current(&mut self) {
        if self.entries_cwd.as_os_str().is_empty() {
            return;
        }
        let cwd = self.entries_cwd.clone();
        let hidden = self.entries_hidden;
        self.cache
            .retain(|c| !(c.cwd == cwd && c.show_hidden == hidden));
        self.cache_used += 1;
        self.cache.push(CacheEntry {
            cwd,
            show_hidden: hidden,
            dir_mtime: self.entries_mtime,
            entries: std::mem::take(&mut self.entries),
            last_used: self.cache_used,
        });
        self.evict_cache();
    }

    /// Évince les entrées les moins récemment utilisées jusqu'aux plafonds.
    fn evict_cache(&mut self) {
        loop {
            let total: usize = self.cache.iter().map(|c| c.entries.len()).sum();
            if self.cache.len() <= CACHE_MAX_DIRS && total <= CACHE_MAX_ENTRIES {
                break;
            }
            let Some(pos) = self
                .cache
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.last_used)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.cache.remove(pos);
        }
    }

    fn clamp_scroll(&mut self) {
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if self.rows > 0 && self.sel >= self.scroll + self.rows {
            self.scroll = self.sel + 1 - self.rows;
        }
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.entries.get(self.sel)
    }

    pub fn move_up(&mut self) {
        self.sel = self.sel.saturating_sub(1);
        self.clamp_scroll();
    }

    pub fn move_down(&mut self) {
        if self.sel + 1 < self.entries.len() {
            self.sel += 1;
        }
        self.clamp_scroll();
    }

    /// Avance/recule d'une page (hauteur visible).
    pub fn page(&mut self, forward: bool) {
        let step = self.rows.max(1);
        if forward {
            self.sel = (self.sel + step).min(self.entries.len().saturating_sub(1));
        } else {
            self.sel = self.sel.saturating_sub(step);
        }
        self.clamp_scroll();
    }

    pub fn go_top(&mut self) {
        self.sel = 0;
        self.clamp_scroll();
    }

    pub fn go_bottom(&mut self) {
        self.sel = self.entries.len().saturating_sub(1);
        self.clamp_scroll();
    }

    /// Entrée : descendre dans un dossier, copier le chemin d'un fichier.
    pub fn enter(&mut self) {
        let Some(e) = self.selected().cloned() else {
            return;
        };
        if e.is_dir {
            self.cwd = e.path;
            self.sel = 0;
            self.scroll = 0;
            self.load();
        } else {
            self.copy_path();
        }
    }

    pub fn parent(&mut self) {
        if let Some(p) = self.cwd.parent() {
            let previous = self.cwd.clone();
            self.cwd = p.to_path_buf();
            self.sel = 0;
            self.scroll = 0;
            self.load();
            if let Some(i) = self
                .entries
                .iter()
                .position(|e| e.path == previous && e.is_dir)
            {
                self.sel = i;
                self.clamp_scroll();
            }
        }
    }

    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.load();
    }

    pub fn refresh(&mut self) {
        self.load_inner(true);
        self.flash("liste relue", true);
    }

    /// Copie le chemin absolu de l'élément sélectionné.
    pub fn copy_path(&mut self) {
        let Some(e) = self.selected().cloned() else {
            return;
        };
        let text = e.path.to_string_lossy().to_string();
        let ok = crate::clipboard::copy(&text);
        self.flash(
            if ok {
                format!("copié : {text}")
            } else {
                "aucun outil presse-papier (wl-copy/xclip/pbcopy)".to_string()
            },
            ok,
        );
    }

    fn flash(&mut self, msg: impl Into<String>, ok: bool) {
        self.status = Some((msg.into(), Instant::now(), ok));
    }

    /// Une entrée = **une seule rangée**, quelle que soit la largeur.
    ///
    /// Bug corrigé : la ligne était composée puis rendue avec `Wrap`, si bien
    /// qu'un nom long la faisait passer sur deux rangées. La fenêtre glissante
    /// (`take(self.rows)`) affichait alors moins d'entrées que prévu et les
    /// derniers dossiers restaient cachés alors que la sélection descendait.
    /// On calcule désormais la largeur disponible **avant** de composer, et on
    /// n'enveloppe plus rien.
    fn build_line(e: &Entry, selected: bool, width: usize) -> Line<'static> {
        let (mark, color) = if e.up {
            ("↰", DIM)
        } else if e.is_dir {
            ("▸", PHOSPHOR)
        } else {
            ("·", DIM)
        };
        let size = if e.is_dir {
            "<DIR>".to_string()
        } else {
            crate::monitor::bytes(e.size)
        };
        // 2 (curseur) + 2 (marque) + 1 (espace) + taille + 1 (espace final)
        let fixed = 2 + 2 + 1 + unicode_width::UnicodeWidthStr::width(size.as_str()) + 1;
        let name_w = width.saturating_sub(fixed);
        let mut name = e.name.clone();
        if unicode_width::UnicodeWidthStr::width(name.as_str()) > name_w {
            name = truncate_width(&name, name_w);
        }
        let pad = name_w.saturating_sub(unicode_width::UnicodeWidthStr::width(name.as_str()));
        Line::from(vec![
            Span::styled(
                if selected { "▶ " } else { "  " },
                Style::default().fg(AMBER).bg(DARK),
            ),
            Span::styled(format!("{mark} "), Style::default().fg(color).bg(DARK)),
            Span::styled(
                name,
                Style::default()
                    .fg(if selected { Color::Black } else { PHOSPHOR })
                    .bg(if selected { PHOSPHOR } else { DARK })
                    .add_modifier(if e.is_dir {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                format!("{}{size} ", " ".repeat(pad)),
                Style::default()
                    .fg(if selected { Color::Black } else { DIM })
                    .bg(if selected { PHOSPHOR } else { DARK }),
            ),
        ])
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(PHOSPHOR))
            .style(Style::default().bg(DARK))
            .title(Span::styled(
                " ▓ 0file ",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height < 3 || inner.width < 8 {
            return;
        }

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);
        self.rows = rows[1].height as usize;
        self.clamp_scroll();

        // Chemin courant, raccourci avec `~`.
        let shown = shorten_home(&self.cwd);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" ⌂ ", Style::default().fg(DIM)),
                Span::styled(shown, Style::default().fg(AMBER)),
            ])),
            rows[0],
        );

        // Liste : fenêtre glissante sur `self.scroll`. Une entrée = une rangée
        // (garanti par `build_line`), donc `take(self.rows)` montre exactement
        // `rows` entrées — avant, un nom long passait sur deux rangées et les
        // derniers dossiers restaient cachés.
        let mut lines: Vec<Line> = Vec::new();
        for (i, e) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(self.rows)
        {
            lines.push(Self::build_line(e, i == self.sel, rows[1].width as usize));
        }
        f.render_widget(
            Paragraph::new(lines).style(Style::default().bg(DARK)),
            rows[1],
        );

        // Pied : statut éphémère, sinon rappel des touches.
        let status = self
            .status
            .as_ref()
            .filter(|(_, at, _)| at.elapsed() < Duration::from_secs(3));
        let footer = if let Some((msg, _, ok)) = status {
            Span::styled(
                format!(" {msg}"),
                Style::default().fg(if *ok { PHOSPHOR } else { AMBER }),
            )
        } else {
            let total = self.entries.len();
            let pos = if total == 0 { 0 } else { self.sel + 1 };
            Span::styled(
                format!(" ↑↓ ↵ c:copier .:cachés  {pos}/{total} "),
                Style::default().fg(DIM),
            )
        };
        f.render_widget(Paragraph::new(Line::from(footer)), rows[2]);
    }
}

/// `~` pour le dossier personnel, sinon chemin tel quel.
pub fn shorten_home(p: &Path) -> String {
    let home = crate::platform::home();
    let s = p.to_string_lossy();
    if !home.is_empty() {
        if let Some(rest) = s.strip_prefix(&home) {
            return format!("~{rest}");
        }
    }
    s.to_string()
}

fn expand_tilde(arg: &str) -> String {
    if arg == "~" {
        return crate::platform::home();
    }
    if let Some(rest) = arg.strip_prefix("~/") {
        return format!("{}/{}", crate::platform::home(), rest);
    }
    arg.to_string()
}

/// Tronque à `width` colonnes, avec `…`.
fn truncate_width(s: &str, width: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width.saturating_sub(1) {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("zer0-file-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("zdir")).unwrap();
        std::fs::create_dir_all(p.join("adir")).unwrap();
        std::fs::write(p.join("b.txt"), b"hello").unwrap();
        std::fs::write(p.join(".cache"), b"x").unwrap();
        p
    }

    #[test]
    fn listing_puts_dirs_first_then_files() {
        let d = tmpdir("order");
        let fe = FileExplorer::open(d.to_str().unwrap());
        let names: Vec<&str> = fe
            .entries
            .iter()
            .filter(|e| !e.up)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["adir", "zdir", "b.txt"], "{names:?}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn hidden_entries_are_filtered_then_shown() {
        let d = tmpdir("hidden");
        let mut fe = FileExplorer::open(d.to_str().unwrap());
        assert!(!fe.entries.iter().any(|e| e.name == ".cache"));
        fe.toggle_hidden();
        assert!(fe.entries.iter().any(|e| e.name == ".cache"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn up_entry_points_to_parent() {
        let d = tmpdir("up");
        let fe = FileExplorer::open(d.join("adir").to_str().unwrap());
        let up = fe.entries.first().expect("..");
        assert!(up.up);
        assert_eq!(up.path, d);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn page_moves_by_visible_height() {
        let d = tmpdir("page");
        for i in 0..30 {
            std::fs::write(d.join(format!("f{i:02}.txt")), b"x").unwrap();
        }
        let mut fe = FileExplorer::open(d.to_str().unwrap());
        fe.rows = 5;
        fe.page(true);
        assert_eq!(fe.sel, 5);
        fe.page(false);
        assert_eq!(fe.sel, 0);
        fe.go_bottom();
        assert_eq!(fe.sel, fe.entries.len() - 1);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn home_is_shortened() {
        let home = crate::platform::home();
        assert_eq!(shorten_home(Path::new(&format!("{home}/src"))), "~/src");
    }

    #[test]
    fn truncate_never_exceeds_width() {
        let s = truncate_width("un nom de fichier très long", 10);
        assert!(unicode_width::UnicodeWidthStr::width(s.as_str()) <= 10);
        assert!(s.ends_with('…'));
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.to_string(),
            path: PathBuf::from(name),
            is_dir,
            size: 12_345,
            up: false,
        }
    }

    #[test]
    fn a_line_never_exceeds_the_available_width() {
        // C'est la garantie qui empêche la sélection de sortir de la fenêtre :
        // si une ligne passait sur deux rangées, `take(rows)` montrerait moins
        // d'entrées que la hauteur disponible, et les derniers dossiers
        // resteraient invisibles.
        for width in [20usize, 30, 40, 60, 100] {
            for (name, is_dir) in [
                ("a", true),
                ("dossier-de-nom-tres-long-qui-deborde", true),
                (
                    "fichier_avec_un_nom_encore_plus_long_que_la_largeur.md",
                    false,
                ),
                ("accentué_é_è_à.txt", false),
                ("日本語のファイル名.txt", false),
            ] {
                let line = FileExplorer::build_line(&entry(name, is_dir), true, width);
                assert!(
                    line.width() <= width,
                    "largeur {width} dépassée ({}) par {name:?}",
                    line.width()
                );
            }
        }
    }

    #[test]
    fn long_names_are_truncated_and_the_size_stays_visible() {
        let e = entry("un-nom-vraiment-tres-long-pour-un-dossier", true);
        let line = FileExplorer::build_line(&e, false, 30);
        let text: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.contains("un-nom"), "{text}");
        assert!(
            text.contains("<DIR>"),
            "la taille doit rester visible : {text}"
        );
    }

    #[test]
    fn a_visible_window_shows_one_entry_per_row() {
        // 30 dossiers pour 5 rangées : en descendant jusqu'au dernier, il doit
        // être dans la fenêtre (`scroll..scroll+rows`).
        let mut fe = FileExplorer {
            cwd: PathBuf::from("."),
            entries: (0..30).map(|_| entry("d", true)).collect(),
            sel: 0,
            scroll: 0,
            rows: 5,
            show_hidden: false,
            status: None,
            cache: Vec::new(),
            cache_used: 0,
            entries_cwd: PathBuf::new(),
            entries_hidden: false,
            entries_mtime: None,
        };
        for _ in 0..30 {
            fe.move_down();
            let last = fe.sel;
            assert!(
                last >= fe.scroll && last < fe.scroll + fe.rows,
                "sélection {last} hors de la fenêtre {}..{}",
                fe.scroll,
                fe.scroll + fe.rows
            );
        }
    }

    #[test]
    fn sort_is_case_insensitive_dirs_first() {
        let mut up = entry("..", true);
        up.up = true;
        let v = vec![
            entry("zeta", false),
            entry("Alpha", false),
            entry("beta", true),
            up,
        ];
        let sorted = sort_entries(v);
        let names: Vec<&str> = sorted.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["..", "beta", "Alpha", "zeta"]);
    }

    #[test]
    fn metadata_parallel_matches_serial() {
        let dir = std::env::temp_dir().join(format!("zer0-0file-meta-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sous-dossier")).unwrap();
        for i in 0..300 {
            std::fs::write(dir.join(format!("f_{i:03}.txt")), b"x").unwrap();
        }
        let mut raw: Vec<(String, PathBuf)> = Vec::new();
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            raw.push((e.file_name().to_string_lossy().to_string(), e.path()));
        }
        let serial: Vec<Option<(bool, u64)>> = raw
            .iter()
            .map(|(_, p)| std::fs::metadata(p).ok().map(|m| (m.is_dir(), m.len())))
            .collect();
        let parallel = metadata_entries(&raw);
        assert_eq!(serial, parallel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_hit_and_refresh_see_new_files() {
        let dir = std::env::temp_dir().join(format!("zer0-0file-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..50 {
            std::fs::write(dir.join(format!("f_{i:03}.txt")), b"x").unwrap();
        }
        let mut fe = FileExplorer::open(dir.to_str().unwrap());
        let n = fe.entries.len();
        fe.load();
        assert_eq!(fe.entries.len(), n, "un hit ne doit rien changer");
        std::fs::write(dir.join("nouveau.txt"), b"x").unwrap();
        fe.refresh();
        assert_eq!(
            fe.entries.len(),
            n + 1,
            "refresh doit voir le nouveau fichier"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_is_bounded_by_number_of_dirs() {
        let base = std::env::temp_dir().join(format!("zer0-0file-bound-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..12 {
            let d = base.join(format!("d{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f.txt"), b"x").unwrap();
        }
        let mut fe = FileExplorer::open(base.to_str().unwrap());
        for i in 0..12 {
            fe.cwd = base.join(format!("d{i:02}"));
            fe.load();
        }
        assert!(
            fe.cache.len() <= CACHE_MAX_DIRS,
            "cache non born? : {}",
            fe.cache.len()
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
