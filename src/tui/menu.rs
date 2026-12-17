//! Arbre des commandes de la palette `/` (et `F2`).
//!
//! Le panneau « Commandes » cliquable a été retiré (v0.7.32) : ce fichier ne
//! sert plus qu'à produire la liste plate utilisée par la palette, avec les
//! libellés groupés (« Contexte · /compact »).

pub struct Node {
    pub label: &'static str,
    /// Commande exécutée/insérée. `None` = groupe (a des enfants).
    pub run: Option<&'static str>,
    pub children: &'static [Node],
}

/// Liste plate des commandes (commande, « groupe · libellé ») pour la palette `/`.
pub fn flat_commands() -> Vec<(String, String)> {
    fn walk(nodes: &'static [Node], group: Option<&str>, out: &mut Vec<(String, String)>) {
        for node in nodes {
            match node.run {
                Some(run) => {
                    let label = match group {
                        Some(g) => format!("{g} · {}", node.label),
                        None => node.label.to_string(),
                    };
                    out.push((run.to_string(), label));
                }
                None => walk(node.children, Some(node.label), out),
            }
        }
    }
    let mut out = Vec::new();
    walk(TREE, None, &mut out);
    out
}

const fn n(label: &'static str, run: &'static str) -> Node {
    Node {
        label,
        run: Some(run),
        children: &[],
    }
}
const fn g(label: &'static str, children: &'static [Node]) -> Node {
    Node {
        label,
        run: None,
        children,
    }
}

/// Arbre complet des commandes. Un `run` finissant par un espace attend un argument.
pub const TREE: &[Node] = &[
    n("help", "/help"),
    n("tools", "/tools"),
    n("new", "/new"),
    n("clear", "/clear"),
    n("history", "/history"),
    n("compact", "/compact"),
    n("maxit", "/maxit"),
    n("resume", "/resume"),
    n("context", "/context"),
    n("think", "/think"),
    n("work", "/work"),
    n("stop", "/stop"),
    n("quit", "/quit"),
    n("menu", "/menu"),
    n("setup", "/setup"),
    n("codeexec", "/codeexec"),
    n("yolo", "/yolo"),
    n("readwrite", "/readwrite"),
    n("stream", "/stream"),
    n("system", "/system"),
    n("nudge", "/nudge"),
    n("mic", "/mic"),
    n("0chan", "/0chan"),
    n("audit", "/audit"),
    n("chats", "/chats"),
    n("login", "/login"),
    n("zer0_mail", "/zer0_mail"),
    n("logout", "/logout"),
    // Visibles directement (sans déplier le groupe « model »).
    n("model use", "/model use "),
    n("free", "/free"),
    n("quota", "/quota"),
    n("vote", "/vote"),
    n("theme", "/theme"),
    n("son on", "/sound on"),
    n("son off", "/sound off"),
    n("update", "/update"),
    g(
        "provider",
        &[
            n("sélection", "/provider"),
            n("list", "/provider list"),
            n("ajouter (assistant)", "/provider add"),
            n("add", "/provider add "),
            n("use", "/provider use "),
            n("remove", "/provider remove "),
        ],
    ),
    g(
        "model",
        &[
            n("sélection", "/model"),
            n("list", "/models"),
            n("image", "/img "),
        ],
    ),
    g(
        "route",
        &[
            n("list", "/route list"),
            n("add", "/route add "),
            n("auto", "/route auto"),
            n("clear", "/route clear"),
        ],
    ),
    g(
        "role",
        &[
            n("list", "/role list"),
            n("off", "/role off"),
            n("on", "/role on"),
            n("set", "/role set "),
            n("use", "/role use "),
            n("auto", "/role auto"),
            n("unset", "/role unset "),
        ],
    ),
    g(
        "ctx",
        &[
            n("status", "/ctx"),
            n("set", "/ctx "),
            n("auto", "/ctx auto"),
        ],
    ),
    g(
        "memory",
        &[
            n("status", "/memory"),
            n("remember", "/remember "),
            n("recall", "/recall "),
            n("forget", "/forget "),
            n("embedder", "/embeddings"),
            n("embedder (alias)", "/embed"),
            n("embedder start/stop", "/embeddings start"),
            n("set embedder", "/embeddings set "),
        ],
    ),
    g(
        "task",
        &[
            n("list", "/task list"),
            n("add", "/task add "),
            n("done", "/task done "),
            n("claim", "/task claim"),
            n("update", "/task update "),
            n("rm", "/task rm "),
            n("clear", "/task clear"),
        ],
    ),
    g(
        "kb",
        &[
            n("stats", "/kb stats"),
            n("search", "/kb search "),
            n("ingest", "/kb ingest"),
            n("rebuild", "/kb rebuild"),
            n("auto", "/kb auto"),
            n("apis", "/apis "),
        ],
    ),
    g(
        "librarian",
        &[
            n("stats", "/librarian stats"),
            n("search", "/librarian search "),
            n("cache stats", "/librarian cache stats"),
            n("cache list", "/librarian cache list"),
            n("cache clear", "/librarian cache clear"),
            n("cache forget", "/librarian cache forget "),
        ],
    ),
    g("project", &[n("status", "/project"), n("set", "/project ")]),
    g(
        "git",
        &[
            n("zer0push", "/zer0push "),
            n("zer0push dry-run", "/zer0push --dry-run"),
            n("newbuild", "/newbuild"),
            n("newbuild dry-run", "/newbuild --dry-run"),
        ],
    ),
    g(
        "0do",
        &[
            n("scan", "/0do scan"),
            n("status", "/0do status "),
            n("key", "/0do key "),
            n("power", "/0do power "),
        ],
    ),
    g(
        "0cg",
        &[
            n("ouvrir", "/0cg"),
            n("add", "/0cg add "),
            n("rm", "/0cg rm "),
            n("list", "/0cg list"),
        ],
    ),
    g("whoami", &[n("status", "/whoami"), n("off", "/whoami off")]),
    g(
        "vault",
        &[n("status", "/vault status"), n("lock", "/vault lock")],
    ),
    g(
        "pdf",
        &[
            n("info", "/pdf info "),
            n("text", "/pdf text "),
            n("merge", "/pdf merge "),
            n("split", "/pdf split "),
        ],
    ),
    g(
        "agents",
        &[
            n("ask", "/ask "),
            n("review", "/review "),
            n("jev", "/jev "),
            n("0box", "/0box "),
            n("select", "/select "),
            n("search", "/search "),
            n("jimmy", "/jimmy"),
            n("provoke", "/provoke "),
        ],
    ),
    g(
        "telegram",
        &[
            n("on", "/telegram on"),
            n("off", "/telegram off"),
            n("status", "/telegram"),
        ],
    ),
    g(
        "mods",
        &[
            n("radio", "/radio"),
            n("bintime", "/bintime"),
            n("t0p", "/t0p"),
            n("0file", "/0file"),
            n("zer0CL", "/0cl"),
            n("pong", "/pong"),
            n("panel (fermer)", "/panel"),
        ],
    ),
    g(
        "fun",
        &[
            n("ouvrir (fun)", "/fun"),
            n("list", "/fun list"),
            n("open", "/fun open"),
            n("reload", "/fun reload"),
            n("zer0build", "/zer0build"),
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Anti-dérive : toute commande gérée dans `mod.rs` doit être dans le menu.
    /// C'est ce test qui aurait empêché `/codeexec` et `/readwrite` d'être
    /// invisibles alors qu'ils arment les outils dangereux.
    #[test]
    fn every_tui_command_appears_in_the_menu() {
        fn flatten(nodes: &[Node], out: &mut Vec<String>) {
            for n in nodes {
                if let Some(run) = n.run {
                    if let Some(cmd) = run.split_whitespace().next() {
                        if cmd.starts_with('/') {
                            out.push(cmd.to_string());
                        }
                    }
                }
                flatten(n.children, out);
            }
        }
        let mut listed = Vec::new();
        flatten(TREE, &mut listed);

        let src = include_str!("mod.rs");
        let mut missing = Vec::new();
        for line in src.lines() {
            let t = line.trim_start();
            if !t.starts_with('"') || !t.contains("\" =>") {
                continue;
            }
            let Some(end) = t[1..].find('"') else {
                continue;
            };
            let cmd = &t[1..1 + end];
            if cmd.starts_with('/') && !listed.iter().any(|c| c == cmd) {
                missing.push(cmd.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "commandes absentes du menu : {missing:?}"
        );
    }

    #[test]
    fn flat_commands_is_non_empty_and_covers_model_provider_role() {
        let cmds = flat_commands();
        assert!(cmds.len() > 10, "palette trop pauvre : {}", cmds.len());
        assert!(cmds.iter().any(|(c, _)| c == "/model"));
        assert!(cmds.iter().any(|(c, _)| c == "/provider"));
        // présentes en direct dans le menu défilable
        assert!(cmds.iter().any(|(c, _)| c == "/model use "));
        assert!(cmds.iter().any(|(c, _)| c == "/free"));
        // les sous-commandes portent le groupe dans le libellé
        assert!(cmds
            .iter()
            .any(|(c, l)| c == "/role off" && l.contains('·')));
        // pas de doublon de commande
        let mut codes: Vec<&String> = cmds.iter().map(|(c, _)| c).collect();
        codes.sort();
        let before = codes.len();
        codes.dedup();
        assert_eq!(before, codes.len(), "commandes en double dans la palette");
    }
}
