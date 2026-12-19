# DFW Audio Router

Routeur audio natif **Windows 11** : l'audio est diffusé **simultanément sur plusieurs sorties**, chacune avec son propre volume, son égaliseur 3 bandes, ses filtres passe-haut / passe-bas, son décalage et sa polarité. La source peut être un fichier, une **entrée virtuelle** (câble virtuel installé ou loopback WASAPI) ou **« Tout le PC »** : jeux, navigateur, Spotify, toutes les applications.

Les **réglages sont sauvegardés automatiquement** et restaurés au lancement, et l'option **« Démarrer avec Windows »** ouvre l'application à l'ouverture de session.

Application Rust autonome, sans navigateur ni dépendance externe. Le moteur parle directement à WASAPI (pas de cpal), l'interface est en egui/eframe. L'exécutable release pèse environ **5,5 Mo**.

![Vue d'accueil](artifacts/ui-accueil.png)

![Vue de détail d'une sortie](artifacts/ui-detail.png)

## Lancer

Prérequis : Windows 11 et une toolchain Rust stable (MSVC). Aucune installation ni droits administrateur ne sont nécessaires : l'exécutable est autonome.

- **Depuis une release** : téléchargez `dfw-audio.exe` sur la page Releases du dépôt et lancez-le.
- **Depuis les sources** :

```powershell
cargo run --release
```

L'exécutable est produit dans `target\release\dfw-audio.exe` et peut être lancé directement.

## Utilisation

1. **Ajoutez des sorties** : dans la colonne de gauche, cliquez sur `+` devant un casque, des haut-parleurs, un câble virtuel… Chaque sortie reçoit le même flux, avec ses propres réglages.
2. **Choisissez une source** (onglet de la sortie sélectionnée) :
   - **Fichier** : glissez-déposez un fichier ou cliquez sur « Ouvrir un fichier… » (MP3, WAV, FLAC, OGG Vorbis, AAC/M4A). Lecture, pause, déplacement dans la piste et lecture en boucle. Raccourcis : `Espace` lecture/pause, `←` / `→` ±5 s.
   - **Entrée live › Tout le PC** (choix par défaut) : un clic sur « Démarrer la capture » et tout ce que joue l'ordinateur — jeux, navigateur, Spotify, lecteur vidéo, toutes les applications — est capté sur la **sortie par défaut de Windows**, puis rediffusé sur les sorties actives avec leurs réglages. Aucun réglage à faire dans les applications, aucun câble. Si la sortie par défaut change (casque branché, réglage Windows), la capture bascule toute seule. La ligne « Capture active » indique le périphérique réellement capté.
   - **Entrée live › autre source** : une entrée virtuelle détectée (Patchd Bus, Voicemod, VB-Cable…), le micro, ou le **loopback** d'une sortie précise (ce que les applications jouent sur *cette* sortie). Le son capté est rediffusé sur les sorties actives avec leurs réglages.
3. **Réglez chaque sortie** : volume 0–150 %, mute, inversion de phase, EQ 3 bandes (grave 120 Hz, médium 1 kHz, aigu 8 kHz, ±12 dB), passe-haut 20 Hz–2 kHz, passe-bas 2–20 kHz, décalage 0–200 ms. Un VU-mètre indique le niveau de crête après traitement.

### Réglages sauvegardés

Tous les réglages sont enregistrés automatiquement (moins d'une seconde après le dernier changement, et à la fermeture) dans :

```
%APPDATA%\DFWAudioRouter\settings.json
```

Sont conservés : modes de latence et de flux, lecture en boucle, gain d'entrée, sorties actives dans leur ordre avec tous leurs réglages (volume, mute, EQ, filtres, décalage, polarité), les sorties en échec en attente de « Réessayer », la dernière source choisie, l'onglet affiché et la sortie sélectionnée. Si la capture était active à la fermeture, elle est relancée automatiquement au démarrage suivant.

Au lancement, les sorties enregistrées sont recréées avec leurs réglages ; si un périphérique est absent (débranché), il apparaît dans « À réessayer » et peut être réactivé d'un clic une fois rebranché. Pour repartir de zéro, supprimez simplement le fichier `settings.json`. Le fichier est écrit de façon atomique (fichier temporaire puis renommage) et un JSON corrompu ou modifié à la main est toléré : les valeurs manquantes reprennent leur défaut, les valeurs hors bornes sont ramenées dans les limites.

### Démarrer avec Windows

En bas de la colonne de gauche, l'interrupteur **« Démarrer avec Windows »** ajoute (ou retire) l'application dans la clé de session de l'utilisateur courant :

```
HKCU\Software\Microsoft\Windows\CurrentVersion\Run   valeur « DFWAudioRouter »
```

Aucun droit administrateur n'est requis et rien n'est installé comme service. La valeur contient le chemin de l'exécutable courant entre guillemets : si vous déplacez `dfw-audio.exe`, désactivez puis réactivez l'interrupteur pour mettre le chemin à jour. Avec les réglages restaurés (dont la capture « Tout le PC » relancée), l'application est prête dès l'ouverture de session.

### Modes de flux et de latence (barre supérieure)

- **Partagé** (par défaut) : compatible avec tous les périphériques. En « Basse latence », le moteur utilise `IAudioClient3` pour obtenir la période minimale du moteur audio ; repli automatique sur le mode partagé classique sinon.
- **Exclusif** : le format 48 kHz stéréo f32 (ou i16) est négocié directement avec la carte, sans mélangeur Windows. Toutes les cartes n'acceptent pas l'exclusif ; en cas de refus, la sortie est signalée et ses réglages conservés pour « Réessayer ».
- **Latence** : Basse (marge 24 ms), Équilibré (48 ms) ou Stable (96 ms). Changer de mode redémarre les sorties actives sans perdre leurs réglages. Chaque sortie affiche sa période WASAPI, la taille de son tampon et la marge moteur.

## Entrée virtuelle : ce qu'il faut savoir

Windows n'autorise pas une application ordinaire à créer un pilote audio noyau. DFW Audio Router ne fabrique donc pas de nouveau câble virtuel ; il s'appuie sur ceux déjà installés sur le PC :

- les **entrées virtuelles** (Patchd Bus, Voicemod, VB-Cable…) sont détectées et listées dans « Entrée live » ;
- le **loopback WASAPI** de n'importe quelle sortie permet de récupérer le mix Windows d'un périphérique sans câble supplémentaire ;
- **« Tout le PC »** est un loopback de la sortie de lecture par défaut de Windows, avec suivi automatique de ce défaut (sondé toutes les ~0,9 s) : il capte le mix de toutes les applications sans rien configurer.

## Architecture

- Format interne unique **48 kHz stéréo f32**.
- `Hub` : tampon circulaire partagé de 2 s ; un curseur de lecture par sortie (les horloges des cartes ne se bloquent jamais entre elles). Le décodeur de fichier cale sa production sur la sortie la plus lente. En entrée live, une marge absorbe la gigue.
- Une thread WASAPI par sortie, en mode événementiel, priorité MMCSS « Pro Audio » et `AVRT_PRIORITY_HIGH`. Chaîne par sortie : passe-haut → EQ → passe-bas → délai → polarité → gain. En mode partagé, le moteur remplit tout l'espace libre ; en mode exclusif événementiel (`GetCurrentPadding` y renvoie toujours la taille du tampon), il pré-remplit le tampon puis réécrit une période à chaque événement.
- Fichiers : décodage Symphonia, rééchantillonnage Catmull-Rom à état vers 48 kHz.
- Entrées live : capture WASAPI (périphérique ou loopback), rééchantillonnage, gain d'entrée, poussée dans le `Hub`. En mode « Tout le PC », la session est recréée sans interruption visible dès que la sortie par défaut change.
- Réglages : `serde` / `serde_json` dans `%APPDATA%\DFWAudioRouter\settings.json`. L'interface compare un instantané de l'état courant à chaque image (ce qui couvre aussi les curseurs, sans plomberie par contrôle) et écrit après 0,7 s de calme, plus une dernière écriture à la fermeture.
- Démarrage avec Windows : API Registre (`RegOpenKeyExW`, `RegSetValueExW`, `RegDeleteValueW`) sur `HKCU\...\Run`, sans admin.

```
src/
  main.rs            point d'entrée (--self-test ou interface)
  engine.rs          orchestration : sorties, fichier, capture, modes, événements
  hub.rs             tampon circulaire + curseurs de lecture
  decoder.rs         lecture de fichiers (Symphonia), boucle, seek, pause
  resample.rs        rééchantillonneur stéréo Catmull-Rom
  filter.rs          biquads : HPF, EQ 3 bandes, LPF, courbe de réponse
  settings.rs        sauvegarde / restauration JSON des réglages
  autostart.rs       démarrage avec Windows (registre HKCU)
  selftest.rs        autotest audio réel
  audio/
    devices.rs       énumération WASAPI, détection des périphériques virtuels, sortie par défaut
    output.rs        thread de sortie, modes partagé/exclusif, traitements
    capture.rs       capture micro / entrée virtuelle / loopback / « Tout le PC »
    format.rs        formats WAVEFORMATEX, conversions f32/i16
  ui/                interface egui (thème, widgets, vues)
examples/            sondes de diagnostic (list_devices, exclusive_probe)
.github/workflows/
  release.yml        CI : tests, build Windows et publication de la release
```

## Tests et autotest

```powershell
cargo test --lib                 # 29 tests unitaires (filtres, hub, rééchantillonnage, formats, réglages)
cargo run -- --self-test         # autotest audio réel (build debug : sortie console)
```

L'autotest utilise de préférence trois câbles virtuels (par ex. Patchd Cable 1–3) et vérifie : multi-sorties avec gains indépendants, passe-haut appliqué à une seule sortie, informations de latence, boucle loopback → hub → sortie, **capture « Tout le PC » → hub → sortie** (un moteur joue sur la sortie par défaut, un second capture), décodage d'un WAV 44,1 kHz mono, et tente le mode exclusif (informatif). Il écrit son rapport dans `selftest-report.txt` et retourne 0 si les tests bloquants passent.

> En build **release**, l'exécutable est compilé en sous-système Windows (pas de console) : `dfw-audio.exe --self-test` travaille sans rien afficher mais écrit toujours `selftest-report.txt` et renvoie le code de sortie. Utilisez le build debug pour voir le détail à l'écran.

Dernier résultat sur le PC de développement (sorties Patchd Cable 1–3, sortie par défaut Patchd Desktop) : volumes indépendants, passe-haut, loopback, « Tout le PC » (crête 0,37 captée sur la sortie par défaut), décodage 44,1 kHz et mode exclusif (période 2 ms, crête 0.315) validés. Côté réglages : restauration vérifiée au lancement (sorties, gains, EQ, HPF, latence, capture relancée), sauvegarde automatique après arrêt de la capture, et interrupteur « Démarrer avec Windows » testé dans les deux sens (valeur `Run` ajoutée puis retirée).

## Intégration continue et releases

Le workflow [`.github/workflows/release.yml`](.github/workflows/release.yml) se déclenche **à chaque push** sur `main` (ou `master`), sur les tags `v*`, et manuellement depuis l'onglet Actions. Sur un runner `windows-latest`, il installe Rust stable, lance `cargo test --lib`, construit la release, vérifie la présence de l'exécutable, puis publie une **release GitHub** (avec les notes générées automatiquement) à laquelle est joint `dfw-audio.exe` :

| Déclencheur | Tag de la release | Nom |
| --- | --- | --- |
| Push sur `main` / `master` | `v0.1.0-build.<n° de run>` | `DFW Audio Router v0.1.0 (build <n°>)` |
| Push d'un tag `v1.2.0` | `v1.2.0` | `DFW Audio Router v1.2.0` |
| Lancement manuel (Actions › Build et release › Run workflow) | comme un push sur la branche | idem |

Les permissions `contents: write` sont déclarées dans le workflow ; aucune clé ni secret n'est à créer, le `GITHUB_TOKEN` fourni par GitHub Actions suffit. Pour activer la publication sur un dépôt neuf :

```powershell
git add -A
git commit -m "DFW Audio Router : première version"
git remote add origin https://github.com/<compte>/<depot>.git
git push -u origin main
```

Chaque `git push` publie ensuite une nouvelle release. Pour versionner proprement, incrémentez `version` dans `Cargo.toml` (ou poussez un tag `v…`). L'autotest `--self-test` n'est pas lancé en CI : il exige des câbles virtuels installés sur la machine.

## Limites connues

- Windows 11 uniquement (WASAPI).
- « Tout le PC » capte la **sortie par défaut** de Windows : un son forcé en mode exclusif par une autre application, ou envoyé vers une autre sortie, n'en fait pas partie (choisissez alors le loopback de cette sortie précise). Sans périphérique de lecture par défaut, la capture affiche une erreur explicite.
- Une seule source à la fois : un fichier **ou** une entrée live, pas les deux simultanément. La lecture d'un fichier n'est pas reprise au redémarrage (seuls les réglages et la capture le sont) ; un fichier s'ouvre à nouveau via « Ouvrir un fichier… » ou le glisser-déposer.
- Les réglages sont liés aux identifiants des périphériques : un périphérique débranché au lancement reste dans « À réessayer » jusqu'à un clic sur « Réessayer » après rebranchement.
- « Démarrer avec Windows » ouvre la fenêtre à l'ouverture de session (pas de démarrage en arrière-plan) ; les réglages sont restaurés et la capture relancée si elle était active.
- Les fréquences de l'égaliseur sont fixes (120 Hz / 1 kHz / 8 kHz) ; le décalage est limité à 200 ms.
- Le mode exclusif dépend du pilote de la carte ; en cas de refus, le mode partagé reste disponible.
- L'« entrée virtuelle » repose sur les câbles virtuels déjà installés ou sur le loopback ; l'application n'installe aucun pilote.
