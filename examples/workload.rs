//! Workload de mesure pour PGO (temporaire).
//!
//! Exerce des fonctions pures du coeur de zer0gh0st : diff, plafonnement de
//! diff, tokenisation, troncature UTF-8. Aucun réseau, aucun terminal.
//!
//! Quantité de travail FIXE (2000 itérations) : la durée varie donc avec la
//! vitesse du code — indispensable pour mesurer un gain.

use std::hint::black_box;

const ITERATIONS: u32 = 2000;

fn main() {
    // Données synthétiques : 400 lignes + une variante modifiée.
    let base: String = (0..400)
        .map(|i| format!("ligne {i} : le contenu de test contient des mots repetes\n"))
        .collect();
    let mut modifie = base.clone();
    modifie.push_str("ligne ajoutee a la fin\n");
    let mut buf = base.clone();

    for _ in 0..ITERATIONS {
        let d = zer0::diff::unified(black_box(&base), black_box(&modifie));
        black_box(d.changed);
        black_box(d.lines.len());

        let plafonne = zer0::diff::cap_diff_blocks(black_box(&base), 200);
        black_box(plafonne.len());

        let jetons = zer0::knowledge::tokens_shared(black_box(&base));
        black_box(jetons.len());

        buf.push('x');
        zer0::util::truncate_utf8(black_box(&mut buf), 2000);
        black_box(buf.len());
    }
    println!("iterations: {ITERATIONS}");
}
