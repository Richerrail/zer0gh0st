//! Code Mode — Phase 2 : étiquetage de provenance des sorties d'outils.
//!
//! Chaque outil de zer0gh0st « étiquette » sa sortie avec une provenance
//! grossière (par outil/capacité, pas par valeur — compromis v0.1 assumé du
//! brief §10). Sert de base au taint : une valeur issue de `fs.read` ne doit
//! jamais alimenter un `http.post`, etc.

use crate::code_mode::{CapabilityId, Provenance};

/// Provenance de la sortie d'un outil, d'après son nom.
///
/// - Lecture locale (fichier/DB) → `Capability(FsRead)`
/// - Réseau → `Capability(HttpGet)` (lecture externe)
/// - Écriture/suppression → `Tool(...)` (la sortie est un simple accusé)
/// - Shell / sous-agent / débat → `Unknown` (non traçable)
pub fn output_provenance(tool_name: &str) -> Provenance {
    match tool_name {
        // Lectures locales → Capability(fs.read).
        "read_image" | "knowledge_search" | "search" | "memory_search" | "task_list" => {
            Provenance::Capability(CapabilityId::FsRead)
        }
        // Réseau (lecture) → Capability(http.get).
        "web_search" | "web_read" => Provenance::Capability(CapabilityId::HttpGet),
        // Écritures / mutations → accusé rattaché à l'outil.
        "text_editor" | "knowledge_add" | "knowledge_delete" | "memory_save" | "memory_update"
        | "memory_delete" | "task_add" | "task_update" | "task_delete" | "email" => {
            Provenance::Tool(CapabilityId::CallTool)
        }
        // Shell, sous-agent, débat, 0box → non traçable.
        "code_exec" | "delegate" | "box0" => Provenance::Unknown,
        // Inconnu → Unknown (ne peut jamais alimenter un arg sensible).
        _ => Provenance::Unknown,
    }
}

/// `true` si la sortie de cet outil est traçable (pas Unknown).
pub fn is_traceable(tool_name: &str) -> bool {
    !matches!(output_provenance(tool_name), Provenance::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_reads_are_fs_read() {
        assert_eq!(
            output_provenance("read_image"),
            Provenance::Capability(CapabilityId::FsRead)
        );
        assert_eq!(
            output_provenance("memory_search"),
            Provenance::Capability(CapabilityId::FsRead)
        );
    }

    #[test]
    fn network_reads_are_http_get() {
        assert_eq!(
            output_provenance("web_search"),
            Provenance::Capability(CapabilityId::HttpGet)
        );
    }

    #[test]
    fn shell_and_delegate_are_unknown() {
        assert_eq!(output_provenance("code_exec"), Provenance::Unknown);
        assert_eq!(output_provenance("delegate"), Provenance::Unknown);
        assert!(!is_traceable("code_exec"));
    }

    #[test]
    fn unknown_tool_is_unknown() {
        assert_eq!(output_provenance("zzz"), Provenance::Unknown);
    }
}
