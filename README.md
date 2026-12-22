# DFW Audio Router

Routeur audio natif **Windows 11** 100 % live : capturez **Tout le PC**, des **applications individuelles** (Discord, Spotify, navigateur, jeux…), des **câbles virtuels intégrés** (USB Audio Class 2.0 sans pilote audio custom, via `usbip-win2`) ou un **loopback**, et aiguillez chaque flux vers une ou plusieurs sorties avec volume, EQ 5 bandes, crossover 20 Hz–20 kHz (12/24 dB/oct), balance, mono, limiteur doux, délai et polarité indépendants.

## Installation

- **Installeur Windows 11 (recommandé)** : téléchargez `DFW-Audio-Router-Setup-<version>.exe` depuis la page Releases (installation utilisateur sans UAC, raccourci Menu Démarrer, désinstalleur propre, option démarrage réduit en zone de notification, et option cochée par défaut pour installer le câble virtuel **`DFW Audio`** via `usbip-win2` + service Windows — décochable et installable plus tard dans l'app).
- **Portable** : téléchargez `dfw-audio.exe` et lancez-le directement.
- **Depuis les sources** :

```powershell
cargo build --release
```

Le script Inno Setup se trouve dans [`installer/dfw-audio.iss`](installer/dfw-audio.iss) et est compilé automatiquement en CI dans [`.github/workflows/release.yml`](.github/workflows/release.yml).

## Empêcher la double lecture (Isolation anti-écho)

Quand DFW Audio Router diffuse vers la sortie physique par défaut de Windows, Windows continue aussi d'envoyer le son brut des applications vers cette même sortie → écho / phasing.

**Solution intégrée** : le bandeau **Isolation anti-écho** détecte automatiquement ce cas et bascule la sortie par défaut de Windows (via `IPolicyConfig`) vers un périphérique « puits » :
1. en priorité le **câble virtuel intégré `DFW Audio`** (USB Audio 2.0, 24 bits · 48 kHz, créé depuis *Sources & Applis → Câbles virtuels intégrés* via le transport `usbip-win2`, sans pilote audio custom — service Windows optionnel pour démarrer sans UAC),
2. sinon un autre **câble virtuel** non utilisé par DFW (ex. `Patchd Desktop`, `VB-Cable`),
3. sinon une **sortie physique secondaire** inutilisée (mise en muet pendant la session).

La sortie par défaut et l'état muet d'origine sont restaurés proprement à la fermeture (`Quitter` ou arrêt Windows).

## Nouveautés principales (v0.2.0)

- **Source « Fichier » supprimée** : moteur 100 % live.
- **Routage par application individuelle** : matrice sources → sorties (`IAudioSessionManager2` + `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`). Quand une appli est routée séparément, « Tout le PC » bascule automatiquement en « Autres applications » pour éviter tout doublon.
- **Volume master & sorties perceptifs** : courbe `x^2,4` naturelle (fini l'effet linéaire brutal), toujours actif même sans sortie par défaut Windows, suivi par les touches clavier.
- **Crossover & DSP complets** : passe-bas abaissé à **20 Hz** (20 Hz–20 kHz), pente **12 / 24 dB/oct (Linkwitz-Riley LR4)**, **EQ 5 bandes** paramétriques avec presets, **balance G/D**, **mono**, **limiteur doux**, lissage sans clic et **générateur de test** intégré (bruit rose, sinus, test G/D).
- **Compensation de dérive d'horloge** dans le tampon circulaire entre cartes son indépendantes.
- **Reconnexion automatique hotplug** (`IMMNotificationClient`) et notifications système en arrière-plan (0 % CPU fenêtre réduite).
- **Installabilité Windows complète** : icône `.ico` multi-tailles + métadonnées PE (`build.rs`), instance unique, démarrage `--minimized`, arrêt Windows propre (`WM_QUERYENDSESSION`/`WM_ENDSESSION`), profils JSON (import/export), raccourci global `Ctrl+Alt+M`, diagnostic/logs et vérification des mises à jour.

## Tests

```powershell
cargo test --workspace --lib
cargo run -- --self-test
```

Les réglages et logs sont enregistrés dans `%APPDATA%\DFWAudioRouter\`.
