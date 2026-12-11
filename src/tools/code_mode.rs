//! Outil `code_mode` : exécute un script JS médié (capacités bornées).

use crate::tools::ToolSpec;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "code_mode",
        description: "Exécute un script JavaScript borné (moteur Boa, ES2020 partiel). Surface: caps.fs.read/list/write/delete, caps.http.get/post, caps.sleep, caps.zer0gh0st.list_tools. Chaque appel est médié (provenance/approval/budget), refus par défaut. Args JSON: {\"script\": \"...\", \"workdir\": \"...\"}. RÈGLES: (1) PAS de `await` (non supporté au top-level -> SyntaxError) ; les capacités sont synchrones. (2) PAS de `console` (n'existe pas) : la DERNIÈRE EXPRESSION du script est le résultat retourné. (3) `caps.fs.delete` exige une confirmation humaine (Ask), même dans le workdir. (4) Chemins hors workdir -> Ask ; chemins sensibles (/etc, /root, .ssh, .aws, .env, ..) -> Deny. (5) `caps.fs.list(dir)` renvoie un TABLEAU d'objets {name, path, is_dir, size} trié par nom (pas une chaîne) ; `caps.fs.read(path)` renvoie une chaîne et lève une erreur explicite sur un binaire ; `caps.fs.write(path, s)` renvoie \"ok\".",
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "script": { "type": "string", "description": "Code JS à exécuter." },
                "workdir": { "type": "string", "description": "Répertoire de travail pour fs.* (défaut: cwd)." }
            },
            "required": ["script"]
        }),
    }
}

pub async fn run(args: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return format!("code_mode: args JSON invalides: {e}"),
    };
    let script = v.get("script").and_then(|s| s.as_str()).unwrap_or("");
    if script.trim().is_empty() {
        return "code_mode: 'script' vide".into();
    }
    let workdir = v
        .get("workdir")
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| ".".into());

    // run() est synchrone (Boa + reqwest::blocking) → hors du thread async.
    let script = script.to_string();
    match tokio::task::spawn_blocking(move || crate::code_mode::interp::run(&script, &workdir))
        .await
    {
        Ok(Ok(out)) => format!("code_mode: ok\n{out}"),
        Ok(Err(e)) => format!("code_mode: refusé/erreur\n{e}"),
        Err(e) => format!("code_mode: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_is_registered() {
        assert_eq!(spec().name, "code_mode");
    }

    #[tokio::test]
    async fn runs_arithmetic() {
        let out = run(r#"{"script":"1+1"}"#).await;
        assert!(out.contains("ok"));
        assert!(out.contains('2'));
    }
}
