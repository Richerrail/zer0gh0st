<#
.SYNOPSIS
  Installe Zer0│GH0ST et les prérequis Zero-chan sous Windows.

.DESCRIPTION
  Par défaut : Rust, Git, Visual Studio Build Tools (C++), FFmpeg, SoX_ng,
  Python 3.12 + faster-whisper, puis compilation release de Zer0.

  -VoiceOnly : installe uniquement la chaîne vocale Zero-chan.
  -Minimal   : installe seulement la chaîne de compilation (sans voix/média).
  -SkipBuild : n'effectue pas la compilation Cargo.
  -NoPull    : n'effectue pas le `git pull` avant la compilation.

.EXAMPLE
  .\scripts\install.cmd

.EXAMPLE
  .\scripts\install.cmd -VoiceOnly

.EXAMPLE
  .\scripts\install-windows.ps1 -SkipBuild
#>
[CmdletBinding()]
param(
  [switch]$VoiceOnly,
  [switch]$Minimal,
  [switch]$SkipBuild,
  [switch]$NoPull
)

# Dossier utilisateur réel. $HOME n'est pas garanti sous Windows PowerShell 5.1.
$UserHome = $env:USERPROFILE
if (-not $UserHome) { $UserHome = [Environment]::GetFolderPath("UserProfile") }

function Info($message) { Write-Host "-> $message" -ForegroundColor Cyan }
function Ok($message)   { Write-Host "OK $message" -ForegroundColor Green }
function Warn($message) { Write-Host "!  $message" -ForegroundColor Yellow }
function Die($message)  { Write-Host "X  $message" -ForegroundColor Red; exit 1 }

if (-not $UserHome) { Die "Dossier utilisateur introuvable (USERPROFILE vide)." }

# Racine du dépôt = parent du dossier scripts. $PSScriptRoot seul donne scripts.
$ProjectRoot = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml"))) {
  $gitRoot = ""
  try { $gitRoot = (& git.exe -C $PSScriptRoot rev-parse --show-toplevel 2>$null) } catch { }
  if ($gitRoot -and (Test-Path (Join-Path $gitRoot.Trim() "Cargo.toml"))) {
    $ProjectRoot = $gitRoot.Trim()
  }
}

# Conserve le Path de la session et ajoute les entrées Machine/User absentes.
# Ne remplace jamais $env:Path : cela casse les commandes déjà résolues.
function Refresh-Path {
  $machine = [Environment]::GetEnvironmentVariable("Path", "Machine")
  $user = [Environment]::GetEnvironmentVariable("Path", "User")
  $current = @($env:Path -split ";" | Where-Object { $_ })
  $extra = @((($machine, $user) -join ";") -split ";" | Where-Object { $_ })
  $seen = @{}
  $merged = @()
  foreach ($entry in ($current + $extra)) {
    $key = $entry.TrimEnd("\").ToLower()
    if ($seen.ContainsKey($key)) { continue }
    $seen[$key] = $true
    $merged += $entry
  }
  $env:Path = ($merged -join ";")
  $cargoBin = Join-Path $UserHome ".cargo\bin"
  if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) {
    $env:Path = "$cargoBin;$env:Path"
  }
}

function Has-Command([string]$name) {
  return [bool](Get-Command $name -ErrorAction SilentlyContinue)
}

# Windows PowerShell transforme la sortie stderr d'un programme natif en
# erreur PowerShell. On la laisse passer sans interrompre le script, puis on
# contrôle explicitement le code de sortie.
# Le pipe vers Out-Host réinitialise $LASTEXITCODE : on le capture avant.
function Invoke-NativeCommand(
  [string]$FilePath,
  [string[]]$ArgumentList
) {
  $previous = $ErrorActionPreference
  $ErrorActionPreference = "Continue"
  try {
    & $FilePath @ArgumentList | Out-Host
    $code = $LASTEXITCODE
    if ($null -eq $code) { $code = 0 }
    return $code
  } finally {
    $ErrorActionPreference = $previous
  }
}

function Install-WingetPackage(
  [string]$Id,
  [string]$Override = ""
) {
  if (-not (Has-Command "winget.exe")) {
    Die "WinGet est introuvable. Installe « App Installer » depuis le Microsoft Store."
  }
  Info "Installation WinGet : $Id"
  $wingetArgs = @(
    "install", "--id", $Id, "--exact",
    "--accept-package-agreements", "--accept-source-agreements",
    "--silent", "--disable-interactivity"
  )
  if ($Override) { $wingetArgs += @("--override", $Override) }
  $code = Invoke-NativeCommand "winget.exe" $wingetArgs
  # 0 = succès, -1978335189 (0x8A15002B) = déjà installé.
  if ($code -eq 0) { Refresh-Path; return }
  if ($code -eq -1978335189) {
    Ok "$Id est déjà installé"
    Refresh-Path
    return
  }
  Die "Échec de l'installation WinGet : $Id (code $code)"
}

function Test-VcTools {
  $pf86 = ${env:ProgramFiles(x86)}
  if (-not $pf86) { $pf86 = $env:ProgramFiles }
  if (-not $pf86) { return $false }
  $vswhere = Join-Path $pf86 "Microsoft Visual Studio\Installer\vswhere.exe"
  if (-not (Test-Path $vswhere)) { return $false }
  $installation = & $vswhere -latest -products * `
    -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
    -property installationPath 2>$null
  return [bool]$installation
}

function Find-Python312 {
  $commands = @("python3.12.exe", "python.exe")
  foreach ($name in $commands) {
    $command = Get-Command $name -ErrorAction SilentlyContinue
    if (-not $command) { continue }
    try {
      $version = & $command.Source -c "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')" 2>$null
      if ($LASTEXITCODE -eq 0 -and $version -and ($version.Trim() -eq "3.12")) {
        return $command.Source
      }
    } catch { }
  }

  $launcher = Get-Command "py.exe" -ErrorAction SilentlyContinue
  if ($launcher) {
    try {
      $candidate = & $launcher.Source -3.12 -c "import sys; print(sys.executable)" 2>$null
      if ($LASTEXITCODE -eq 0 -and $candidate) { return $candidate.Trim() }
    } catch { }
  }

  $candidates = @(
    (Join-Path $env:LOCALAPPDATA "Programs\Python\Python312\python.exe"),
    (Join-Path $env:ProgramFiles "Python312\python.exe")
  )
  foreach ($candidate in $candidates) {
    if (Test-Path $candidate) { return $candidate }
  }
  return $null
}

function Install-CoreTools {
  if (-not (Has-Command "git.exe")) {
    Install-WingetPackage "Git.Git"
  } else { Ok "Git déjà installé" }

  Refresh-Path
  if (-not (Has-Command "cargo.exe")) {
    Install-WingetPackage "Rustlang.Rustup"
    Refresh-Path
    if (Has-Command "rustup.exe") {
      Info "Installation de la toolchain Rust stable…"
      $code = Invoke-NativeCommand "rustup.exe" @("toolchain", "install", "stable")
      if ($code -ne 0) { Die "Échec de l'installation de la toolchain Rust stable." }
      $code = Invoke-NativeCommand "rustup.exe" @("default", "stable")
      if ($code -ne 0) { Die "Échec de la sélection de la toolchain Rust stable." }
      Refresh-Path
    }
  } else { Ok "Rust/Cargo déjà installé" }

  if (-not (Test-VcTools)) {
    $override = "--wait --passive --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
    Install-WingetPackage "Microsoft.VisualStudio.2022.BuildTools" $override
    Refresh-Path
    if (-not (Test-VcTools)) {
      Die "Visual Studio Build Tools n'expose toujours pas les outils C++. Relance le script après installation."
    }
  } else { Ok "Visual Studio Build Tools (C++) déjà installé" }
}

# Chemin canonique de l'installeur UB-Mannheim. Un stub tesseract.exe dans
# system32 ne doit pas faire croire que l'OCR est installé.
function Find-Tesseract {
  $candidates = @(
    (Join-Path $env:ProgramFiles "Tesseract-OCR\tesseract.exe"),
    (Join-Path $UserHome "AppData\Local\Programs\Tesseract-OCR\tesseract.exe")
  )
  foreach ($candidate in $candidates) {
    if (Test-Path $candidate) { return $candidate }
  }
  return $null
}

function Install-OcrTools {
  Refresh-Path

  $tesseract = Find-Tesseract
  if (-not $tesseract) {
    Install-WingetPackage "UB-Mannheim.TesseractOCR"
    Refresh-Path
    $tesseract = Find-Tesseract
  } else { Ok "Tesseract OCR déjà installé : $tesseract" }

  if (-not $tesseract) {
    Warn "Tesseract reste introuvable : l'outil read_image (OCR) sera indisponible."
    Warn "Installe-le à la main : winget install --id UB-Mannheim.TesseractOCR -e"
    return
  }

  $tessdata = Join-Path (Split-Path -Parent $tesseract) "tessdata"
  $fra = Join-Path $tessdata "fra.traineddata"
  if (-not (Test-Path $fra)) {
    Info "Téléchargement de fra.traineddata…"
    $url = "https://github.com/tesseract-ocr/tessdata_fast/raw/main/fra.traineddata"
    $expected = "ced037562e8c80c13122dece28dd477d399af80911a28791a66a63ac1e3445ca"
    try {
      New-Item -ItemType Directory -Force -Path $tessdata | Out-Null
      Invoke-WebRequest -Uri $url -OutFile $fra -UseBasicParsing
      $hash = (Get-FileHash -Path $fra -Algorithm SHA256).Hash.ToLower()
      if ($hash -ne $expected) {
        Remove-Item -Path $fra -Force -ErrorAction SilentlyContinue
        Warn "fra.traineddata corrompu (SHA-256 inattendu) : fichier supprimé."
        Warn "Attendu : $expected"
        Warn "Obtenu  : $hash"
      }
    } catch {
      Warn "Téléchargement de fra.traineddata impossible : $($_.Exception.Message)"
      Warn "Copie-le à la main dans $tessdata"
    }
  }
  if (Test-Path $fra) { Ok "Tesseract : langue fra disponible" }
  else { Warn "Langue française absente de Tesseract." }
}

function Install-VoiceTools {
  Refresh-Path

  if (-not (Has-Command "ffmpeg.exe")) {
    Install-WingetPackage "Gyan.FFmpeg"
  } else { Ok "FFmpeg déjà installé" }

  if (-not (Has-Command "sox_ng.exe")) {
    # L'identifiant WinGet de SoX_ng n'est pas stable : l'échec ne doit pas
    # interrompre l'installation. SoX reste optionnel pour Zero-chan.
    try { Install-WingetPackage "sox_ng.sox_ng" }
    catch { Warn "SoX_ng non installé (identifiant WinGet incertain)." }
    if (-not (Has-Command "sox_ng.exe")) {
      Warn "SoX_ng absent : installe-le à la main si le rééchantillonnage audio échoue."
    }
  } else { Ok "SoX_ng déjà installé" }

  $python = Find-Python312
  if (-not $python) {
    Install-WingetPackage "Python.Python.3.12"
    Refresh-Path
    $python = Find-Python312
  }
  if (-not $python) { Die "Python 3.12 introuvable après l'installation WinGet." }
  Ok "Python 3.12 : $python"

  $venv = Join-Path $UserHome ".venvs\zer0-whisper"
  $venvPython = Join-Path $venv "Scripts\python.exe"
  if (-not (Test-Path $venvPython)) {
    Info "Création du venv STT : $venv"
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $venv) | Out-Null
    $code = Invoke-NativeCommand $python @("-m", "venv", $venv)
    if ($code -ne 0) { Die "Création du venv Python impossible." }
  } else { Ok "venv STT déjà présent : $venv" }

  # Certains Python (uv, distributions embarquées) créent un venv sans pip.
  $pipReady = $false
  try {
    & $venvPython -m pip --version *> $null
    $pipReady = ($LASTEXITCODE -eq 0)
  } catch { $pipReady = $false }
  if (-not $pipReady) {
    Info "Initialisation de pip dans le venv…"
    $code = Invoke-NativeCommand $venvPython @("-m", "ensurepip", "--upgrade")
    if ($code -ne 0) { Die "Impossible d'initialiser pip dans le venv Python." }
  }

  Info "Installation de faster-whisper + PyAV compatible…"
  $code = Invoke-NativeCommand $venvPython @("-m", "pip", "install", "--upgrade", "pip")
  if ($code -ne 0) { Die "Mise à jour de pip impossible." }
  # av 19 a retiré `metadata_errors`, encore utilisé par faster-whisper 1.2.1.
  $code = Invoke-NativeCommand $venvPython @("-m", "pip", "install", "--upgrade", "faster-whisper", "av<16")
  if ($code -ne 0) { Die "Installation de faster-whisper impossible." }

  $code = Invoke-NativeCommand $venvPython @("-c", "import faster_whisper, av; print(f'   faster-whisper {faster_whisper.__version__} - PyAV {av.__version__}')")
  if ($code -ne 0) { Die "Le venv STT est installé mais ses imports échouent." }

  # User suffit : le venv vit dans le profil. Machine exigerait l'élévation.
  [Environment]::SetEnvironmentVariable("ZER0_PYTHON", $venvPython, "User")
  $env:ZER0_PYTHON = $venvPython
  Ok "ZER0_PYTHON configuré : $venvPython"
  Ok "Zer0 détecte aussi ce venv automatiquement"
}

Write-Host ""
Write-Host "=== Installation de Zer0│GH0ST / Zero-chan (Windows) ===" -ForegroundColor Magenta
Write-Host ""

if ($VoiceOnly) {
  Install-VoiceTools
  Install-OcrTools
  Write-Host ""
  Ok "Prérequis Zero-chan installés."
  exit 0
}

Install-CoreTools

if (-not $Minimal) {
  Install-VoiceTools
  Install-OcrTools
} else {
  Warn "Mode minimal : voix, média et OCR ne sont pas installés."
}

if (-not $SkipBuild) {
  Refresh-Path
  if (-not (Has-Command "cargo.exe")) { Die "Cargo est introuvable après l'installation de Rust." }
  $manifest = Join-Path $ProjectRoot "Cargo.toml"
  if (-not (Test-Path $manifest)) {
    Die "Cargo.toml introuvable dans $ProjectRoot. Lance le script depuis le dépôt Zer0."
  }
  Push-Location $ProjectRoot
  try {
    # Récupère la dernière version du dépôt avant de compiler.
    # Sans ce pull, le binaire compilé reste celui du clone d'origine.
    if (-not $NoPull) {
      $gitExe = $null
      foreach ($candidate in @("git.exe", "git")) {
        if (Has-Command $candidate) { $gitExe = $candidate; break }
      }
      if ($gitExe) {
        $isRepo = $false
        try {
          $ErrorActionPreference = "Continue"
          & $gitExe -C $ProjectRoot rev-parse --is-inside-work-tree *> $null
          $isRepo = ($LASTEXITCODE -eq 0)
        } catch { $isRepo = $false }
        if ($isRepo) {
          Info "Récupération de la dernière version (git pull)…"
          $code = Invoke-NativeCommand $gitExe @("-C", $ProjectRoot, "pull", "--ff-only", "origin", "main")
          if ($code -ne 0) {
            Warn "git pull a échoué (code $code). Compilation de la version locale."
          }
        } else {
          Warn "Dossier sans dépôt git : pull ignoré."
        }
      } else {
        Warn "git introuvable : pull ignoré."
      }
    } else {
      Info "Pull ignoré (-NoPull)."
    }
    Info "Compilation de Zer0 + passerelle zer0-gw (release)…"
    $code = Invoke-NativeCommand "cargo.exe" @("build", "--release", "--features", "gateway")
    if ($code -ne 0) { Die "La compilation Cargo a échoué." }
  } finally {
    Pop-Location
  }
}

# Prépare la configuration de la passerelle : dossier, gw.toml, jeton admin.
# Le jeton n'est jamais affiché ni journalisé.
function Initialize-GatewayConfig {
  $configDir = Join-Path $env:ProgramData "zer0-gw"
  $configFile = Join-Path $configDir "gw.toml"
  try {
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null
  } catch {
    Warn "Dossier $configDir non créé : $($_.Exception.Message)"
    Warn "Crée-le à la main (droits administrateur) puis relance."
    return
  }

  if (-not (Test-Path $configFile)) {
    $template = @"
# Configuration zer0-gw. Généré par install-windows.ps1.
listen = "127.0.0.1:8787"
log_level = "info"
"@
    try {
      Set-Content -Path $configFile -Value $template -Encoding UTF8
      Ok "Configuration créée : $configFile"
    } catch {
      Warn "Écriture de $configFile impossible : $($_.Exception.Message)"
    }
  } else { Ok "Configuration déjà présente : $configFile" }

  $token = [Environment]::GetEnvironmentVariable("ZER0_GW_ADMIN_TOKEN", "User")
  if (-not $token) {
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    $rng.GetBytes($bytes)
    $token = -join ($bytes | ForEach-Object { $_.ToString("x2") })
    [Environment]::SetEnvironmentVariable("ZER0_GW_ADMIN_TOKEN", $token, "User")
    $env:ZER0_GW_ADMIN_TOKEN = $token
    Ok "Jeton admin généré (variable User ZER0_GW_ADMIN_TOKEN, valeur non affichée)"
  } else { Ok "Jeton admin déjà configuré" }
}

# Démarre la passerelle quelques secondes et vérifie /health.
function Test-GatewayStart([string]$ExePath, [string]$ConfigFile) {
  Info "Test de démarrage de zer0-gw…"
  $proc = $null
  try {
    $proc = Start-Process -FilePath $ExePath -ArgumentList $ConfigFile -PassThru -WindowStyle Hidden
    $deadline = (Get-Date).AddSeconds(10)
    $healthy = $false
    while ((Get-Date) -lt $deadline) {
      Start-Sleep -Milliseconds 500
      try {
        $response = Invoke-WebRequest -Uri "http://127.0.0.1:8787/health" -UseBasicParsing -TimeoutSec 2
        if ($response.StatusCode -eq 200) { $healthy = $true; break }
      } catch { }
    }
    if ($healthy) { Ok "Passerelle : /health répond 200" }
    else { Warn "Passerelle : /health ne répond pas. Vérifie $ConfigFile et le port 8787." }
  } catch {
    Warn "Démarrage de zer0-gw impossible : $($_.Exception.Message)"
  } finally {
    if ($proc -and -not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
  }
}

Write-Host ""
Ok "Installation terminée."
Info "Binaire : $(Join-Path $ProjectRoot 'target\release\zer0.exe')"
$gw = Join-Path $ProjectRoot "target\release\zer0-gw.exe"
if (Test-Path $gw) {
  Info "Passerelle : $gw (optionnelle, port 8787)"
  Initialize-GatewayConfig
  Test-GatewayStart $gw (Join-Path $env:ProgramData "zer0-gw\gw.toml")
} elseif (-not $SkipBuild) {
  Warn "zer0-gw.exe absent : la passerelle n'a pas été compilée."
}
if (-not $Minimal) {
  Info "Dans la TUI : F8 active Zero-chan, F10 active le micro."
}
