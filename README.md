# ZER0│GH0ST

> **Un agent IA qui vit dans votre terminal.** Rust · TUI · local ou cloud · zéro dépendance Python pour le noyau.

<img src="./logo.png" alt="ZER0│GH0ST" width="520">

![ZER0│GH0ST](./zer0-ghost.png)

![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)
![Rust](https://img.shields.io/badge/rust-edition%202021-orange.svg)
![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg)
![CLI only](https://img.shields.io/badge/interface-CLI%20%2F%20TUI-black.svg)
![CI](https://github.com/Richerrail/zer0gh0st/actions/workflows/ci.yml/badge.svg)
![Release](https://img.shields.io/github/v/release/Richerrail/zer0gh0st?label=release)

**Licence** : MIT · **Interface** : terminal uniquement (pas de GUI web).

> Version : voir le badge *release* ci-dessus ou [`CHANGELOG.md`](./CHANGELOG.md).

## ▶ Démo

![Démo ZER0│GH0ST : code_mode, rôles, base de connaissance, 0box, 0chan et modules fun](./demo.gif)

Le GIF est en **1920×1080**. GitHub l'affiche directement.

1. `code_mode` + `text_editor` : l'agent enchaîne plusieurs outils dans un seul
   script JS borné.
2. `/role on` : routage par rôle.
3. Question simple : l'agent liste les 3 plus gros fichiers du projet.
4. `/kb stats` : état de la base de connaissance locale.
5. `/maxit 24` : budget d'itérations.
6. `/yolo on` : approbations automatiques.
7. `/think` : raisonnement étendu.
8. `/0box` : débat multi-agents sur « le mode `/yolo` doit-il être par défaut ? ».
9. `/0chan` : Zero-chan dans le panneau latéral.
10. `/fun` : modules dynamiques (`0meteo`, `dosgames`, `redbouton`, `soundrec`).
11. `/kb search set -euo pipefail` : recherche hybride dans la base.
12. `/yolo off`, `/role off`, `/quit`.

> Le GIF est **versionné** tel quel. Le dépôt ne contient aucun script de
> génération.

| `code_mode` et Zero-chan | Modules `/fun` |
|---|---|
| ![code_mode et Zero-chan](./screenshot.png) | ![Modules fun](./screenshot1.png) |

**Zer0** est un agent d'ingénierie. Il vit dans un terminal. Il est réécrit de
zéro en **Rust**. Il s'inspire d'Agent Zero, de Spynel et de Synnoesis. Son nom
— *ghost in the shell* — décrit le principe : le **shell** est votre terminal
Unix, le **ghost** est l'IA à l'intérieur.

> ⚠️ **Avant le mode outils** : `code_exec` exécute de **vraies commandes shell
> avec vos droits**. Il n'y a **pas de bac à sable**. Lisez
> [`SAFETY.md`](./SAFETY.md) avant de l'activer.

---

## Sommaire

1. [Démarrage rapide](#1-démarrage-rapide)
2. [Ce que c'est](#2-ce-que-cest)
3. [Sécurité](#3-sécurité)
4. [Fonctionnalités](#4-fonctionnalités)
4bis. [Windows et macOS](#4bis-windows-et-macos)
5. [Installation](#5-installation)
6. [Usage & exemples](#6-usage--exemples)
6bis. [Suggestions d'amélioration](#6bis-suggestions-damélioration)
7. [Commandes](#7-commandes)
8. [Zero-chan (voix)](#8-zero-chan-voix)
9. [Vote (👍 / 👎)](#8bis-vote-👍-)
10. [Configuration](#9-configuration)
11. [Modules fun](#10-modules-fun)
12. [Limites connues](#11-limites-connues)
13. [Documentation](#12-documentation)
14. [Contribuer](#13-contribuer)
15. [Crédits](#14-crédits)
16. [Soutenez le projet](#soutenez-le-projet)
17. [Licence](#16-licence)

---

## 1. Démarrage rapide

```bash
git clone https://github.com/Richerrail/zer0gh0st.git && cd zer0gh0st
./scripts/install.sh           # dépendances + build (ou : cargo build --release)
./target/release/zer0          # ou : ./scripts/run.sh
```

Mode **100 % local** : chat rapide, **sans outils**, sans clé API.

```bash
# 1. Déposez un GGUF (format llama.cpp, template de chat inclus) ici :
#    ~/ZER0v1/models/ollama_models/mon-modele.gguf
# 2. Dans la TUI :
/provider use local      # llama-server démarre tout seul (port 8080)
/model                   # menu : tous les .gguf du dossier sont listés
```

Le mode local est un **chat conversationnel**. L'agent n'envoie aucun outil au
modèle. Il n'y a pas de base de connaissances et pas de prompt d'agent. Ce choix
rend le mode local rapide sur une petite machine. L'agent outillé (`code_exec`,
fichiers, recherche, sous-agents) reste sur le **cloud**. `/role`, `/route`,
`0box`, `/select` et les embeddings ne s'appliquent pas en local. zer0 le
rappelle au démarrage.

Réglages par défaut du serveur local :

| Réglage | Valeur | Variable |
|---|---|---|
| Threads | **tous les cœurs** détectés | `ZER0_THREADS` |
| Contexte | 2048 | `ZER0_CTX` |
| Raisonnement | coupé (`--reasoning-budget 0`) | — |
| Streaming | activé (`/stream off` pour le couper) | config |

**Protection thermique** (Linux) : la génération s'arrête à `ZER0_TEMP_STOP`
(88 °C). `llama-server` s'arrête à `ZER0_TEMP_KILL` (92 °C). Un avertissement
apparaît à `ZER0_TEMP_WARN` (80 °C). Sur macOS et Windows, les capteurs ne sont
pas exposés de façon portable. La protection est donc inactive.

Le modèle doit contenir son **template de chat** dans le GGUF. Un blob extrait
d'ollama ne suffit pas. ollama garde le template et le parseur d'outils dans son
manifeste. zer0 ignore les fichiers `mmproj` (projecteurs multimodaux).

zer0 maintient deux prompts système distincts :

- un prompt **court** pour le local (`/system local <texte>`, défaut adapté au
  CPU) ;
- le prompt du cloud (`/system cloud <texte>`).

`… reset` revient au défaut. Le silence maximal entre deux tokens est de 240 s
(`ZER0_STREAM_IDLE_SECS`). En non-streaming, le délai total est de 600 s
(`ZER0_HTTP_TIMEOUT_SECS`).

`scripts/serve.sh` reste disponible pour lancer le serveur à la main.

Mode **cloud** (clé optionnelle) :

```bash
zer0 provider add openrouter sk-or-...
zer0 models --free             # liste les modèles gratuits
```

Prérequis : **Rust** (cargo) et un **compilateur C** (`cc`). `llama-server`
(llama.cpp) est nécessaire uniquement pour le mode local.

---

## 2. Ce que c'est

Un binaire `zer0`. Une TUI. Une boucle : *utilisateur → modèle → outils → modèle
→ réponse*. L'inférence est **déléguée** : llama-server local ou tout provider
OpenAI-compatible. Zer0 ne réimplémente **aucun** modèle.

```
┌───────────────────────────────────────────── TUI (ratatui) ─────────────────────────────────────────────┐
│  status · banner ZER0│GH0ST · chat · input · footer            │  panneau latéral (/radio, /bintime)      │
└────────────────────────────────────────────────────────────────┴──────────────────────────────────────────┘
        │ Entrée
        ▼
   boucle d'agent ──► sélection de rôle ──► chaîne d'endpoints ──► modèle (SSE) ──► outils ──► …
        │                                            │
        └── mémoire (JSONL)                          └── failover · 429/backoff · mémoire d'échecs
```

---

## 3. Sécurité

> **Zer0 n'est pas isolé.** Quand `code_exec` est activé, le modèle peut lancer
> toute commande que **vous** pouvez lancer. Il peut supprimer des fichiers,
> installer des paquets ou envoyer des données sur le réseau.

- Les outils sont **désactivés par défaut**. `F4` bascule `code_exec` en direct.
  `--allow-exec` démarre avec l'exécution activée.
- Le coffre (`/vault`) **chiffre les clés au repos**. Il **ne protège pas**
  contre l'exfiltration par le processus lui-même.
- zer0 ne stocke aucune clé API dans le dépôt. Les clés vivent dans
  `~/.config/zer0/` (chmod 600).
- **Déploiement durci (recommandé)** : la passerelle `zer0-gw` garde les clés
  **hors du processus agent**. L'egress nftables limite l'agent au loopback.
  `code_exec` n'hérite plus des variables secrètes. Voir `deploy/` et
  [`SAFETY.md`](./SAFETY.md) §7.
- `code_exec` **ne voit plus les secrets dans son environnement**. zer0 retire
  les variables `*API_KEY*`, `*TOKEN*`, `*PASSPHRASE*`, etc. des processus
  enfants.
- Avec `/img`, l'image (base64) **part au provider**. Elle n'est pas écrite dans
  l'historique, mais elle quitte la machine. Ne l'utilisez pas sur du contenu
  sensible.

Détail complet du modèle de menace : [`SAFETY.md`](./SAFETY.md).

---

## 4. Fonctionnalités

| Domaine | Détail |
|---|---|
| **TUI** | banner `ZER0│GH0ST` (`ghost in the shell`) animé, statut, **palette `/` filtrante** (`F2` l'ouvre aussi), **sélection navigable** `/model` et `/provider`, **molette** (conversation / panneaux), raisonnement affiché, **panneau latéral**, **saisie style Pi**, **historique ↑↓** |
| **Boucle d'agent** | appels d'outils, streaming SSE, 8 itérations maximum, budget de 24 outils par tour, détection de boucle |
| **Containment** | sortie d'outil envoyée au modèle plafonnée à **4 000 caractères** (tête + queue), buffer de streaming plafonné à **1,2 M caractères**, timeout d'inactivité 240 s, `/stop` |
| **Multi-provider** | **11 providers intégrés** (dont `local` et `local-embed`) et des providers personnalisés, **transport automatique** via `zer0-gw` (clés hors de l'agent) ou direct, failover |
| **Résilience** | bascule d'endpoints, backoff 429, blacklist d'échecs 120 s, messages par code HTTP |
| **Gratuit** | découverte des modèles `:free` (OpenRouter public), `select` par **benchmarks réels** |
| **Rôles** | `main/code/reasoning/writing/vision/fast/utility/review`, sélection auto par catégorie · `/role off` = un seul modèle, sans bascule |
| **Mémoire** | store JSONL, recherche sémantique optionnelle, **enveloppe d'honnêteté** |
| **Connaissance** | base **SQLite + FTS5** (hybride **si** un embedder est configuré, sinon FTS5 seul), **injection auto** dans le prompt (+ `knowledge_search`/`knowledge_add`/`knowledge_delete`) |
| **Catalogue d'APIs** | `/apis <besoin>` — catalogue public-apis (source communautaire, **datée**), avec colonne « clé requise » et filtre `keyless` |
| **Zero-chan** | assistante vocale **intégrée à la TUI** : bloc d'état à droite du banner + boutons `0chan`/`micro` à droite de la saisie. **Réutilise le chat et l'input de l'agent**. STT = Whisper local. |
| **Sorties d'outils** | repliées à **3 lignes**, dépliage **par bloc** (clic droit) ou `Ctrl+O` (dernier) ; appels d'outils résumés sur une ligne |
| **Vision** | `/img <fichier>` (TUI) et `--img` (CLI) : l'image part en **content-parts** vers un modèle multimodal ; **jamais persistée** dans l'historique |
| **Mise à jour** | `zer0 update` / `/update` : binaire brut + `SHA256SUMS` depuis les Releases GitHub, intégrité vérifiée, remplacement atomique |
| **Telegram** | bot à distance : `/telegram on\|off` dans la TUI ; chat, **vocal** (Whisper), **fichiers**, `/progress`, `/exec on\|off`, `/shutdown`. **Long polling** (aucune exposition réseau). |
| **Historique** | **conversation persistée** (JSONL) ; au démarrage = **nouvelle conversation** (l'ancienne est archivée, `--resume` pour reprendre) ; `/history`, `/new` ; **F6** liste/recharge les sessions |
| **Sélection** | clic + glisser dans le chat/saisie → surbrillance + **copie presse-papier** auto |
| **Contexte** | compaction automatique : budget = 60 % du contexte, plafonné à 4 000 tokens (4 000 si contexte inconnu), via le rôle `utility` |
| **Tâches** | liste Markdown `.zer0/tasks.md`, `claim/done`, boucle `/work` par sous-agent ; **porte d'honnêteté** : `done` refusé si un livrable mentionné est absent ou vide |
| **Sous-agents** | `/ask`, `/review`, `/jev` en contexte isolé |
| **0box** | débat code → reasoning → MAIN : MAIN **synthétise en texte** ; il n'ouvre les outils d'écriture que si le sujet demande explicitement un livrable |
| **Outils** | **20 outils** : `code_exec`, `code_mode`, `text_editor`, `read_image` (OCR), `web_search`, `web_read`, `email`, `memory_*`, `knowledge_*`, `task_*`, `delegate`, `0box` |
| **Local** | chat rapide **sans outils** (prompt d'une phrase, contexte 2048, `--no-warmup`, `-np 1`), GGUF scannés, serveur préchargé en arrière-plan |
| **GPU** | `-ngl` automatique : CUDA/Vulkan/ROCm via `llama-server --list-devices`, **Metal** sur macOS ; `ZER0_GPU_LAYERS=auto\|0\|N` |
| **Thermique** | Linux : alerte 80 °C, génération coupée à 88 °C, serveur arrêté à 92 °C (`ZER0_TEMP_*`) |
| **Explorateur** | mod `0file` dans le panneau latéral : dossiers/fichiers, navigation, tailles, `c` copie le chemin absolu, `.` cachés. Lecture seule |
| **Thèmes** | `/theme` : `ghost` (historique), `noir`, `noir-rouge`, **`castle`** (Wolfenstein 3D), **`paper`** (feuille blanche, encres bleue/rouge/verte, cartouche « plan ») ; persistant |
| **Sons** | packs WAV **embarqués** (CC0, synthétisés) : tick, switch, porte, erreur, fin de tour ; **désactivés par défaut**, `/sound on` |
| **zer0CL** | shell dans le panneau latéral (`/0cl`) : exécute des commandes **tapées par vous**, sortie en direct, historique ↑↓, `cd`, `clear`. Aucune dépendance, aucun accès du modèle |
| **Moniteur** | mod `t0p` dans le panneau latéral (comme radio/bintime) : CPU (global + cœurs), RAM/swap, charge, températures, top 8 processus. Aussi `zer0 t0p [--watch]` en CLI |
| **Vote** | **👍 / 👎 en bas à droite de l'écran principal** (cliquables) : le pouce haut = **une star GitHub** sur [Richerrail/zer0gh0st](https://github.com/Richerrail/zer0gh0st), le bas retire la star. `/vote` ou `zer0 vote up\|down\|status\|login\|logout`. Compteur réel lu sur l'API GitHub. Connexion GitHub par device flow OAuth (`vote login`) → votes ensuite automatiques. |
| **Mods** | `mods/` : programmes externes. Fourni : `zer0do` (`/0do`) — appareils du réseau (Roku ECP) : `scan`, `status`, `apps`, `launch`, `search`, `key`, `power on` (Wake-on-LAN) ; actions sous **allowlist** |
| **Divers** | `/vault`, `/pdf`, personas `/whoami`, recherche `/search` |

### Librarian

![Librarian](librarian.png)

Le librarian est un sous-agent isolé qui interroge la base **Book of Secret
Knowledge** (903 entrées : CLI, cheatsheets, pentest, sysadmin).

- **Base** : `~/.local/share/zer0gh0st/librarian.db` (SQLite + FTS5).
- **Import** : `scripts/kb-import-librarian.sh [chemin-du-clone]`. Le script
  parse le HTML du README amont. Il écrit aussi `librarian_import.json`
  (date d'import, nombre d'entrées).
- **Appel** : `delegate` avec `role: "librarian"`.
- **Contraintes** : 1 seul outil (`librarian_search`), 3 appels maximum,
  sortie plafonnée à 4 000 caractères.
- **Honnêteté** : chaque réponse porte la ligne « Source : Book of Secret
  Knowledge, import du <date> — liens non vérifiés en temps réel. »
- **Routage** : `search` avec `scope=world` interroge `librarian.db`.
  `knowledge_search` n'ouvre jamais cette base.

Commandes :

| Commande | Description |
|---|---|
| `/librarian` ou `/librarian stats` | Statistiques de la base |
| `/librarian search <requête>` | Recherche dans la base |
| `/librarian cache stats\|list\|clear\|forget <q>` | Gestion du cache de recherche |

En CLI : `zer0 librarian [stats|search <q>|cache …]`.



`code_exec` a un timeout par défaut de 300 s (3600 s maximum). Modifiez-le
globalement avec `ZER0_EXEC_TIMEOUT` ou par appel (`timeout_secs`).

---

## 4bis. Windows et macOS

Les trois plateformes compilent en CI (Ubuntu, macOS, Windows). Points
spécifiques :

| Sujet | Windows | macOS |
|---|---|---|
| `code_exec` | bash (Git Bash) si présent, sinon PowerShell, sinon cmd — forçable par `ZER0_SHELL=bash\|powershell\|cmd` | `bash -lc` |
| GPU local | `ZER0_GPU_LAYERS=auto` interroge `llama-server --list-devices` (CUDA/Vulkan/ROCm) | Metal par défaut (`-ngl 999`) |
| Protection thermique | inactive (pas de capteurs portables) | inactive |
| OCR (`read_image`) | `tesseract` via `winget install UB-Mannheim.TesseractOCR` ; langues via `tesseract --list-langs` | `brew install tesseract tesseract-lang` ; langues via `tesseract --list-langs` |
| Serveur local | `llama-server.exe` : WinGet, Scoop, Chocolatey, `Program Files`, dossier de zer0, `PATH` ou `ZER0_LLAMA_SERVER` | Homebrew, `/usr/local/bin`, `~/.local/bin`, `PATH` ou `ZER0_LLAMA_SERVER` |
| Config / clés | `%APPDATA%\zer0\` | `~/Library/Application Support/zer0/` |
| Passerelle | `zer0-gw.exe` (fourni dans le `.zip`) | `zer0-gw` (fourni dans le `.tar.gz`) |

`ZER0_GPU_LAYERS=0` force le CPU. `=N` fixe le nombre de couches. Si zer0 ne
détecte aucun GPU, le message de démarrage indique « CPU seul ».

## 5. Installation

Prérequis : **Rust** (cargo) et un **compilateur C** (`cc`). `rusqlite` est
compilé *bundled* : rien à installer côté SQLite. `llama-server` (llama.cpp) est
nécessaire uniquement pour le mode **local**.

**Portabilité** : presse-papier via `wl-copy` (Wayland) → `xclip`/`xsel` (X11) →
OSC 52. Micro via `pw-record` (PipeWire) → `parecord` (PulseAudio) → `arecord`
(ALSA) → `sox_ng`/`sox` (macOS et Windows).

### Depuis GitHub

> 🍎 **macOS** : Homebrew est nécessaire pour `sox`, `mpv`, `ffmpeg` et
> `python@3.12`. S'il n'est pas installé :
> `/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"`
> puis `xcode-select --install` pour les outils de compilation.
>
> 💡 **Installation automatique** Linux/macOS (dépendances selon la distro —
> Debian/Ubuntu/**Kali**/Fedora/Arch/openSUSE) : `./scripts/install.sh`.
> Sous Windows : `.\scripts\install.cmd`. Les deux installent aussi les
> prérequis **Zero-chan** (micro + Whisper local), sauf en mode minimal
> (`--minimal` sous Unix, `-Minimal` sous Windows).

```bash
git clone https://github.com/Richerrail/zer0gh0st.git
cd zer0gh0st
./scripts/install.sh         # dépendances + Zero-chan + build (ou : cargo build --release)
./target/release/zer0        # ou : ./scripts/run.sh
```

### macOS

```bash
# 1. Outils de compilation Apple
xcode-select --install

# 2. Homebrew (si absent) — puis relancer le shell
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"

# 3. Dépendances (voix, média, presse-papier)
brew install sox mpv ffmpeg python@3.12 tesseract tesseract-lang

# 4. Zer0 + passerelle locale
git clone https://github.com/Richerrail/zer0gh0st.git
cd zer0gh0st
./scripts/install.sh          # build avec la feature gateway
./target/release/zer0         # TUI
./target/release/zer0-gw      # passerelle locale optionnelle (port 8787)
```

**Chemins sur macOS** (différents de Linux) :

| Élément | macOS |
|---|---|
| Config + clés + coffre | `~/Library/Application Support/zer0/` |
| Données (conversations, mémoire) | `~/Library/Application Support/zer0gh0st/` |
| Vault | `~/Library/Application Support/zer0/vault.enc` |

`zer0 provider list` affiche la clé comme présente. Un **401** signifie que la
clé est refusée ou que le coffre n'est pas déverrouillé. Le message d'erreur
indique le chemin exact de la config.

### Windows

**Option 1 — binaire précompilé** (le plus simple), depuis
[Releases](https://github.com/Richerrail/zer0gh0st/releases/latest) :

- **`.zip`** (recommandé) : clic droit → **Extraire tout** (ou 7-Zip) →
  `zer0.exe`.
- **`.tar.gz`** (si vous n'avez **que 7-Zip**) : **deux extractions**.
  1. Clic droit sur `….tar.gz` → **7-Zip → Extraire vers « …\ »**. Vous obtenez
     un `.tar`.
  2. Clic droit sur ce `.tar` → **7-Zip → Extraire ici**. Vous obtenez
     `zer0.exe`.

Puis, dans **PowerShell** (pour voir la sortie) :

```powershell
.\zer0.exe
```

> Windows SmartScreen peut avertir (exe non signé) : *Informations
> complémentaires → Exécuter quand même*. Sur Windows 10+, la commande
> `tar -xzf …` marche aussi.

**Option 2 — depuis les sources, installation automatique** (PowerShell) :

```powershell
winget install Git.Git                  # requis pour cloner le dépôt
git clone https://github.com/Richerrail/zer0gh0st.git
cd zer0gh0st
.\scripts\install.cmd
```

`install.cmd` installe et vérifie :

- Rust/Cargo, Git et Visual Studio Build Tools (compilateur C++ de `rusqlite`) ;
- FFmpeg et **SoX_ng** pour l'enregistrement du micro Windows ;
- **Tesseract OCR** (`UB-Mannheim.TesseractOCR`) et le modèle français `fra` pour `read_image` ;
- Python 3.12 dans un venv `~\.venvs\zer0-whisper` ;
- `faster-whisper` et une version compatible de PyAV (`av<16`) ;
- la variable utilisateur `ZER0_PYTHON`, puis le binaire release **et la passerelle** (`--features gateway`).

Options utiles :

```powershell
.\scripts\install.cmd -VoiceOnly  # uniquement micro + Whisper (installation déjà faite)
.\scripts\install.cmd -Minimal    # outils de compilation seulement, sans voix/média
.\scripts\install.cmd -SkipBuild  # installe les dépendances sans compiler
```

Si l'automatisation n'est pas possible, équivalent manuel :

```powershell
winget install Rustlang.Rustup
winget install Microsoft.VisualStudio.2022.BuildTools
winget install Gyan.FFmpeg
winget install sox_ng.sox_ng
winget install UB-Mannheim.TesseractOCR
winget install Python.Python.3.12
py -3.12 -m venv "$env:USERPROFILE\.venvs\zer0-whisper"
& "$env:USERPROFILE\.venvs\zer0-whisper\Scripts\python.exe" -m pip install "faster-whisper" "av<16"
cargo build --release --features gateway
.\target\release\zer0.exe
.\target\release\zer0-gw.exe
```

> - `--features gateway` est **requis** pour produire `zer0-gw.exe` : la cible a
>   `required-features = ["gateway"]` dans `Cargo.toml`. Sans cette option,
>   `cargo build --release` ne compile que `zer0.exe`.
> - Tesseract doit exposer la langue `fra` : vérifiez avec
>   `tesseract --list-langs`. Si `fra` manque, téléchargez `fra.traineddata`
>   depuis <https://github.com/tesseract-ocr/tessdata> et copiez-le dans le
>   dossier `tessdata` de l'installation Tesseract.

> - `install.sh` est un script **bash**. Sous Windows, lancez-le via **Git Bash**
>   (`bash scripts/install.sh`) ou **WSL**.
> - `code_exec` choisit son shell dans cet ordre : `ZER0_SHELL` explicite,
>   sinon **Git Bash** s'il est présent, sinon **PowerShell**, sinon **cmd**.
>   Installez **Git Bash** pour disposer des commandes POSIX (`wc`, `grep`…).
>   Forcez avec `ZER0_SHELL=bash|powershell|cmd`.
> - `install.cmd` est un lanceur : il appelle `scripts/install-windows.ps1` avec
>   `-ExecutionPolicy Bypass`. Si une stratégie d'entreprise bloque PowerShell,
>   lancez le `.ps1` manuellement ou suivez l'installation manuelle ci-dessous.
> - Installation **manuelle** de la voix (si `install.cmd` n'est pas utilisé) :
>   ```powershell
>   winget install Gyan.FFmpeg
>   winget install sox_ng.sox_ng
>   winget install Python.Python.3.12
>   py -3.12 -m venv "$env:USERPROFILE\.venvs\zer0-whisper"
>   & "$env:USERPROFILE\.venvs\zer0-whisper\Scripts\python.exe" -m pip install "faster-whisper" "av<16"
>   [Environment]::SetEnvironmentVariable("ZER0_PYTHON", "$env:USERPROFILE\.venvs\zer0-whisper\Scripts\python.exe", "User")
>   ```
>   Redémarrez ensuite le terminal. Zer0 détecte aussi automatiquement le venv
>   `~/.venvs/zer0-whisper`, même si `ZER0_PYTHON` n'est pas encore exporté.

### Binaires précompilés

À chaque tag `v*`, la CI publie des binaires **Linux (x86_64)**, **macOS (Intel
+ Apple Silicon)** et **Windows (x86_64)** dans
[Releases](https://github.com/Richerrail/zer0gh0st/releases).

### Plateformes

| OS | Prérequis | Notes |
|---|---|---|
| 🐧 **Linux** | `build-essential pkg-config` · audio `pipewire`/`pulseaudio-utils` · `wl-clipboard`\|`xclip` · `mpv`/`ffmpeg` · `tesseract-ocr` + `tesseract-ocr-fra` | cible principale (testé) |
| 🍎 **macOS** | Xcode CLT · `brew install sox mpv ffmpeg tesseract tesseract-lang` | via `pbcopy`, micro via `sox` |
| 🪟 **Windows** | **Visual Studio Build Tools (C++)** · `winget install Gyan.FFmpeg` + `winget install sox_ng.sox_ng` + `winget install UB-Mannheim.TesseractOCR` | micro via `sox_ng` ; OCR via Tesseract ; `code_exec` = bash (Git Bash) → PowerShell → cmd, surcharge `ZER0_SHELL` |

### Mode 100 % local (aucune clé API)

Le mode local est un **chat conversationnel** (pas d'outils). Ce choix le rend
utilisable sur une petite machine. Voir le détail en
[§1 Démarrage rapide](#1-démarrage-rapide).

```bash
zer0gh0st                 # précharge llama-server en arrière-plan
# puis, dans la TUI :
/provider use local
/model                    # choisit un .gguf du dossier models/
```

Réglages : tous les cœurs détectés (génération), moitié en préfill, contexte
2048, raisonnement coupé, GPU automatique. Surcharges : `ZER0_THREADS`,
`ZER0_THREADS_BATCH`, `ZER0_CTX`, `ZER0_GPU_LAYERS`, `ZER0_TEMP_STOP`.

`scripts/serve.sh` reste disponible pour lancer le serveur à la main.

### Embedder local (mémoire sémantique hors ligne)

L'embedder est un serveur. Il transforme un texte en vecteur. La base de
connaissance utilise ces vecteurs.

Un embedder distant utilise le réseau. Un embedder local fonctionne hors ligne.
Un embedder local est gratuit. Il utilise `llama-server`.

Procédure d'installation :

1. Téléchargez le modèle :

   ```bash
   zer0 kb embed fetch
   ```

2. Configurez l'embedder local :

   ```bash
   /embeddings set local-embed bge-m3-q8_0
   ```

Le modèle `bge-m3` est multilingue. Il utilise 1024 dimensions. Le fichier GGUF
n'est pas dans le binaire. Il est dans `<données>/models/`.

#### Découverte de llama-server

zer0 trouve `llama-server` automatiquement. zer0 cherche dans cet ordre :

1. La variable `ZER0_LLAMA_SERVER`.
2. Le dossier du binaire zer0.
3. WinGet, Scoop, Chocolatey et `Program Files` (Windows).
4. Homebrew, `/usr/local/bin`, `~/.local/bin` et `~/.cargo/bin` (Linux, macOS).
5. La variable `PATH`.

Ne modifiez pas `PATH`.

#### Démarrage et veille

`warm_start` est actif par défaut. zer0 démarre l'embedder en arrière-plan.
Pour désactiver le démarrage automatique, mettez `warm_start = false`.

zer0 ne démarre pas l'embedder dans ces cas :

- `llama-server` est absent.
- Le fichier GGUF est absent.
- La RAM libre est inférieure à `ZER0_EMBED_WARM_MIN_MB` (2560 Mio par défaut).

`idle_stop_minutes` vaut 5 minutes par défaut. zer0 arrête son embedder après
5 minutes sans chat. Mettez `0` pour désactiver la veille.

zer0 arrête seulement un serveur qu'il a démarré. zer0 ne touche jamais un
serveur manuel.

#### Relance

Sur Linux, zer0 ne relance pas l'embedder automatiquement. Il en va de même sur
un ordinateur avec moins de 8 Gio de RAM. zer0 affiche un message. Utilisez :

```bash
/embeddings start
```

L'alias `/embed start` est aussi disponible.

Sur les autres ordinateurs, zer0 relance l'embedder au message suivant.

#### Protection mémoire

zer0 surveille la RAM libre toutes les 10 secondes. Si la RAM libre est
inférieure à `ZER0_EMBED_MIN_AVAILABLE_MB` (1024 Mio par défaut), zer0 arrête
son embedder. zer0 annule aussi un démarrage en cours. Cette protection est
utile pendant une compilation.

#### Commandes

| Commande | Action |
|---|---|
| `/embeddings start` | Démarre l'embedder. |
| `/embeddings stop` | Arrête l'embedder de zer0. |
| `/embeddings status` | Affiche l'état. |
| `/embeddings set <provider> <model>` | Configure l'embedder. |
| `/embeddings unset` | Supprime la configuration. |

Les alias `/embed start`, `/embed stop` et `/embed status` sont disponibles.

#### Cache

zer0 garde les vecteurs de requête en mémoire. Le cache contient 128 entrées.
Une requête répétée ne rappelle pas l'embedder.

#### Changement d'embedder

Un changement d'embedder invalide les vecteurs existants. Réindexez la base :

```bash
zer0 kb ingest <dir> --embed
```

### Compatibilité de la base (schéma v2)

Depuis la **0.9.7**, `knowledge.db` utilise le schéma **v2** (`documents` +
`document_id`). La migration est automatique à la première ouverture. La
migration est **forward-only**. Un binaire antérieur (schéma v1) refuse une base
déjà migrée avec « base créée par une version plus récente ». Sauvegardez
`knowledge.db` avant tout retour à une version précédente.

### zer0CL — un shell dans le panneau

```bash
/0cl            # ouvre le shell (panneau latéral, focus direct)
```

- Les commandes sont **tapées par vous**. Le modèle ne peut pas s'en servir.
- zer0 utilise le shell de la plateforme (`ZER0_SHELL` pour forcer). Sous
  Windows : PowerShell si Zer0 a été lancé depuis PowerShell, bash depuis Git
  Bash.
- `↑↓` historique, `cd`, `clear`, molette/`PageUp`/`PageDown` pour la sortie.
  `Tab` rend le focus au chat. `Esc` ferme.

### Thèmes et sons

```bash
/theme              # menu avec aperçus (ghost, noir, noir-rouge, castle, paper)
/theme castle       # applique directement (alias : wolf, wolf3d, acier)
/theme paper default   # mémorise `paper` comme thème PAR DÉFAUT (et l'applique)
/theme default      # revient au thème par défaut (sinon : le premier, `ghost`)
/sound on           # active les sons d'interface (désactivés par défaut)
/sound off
```

Le thème **actif** et le thème **par défaut** sont deux réglages distincts
(`theme` et `theme_default` dans `config.toml`). Vous pouvez essayer `paper`,
revenir à `ghost`, puis `/theme default` pour retrouver votre préférence sans
mémoriser le nom. Le menu des thèmes marque les deux (`· actif`, `· défaut`).

Le pack `castle` (WAV 16 bits, originaux CC0) est embarqué dans le binaire.
Aucun fichier à télécharger. Aucun son ne sort si aucun lecteur audio n'est
présent.

### Moniteur système

```bash
zer0 t0p              # un relevé
zer0 t0p --watch      # rafraîchi toutes les secondes (Ctrl+C pour sortir)
```

Dans la TUI : `/0file [chemin]` ouvre l'explorateur (lecture seule, copie du
chemin avec `c`, `Tab` pour le focus, `Esc` pour fermer).

Dans la TUI : `/t0p` ouvre le **panneau latéral** (même place que `/radio` et
`/bintime`). `/panel` le ferme, ou `Esc` une fois le panneau focus (Tab). Les
températures sont disponibles uniquement sur Linux (ailleurs : « indisponible »).

### Providers cloud (clé optionnelle)

```bash
zer0 provider add openrouter sk-or-...     # si zer0-gw tourne : déposée sur la passerelle, jamais ici
zer0 provider use openrouter
zer0 models --free                         # liste les modèles gratuits
zer0 select "Écris une fonction Rust"      # recommande un modèle :free
```

---

### Catalogue d'APIs publiques

Le dépôt [public-apis/public-apis](https://github.com/public-apis/public-apis)
(MIT) recense un large catalogue d'APIs gratuites. Un script l'importe dans une
**table structurée** (recherche par nom/description/catégorie, colonne « clé
requise ») :

```bash
./scripts/kb-import-public-apis.sh          # importe (réf épinglée, date conservée)
./scripts/kb-import-public-apis.sh --kb     # indexe aussi pour l'agent (knowledge_search)
```

Puis, dans la TUI :

```
/apis                    → état : nb d'APIs, source, date d'import, catégories
/apis météo gratuit      → les APIs correspondantes
/apis crypto keyless     → seulement celles qui marchent SANS clé
```

CLI : `zer0 apis search "weather" --keyless`, `zer0 apis categories`,
`zer0 apis stats`.

> **Honnêteté** : c'est une **liste communautaire de liens**, un *candidat*, pas
> une garantie. Beaucoup d'APIs sont mortes. La source et la date d'import sont
> affichées avec chaque résultat. Le rappel « à vérifier » est explicite. Le
> catalogue n'est **pas** versionné dans le dépôt. Il est réimporté quand vous
> voulez, donc il n'est jamais périmé.

### Thèmes de couleurs

La TUI propose un menu de thèmes accessible de deux façons :

```
/theme                 # ouvre le menu avec aperçus de couleurs
/theme noir-rouge      # applique directement le thème noir et rouge
```

| Thème | Identifiant | Couleurs |
|---|---|---|
| **Ghost** | `ghost` | rose, violet et cyan — thème historique |
| **Noir** | `noir` | noir, gris et blanc, minimaliste |
| **Noir & Rouge** | `noir-rouge` | noir profond, rouge vif et rose pâle |
| **Castle** | `castle` | acier bleu et rouge sang (Wolfenstein 3D) + sons rétro |
| **Paper** | `paper` | feuille blanche, encres bleue (accent), rouge (danger), verte (succès), noire (texte) — style dessin industriel |

Le choix s'applique immédiatement à toute l'interface (chat, menus, picker,
assistant et Zero-chan). Il est ensuite persisté dans
`~/.config/zer0/config.toml` avec `theme = "noir-rouge"`.

#### `paper` — feuille blanche, dessin industriel

C'est le seul thème **clair**. C'est aussi le seul à changer la structure en
plus des couleurs :

- **fond blanc papier forcé** (`Rgb(250,249,245)`), pas `Reset`. Un thème clair
  hérité sur un terminal sombre serait illisible ;
- **banner en blocs 3D** : lettres pleines avec **arête éclairée** (haut/gauche)
  et **ombre** (bas/droite), calculées sur le masque des glyphes. Arc-en-ciel au
  repos, **4 encres** (bleu, rouge, vert, ocre) qui défilent quand le modèle
  travaille ;
- **champ de plan** : cadre fin gradué, cartouche `№ 0042 · PLAN DE COUPE` dans
  le bord supérieur, trame de points dans les zones vides. Le chat est inséré
  d'une cellule, uniquement sur ce thème ;
- **cartouche en pied de page** : `⟐ PLAN  ÉCH. 1:1 │ …` avant les raccourcis ;
- **hachures** `▚▚▚` au lieu de `…` sur les sorties d'outils repliées.

Un test vérifie le **contraste** de chaque thème (≥ 4,5:1 pour le texte, ≥ 3:1
pour les traits). `paper` a révélé des traits et des rouges trop sombres dans
`noir`, `noir-rouge` et `castle`. Ces défauts sont corrigés.

### Mise à jour

```bash
zer0 update                 # télécharge et remplace le binaire (Releases GitHub)
zer0 update --check         # vérifie sans installer
zer0 update --force         # réinstalle même si à jour
./scripts/update.sh         # (depuis les sources) installe/rafraîchit ~/.local/bin/zer0gh0st
```

Le binaire est choisi selon la plateforme. Le **SHA256 est vérifié** quand la
release publie `SHA256SUMS` (sinon zer0 le dit explicitement). Le remplacement
est **atomique**. Limites assumées : API GitHub non authentifiée (60 req/h),
checksum issu du même dépôt (protège d'une corruption, pas d'un dépôt
compromis), et Windows ne peut pas écraser un `.exe` en cours d'exécution
(l'ancien est renommé puis supprimé). Si le binaire tourne depuis `target/`
(build Cargo), `zer0 update` **refuse** de le remplacer. Pour un dev, c'est
`cargo build --release` qui fait foi (`--force` pour passer outre).

### Désinstaller

| Installation | Suppression |
|---|---|
| **Depuis les sources** | supprime le dossier cloné : `rm -rf zer0gh0st` |
| **Binaire précompilé** (Releases) | supprime le fichier : `rm zer0` (`zer0.exe` sous Windows) |
| **`cargo install --path .`** | `cargo uninstall zer0` |

**Données & configuration** — pour effacer aussi mémoire, historique, clés, base
de connaissance :

| OS | À supprimer |
|---|---|
| 🐧 Linux | `rm -rf ~/.config/zer0 ~/.local/share/zer0gh0st` |
| 🍎 macOS | `rm -rf ~/Library/Application\ Support/zer0 ~/Library/Application\ Support/zer0gh0st` |
| 🪟 Windows | `%APPDATA%\zer0` et `%APPDATA%\zer0gh0st` |
| 🐧🍎🪟 `cargo install` | le binaire est dans `~/.cargo/bin/zer0` (`cargo uninstall zer0`) |

> `zer0` (ou `zer0.exe`) est un **binaire autonome**. Le supprimer ne laisse
> rien derrière, sauf les dossiers de données ci-dessus.

---

## 6. Usage & exemples

Zer0 agit. Vous décrivez un but. Il appelle les outils nécessaires.

```text
> analyse mes processus et dis-moi lesquels fermer
> refactore src/tools/mod.rs puis lance les tests
> cherche les actus Rust 2026 et résume-les en 5 points
> indexe base_connaissance/ dans la base de connaissance
> crée la tâche « ajouter le support PDF » et traite-la
```

### Raccourcis clavier

| Touche | Action |
|---|---|
| `Entrée` | envoyer · `Maj+Entrée` / `Alt+Entrée` : nouvelle ligne |
| `↑` `↓` | historique de saisie |
| **taper `/`** | palette de commandes (filtre en tapant, ↑↓, Entrée) |
| `PgUp` `PgDn` · **molette** | faire défiler la conversation |
| `Ctrl+O` · **clic droit** | déplier/replier une sortie d'outil |
| `F4` | activer/désactiver `code_exec` |
| `F6` | gérer les conversations (sessions sauvegardées) |
| `F7` | relancer/poursuivre l'agent (nudge) |
| `F8` / `F10` | zero-chan (assistante) / micro |
| `Échap` / `/stop` | demander l'arrêt de la génération ou de l'action en cours |
| `Ctrl+C` / `/quit` | quitter Zer0gh0st |
| souris | clic + glisser → sélection, relâcher → copie ; **clic droit** = déplier un bloc |

---

## 6bis. Suggestions d'amélioration

Idées **non implémentées** (TTS/M8, vision multimodale, etc.), avec leurs
contraintes : [docs/IMPROVEMENTS.md](docs/IMPROVEMENTS.md).

## 7. Commandes

**TUI** (extrait) : `/help` `/think` `/provider` `/model` `/models` `/quota`
`/vote` `/ctx` `/free` `/select` `/route` `/telegram` `/tg` `/role` `/project`
`/memory` `/recall` `/compact` `/task` `/work` `/ask` `/review` `/search`
`/stop` `/context` `/whoami` `/vault` `/pdf` `/jev` `/kb` `/new` `/history`
`/radio` `/bintime` `/0do` `/pong` `/panel` `/clear` `/quit` `/img` `/theme`
`/update` `/embeddings` (`/embed`).

`/embeddings start` démarre l'embedder. `/embeddings stop` arrête l'embedder de
zer0.

**CLI** : `zer0 provider|models|model|select|route|role|project|memory|embeddings|task|search|whoami|vault|pdf|jev|bintime|pong|kb|update|quota|vote|0box`.
Alias débat : `zer0box "<sujet>"` (binaire-lien ou `scripts/zer0box.cmd` depuis
les sources).

Détails : `zer0 --help`, ou [`docs/COMMANDS.md`](./docs/COMMANDS.md).

### Limite de sortie du modèle

La limite par défaut est **16 384 tokens**. Modifiez-la avec `--max-tokens` :

```bash
zer0-fast --max-tokens 16384
```

Les modèles `:free` sont plafonnés à **2 048 tokens**. La limite du provider peut
être plus basse. Le contexte du modèle est géré séparément (`/ctx`).

---

## 8. Zero-chan (voix)

Assistante vocale intégrée, **sans boîte chat ni barre dédiée** :

- **Bloc d'état** en haut à droite du banner (visible quand activé) : humeur,
  état (`en veille` / `écoute…` / `réfléchit…` / `parle…`), mini-visualiseur
  animé.
- **Deux boutons** à droite de la barre de saisie : `0chan:ON/off` et
  `MIC:REC/off`. Cliquables à la souris, ou **`F8`** (0chan) / **`F10`**
  (micro).
- Le **micro** enregistre en WAV mono 16 kHz (`pw-record`, `parecord`,
  `arecord`, `sox_ng`/`sox`). Il transcrit ensuite avec `faster-whisper`. Le
  texte reconnu est envoyé **dans le chat de l'agent**, comme un message tapé.
  Sous Windows, `sox_ng` est recommandé : l'ancien SoX 14.4 ne sait pas toujours
  ouvrir le micro par défaut.
- L'avatar et la voix ne dupliquent **pas** l'UI. Ils réutilisent le chat et
  l'input de l'agent.

Roadmap et détails : [`BRAINSTORM_ZEROCHAN.md`](./BRAINSTORM_ZEROCHAN.md).

---

## 8bis. Vote (👍 / 👎)

Deux petits pouces **en bas à droite de l'écran principal** (dans le pied de
page), cliquables à la souris :

- **👍 (upvote) = une star GitHub** sur
  [Richerrail/zer0gh0st](https://github.com/Richerrail/zer0gh0st).
- **👎 (downvote) = le retrait de cette star.**
- Le nombre affiché est le **compteur réel** lu sur l'API GitHub
  (`stargazers/count`), pas un chiffre décoratif. S'il est inconnu, c'est `?`.

Deux modes, selon le jeton disponible :

| Jeton | Effet du 👍 |
|---|---|
| `ZER0_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`, ou clé `github` dans la config / le coffre | **star posée via l'API** (`PUT /user/starred/...`) — 1 upvote = 1 star, automatiquement |
| aucun | la **page du dépôt s'ouvre** dans le navigateur : cliquez sur « ★ Star » |

> Le jeton n'est **jamais stocké** par Zer0. Il est lu dans l'environnement, le
> coffre chiffré ou `config.toml` (comme les autres clés). Le vote est aussi
> accessible sans souris : `/vote up`, `/vote down`, `/vote status`, ou
> `zer0 vote up|down|status`.

### Se connecter à GitHub (une fois)

Pour que le 👍 pose une vraie star sans intervention, il faut un jeton GitHub.
Zer0 l'obtient via le **device flow OAuth** :

```bash
zer0 vote login        # ou /vote login dans la TUI
# → ouvre https://github.com/login/device : colle le code affiché
```

Au **premier lancement**, zer0 propose cette connexion dans la fenêtre
principale. Il glisse un rappel discret les fois suivantes. Sans jeton, le 👍
ouvre simplement la page du dépôt. Pour une vraie star, connectez votre compte.

Le jeton est rangé **chiffré dans le coffre** (créé automatiquement au premier
`vote login`). Les votes suivants sont automatiques. Depuis la TUI, le coffre
doit déjà exister. Le premier `vote login` se fait donc en CLI (une passphrase ne
se saisit pas en mode raw). L'application OAuth **Zer0** est préconfigurée :
`zer0 vote login` fonctionne donc out of the box, sans rien configurer. Le
`client_id` est public : c'est un identifiant, pas un secret. Le device flow n'a
besoin d'aucun `client_secret`. Pour pointer une autre application :
`ZER0_GITHUB_CLIENT_ID` ou `github_client_id` dans `config.toml`.

```bash
zer0 vote logout       # retire le jeton du coffre
```

Le jeton est aussi cherché dans l'environnement (`ZER0_GITHUB_TOKEN` /
`GITHUB_TOKEN` / `GH_TOKEN`) et dans `config.toml` (`[keys] github`). C'est
pratique pour la CI.

---

## 9. Configuration

`<données>` désigne le dossier de données de zer0 :

- Linux : `~/.local/share/zer0gh0st`
- macOS : `~/Library/Application Support/zer0gh0st`
- Windows : `%APPDATA%\zer0gh0st\data`
- Surcharge : `ZER0_DATA_DIR`

| Chemin | Rôle |
|---|---|
| `~/.config/zer0/config.toml` | **réglages** (provider/modèle, routes, rôles) — **aucun secret** (chmod 600) — modèle : [`config.example.toml`](./config.example.toml) |
| `~/.config/zer0/telegram.env` | token du bot Telegram (chmod 600) |
| `~/.config/zer0/vault.enc`<br>(Windows : `%APPDATA%\zer0\config\vault.enc`) | coffre **optionnel** de clés (Argon2 + ChaCha20-Poly1305) |
| `/etc/zer0-gw/gw.toml` | **passerelle** : upstreams + chemins autorisés (user `zer0-gw`) |
| `/etc/zer0-gw/keys.managed` | clés déposées via `/provider add` (0600, jamais lisibles par l'agent) |
| `/etc/zer0-gw/keys.env` | clés « style variable d'env » (injectées par systemd) |
| `<données>/memory.jsonl` | mémoire persistante |
| `<données>/conversation.jsonl` | historique de conversation (rechargé au démarrage) |
| `<données>/personas/` | personas (`/whoami`) — la persona fournie `zero-audit` s'installe avec `zer0 whoami add zero-audit personas/zero-audit.md` |
| `<données>/knowledge.db` | base de connaissance (SQLite + FTS5) **+ table `public_apis`** |
| `<projet>/base_connaissance/` | sources indexables (texte/markdown/tsv) — en checkout source. Hors checkout : `<données>/base_connaissance/` |
| `.zer0/project.toml` | surcharge par projet (provider, modèle, rôles, routes, prompt) |
| `./music/` | dossier audio par défaut (`/radio`) |
| `./mods/` | programmes fun copiés |

---

## 10. Modules fun

| Commande | Quoi | Où |
|---|---|---|
| `/radio [dossier\|fichier\|url]` | panneau audio à droite, playlist auto | natif Rust |
| `/bintime` | panneau horloge binaire CRT | natif Rust |
| `/pong` | Pong **contre l'agent** (plein écran) | natif Rust |
| `/fun list` | liste les modules dynamiques chargés | zer0build |
| `/fun reload [nom]` | recharge un module (hot-reload) | zer0build |
| `/fun unload <nom>` | décharge un module | zer0build |
| `/fun dir` | affiche le répertoire des modules | zer0build |
| `/zer0build` | overlay avec toute la documentation | zer0build |
| `/<nom>` | active un module dynamique (ex: `/pomodoro`) | zer0build |

### Modules dynamiques (zer0build)

Les modules fun peuvent être créés, compilés et installés dynamiquement avec
**zer0build** :

```bash
# Créer un module
zer0build new monmodule --template basic

# Compiler et installer
cd monmodule
zer0build build --release
zer0build install

# Dans zer0gh0st
/monmodule
```

**Caractéristiques :**

- **Hot-reload** : recharge les modules sans redémarrer zer0gh0st.
- **Signature ed25519** : vérification de l'intégrité des modules.
- **Cross-compilation** : Linux, macOS, Windows.
- **Génération IA** : `zer0build ai "un jeu de snake"` via OpenRouter.

**Repo zer0build** : [https://github.com/Richerrail/zer0build.git](https://github.com/Richerrail/zer0build.git)

Un mod est **fourni** : [`zer0do`](./mods/README.md) (`/0do`) — appareils du
réseau local en Roku ECP : `scan`, `status`, `key`, `power`. Les actions exigent
une **allowlist** (`.zer0/zer0do.allow`) écrite à la main. Les autres marques
(Tizen, webOS, Bravia, Chromecast) ne sont **pas** pilotées, et le mod le dit.
Détails : [`mods/README.md`](./mods/README.md) ·
[`ECOSYSTEM.md`](./ECOSYSTEM.md).

---

## 11. Limites connues

Le projet assume ses limites (principe directeur, §12) :

- **`code_exec` n'est pas isolé** : accès complet à votre machine avec vos
  droits.
- **Dépend du modèle** : un petit modèle local peut mal enchaîner les outils.
  Certains tags propriétaires (ex. `<|…|>` de Kimi) sont nettoyés mais restent
  imparfaits.
- **Rate-limits fournisseurs** : les paliers gratuits (NVIDIA, OpenRouter)
  renvoient parfois des `429`. Le failover prend le relais, mais la réponse peut
  être vide.
- **Whisper local requis** pour la voix (`faster-whisper`). Sinon, le STT est
  indisponible.
- **Linux** : testé au quotidien. **macOS/Windows** : compilés et testés en CI.
  Les premières installations réelles sont en cours. Les retours sont utiles.

---

## 12. Documentation

| Fichier | Contenu |
|---|---|
| [`SAFETY.md`](./SAFETY.md) | modèle de menace, choix assumés, ce qui **n'est pas** protégé |
| [`ARCHITECTURE.md`](./ARCHITECTURE.md) | structure technique, flux, modules |
| [`ECOSYSTEM.md`](./ECOSYSTEM.md) | modules fun, portabilité Linux/macOS/Windows |
| [`BRAINSTORM_ZEROCHAN.md`](./BRAINSTORM_ZEROCHAN.md) | analyse & roadmap Zero-chan |
| [`CHANGELOG.md`](./CHANGELOG.md) | historique des versions |
| [`docs/COMMANDS.md`](./docs/COMMANDS.md) | référence des commandes, générée depuis le CLI |
| [`personas/zero-audit.md`](./personas/zero-audit.md) | persona *auditeur de code* : cherche les bugs, exige des preuves, écrit `AUDIT_<date>.md` |
| [`LICENSE`](./LICENSE) | MIT |

**Principe directeur :**

> **Ne jamais prétendre qu'une chose est sûre ou fiable quand elle ne l'est pas.**

Cette règle (reprise de Synnoesis) traverse le projet. La mémoire **déclare** ses
dégradations. Le classement de modèles **dit** qu'il est heuristique. Le coffre
**ne prétend pas** protéger contre l'exfiltration par le processus. Et
`SAFETY.md` liste ce que le bac à sable ne couvre pas.

---

## 13. Contribuer

1. Fork + branche (`git checkout -b feat/ma-feature`).
2. `cargo build` et `cargo clippy` doivent passer sans avertissement.
3. Faites des commits clairs. Ouvrez une *pull request* et décrivez le
   **pourquoi**.
4. Par principe : documentez les **limites** de ce que vous ajoutez. Ne faites
   pas de promesse non tenue.

---

## 14. Crédits & remerciements

**Inspirations**

- **Agent Zero** (Python) — architecture d'agent et d'outils.
- **Spynel** — approche modulaire.
- **pi** — [pi.dev](https://pi.dev) — référence d'ergonomie pour la CLI/TUI.

**🙏 Remerciements appuyés**

- Un **immense merci à [kioptix](https://github.com/kioptix)**, un **ami**, pour
  **Synnoesis**. C'est de sa **philosophie d'honnêteté** que Zer0 s'inspire
  directement. **Soutenez son travail :**
  [github.com/kioptix/synnoesis](https://github.com/kioptix/synnoesis) ·
  [synnoesis.dev](https://synnoesis.dev)
  — **fork maintenu par nous :**
  [github.com/Richerrail/synnoesis](https://github.com/Richerrail/synnoesis)

**Divers**

- site : https://zer0gh0st.pages.dev
- Nom : référence à ***Ghost in the Shell***.
- Inférence : [llama.cpp](https://github.com/ggerganov/llama.cpp) · TUI :
  [ratatui](https://github.com/ratatui/ratatui).

---

## Soutenez le projet

<p align="center">
  <a href="https://www.buymeacoffee.com/richerrailk" target="_blank" rel="noopener noreferrer">
    <img src="https://cdn.buymeacoffee.com/buttons/v2/default-yellow.png" alt="Buy Me A Coffee">
  </a>
</p>

---

## 16. Licence

**MIT** — usage libre, modification encouragée. Copyright (c) 2026 richerrail.
Voir [`LICENSE`](./LICENSE).
