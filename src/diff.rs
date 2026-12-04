//! Diff ligne à ligne pour montrer ce que `text_editor` a **réellement** changé.
//!
//! Pourquoi ici plutôt que dans le rendu : l'outil a l'avant et l'après en main,
//! la TUI n'a que du texte. Calculer le diff dans l'outil évite toute lecture de
//! fichier en plus (et tout I/O par frame).
//!
//! Le format sorti est du **diff unifié** lisible tel quel :
//!
//! ```text
//! @@ -58,8 +58,10 @@
//!    58    options: ChatOptions,
//!   - 61      crate::cancel::clear();
//!   + 61      // B5 : le drapeau n'est remis à zéro que pour un tour…
//! ```
//!
//! Choix assumés :
//! - **CRLF normalisé** avant comparaison : sinon un fichier Windows réécrit à
//!   l'identique apparaît entièrement modifié (faux « tout a changé »).
//! - **Préfixe/suffixe communs retirés** avant l'alignement : une retouche de
//!   3 lignes dans un fichier de 1000 lignes ne coûte pas 1000×1000 cellules de
//!   programmation dynamique.
//! - **Plafond dur** : au-delà de `MAX_DP_LINES`, on renonce à l'alignement fin
//!   (mémoire quadratique) et on signale un remplacement de bloc.
//! - Aucune dépendance ajoutée.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

/// Nombre de lignes de contexte autour de chaque changement.
pub const CONTEXT: usize = 3;

/// Au-delà de cette taille (après retrait du préfixe/suffixe commun), on renonce
/// à l'alignement optimal : `n × m` entiers coûterait des centaines de Mo sur un
/// fichier de 20 000 lignes.
const MAX_DP_LINES: usize = 2000;

/// Statistiques d'un diff (ce qu'on affiche même replié).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub added: usize,
    pub removed: usize,
}

impl Stats {
    /// `(+3 / -1)`, ou vide quand rien n'a changé.
    pub fn label(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        format!("(+{} / -{})", self.added, self.removed)
    }

    pub fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0
    }

    /// Réécriture : beaucoup d'ajouts **et** beaucoup de suppressions.
    ///
    /// C'est le signal qui compte pour l'utilisateur : un modèle qui « corrige »
    /// en réécrivant tout le fichier. On le nomme au lieu de le laisser deviner.
    pub fn looks_like_rewrite(&self) -> bool {
        let max = self.added.max(self.removed);
        let min = self.added.min(self.removed);
        max >= 20 && min * 100 / max >= 60
    }
}

/// Nature d'une ligne de diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Added,
    Removed,
    Context,
}

impl Kind {
    /// Préfixe affiché (`+`, `-`, ` `) ; l'en-tête `@@` est en contexte.
    pub fn marker(self) -> char {
        match self {
            Kind::Added => '+',
            Kind::Removed => '-',
            Kind::Context => ' ',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: Kind,
    pub text: String,
}

/// Résultat complet : lignes de diff (en-têtes `@@` compris) + statistiques.
#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub lines: Vec<DiffLine>,
    pub stats: Stats,
    /// Nombre de lignes réellement changées, avant plafonnement d'affichage.
    pub changed: usize,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.stats.is_empty()
    }

    /// Rendu `text/diff` prêt à mettre dans un bloc ```diff```.
    ///
    /// `max` plafonne le nombre de lignes **affichées** ; les lignes en trop sont
    /// remplacées par un marqueur explicite (on ne tronque jamais en silence).
    pub fn render(&self, max: usize) -> String {
        let mut out = String::new();
        let mut shown = 0usize;
        let mut skipped = 0usize;
        for line in &self.lines {
            if max > 0 && shown >= max {
                skipped += 1;
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            // L'en-tête `@@` n'a pas de préfixe dans un diff unifié.
            if line.text.starts_with("@@") {
                out.push_str(&line.text);
            } else {
                out.push(line.kind.marker());
                out.push(' ');
                out.push_str(&line.text);
            }
            shown += 1;
        }
        if skipped > 0 {
            out.push_str(&format!("\n… {skipped} ligne(s) masquée(s)"));
        }
        out
    }
}

/// Combien de lignes de diff un **modèle** reçoit dans un résultat d'outil.
///
/// L'utilisateur voit le diff complet (40 lignes repliables) ; le modèle n'a
/// aucun besoin de relire ce qu'il vient d'écrire. Garder 40 lignes dans le
/// contexte coûtait ~400 tokens par écriture, pour rien.
pub const MODEL_MAX_LINES: usize = 12;

/// Réduit les blocs ```diff``` d'un texte à `max` lignes de contenu.
///
/// Tout le reste du texte (et les autres blocs de code) est laissé intact :
/// cette fonction ne sert qu'à préparer la copie envoyée au modèle.
pub fn cap_diff_blocks(text: &str, max: usize) -> String {
    if !text.contains("```diff") {
        return text.to_string();
    }
    // Un seul builder : l'ancienne version allouait une `String` par ligne
    // puis faisait un `join`.
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    let mut in_diff = false;
    let mut shown = 0usize;
    let mut omitted = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_diff {
                if omitted > 0 {
                    let marker = format!("… {omitted} ligne(s) de diff omises");
                    push_capped_line(&mut out, &mut first, &marker);
                    omitted = 0;
                }
                in_diff = false;
            } else if trimmed.trim_start_matches("```").trim() == "diff" {
                in_diff = true;
                shown = 0;
            }
            push_capped_line(&mut out, &mut first, line);
            continue;
        }
        if in_diff {
            if shown < max {
                push_capped_line(&mut out, &mut first, line);
                shown += 1;
            } else {
                omitted += 1;
            }
        } else {
            push_capped_line(&mut out, &mut first, line);
        }
    }
    if omitted > 0 {
        let marker = format!("… {omitted} ligne(s) de diff omises");
        push_capped_line(&mut out, &mut first, &marker);
    }
    out
}

#[inline]
fn push_capped_line(out: &mut String, first: &mut bool, line: &str) {
    if !*first {
        out.push('\n');
    }
    *first = false;
    out.push_str(line);
}

/// Une opération d'alignement désigne sa ligne par un **index**, pas par une
/// `String` clonée : un fichier de 20 000 lignes ne coûte plus 20 000
/// allocations avant même de savoir quelles lignes seront affichées.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// Ligne commune : index dans l'ancien texte.
    Context(usize),
    /// Ligne supprimée : index dans l'ancien texte.
    Removed(usize),
    /// Ligne ajoutée : index dans le nouveau texte.
    Added(usize),
}

impl Op {
    fn kind(self) -> Kind {
        match self {
            Op::Context(_) => Kind::Context,
            Op::Removed(_) => Kind::Removed,
            Op::Added(_) => Kind::Added,
        }
    }
}

/// Découpe sans allouer : `str::lines` reconnaît déjà `\n` **et** `\r\n`.
/// L'ancienne normalisation `replace("\r\n", "\n")` construisait une copie
/// complète du fichier pour un résultat identique.
fn split_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// Diff unifié entre `old` et `new`.
pub fn unified(old: &str, new: &str) -> Diff {
    let a = split_lines(old);
    let b = split_lines(new);

    // 1. Retirer les lignes communes de tête et de queue.
    let mut start = 0usize;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut end = 0usize;
    while end + start < a.len()
        && end + start < b.len()
        && a[a.len() - 1 - end] == b[b.len() - 1 - end]
    {
        end += 1;
    }
    let mid_a = &a[start..a.len() - end];
    let mid_b = &b[start..b.len() - end];
    if mid_a.is_empty() && mid_b.is_empty() {
        return Diff::default();
    }

    // 2. Alignement du milieu (LCS) — ou remplacement de bloc si trop gros.
    let mid: Vec<Op> = if mid_a.len() > MAX_DP_LINES || mid_b.len() > MAX_DP_LINES {
        let mut ops = Vec::with_capacity(mid_a.len() + mid_b.len());
        ops.extend((start..start + mid_a.len()).map(Op::Removed));
        ops.extend((start..start + mid_b.len()).map(Op::Added));
        ops
    } else {
        let cells = mid_a.len().saturating_mul(mid_b.len());
        if cells > MYERS_MIN_DP_CELLS {
            let ha = prepare_line_hashes(old, &a);
            let hb = prepare_line_hashes(new, &b);
            diff_ops_with(
                mid_a,
                mid_b,
                Some((&ha[start..a.len() - end], &hb[start..b.len() - end])),
                start,
                start,
            )
        } else {
            diff_ops(mid_a, mid_b, start, start)
        }
    };

    // 3. Reconstitue le fichier complet, puis ne garde que les hunks utiles.
    let mut ops: Vec<Op> = Vec::with_capacity(a.len() + mid.len());
    ops.extend((0..start).map(Op::Context));
    ops.extend(mid);
    ops.extend((a.len() - end..a.len()).map(Op::Context));

    let mut stats = Stats::default();
    let mut changed = 0usize;
    for op in &ops {
        match op.kind() {
            Kind::Added => stats.added += 1,
            Kind::Removed => stats.removed += 1,
            Kind::Context => {}
        }
        if op.kind() != Kind::Context {
            changed += 1;
        }
    }

    // Positions cumulées : nombre de lignes avant l'indice `i` dans l'ancien et
    // dans le nouveau fichier (sert aux en-têtes `@@ -a,n +b,m @@`).
    let mut old_pos = Vec::with_capacity(ops.len() + 1);
    let mut new_pos = Vec::with_capacity(ops.len() + 1);
    let (mut o, mut n) = (0usize, 0usize);
    for op in &ops {
        old_pos.push(o);
        new_pos.push(n);
        match op.kind() {
            Kind::Added => n += 1,
            Kind::Removed => o += 1,
            Kind::Context => {
                o += 1;
                n += 1;
            }
        }
    }
    old_pos.push(o);
    new_pos.push(n);

    // Regroupe les changements proches (±CONTEXT lignes de contexte).
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        if op.kind() == Kind::Context {
            continue;
        }
        let from = i.saturating_sub(CONTEXT);
        let to = (i + CONTEXT).min(ops.len().saturating_sub(1));
        match groups.last_mut() {
            Some(g) if from <= g.1 + 1 => g.1 = g.1.max(to),
            _ => groups.push((from, to)),
        }
    }

    let mut lines = Vec::new();
    for (from, to) in groups {
        let old_count = old_pos[to + 1] - old_pos[from];
        let new_count = new_pos[to + 1] - new_pos[from];
        // Convention diff : un côté vide s'écrit `-0,0` (création) ou `+0,0`
        // (suppression), pas `-1,0`.
        let old_start = if old_count == 0 {
            old_pos[from]
        } else {
            old_pos[from] + 1
        };
        let new_start = if new_count == 0 {
            new_pos[from]
        } else {
            new_pos[from] + 1
        };
        lines.push(DiffLine {
            kind: Kind::Context,
            text: format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
        });
        for op in &ops[from..=to] {
            let (kind, text) = match *op {
                Op::Context(i) => (Kind::Context, a[i]),
                Op::Removed(i) => (Kind::Removed, a[i]),
                Op::Added(j) => (Kind::Added, b[j]),
            };
            // Seules les lignes des hunks affichés sont copiées.
            lines.push(DiffLine {
                kind,
                text: text.to_string(),
            });
        }
    }

    Diff {
        lines,
        stats,
        changed,
    }
}

/// Alignement LCS classique, rendu en opérations (contexte / ajout / suppression).
///
/// La table DP est **plate** (une allocation, accès contigus) et les opérations
/// ne contiennent que des index ; les textes ne sont copiés qu'au rendu du hunk.
fn lcs_ops(a: &[&str], b: &[&str], a_off: usize, b_off: usize) -> Vec<Op> {
    let (n, m) = (a.len(), b.len());
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        let row = i * w;
        let next = row + w;
        for j in (0..m).rev() {
            dp[row + j] = if a[i] == b[j] {
                dp[next + j + 1] + 1
            } else {
                dp[next + j].max(dp[row + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(Op::Context(a_off + i));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
            ops.push(Op::Removed(a_off + i));
            i += 1;
        } else {
            ops.push(Op::Added(b_off + j));
            j += 1;
        }
    }
    ops.extend((i..n).map(|k| Op::Removed(a_off + k)));
    ops.extend((j..m).map(|k| Op::Added(b_off + k)));
    ops
}

/// En dessous de ce nombre de cellules, le DP plat reste plus rapide que
/// Myers (moins de surcoût, meilleure localité).
const MYERS_MIN_DP_CELLS: usize = 250_000;

/// Choisit entre DP et Myers selon la taille de la zone modifiée.
fn diff_ops(a: &[&str], b: &[&str], a_off: usize, b_off: usize) -> Vec<Op> {
    diff_ops_with(a, b, None, a_off, b_off)
}

fn diff_ops_with(
    a: &[&str],
    b: &[&str],
    hashes: Option<(&[u64], &[u64])>,
    a_off: usize,
    b_off: usize,
) -> Vec<Op> {
    let cells = a.len().saturating_mul(b.len());
    if cells <= MYERS_MIN_DP_CELLS {
        return lcs_ops(a, b, a_off, b_off);
    }
    // Réécriture totale : aucune ligne commune. Le LCS vaut zéro, inutile de
    // lancer Myers (qui payerait O((N+M)²) avant de renoncer).
    let common = match hashes {
        Some((ha, hb)) => has_common_hash(ha, hb),
        None => has_common_line(a, b),
    };
    if !common {
        let mut ops = Vec::with_capacity(a.len() + b.len());
        ops.extend((0..a.len()).map(|i| Op::Removed(a_off + i)));
        ops.extend((0..b.len()).map(|j| Op::Added(b_off + j)));
        return ops;
    }
    match hashes {
        Some(hashes) => myers_ops_with(a, b, Some(hashes), a_off, b_off),
        None => myers_ops(a, b, a_off, b_off),
    }
}

fn has_common_line(a: &[&str], b: &[&str]) -> bool {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let set: HashSet<&str> = small.iter().copied().collect();
    large.iter().any(|line| set.contains(line))
}

fn has_common_hash(a: &[u64], b: &[u64]) -> bool {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let set: HashSet<u64> = small.iter().copied().collect();
    large.iter().any(|h| set.contains(h))
}

const LINE_CACHE_CAP: usize = 8;
const LINE_CACHE_MAX_INPUT: usize = 4 * 1024 * 1024;

type LineKey = (u64, u64, usize);
type LineCache = Mutex<VecDeque<(LineKey, Arc<Vec<u64>>)>>;

static LINE_CACHE: OnceLock<LineCache> = OnceLock::new();

fn line_cache() -> &'static LineCache {
    LINE_CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn cache_get_line(key: LineKey) -> Option<Arc<Vec<u64>>> {
    let mut cache = line_cache().lock().ok()?;
    let pos = cache.iter().position(|(k, _)| *k == key)?;
    let entry = cache.remove(pos)?;
    let out = entry.1.clone();
    cache.push_back(entry);
    Some(out)
}

fn cache_put_line(key: LineKey, hashes: Arc<Vec<u64>>) {
    let Ok(mut cache) = line_cache().lock() else {
        return;
    };
    cache.push_back((key, hashes));
    while cache.len() > LINE_CACHE_CAP {
        cache.pop_front();
    }
}

#[inline]
fn hash_text(text: &str) -> (u64, u64) {
    let mut a = 0xcbf2_9ce4_8422_2325u64;
    let mut b = 0x9e37_79b9_7f4a_7c15u64;
    for &x in text.as_bytes() {
        a = (a ^ x as u64).wrapping_mul(0x1000_0000_01b3);
        b = (b.rotate_left(5) ^ x as u64).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }
    (
        a ^ text.len() as u64,
        b ^ (text.len() as u64).rotate_left(32),
    )
}

fn prepare_line_hashes(text: &str, lines: &[&str]) -> Arc<Vec<u64>> {
    if text.len() > LINE_CACHE_MAX_INPUT {
        return Arc::new(line_hashes(lines));
    }
    let (h1, h2) = hash_text(text);
    let key = (h1, h2, text.len());
    if let Some(hit) = cache_get_line(key) {
        return hit;
    }
    let hashes = Arc::new(line_hashes(lines));
    cache_put_line(key, hashes.clone());
    hashes
}

/// Myers avec recherche du « serpent du milieu » (division récursive).
///
/// Contrairement au DP, la mémoire reste linéaire : on ne stocke que les
/// diagonales actives. Les plages sont traitées avec une pile explicite pour
/// éviter une récursion profonde.
fn myers_ops(a: &[&str], b: &[&str], a_off: usize, b_off: usize) -> Vec<Op> {
    myers_ops_with(a, b, None, a_off, b_off)
}

fn myers_ops_with(
    a: &[&str],
    b: &[&str],
    hashes: Option<(&[u64], &[u64])>,
    a_off: usize,
    b_off: usize,
) -> Vec<Op> {
    let eq = |i: usize, j: usize| match hashes {
        Some((ha, hb)) => ha[i] == hb[j] && a[i] == b[j],
        None => a[i] == b[j],
    };
    let mut ops = Vec::with_capacity(a.len() + b.len());
    let mut stack = vec![(0usize, a.len(), 0usize, b.len())];

    while let Some((a0, a1, b0, b1)) = stack.pop() {
        let n = a1 - a0;
        let m = b1 - b0;
        if n == 0 {
            ops.extend((b_off + b0..b_off + b1).map(Op::Added));
            continue;
        }
        if m == 0 {
            ops.extend((a_off + a0..a_off + a1).map(Op::Removed));
            continue;
        }

        // Préfixe commun : le sortir tout de suite évite du travail à Myers.
        let mut p = 0usize;
        while p < n && p < m && eq(a0 + p, b0 + p) {
            p += 1;
        }
        if p > 0 {
            ops.extend((a_off + a0..a_off + a0 + p).map(Op::Context));
            if a0 + p < a1 || b0 + p < b1 {
                stack.push((a0 + p, a1, b0 + p, b1));
            }
            continue;
        }

        if n.saturating_mul(m) <= MYERS_MIN_DP_CELLS {
            ops.extend(lcs_ops(&a[a0..a1], &b[b0..b1], a_off + a0, b_off + b0));
            continue;
        }

        let split = match hashes {
            Some((ha, hb)) => {
                bisect_split(&a[a0..a1], &b[b0..b1], Some(&ha[a0..a1]), Some(&hb[b0..b1]))
            }
            None => bisect_split(&a[a0..a1], &b[b0..b1], None, None),
        };
        if let Some((x, y)) = split {
            if (x > 0 || y > 0) && (x < n || y < m) {
                // Droite puis gauche : la pile (LIFO) traite la gauche d'abord.
                stack.push((a0 + x, a1, b0 + y, b1));
                stack.push((a0, a0 + x, b0, b0 + y));
                continue;
            }
        }

        // Aucun point de coupe exploitable : repli DP, puis remplacement si la
        // zone est trop grande pour la table.
        if n <= MAX_DP_LINES && m <= MAX_DP_LINES {
            ops.extend(lcs_ops(&a[a0..a1], &b[b0..b1], a_off + a0, b_off + b0));
        } else {
            ops.extend((a0..a1).map(|i| Op::Removed(a_off + i)));
            ops.extend((b0..b1).map(|j| Op::Added(b_off + j)));
        }
    }

    ops
}

/// Hash de ligne, pour comparer des `u64` avant de retomber sur `&str`.
fn line_hash(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        h = (h ^ b as u64).wrapping_mul(0x1000_0000_01b3);
    }
    h ^ s.len() as u64
}

fn line_hashes(lines: &[&str]) -> Vec<u64> {
    lines.iter().map(|l| line_hash(l)).collect()
}

/// Trouve le point de coupe du serpent du milieu (Myers linéaire).
fn bisect_split(
    a: &[&str],
    b: &[&str],
    ha: Option<&[u64]>,
    hb: Option<&[u64]>,
) -> Option<(usize, usize)> {
    let eq = |i: usize, j: usize| match (ha, hb) {
        (Some(ha), Some(hb)) => ha[i] == hb[j] && a[i] == b[j],
        _ => a[i] == b[j],
    };
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max_d = (n + m + 1) / 2;
    let v_offset = max_d;
    let v_length = (2 * max_d + 2) as usize;
    let mut v1 = vec![-1isize; v_length];
    let mut v2 = vec![-1isize; v_length];
    v1[(v_offset + 1) as usize] = 0;
    v2[(v_offset + 1) as usize] = 0;

    let delta = n - m;
    let front = delta % 2 != 0;
    let mut k1start = 0isize;
    let mut k1end = 0isize;
    let mut k2start = 0isize;
    let mut k2end = 0isize;

    for d in 0..max_d {
        let mut k1 = -d + k1start;
        let end1 = d - k1end;
        while k1 <= end1 {
            let idx = v_offset + k1;
            let x1 = if k1 == -d || (k1 != d && v1[(idx - 1) as usize] < v1[(idx + 1) as usize]) {
                v1[(idx + 1) as usize]
            } else {
                v1[(idx - 1) as usize] + 1
            };
            let mut x = x1;
            let mut y = x1 - k1;
            while x >= 0 && y >= 0 && x < n && y < m && eq(x as usize, y as usize) {
                x += 1;
                y += 1;
            }
            v1[idx as usize] = x;
            if x > n {
                k1end += 2;
            } else if y > m {
                k1start += 2;
            } else if front {
                let k2_offset = v_offset + delta - k1;
                if k2_offset >= 0 && (k2_offset as usize) < v_length {
                    let x2 = v2[k2_offset as usize];
                    if x2 != -1 && x >= n - x2 && x >= 0 && y >= 0 && x <= n && y <= m {
                        return Some((x as usize, y as usize));
                    }
                }
            }
            k1 += 2;
        }

        let mut k2 = -d + k2start;
        let end2 = d - k2end;
        while k2 <= end2 {
            let idx = v_offset + k2;
            let x2 = if k2 == -d || (k2 != d && v2[(idx - 1) as usize] < v2[(idx + 1) as usize]) {
                v2[(idx + 1) as usize]
            } else {
                v2[(idx - 1) as usize] + 1
            };
            let mut x = x2;
            let mut y = x2 - k2;
            while x >= 0
                && y >= 0
                && x < n
                && y < m
                && eq((n - x - 1) as usize, (m - y - 1) as usize)
            {
                x += 1;
                y += 1;
            }
            v2[idx as usize] = x;
            if x > n {
                k2end += 2;
            } else if y > m {
                k2start += 2;
            } else if !front {
                let k1_offset = v_offset + delta - k2;
                if k1_offset >= 0 && (k1_offset as usize) < v_length {
                    let x1 = v1[k1_offset as usize];
                    if x1 != -1 {
                        let y1 = v_offset + x1 - k1_offset;
                        if x1 >= n - x && x1 >= 0 && y1 >= 0 && x1 <= n && y1 <= m {
                            return Some((x1 as usize, y1 as usize));
                        }
                    }
                }
            }
            k2 += 2;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(d: &Diff) -> Vec<(char, String)> {
        d.lines
            .iter()
            .map(|l| (l.kind.marker(), l.text.clone()))
            .collect()
    }

    #[test]
    fn identical_text_has_no_diff() {
        let d = unified("a\nb\nc\n", "a\nb\nc\n");
        assert!(d.is_empty());
        assert!(d.lines.is_empty());
        assert_eq!(d.stats.label(), "");
    }

    #[test]
    fn one_added_line_is_reported_with_context() {
        let d = unified("a\nb\nc\n", "a\nb\nNEW\nc\n");
        assert_eq!(
            d.stats,
            Stats {
                added: 1,
                removed: 0
            }
        );
        let k = kinds(&d);
        assert_eq!(k[0].0, ' ', "l'en-tête @@ est une ligne de contexte");
        assert!(k[0].1.starts_with("@@ -"), "{:?}", k[0]);
        assert!(k.iter().any(|(m, t)| *m == '+' && t == "NEW"));
        assert!(
            k.iter().any(|(m, t)| *m == ' ' && t == "b"),
            "contexte absent"
        );
    }

    #[test]
    fn replacement_shows_both_sides() {
        let d = unified("x = 1\ny = 2\n", "x = 1\ny = 3\n");
        assert_eq!(
            d.stats,
            Stats {
                added: 1,
                removed: 1
            }
        );
        let k = kinds(&d);
        assert!(k.iter().any(|(m, t)| *m == '-' && t == "y = 2"));
        assert!(k.iter().any(|(m, t)| *m == '+' && t == "y = 3"));
    }

    #[test]
    fn crlf_rewrite_of_the_same_text_is_not_a_change() {
        // Le piège Windows : mêmes lignes, fins de ligne différentes.
        let d = unified("a\nb\nc\n", "a\r\nb\r\nc\r\n");
        assert!(
            d.is_empty(),
            "CRLF ne doit pas produire de faux diff : {d:?}"
        );
    }

    #[test]
    fn unchanged_head_and_tail_do_not_appear() {
        let old = (1..=50)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = old.replace("l25", "l25-modifiee");
        let d = unified(&old, &new);
        assert_eq!(
            d.stats,
            Stats {
                added: 1,
                removed: 1
            }
        );
        // En-tête + 3 lignes avant + 1 - + 1 + + 3 après = 9.
        assert!(d.lines.len() <= 10, "trop de lignes : {}", d.lines.len());
        let out = d.render(0);
        assert!(out.contains("l25-modifiee"));
        assert!(
            !out.contains("l1\n"),
            "la tête du fichier ne doit pas apparaître"
        );
    }

    #[test]
    fn render_caps_and_says_how_many_lines_were_hidden() {
        let new = (1..=40)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let d = unified("", &new);
        assert_eq!(d.stats.added, 40);
        let out = d.render(10);
        let body: Vec<&str> = out.lines().filter(|l| !l.starts_with('…')).collect();
        assert_eq!(body.len(), 10, "plafond non respecté : {out}");
        assert!(out.contains("31 ligne(s) masquée(s)"), "{out}");
        assert!(
            out.starts_with("@@ -0,0 +1,40 @@"),
            "en-tête absent : {out}"
        );
    }

    #[test]
    fn only_diff_fences_are_capped() {
        let text = "Remplacement (+3 / -1)\n```rust\nfn a() {}\n```\n```diff\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n```\nfin";
        let capped = cap_diff_blocks(text, 2);
        // 2 lignes de diff gardées, le reste annoncé.
        assert!(capped.contains("@@ -1,2 +1,2 @@\n a"), "{capped}");
        assert!(capped.contains("2 ligne(s) de diff omises"), "{capped}");
        assert!(
            !capped.contains("+c"),
            "ligne au-delà du plafond conservée : {capped}"
        );
        // Le bloc rust et la prose sont intacts.
        assert!(capped.contains("fn a() {}"), "{capped}");
        assert!(capped.starts_with("Remplacement (+3 / -1)"), "{capped}");
        assert!(capped.ends_with("fin"), "{capped}");
    }

    #[test]
    fn text_without_diff_is_returned_unchanged() {
        let text = "sortie d'outil banale\nligne 2";
        assert_eq!(cap_diff_blocks(text, 12), text);
    }

    #[test]
    fn cap_under_the_limit_changes_nothing() {
        let text = "```diff\n@@ -1 +1 @@\n-a\n+b\n```";
        assert_eq!(cap_diff_blocks(text, 12), text);
    }

    #[test]
    fn rewrite_is_named_as_such() {
        let big = Stats {
            added: 40,
            removed: 38,
        };
        assert!(big.looks_like_rewrite());
        // Une vraie retouche ne crie pas au loup.
        let small = Stats {
            added: 4,
            removed: 2,
        };
        assert!(!small.looks_like_rewrite());
        // Un ajout massif sans suppression non plus.
        let add = Stats {
            added: 60,
            removed: 0,
        };
        assert!(!add.looks_like_rewrite());
    }

    #[test]
    fn huge_block_replacement_still_works_without_blowing_memory() {
        let old = (1..=3000)
            .map(|i| format!("a{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (1..=3000)
            .map(|i| format!("b{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let d = unified(&old, &new);
        assert_eq!(
            d.stats,
            Stats {
                added: 3000,
                removed: 3000
            }
        );
        assert!(!d.lines.is_empty());
    }

    #[test]
    fn large_scattered_changes_use_myers_and_keep_stats() {
        let old: String = (0..600)
            .map(|i| format!("ligne {i} : contenu commun\n"))
            .collect();
        let mut new = old.clone();
        for i in (0..600).step_by(20) {
            new = new.replace(
                &format!("ligne {i} : contenu commun"),
                &format!("ligne {i} : contenu modifie"),
            );
        }
        let d = unified(&old, &new);
        assert_eq!(
            d.stats,
            Stats {
                added: 30,
                removed: 30
            }
        );
        assert!(d.render(0).contains("contenu modifie"));
    }

    #[test]
    fn large_rewrite_has_no_context_line() {
        let old: String = (0..600).map(|i| format!("ancien {i}\n")).collect();
        let new: String = (0..600).map(|i| format!("nouveau {i}\n")).collect();
        let d = unified(&old, &new);
        assert_eq!(
            d.stats,
            Stats {
                added: 600,
                removed: 600
            }
        );
        assert!(d
            .lines
            .iter()
            .all(|l| l.kind != Kind::Context || l.text.starts_with("@@")));
    }

    fn op_counts(ops: &[Op]) -> (usize, usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        let mut context = 0;
        for op in ops {
            match op {
                Op::Added(_) => added += 1,
                Op::Removed(_) => removed += 1,
                Op::Context(_) => context += 1,
            }
        }
        (added, removed, context)
    }

    fn assert_ops_reconstruct(ops: &[Op], a: &[&str], b: &[&str]) {
        let mut ai = 0usize;
        let mut bi = 0usize;
        for op in ops {
            match *op {
                Op::Context(i) => {
                    assert_eq!(i, ai);
                    assert_eq!(a[i], b[bi]);
                    ai += 1;
                    bi += 1;
                }
                Op::Removed(i) => {
                    assert_eq!(i, ai);
                    ai += 1;
                }
                Op::Added(j) => {
                    assert_eq!(j, bi);
                    bi += 1;
                }
            }
        }
        assert_eq!(ai, a.len());
        assert_eq!(bi, b.len());
    }

    fn next_rand(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed >> 33
    }

    #[test]
    fn myers_matches_dp_and_reconstructs() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        for case in 0..300 {
            let n = 20 + (next_rand(&mut seed) as usize % 21);
            let m = 20 + (next_rand(&mut seed) as usize % 21);
            let a: Vec<String> = (0..n)
                .map(|_| format!("l{}", next_rand(&mut seed) % 6))
                .collect();
            let b: Vec<String> = (0..m)
                .map(|_| format!("l{}", next_rand(&mut seed) % 7))
                .collect();
            let ar: Vec<&str> = a.iter().map(String::as_str).collect();
            let br: Vec<&str> = b.iter().map(String::as_str).collect();

            let dp = lcs_ops(&ar, &br, 0, 0);
            let myers = myers_ops(&ar, &br, 0, 0);
            assert_eq!(
                op_counts(&dp),
                op_counts(&myers),
                "case {case}: n={n} m={m} a={a:?} b={b:?}"
            );
            assert_ops_reconstruct(&myers, &ar, &br);

            let ha = line_hashes(&ar);
            let hb = line_hashes(&br);
            let hashed = myers_ops_with(&ar, &br, Some((&ha, &hb)), 0, 0);
            assert_eq!(
                op_counts(&myers),
                op_counts(&hashed),
                "hashed case {case}: n={n} m={m}"
            );
            assert_ops_reconstruct(&hashed, &ar, &br);
        }
    }

    #[test]
    #[ignore]
    fn bench_myers() {
        use std::hint::black_box;
        use std::time::Instant;

        let n = 2000usize;
        let base: Vec<String> = (0..n)
            .map(|i| format!("ligne {i} : contenu de test avec des mots repetes"))
            .collect();
        let ar: Vec<&str> = base.iter().map(String::as_str).collect();
        let ha = line_hashes(&ar);

        for &changes in &[20usize, 100, 400] {
            let mut modified = base.clone();
            for c in 0..changes {
                let idx = c * (n - 1) / changes;
                modified[idx].push_str(" modifiee");
            }
            let br: Vec<&str> = modified.iter().map(String::as_str).collect();
            let hb = line_hashes(&br);
            let iters = match changes {
                20 => 20,
                100 => 10,
                _ => 5,
            };
            let mut sink = 0usize;

            let t = Instant::now();
            for _ in 0..iters {
                let ops = lcs_ops(black_box(&ar), black_box(&br), 0, 0);
                sink += ops.len();
            }
            let dp = t.elapsed();

            let t = Instant::now();
            for _ in 0..iters {
                let ops = myers_ops(black_box(&ar), black_box(&br), 0, 0);
                sink += ops.len();
            }
            let myers = t.elapsed();

            let t = Instant::now();
            for _ in 0..iters {
                let ops = myers_ops_with(
                    black_box(&ar),
                    black_box(&br),
                    Some((black_box(&ha), black_box(&hb))),
                    0,
                    0,
                );
                sink += ops.len();
            }
            let myers_hash = t.elapsed();
            eprintln!(
                "diff 2000 lines, {changes} changes: DP={dp:?} Myers={myers:?} Myers+hash={myers_hash:?} ratio={:.2} hash_ratio={:.2} (sink={sink})",
                dp.as_secs_f64() / myers.as_secs_f64(),
                myers.as_secs_f64() / myers_hash.as_secs_f64()
            );
        }
    }

    #[test]
    #[ignore]
    fn bench_cap_diff_blocks() {
        use std::hint::black_box;
        use std::time::Instant;

        let mut text = String::from("Sortie d'outil :\n```diff\n");
        for i in 0..2_000 {
            text.push_str(&format!("-ligne {i}\n+ligne {i} modifiee\n"));
        }
        text.push_str("```\nFin.\n");
        let iters = 5_000usize;
        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iters {
            sink += cap_diff_blocks(black_box(&text), 12).len();
        }
        eprintln!(
            "cap_diff_blocks: {:?} for {iters} iterations ({} bytes, sink={sink})",
            t.elapsed(),
            text.len()
        );
    }

    #[test]
    #[ignore]
    fn bench_unified() {
        use std::hint::black_box;
        use std::time::Instant;

        let base: String = (0..400)
            .map(|i| format!("ligne {i} : le contenu de test contient des mots repetes\n"))
            .collect();
        let mut appended = base.clone();
        appended.push_str("ligne ajoutee a la fin\n");

        let mut modified = base.clone();
        modified = modified.replace("ligne 200 :", "ligne 200 modifiee :");

        let iterations = 5000usize;
        for (name, new) in [("append", &appended), ("middle", &modified)] {
            let t = Instant::now();
            let mut sink = 0usize;
            for _ in 0..iterations {
                let d = unified(black_box(&base), black_box(new));
                sink += d.changed + d.lines.len();
            }
            let elapsed = t.elapsed();
            eprintln!("unified {name}: {elapsed:?} for {iterations} iterations (sink={sink})");
        }
    }

    #[test]
    #[ignore]
    fn bench_workload_parts() {
        use std::hint::black_box;
        use std::time::Instant;

        let base: String = (0..400)
            .map(|i| format!("ligne {i} : le contenu de test contient des mots repetes\n"))
            .collect();
        let mut modified = base.clone();
        modified.push_str("ligne ajoutee a la fin\n");
        let iterations = 2000usize;

        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iterations {
            let d = unified(black_box(&base), black_box(&modified));
            sink += d.changed + d.lines.len();
        }
        eprintln!("part unified: {:?} (sink={sink})", t.elapsed());

        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iterations {
            let capped = crate::diff::cap_diff_blocks(black_box(&base), 200);
            sink += capped.len();
        }
        eprintln!("part cap_diff_blocks: {:?} (sink={sink})", t.elapsed());

        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iterations {
            let toks = crate::knowledge::tokens(black_box(&base));
            sink += toks.len();
        }
        eprintln!("part tokens: {:?} (sink={sink})", t.elapsed());

        let mut buf = base.clone();
        let t = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iterations {
            buf.push('x');
            crate::util::truncate_utf8(black_box(&mut buf), 2000);
            sink += buf.len();
        }
        eprintln!("part truncate_utf8: {:?} (sink={sink})", t.elapsed());
    }
}
