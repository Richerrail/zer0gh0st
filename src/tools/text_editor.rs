use serde_json::json;
use std::fs;
use std::path::Path;

use super::ToolSpec;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "text_editor",
        description: "View, create, edit or delete text files. Commands: view, create, str_replace, insert, delete. \
                      For `create`, `file_text` is REQUIRED and must contain the FULL file content — \
                      an empty `file_text` writes nothing and is reported as an error. \
                      Use `delete` to clean up temporary/test files after verification.",
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "enum": ["view", "create", "str_replace", "insert", "delete"],
                    "description": "The action to perform."
                },
                "path": { "type": "string", "description": "Absolute file path." },
                "offset": { "type": "integer", "description": "view: first line (1-based, default 1)." },
                "limit": { "type": "integer", "description": "view: max lines (default 400, max 2000)." },
                "file_text": { "type": "string", "description": "FULL content for `create` (required)." },
                "content": { "type": "string", "description": "Alias for `file_text`." },
                "old_str": { "type": "string", "description": "Text to replace for `str_replace`." },
                "new_str": { "type": "string", "description": "Replacement / inserted text." },
                "insert_line": { "type": "integer", "description": "1-based line for `insert`." }
            },
            "required": ["command", "path"]
        }),
    }
}

pub fn run(args: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return format!("Erreur: arguments JSON invalides ({e})"),
    };
    let command = v
        .get("command")
        .and_then(|x| x.as_str())
        .unwrap_or_default();
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or_default();
    if path.is_empty() {
        return "Erreur: `path` manquant".into();
    }

    let content = v
        .get("file_text")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("content").and_then(|x| x.as_str()))
        .or_else(|| v.get("text").and_then(|x| x.as_str()))
        .unwrap_or("");

    match command {
        "view" => view(
            path,
            v.get("offset").and_then(|x| x.as_u64()).map(|n| n as usize),
            v.get("limit").and_then(|x| x.as_u64()).map(|n| n as usize),
        ),
        "create" => create(path, content),
        "str_replace" => str_replace(
            path,
            v.get("old_str")
                .and_then(|x| x.as_str())
                .unwrap_or_default(),
            v.get("new_str")
                .and_then(|x| x.as_str())
                .unwrap_or_default(),
        ),
        "insert" => insert(
            path,
            v.get("insert_line").and_then(|x| x.as_i64()).unwrap_or(1) as usize,
            v.get("new_str")
                .and_then(|x| x.as_str())
                .unwrap_or_default(),
        ),
        "delete" | "remove" => delete(path),
        other => format!("Erreur: commande inconnue `{other}`"),
    }
}

/// Sauvegarde le fichier avant de l'écraser ou de le supprimer.
///
/// ZER0|GH0ST agit avec les droits de l'utilisateur, sans bac à sable. Un outil
/// qui réécrit un fichier sans garder de copie rend toute erreur du modèle
/// irréversible. La sauvegarde est posée **à côté** du fichier (`<nom>.zer0.bak`),
/// donc trouvable sans connaître l'état interne de l'agent.
fn backup(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().to_string();
    let dest = path.with_file_name(format!("{name}.zer0.bak"));
    fs::copy(path, &dest).ok()?;
    Some(dest.display().to_string())
}

fn backup_note(path: &Path) -> String {
    match backup(path) {
        Some(dest) => format!(" (sauvegarde : {dest})"),
        None => String::new(),
    }
}

fn stats(content: &str) -> String {
    format!(
        "{} octet(s), {} ligne(s)",
        content.len(),
        content.lines().count()
    )
}

fn view(path: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    match fs::read_to_string(path) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            let total = lines.len();
            let start = offset.unwrap_or(1).max(1);
            // 400 lignes par défaut : un README de 600 lignes ne doit plus être
            // avalé d'un coup (le modèle demande la suite avec `offset`).
            let count = limit.unwrap_or(400).clamp(1, 2_000);
            let from = (start - 1).min(total);
            let to = (from + count).min(total);
            let mut header = format!("{path} — {}", stats(&content));
            if from > 0 || to < total {
                header.push_str(&format!(
                    " — lignes {}-{} sur {total} (offset={}, limit={})",
                    from + 1,
                    to,
                    start,
                    count
                ));
            }
            let numbered: String = lines[from..to]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{:>5}  {l}\n", from + i + 1))
                .collect();
            let mut out = truncate(format!("{header}\n{numbered}"), 16_000);
            if to < total {
                out.push_str(&format!(
                    "… {} ligne(s) restante(s) — relance `view` avec offset={}",
                    total - to,
                    to + 1
                ));
            }
            out
        }
        Err(e) => format!("Erreur de lecture: {e}"),
    }
}

/// Lignes de diff affichées dans le résultat (repliable dans la TUI).
const DIFF_MAX_LINES: usize = 40;

/// Bloc ```diff``` à ajouter au résultat, ou chaîne vide si rien n'a bougé.
///
/// Le bloc part **dans le résultat de l'outil** : l'agent comme l'utilisateur
/// voient la même chose, et la TUI n'a aucune lecture de fichier à refaire.
fn diff_block(before: &str, after: &str) -> String {
    let d = crate::diff::unified(before, after);
    if d.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n```diff\n");
    out.push_str(&d.render(DIFF_MAX_LINES));
    out.push_str("\n```");
    out
}

/// Suffixe lisible : ` (+3 / -1)` + avertissement de réécriture.
///
/// Le compteur est ce qui reste visible quand le message est replié à 3 lignes :
/// il doit donc porter l'information la plus utile.
fn diff_suffix(before: &str, after: &str) -> String {
    let d = crate::diff::unified(before, after);
    if d.is_empty() {
        return String::new();
    }
    let mut out = format!(" {}", d.stats.label());
    if d.stats.looks_like_rewrite() {
        out.push_str(" — réécriture complète ?");
    }
    out
}

fn create(path: &str, content: &str) -> String {
    // Guard: never silently write an empty file.
    if content.trim().is_empty() {
        return format!(
            "Erreur: contenu vide — `{path}` n'a PAS été écrit. \
             Fournis le contenu complet dans `file_text` (ou `content`). \
             Si le contenu est en plusieurs fois, écris d'abord la première partie puis utilise `insert`/`str_replace`."
        );
    }
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                return format!("Erreur: {e}");
            }
        }
    }
    // Contenu précédent (le cas « create » sur un fichier existant est une
    // réécriture : c'est justement ce que le diff doit rendre visible).
    let before = fs::read_to_string(path).unwrap_or_default();
    let note = backup_note(Path::new(path));
    match fs::write(path, content) {
        Ok(()) => {
            // Verify the write actually landed.
            match fs::metadata(path) {
                Ok(m) if m.len() > 0 => {
                    let first = content.lines().next().unwrap_or("");
                    format!(
                        "Fichier écrit: {path}{} ({}). Première ligne: {first}{note}{diff}",
                        diff_suffix(&before, content),
                        stats(content),
                        diff = diff_block(&before, content)
                    )
                }
                _ => format!("Erreur: {path} est vide après écriture."),
            }
        }
        Err(e) => format!("Erreur d'écriture: {e}"),
    }
}

fn str_replace(path: &str, old: &str, new: &str) -> String {
    if old.is_empty() {
        return format!("Erreur: `old_str` vide pour {path}");
    }
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => return format!("Erreur de lecture: {e}"),
    };
    let count = content.matches(old).count();
    let updated = if count == 1 {
        content.replacen(old, new, 1)
    } else if count > 1 {
        return format!("Erreur: `old_str` apparaît {count} fois, rends-le unique");
    } else {
        // Repli tolérant aux espaces/indentation (bloc multi-lignes) : compare
        // ligne par ligne en ignorant les espaces de bord (indentation).
        match fuzzy_replace(&content, old, new) {
            Fuzzy::One(u) => u,
            Fuzzy::None => {
                return format!(
                    "Erreur: `old_str` introuvable dans {path} (même en ignorant l'indentation). \
                     Contexte proche :\n{}",
                    nearest_context(&content, old)
                );
            }
            Fuzzy::Many(n) => {
                return format!(
                    "Erreur: `old_str` correspond (en ignorant l'indentation) à {n} endroits, \
                     rends-le plus précis"
                );
            }
        }
    };
    let note = backup_note(Path::new(path));
    match fs::write(path, &updated) {
        Ok(()) => format!(
            "Remplacement effectué dans {path}{} ({}){note}{diff}",
            diff_suffix(&content, &updated),
            stats(&updated),
            diff = diff_block(&content, &updated)
        ),
        Err(e) => format!("Erreur d'écriture: {e}"),
    }
}

/// Résultat d'un remplacement flou (lignes).
enum Fuzzy {
    One(String),
    None,
    Many(usize),
}

/// Remplace un bloc de lignes en ignorant l'indentation (espaces/tabs de bord).
fn fuzzy_replace(content: &str, old: &str, new: &str) -> Fuzzy {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() {
        return Fuzzy::None;
    }
    let content_lines: Vec<&str> = content.lines().collect();
    let n = old_lines.len();
    if n > content_lines.len() {
        return Fuzzy::None;
    }
    let matches_trim = |a: &str, b: &str| a.trim() == b.trim();
    let mut found: Option<(usize, usize)> = None; // (start_line, end_line_exclusive)
    let mut count = 0usize;
    for i in 0..=(content_lines.len() - n) {
        if (0..n).all(|k| matches_trim(content_lines[i + k], old_lines[k])) {
            count += 1;
            if found.is_none() {
                found = Some((i, i + n));
            }
        }
    }
    match count {
        0 => Fuzzy::None,
        1 => {
            let (s, e) = found.unwrap();
            // Reconstruit en préservant la présence/absence de newline final.
            let had_trailing = content.ends_with('\n');
            let mut out: Vec<String> = content_lines[..s].iter().map(|l| l.to_string()).collect();
            if !new.is_empty() {
                // Un `new` terminé par `\n` ne doit pas ajouter une ligne vide.
                let body = new.strip_suffix('\n').unwrap_or(new);
                for l in body.split('\n') {
                    out.push(l.to_string());
                }
            }
            out.extend(content_lines[e..].iter().map(|l| l.to_string()));
            let mut joined = out.join("\n");
            if had_trailing {
                joined.push('\n');
            }
            Fuzzy::One(joined)
        }
        n => Fuzzy::Many(n),
    }
}

/// Extrait les lignes proches du bloc `old` (pour un message d'erreur utile).
fn nearest_context(content: &str, old: &str) -> String {
    let first = old.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return "(aucun indice)".into();
    }
    let mut out = String::new();
    for (i, l) in content.lines().enumerate() {
        if l.contains(first) {
            let lo = i.saturating_sub(1);
            let hi = (i + 3).min(content.lines().count());
            for (j, cl) in content.lines().enumerate().take(hi).skip(lo) {
                out.push_str(&format!("{:>4} | {}\n", j + 1, cl));
            }
            break;
        }
    }
    if out.is_empty() {
        "(introuvable — vérifie le chemin et le contenu exact via 'view')".into()
    } else {
        out
    }
}

fn insert(path: &str, line: usize, text: &str) -> String {
    // B7 : aligné sur `create`/`str_replace`/`delete`. `insert` réécrit tout le
    // fichier (`lines.join`), c'est l'opération la plus risquée : sans ces
    // gardes, une ligne 0 insérait silencieusement en tête et un texte vide
    // ajoutait une ligne fantôme.
    if text.is_empty() {
        return format!("Erreur: `new_str` vide pour {path} — rien n'a été inséré");
    }
    if line == 0 {
        return format!("Erreur: `insert_line` doit être >= 1 (reçu 0) pour {path}");
    }
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => return format!("Erreur de lecture: {e}"),
    };
    // On préserve la présence (ou l'absence) de newline final : insérer une ligne
    // ne doit pas réécrire la fin du fichier.
    let had_trailing_newline = content.ends_with('\n');
    let mut lines: Vec<&str> = content.lines().collect();
    let idx = (line - 1).min(lines.len());
    lines.insert(idx, text);
    let mut updated = lines.join("\n");
    if had_trailing_newline {
        updated.push('\n');
    }
    let note = backup_note(Path::new(path));
    match fs::write(path, &updated) {
        Ok(()) => format!(
            "Insertion effectuée dans {path} à la ligne {line}{} ({}){note}{diff}",
            diff_suffix(&content, &updated),
            stats(&updated),
            diff = diff_block(&content, &updated)
        ),
        Err(e) => format!("Erreur d'écriture: {e}"),
    }
}

fn delete(path: &str) -> String {
    let p = Path::new(path);
    if !p.exists() {
        return format!("{path} n'existe pas (rien à supprimer)");
    }
    if p.is_dir() {
        return format!("Erreur: {path} est un répertoire, supprime son contenu d'abord");
    }
    let before = fs::read_to_string(p).unwrap_or_default();
    let note = backup_note(p);
    match fs::remove_file(p) {
        Ok(()) => format!(
            "Fichier supprimé: {path}{} ({}){note}{diff}",
            diff_suffix(&before, ""),
            stats(&before),
            diff = diff_block(&before, "")
        ),
        Err(e) => format!("Erreur de suppression: {e}"),
    }
}

fn truncate(mut s: String, max: usize) -> String {
    // Troncature sûre : `String::truncate` panique au milieu d'un caractère
    // multi-octets (fichier français > 16 Ko → crash de la tâche de génération).
    if crate::util::truncate_utf8(&mut s, max) {
        s.push_str("\n… (tronqué)");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("zer0-te-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join(name).to_string_lossy().to_string()
    }

    #[test]
    fn empty_create_is_refused() {
        let p = tmp("vide.txt");
        let out = create(&p, "   \n");
        assert!(out.contains("PAS été écrit"));
        assert!(!Path::new(&p).exists());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn create_then_view_roundtrip() {
        let p = tmp("ok.txt");
        let out = create(&p, "ligne 1\nligne 2\n");
        assert!(out.contains("Fichier écrit"));
        let v = view(&p, None, None);
        assert!(v.contains("ligne 2"));
        assert!(v.contains("    1  ligne 1"), "got: {v}");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn view_paginates_with_offset_and_limit() {
        let p = tmp("pages.txt");
        let body: String = (1..=10).map(|i| format!("l{i}\n")).collect();
        create(&p, &body);
        let v = view(&p, Some(3), Some(2));
        assert!(v.contains("    3  l3"), "got: {v}");
        assert!(v.contains("    4  l4"));
        assert!(!v.contains("    2  l2"));
        assert!(!v.contains("    5  l5"));
        assert!(v.contains("lignes 3-4 sur 10"));
        assert!(v.contains("offset=5"), "pied de page manquant: {v}");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn str_replace_requires_unique_match() {
        let p = tmp("dup.txt");
        create(&p, "a\na\n");
        assert!(str_replace(&p, "a", "b").contains("2 fois"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn str_replace_multiline_ignores_indentation() {
        let p = tmp("indent.txt");
        create(&p, "fn main() {\n    let x = 1;\n    let y = 2;\n}\n");
        // old_str avec indentation DIFFÉRENTE (2 espaces au lieu de 4).
        let r = str_replace(
            &p,
            "  let x = 1;\n  let y = 2;",
            "  let x = 9;\n  let y = 9;",
        );
        assert!(r.contains("Remplacement effectué"), "{r}");
        let c = fs::read_to_string(&p).unwrap();
        assert!(c.contains("let x = 9;"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn fuzzy_replace_does_not_add_blank_line_for_trailing_newline() {
        let content = "x\n  hello\n  world\ny\n";
        let out = match fuzzy_replace(content, "hello\nworld", "replaced\n") {
            Fuzzy::One(s) => s,
            _ => panic!("attendu : un remplacement"),
        };
        assert_eq!(out, "x\nreplaced\ny\n");
    }

    #[test]
    fn fuzzy_replace_empty_new_deletes_the_block() {
        let content = "x\n  hello\n  world\ny\n";
        let out = match fuzzy_replace(content, "hello\nworld", "") {
            Fuzzy::One(s) => s,
            _ => panic!("attendu : un remplacement"),
        };
        assert_eq!(out, "x\ny\n");
    }

    #[test]
    fn insert_preserves_missing_trailing_newline() {
        let p = tmp("nolf.txt");
        fs::write(&p, "un\ndeux").unwrap();
        insert(&p, 2, "milieu");
        assert_eq!(fs::read_to_string(&p).unwrap(), "un\nmilieu\ndeux");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn insert_preserves_trailing_newline() {
        let p = tmp("lf.txt");
        fs::write(&p, "un\ndeux\n").unwrap();
        insert(&p, 2, "milieu");
        assert_eq!(fs::read_to_string(&p).unwrap(), "un\nmilieu\ndeux\n");
        let _ = fs::remove_file(&p);
    }

    /// B7 : `insert` doit sauvegarder comme `create`/`str_replace`/`delete`.
    #[test]
    fn insert_creates_a_backup_like_the_other_commands() {
        let p = tmp("b7_backup.txt");
        fs::write(&p, "un\ndeux\n").unwrap();
        let msg = insert(&p, 2, "milieu");
        assert!(msg.contains("sauvegarde"), "pas de sauvegarde : {msg}");
        let bak = format!("{p}.zer0.bak");
        assert!(
            std::path::Path::new(&bak).exists(),
            "fichier .zer0.bak absent : {bak}"
        );
        assert_eq!(fs::read_to_string(&bak).unwrap(), "un\ndeux\n");
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(&bak);
    }

    /// B7 : une ligne 0 insérait silencieusement en tête du fichier.
    #[test]
    fn insert_rejects_line_zero() {
        let p = tmp("b7_line0.txt");
        fs::write(&p, "un\ndeux\n").unwrap();
        let msg = insert(&p, 0, "intrus");
        assert!(msg.contains(">= 1"), "ligne 0 acceptée : {msg}");
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "un\ndeux\n",
            "le fichier a été modifié malgré l'erreur"
        );
        let _ = fs::remove_file(&p);
    }

    /// B7 : un texte vide ajoutait une ligne fantôme.
    #[test]
    fn insert_rejects_empty_text() {
        let p = tmp("b7_empty.txt");
        fs::write(&p, "un\ndeux\n").unwrap();
        let msg = insert(&p, 2, "");
        assert!(msg.contains("vide"), "texte vide accepté : {msg}");
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "un\ndeux\n",
            "le fichier a été modifié malgré l'erreur"
        );
        let _ = fs::remove_file(&p);
    }

    /// Régression : `view` sur un fichier français > 16 Ko faisait paniquer
    /// `String::truncate` (frontière UTF-8).
    #[test]
    fn view_multibyte_file_does_not_panic() {
        let p = tmp("fr.txt");
        let mut content = String::from("a");
        content.push_str(&"é".repeat(20_000));
        fs::write(&p, &content).unwrap();
        let v = view(&p, None, None);
        assert!(v.contains("tronqué"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn overwrite_keeps_a_backup() {
        let p = tmp("garde.txt");
        fs::write(&p, "version 1").unwrap();
        let out = create(&p, "version 2");
        assert!(out.contains("sauvegarde"), "{out}");
        let bak = format!("{p}.zer0.bak");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "version 1");
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(&bak);
    }

    #[test]
    fn delete_keeps_a_backup() {
        let p = tmp("supprime.txt");
        fs::write(&p, "contenu").unwrap();
        let out = delete(&p);
        assert!(out.contains("sauvegarde"), "{out}");
        let bak = format!("{p}.zer0.bak");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "contenu");
        assert!(!Path::new(&p).exists());
        let _ = fs::remove_file(&bak);
    }

    #[test]
    fn delete_reports_missing_file() {
        assert!(delete("/tmp/zer0-inexistant-xyz").contains("n'existe pas"));
    }
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    fn tmpf(name: &str, content: &str) -> String {
        let p = std::env::temp_dir().join(format!("z0te-{}-{name}", std::process::id()));
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn str_replace_shows_the_hunk_and_the_counter() {
        let path = tmpf(
            "replace.rs",
            "fn a() {\n    un();\n    deux();\n    trois();\n}\n",
        );
        let out = str_replace(&path, "    deux();\n", "    deux_modified();\n");
        // Première ligne : lisible même replié (compteur visible).
        let first = out.lines().next().unwrap();
        assert!(first.contains("(+1 / -1)"), "compteur absent : {first}");
        // Bloc diff exploitable par la TUI.
        assert!(out.contains("```diff"), "bloc diff absent : {out}");
        assert!(
            out.contains("\n-     deux();"),
            "ligne retirée absente : {out}"
        );
        assert!(
            out.contains("\n+     deux_modified();"),
            "ligne ajoutée absente : {out}"
        );
        assert!(
            out.contains("@@ -1,5 +1,5 @@"),
            "en-tête de hunk absent : {out}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_on_an_existing_file_warns_about_a_rewrite() {
        let old = (1..=40)
            .map(|i| format!("ligne {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let path = tmpf("rewrite.rs", &old);
        let new = (1..=40)
            .map(|i| format!("autre {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = create(&path, &new);
        let first = out.lines().next().unwrap();
        assert!(first.contains("(+40 / -40)"), "compteur absent : {first}");
        assert!(
            first.contains("réécriture complète"),
            "une réécriture doit être nommée : {first}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_of_a_new_file_has_no_removal_side() {
        let p = std::env::temp_dir().join(format!("z0te-neuf-{}.rs", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let out = create(&p.to_string_lossy(), "a\nb\nc\n");
        let first = out.lines().next().unwrap();
        assert!(first.contains("(+3 / -0)"), "compteur absent : {first}");
        assert!(!first.contains("réécriture"), "{first}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn delete_shows_every_removed_line() {
        let path = tmpf("suppr.txt", "un\ndeux\n");
        let out = delete(&path);
        let first = out.lines().next().unwrap();
        assert!(first.contains("(+0 / -2)"), "compteur absent : {first}");
        assert!(out.contains("\n- un"), "{out}");
        assert!(out.contains("\n- deux"), "{out}");
    }

    #[test]
    fn insert_points_at_the_line_it_touched() {
        let path = tmpf("insere.txt", "a\nb\nc\n");
        let out = insert(&path, 2, "INSERE");
        let first = out.lines().next().unwrap();
        assert!(first.contains("à la ligne 2"), "{first}");
        assert!(first.contains("(+1 / -0)"), "{first}");
        assert!(out.contains("\n+ INSERE"), "{out}");
        let _ = std::fs::remove_file(&path);
    }
}
