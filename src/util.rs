//! Petits utilitaires de texte partagés.
//!
//! Pourquoi ce module existe : `String::truncate(n)` **panique** si `n` n'est pas
//! une frontière de caractère UTF-8. La moindre sortie d'outil accentuée de plus
//! de 16 000 octets pouvait donc faire tomber la tâche de génération (et laisser
//! la TUI bloquée en « streaming » pour toujours). Toute troncature passe
//! désormais par ici.

/// Plus grande longueur d'octets `<= max` qui tombe sur une frontière de
/// caractère. Ne panique jamais (au pire, renvoie `0`).
// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "x86_64"))]
pub fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    // Un caractère UTF-8 fait au plus 4 octets : au plus 3 itérations.
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn floor_char_boundary_0ass_asm(s: &str, max: usize) -> usize {
    core::arch::naked_asm!(
        "	movq	8(%rcx), %rax",
        "	cmpq	%rax, %rdx",
        "	jae	_0ass_floor_char_boundary_0ass_asm_BB0_7",
        "	testq	%rdx, %rdx",
        "	je	_0ass_floor_char_boundary_0ass_asm_BB0_2",
        "	movq	(%rcx), %rcx",
        "	xorl	%eax, %eax",
        "	.p2align	4",
        "_0ass_floor_char_boundary_0ass_asm_BB0_4:",
        "	cmpb	$-65, (%rcx,%rdx)",
        "	jg	_0ass_floor_char_boundary_0ass_asm_BB0_5",
        "	decq	%rdx",
        "	jne	_0ass_floor_char_boundary_0ass_asm_BB0_4",
        "_0ass_floor_char_boundary_0ass_asm_BB0_7:",
        "	retq",
        "_0ass_floor_char_boundary_0ass_asm_BB0_2:",
        "	xorl	%eax, %eax",
        "	retq",
        "_0ass_floor_char_boundary_0ass_asm_BB0_5:",
        "	movq	%rdx, %rax",
        "	retq",
        options(att_syntax),
    );
}

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
pub fn floor_char_boundary(s: &str, max: usize) -> usize {
    floor_char_boundary_0ass_asm(s, max)
}

/// Tronque `s` à au plus `max` octets sans casser un caractère.
///
/// Retourne `true` si une troncature a effectivement eu lieu (l'appelant peut
/// alors ajouter un marqueur « … (tronqué) »).
pub fn truncate_utf8(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    let cut = floor_char_boundary(s, max);
    s.truncate(cut);
    true
}

/// Entier lu depuis une variable d'environnement, avec valeur par défaut et
/// minimum (les valeurs absurdes — 0, négatif, non numérique — sont ignorées).
pub fn env_u64(name: &str, default: u64, min: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= min)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_string_untouched() {
        let mut s = String::from("bonjour");
        assert!(!truncate_utf8(&mut s, 100));
        assert_eq!(s, "bonjour");
    }

    #[test]
    fn ascii_truncation_is_exact() {
        let mut s = "x".repeat(50);
        assert!(truncate_utf8(&mut s, 10));
        assert_eq!(s.len(), 10);
    }

    /// Régression : `"a" + "é"*20_000` faisait paniquer `String::truncate(16_000)`
    /// (« assertion failed: self.is_char_boundary ») et tuait la tâche de génération.
    #[test]
    fn multibyte_boundary_does_not_panic() {
        let mut s = String::from("a");
        s.push_str(&"é".repeat(20_000));
        assert!(truncate_utf8(&mut s, 16_000));
        assert_eq!(s.len(), 15_999); // 1 + 2*7_999
        assert!(s.chars().all(|c| c == 'a' || c == 'é'));
    }

    #[test]
    fn zero_cut_is_safe() {
        let mut s = String::from("é");
        assert!(truncate_utf8(&mut s, 1));
        assert!(s.is_empty());
    }

    #[test]
    fn emoji_and_accent_mix() {
        // 4 octets (emoji) + 2 octets (é) : coupe demandée au milieu de l'emoji.
        let mut s = String::from("🦀é🦀é");
        assert!(truncate_utf8(&mut s, 3));
        assert_eq!(s.len(), 0);
    }
}
