//! Petits utilitaires de texte partagés.
//!
//! Pourquoi ce module existe : `String::truncate(n)` **panique** si `n` n'est pas
//! une frontière de caractère UTF-8. La moindre sortie d'outil accentuée de plus
//! de 16 000 octets pouvait donc faire tomber la tâche de génération (et laisser
//! la TUI bloquée en « streaming » pour toujours). Toute troncature passe
//! désormais par ici.

/// Plus grande longueur d'octets `<= max` qui tombe sur une frontière de
/// caractère. Ne panique jamais (au pire, renvoie `0`).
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

/// Version portable, 4 accumulateurs indépendants (SSE/AVX 128 bits).
pub fn cosine_portable(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let a = &a[..n];
    let b = &b[..n];

    let mut dot = [0.0f32; 4];
    let mut na = [0.0f32; 4];
    let mut nb = [0.0f32; 4];

    let mut i = 0usize;
    while i + 4 <= n {
        for k in 0..4 {
            let x = a[i + k];
            let y = b[i + k];
            dot[k] += x * y;
            na[k] += x * x;
            nb[k] += y * y;
        }
        i += 4;
    }

    let mut d = (dot[0] + dot[1]) + (dot[2] + dot[3]);
    let mut aa = (na[0] + na[1]) + (na[2] + na[3]);
    let mut bb = (nb[0] + nb[1]) + (nb[2] + nb[3]);
    while i < n {
        let x = a[i];
        let y = b[i];
        d += x * y;
        aa += x * x;
        bb += y * y;
        i += 1;
    }

    if aa == 0.0 || bb == 0.0 {
        0.0
    } else {
        d / (aa.sqrt() * bb.sqrt())
    }
}

/// Similarité cosinus ; utilise AVX2/FMA quand le CPU le permet, sinon le
/// repli portable 4-lane.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            // SAFETY: dispatch runtime vérifie avx2+fma.
            return unsafe { cosine_avx2(a, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // NEON est le jeu de base d'AArch64 : pas de détection à l'exécution.
        // SAFETY: intrinsics NEON disponibles sur toutes les cibles aarch64.
        unsafe { cosine_neon(a, b) }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        cosine_portable(a, b)
    }
}

/// Cosinus entre un vecteur `f32` et un vecteur sérialisé en little-endian
/// (format des BLOB d'embeddings). **Fusionne décodage et produit scalaire** :
/// aucun `Vec<f32>` intermédiaire par ligne (moins d'allocations et de trafic
/// mémoire). Corpus §16/§24.5.
///
/// x86_64 little-endian : AVX2 directement sur les octets (`loadu` non aligné).
/// Ailleurs : repli scalaire sans allocation.
pub fn cosine_le_bytes(a: &[f32], blob: &[u8]) -> f32 {
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            // SAFETY: dispatch runtime vérifie avx2+fma.
            return unsafe { cosine_le_bytes_avx2(a, blob) };
        }
    }
    cosine_le_bytes_scalar(a, blob)
}

fn cosine_le_bytes_scalar(a: &[f32], blob: &[u8]) -> f32 {
    let n = a.len().min(blob.len() / 4);
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..n {
        let x = a[i];
        let y = f32::from_le_bytes([
            blob[i * 4],
            blob[i * 4 + 1],
            blob[i * 4 + 2],
            blob[i * 4 + 3],
        ]);
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// AVX2 sur octets bruts. `_mm256_loadu_ps` lit des adresses **non alignées** :
/// un BLOB (`Vec<u8>`) n'a pas besoin d'être aligné sur 4 octets.
#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn cosine_le_bytes_avx2(a: &[f32], blob: &[u8]) -> f32 {
    use core::arch::x86_64::*;
    let n = a.len().min(blob.len() / 4);
    let mut dot = _mm256_setzero_ps();
    let mut na = _mm256_setzero_ps();
    let mut nb = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= n {
        let x = _mm256_loadu_ps(a.as_ptr().add(i));
        let y = _mm256_loadu_ps(blob.as_ptr().add(i * 4) as *const f32);
        dot = _mm256_fmadd_ps(x, y, dot);
        na = _mm256_fmadd_ps(x, x, na);
        nb = _mm256_fmadd_ps(y, y, nb);
        i += 8;
    }
    let mut d = hsum256(dot);
    let mut aa = hsum256(na);
    let mut bb = hsum256(nb);
    while i < n {
        let x = *a.get_unchecked(i);
        let y = f32::from_le_bytes([
            *blob.get_unchecked(i * 4),
            *blob.get_unchecked(i * 4 + 1),
            *blob.get_unchecked(i * 4 + 2),
            *blob.get_unchecked(i * 4 + 3),
        ]);
        d += x * y;
        aa += x * x;
        bb += y * y;
        i += 1;
    }
    if aa == 0.0 || bb == 0.0 {
        0.0
    } else {
        d / (aa.sqrt() * bb.sqrt())
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn hsum256(v: core::arch::x86_64::__m256) -> f32 {
    use core::arch::x86_64::*;
    let lo = _mm256_castps256_ps128(v);
    let hi = _mm256_extractf128_ps(v, 1);
    let sum = _mm_add_ps(lo, hi);
    let sum = _mm_hadd_ps(sum, sum);
    let sum = _mm_hadd_ps(sum, sum);
    _mm_cvtss_f32(sum)
}

/// Produit scalaire/normes en AVX2 256 bits (8 f32) + FMA.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn cosine_avx2(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let mut dot = _mm256_setzero_ps();
    let mut na = _mm256_setzero_ps();
    let mut nb = _mm256_setzero_ps();

    let mut i = 0usize;
    while i + 8 <= n {
        let x = _mm256_loadu_ps(a.as_ptr().add(i));
        let y = _mm256_loadu_ps(b.as_ptr().add(i));
        dot = _mm256_fmadd_ps(x, y, dot);
        na = _mm256_fmadd_ps(x, x, na);
        nb = _mm256_fmadd_ps(y, y, nb);
        i += 8;
    }

    let mut d = hsum256(dot);
    let mut aa = hsum256(na);
    let mut bb = hsum256(nb);
    while i < n {
        let x = a[i];
        let y = b[i];
        d += x * y;
        aa += x * x;
        bb += y * y;
        i += 1;
    }

    if aa == 0.0 || bb == 0.0 {
        0.0
    } else {
        d / (aa.sqrt() * bb.sqrt())
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn hsum128(v: core::arch::aarch64::float32x4_t) -> f32 {
    use core::arch::aarch64::*;
    vaddvq_f32(v)
}

/// Produit scalaire/normes en NEON 128 bits (4 f32) + FMA.
///
/// NEON est disponible sur toutes les cibles aarch64 (Apple Silicon, ARM64
/// Linux) : aucun dispatch runtime n'est nécessaire.
#[cfg(target_arch = "aarch64")]
unsafe fn cosine_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let mut dot = vdupq_n_f32(0.0);
    let mut na = vdupq_n_f32(0.0);
    let mut nb = vdupq_n_f32(0.0);

    let mut i = 0usize;
    while i + 4 <= n {
        let x = vld1q_f32(a.as_ptr().add(i));
        let y = vld1q_f32(b.as_ptr().add(i));
        dot = vfmaq_f32(dot, x, y);
        na = vfmaq_f32(na, x, x);
        nb = vfmaq_f32(nb, y, y);
        i += 4;
    }

    let mut d = hsum128(dot);
    let mut aa = hsum128(na);
    let mut bb = hsum128(nb);
    while i < n {
        let x = a[i];
        let y = b[i];
        d += x * y;
        aa += x * x;
        bb += y * y;
        i += 1;
    }

    if aa == 0.0 || bb == 0.0 {
        0.0
    } else {
        d / (aa.sqrt() * bb.sqrt())
    }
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

    #[test]
    fn cosine_accelerated_matches_portable() {
        let cases = [
            (
                vec![1.0f32, 2.0, 3.0, 4.0, 5.0],
                vec![2.0, 0.0, 1.0, 0.5, 3.0],
            ),
            (vec![0.1f32; 17], vec![0.2f32; 17]),
            (vec![], vec![]),
        ];
        for (a, b) in cases {
            let portable = cosine_portable(&a, &b);
            let accelerated = cosine(&a, &b);
            assert!(
                (portable - accelerated).abs() < 1e-5,
                "{portable} vs {accelerated}"
            );
        }
    }

    #[test]
    fn cosine_identical_and_orthogonal() {
        let a = [1.0f32, 2.0, 3.0];
        let b = [1.0f32, 2.0, 3.0];
        assert!((cosine(&a, &b) - 1.0).abs() < 1e-6);
        let c = [0.0f32, 0.0, 0.0];
        assert_eq!(cosine(&a, &c), 0.0);
        let d = [-1.0f32, -2.0, -3.0];
        assert!((cosine(&a, &d) + 1.0).abs() < 1e-6);
        let e = [2.0f32, -1.0, 0.0];
        assert!(cosine(&a, &e).abs() < 1e-6);
    }

    #[test]
    fn cosine_handles_different_lengths() {
        let a = [1.0f32, 2.0, 3.0, 4.0, 5.0];
        let b = [1.0f32, 2.0];
        let expected = cosine(&a[..2], &b);
        assert!((cosine(&a, &b) - expected).abs() < 1e-6);
    }

    /// Corpus 24.8 : le cosinus fusionné (octets) doit egaler le decodage +
    /// cosinus, y compris sur un BLOB non aligné.
    #[test]
    fn cosine_le_bytes_matches_decode() {
        let n = 1_001usize;
        let a: Vec<f32> = (0..n).map(|i| ((i * 7) % 101) as f32 / 101.0).collect();
        let b: Vec<f32> = (0..n).map(|i| ((i * 13) % 97) as f32 / 97.0).collect();
        let mut blob = Vec::with_capacity(b.len() * 4);
        for x in &b {
            blob.extend_from_slice(&x.to_le_bytes());
        }
        let decoded = cosine(&a, &b);
        let fused = cosine_le_bytes(&a, &blob);
        assert!((decoded - fused).abs() < 1e-5, "{decoded} vs {fused}");

        // Decalage d'un octet : adresse non alignee sur f32.
        let mut shifted = vec![0u8];
        shifted.extend_from_slice(&blob);
        let fused2 = cosine_le_bytes(&a, &shifted[1..]);
        assert!((decoded - fused2).abs() < 1e-5, "{decoded} vs {fused2}");
    }

    fn cosine_scalar(a: &[f32], b: &[f32]) -> f32 {
        let mut dot = 0.0f32;
        let mut na = 0.0f32;
        let mut nb = 0.0f32;
        for (x, y) in a.iter().zip(b.iter()) {
            dot += x * y;
            na += x * x;
            nb += y * y;
        }
        if na == 0.0 || nb == 0.0 {
            0.0
        } else {
            dot / (na.sqrt() * nb.sqrt())
        }
    }

    #[test]
    #[ignore]
    fn bench_cosine() {
        use std::hint::black_box;
        use std::time::Instant;
        let n = 1536usize;
        let a: Vec<f32> = (0..n).map(|i| (i as f32 * 0.001).sin()).collect();
        let b: Vec<f32> = (0..n).map(|i| (i as f32 * 0.0017).cos()).collect();
        let avx2: fn(&[f32], &[f32]) -> f32 = cosine;
        let port: fn(&[f32], &[f32]) -> f32 = cosine_portable;
        let scalar: fn(&[f32], &[f32]) -> f32 = cosine_scalar;
        assert!((avx2(&a, &b) - scalar(&a, &b)).abs() < 1e-4);
        assert!((port(&a, &b) - scalar(&a, &b)).abs() < 1e-4);

        let iters = 20_000usize;
        let mut sink = 0.0f32;
        let t = Instant::now();
        for _ in 0..iters {
            sink += scalar(black_box(&a), black_box(&b));
        }
        let t_scalar = t.elapsed();
        let t = Instant::now();
        for _ in 0..iters {
            sink += port(black_box(&a), black_box(&b));
        }
        let t_port = t.elapsed();
        let t = Instant::now();
        for _ in 0..iters {
            sink += avx2(black_box(&a), black_box(&b));
        }
        let t_avx2 = t.elapsed();
        eprintln!(
            "cosine scalar={:?} portable4={:?} avx2={:?} scalar/avx2={:.2} port4/avx2={:.2} sink={}",
            t_scalar,
            t_port,
            t_avx2,
            t_scalar.as_secs_f64() / t_avx2.as_secs_f64(),
            t_port.as_secs_f64() / t_avx2.as_secs_f64(),
            sink
        );
    }
}
