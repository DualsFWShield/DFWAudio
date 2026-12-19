# DFW Audio Router

Routeur audio natif **Windows 11** : l'audio est diffusé **simultanément sur plusieurs sorties**, chacune avec son propre volume, son égaliseur 3 bandes, ses filtres passe-haut / passe-bas, son décalage et sa polarité. La source peut être un fichier, une **entrée virtuelle** (câble virtuel installé ou loopback WASAPI) ou **« Tout le PC »** : jeux, navigateur, Spotify, toutes les applications.

Un **volume master** unique atténue le gain (en dB) de **toutes les sorties actives** dans le moteur audio, **sans baisser le volume Windows** ; les touches de volume du clavier, les potentiomètres et le mélangeur Windows règlent quand même ce volume master (le volume Windows est remis à sa valeur). La fenêtre se **réduit en arrière-plan** : elle quitte la barre des tâches et ne reste que dans les icônes cachées (zone de notification), le son continue, et l'application **se lance automatiquement à l'ouverture de session** si « Démarrer avec Windows » est activé.

Les **réglages sont sauvegardés automatiquement** et restaurés au lancement.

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

1. **Volume master** (en haut de la colonne de gauche) : curseur 0–100 % et bouton **Muet** qui atténuent le gain de **toutes les sorties actives** dans le moteur audio, **sans modifier le volume Windows**. Les touches de volume du clavier, les potentiomètres et le mélangeur Windows règlent aussi ce volume master : leur variation est reportée sur le curseur (même fenêtre réduite) et le volume Windows de la sortie par défaut est aussitôt remis à sa valeur de départ, pour ne pas baisser le volume système ni atténuer deux fois. Le mute système bascule le mute master de la même façon. Si la sortie par défaut change, la surveillance suit la nouvelle sortie. Chaque sortie active garde ensuite son propre volume (étape 4).
2. **Ajoutez des sorties** : dans la colonne de gauche, cliquez sur `+` devant un casque, des haut-parleurs, un câble virtuel… Chaque sortie reçoit le même flux, avec ses propres réglages.
3. **Choisissez une source** (onglet de la sortie sélectionnée) :
   - **Fichier** : glissez-déposez un fichier ou cliquez sur « Ouvrir un fichier… » (MP3, WAV, FLAC, OGG Vorbis, AAC/M4A). Lecture, pause, déplacement dans la piste et lecture en boucle. Raccourcis : `Espace` lecture/pause, `←` / `→` ±5 s.
   - **Entrée live › Tout le PC** (choix par défaut) : un clic sur « Démarrer la capture » et tout ce que jouent les applications — jeux, navigateur, Spotify, lecteur vidéo… — est capté (son rendu vers la **sortie par défaut de Windows**), puis rediffusé sur les sorties actives avec leurs réglages. DFW Audio Router est **exclu de la capture** : sa propre sortie n'est jamais recapturée, donc pas de boucle ni d'écho. Aucun réglage à faire dans les applications, aucun câble. Si la sortie par défaut change (casque branché, réglage Windows), la capture bascule toute seule. La ligne « Capture active » indique le périphérique réellement capté.
   - **Entrée live › autre source** : une entrée virtuelle détectée (Patchd Bus, Voicemod, VB-Cable…), le micro, ou le **loopback** d'une sortie précise (ce que les applications jouent sur *cette* sortie). Le son capté est rediffusé sur les sorties actives avec leurs réglages.
4. **Réglez chaque sortie** : volume 0–150 %, mute, inversion de phase, EQ 3 bandes (grave 120 Hz, médium 1 kHz, aigu 8 kHz, ±12 dB), passe-haut 20 Hz–2 kHz, passe-bas 2–20 kHz, décalage 0–200 ms. Un VU-mètre indique le niveau de crête après traitement.

### Enceintes + caisson de basses

Pour envoyer le même son vers des enceintes et un caisson, chacun avec son propre traitement :

1. Cliquez sur `+` devant **chacune des deux sorties** (enceintes et caisson) et vérifiez qu'elles sont toutes deux cochées comme sorties actives.
2. Choisissez une source : **Fichier** (ouvrez un morceau) ou **Entrée live › Tout le PC** puis « Démarrer la capture ». Les deux sorties reçoivent le même flux.
3. Sélectionnez le **caisson** dans « Sorties actives » : montez le **passe-bas** (80–120 Hz selon le caisson) pour ne lui envoyer que les graves, puis ajustez son volume, son **délai** (0–200 ms) et sa polarité pour le caler sur les enceintes.
4. Sélectionnez les **enceintes** : activez un **passe-haut** (par ex. 80 Hz) pour ne pas leur envoyer les graves déjà confiés au caisson, et affinez l'égaliseur 3 bandes et le volume.
5. Le **volume master** règle l'ensemble d'un seul geste (touches du clavier ou curseur) ; les volumes de chaque sortie restent indépendants pour équilibrer caisson et enceintes.

Le délai d'une sortie retarde son propre signal : si le caisson est physiquement plus proche de vous que les enceintes, retardez le caisson de quelques millisecondes pour que graves et aigus arrivent ensemble ; s'il est plus loin, retardez plutôt les enceintes.

### Arrière-plan, zone de notification et fermeture

- La **croix de fermeture**, `Alt+F4` ou le bouton de réduction de Windows **réduit** la fenêtre : l'application continue de tourner en arrière-plan, l'audio et la capture aussi. Dans cet état, l'interface ne se redessine plus et la consommation CPU est quasi nulle.
- La fenêtre réduite **disparaît de la barre des tâches** : elle n'apparaît plus que sous forme d'**icône dans les icônes cachées** (zone de notification, à côté de l'horloge). Un **clic gauche** sur l'icône rouvre la fenêtre au premier plan (et remet son bouton dans la barre des tâches), un **clic droit** ouvre le menu **« Ouvrir DFW Audio Router »** / **« Quitter »**. Si l'explorateur redémarre, l'icône et le retrait de la barre des tâches sont réappliqués.
- **Quitter** (menu de l'icône) est la seule façon d'arrêter réellement l'application : elle enregistre les réglages, arrête le moteur audio et retire l'icône. `Alt+F4` sur la fenêtre la réduit simplement, comme la croix.

### Réglages sauvegardés

Tous les réglages sont enregistrés automatiquement (moins d'une seconde après le dernier changement, dès que la fenêtre passe en arrière-plan et avant de quitter) dans :

```
%APPDATA%\DFWAudioRouter\settings.json
```

Sont conservés : modes de latence et de flux, lecture en boucle, gain d'entrée, sorties actives dans leur ordre avec tous leurs réglages (volume, mute, EQ, filtres, décalage, polarité), les sorties en échec en attente de « Réessayer », la dernière source choisie, l'onglet affiché, la sortie sélectionnée, ainsi que le **volume master et son mute** (`master_volume`, `master_mute`), appliqués dès le lancement. Si la capture était active à la fermeture, elle est relancée automatiquement au démarrage suivant.

Au lancement, les sorties enregistrées sont recréées avec leurs réglages ; si un périphérique est absent (débranché), il apparaît dans « À réessayer » et peut être réactivé d'un clic une fois rebranché. Pour repartir de zéro, supprimez simplement le fichier `settings.json`. Le fichier est écrit de façon atomique (fichier temporaire puis renommage) et un JSON corrompu ou modifié à la main est toléré : les valeurs manquantes reprennent leur défaut, les valeurs hors bornes sont ramenées dans les limites.

### Démarrer avec Windows

En bas de la colonne de gauche, l'interrupteur **« Démarrer avec Windows »** ajoute (ou retire) l'application dans la clé de session de l'utilisateur courant :

```
HKCU\Software\Microsoft\Windows\CurrentVersion\Run   valeur « DFWAudioRouter »
```

Aucun droit administrateur n'est requis et rien n'est installé comme service. La valeur contient le chemin de l'exécutable courant entre guillemets : si vous déplacez `dfw-audio.exe`, désactivez puis réactivez l'interrupteur pour mettre le chemin à jour. Avec les réglages restaurés (dont la capture « Tout le PC » relancée), l'application est prête dès l'ouverture de session ; la réduire la laisse tourner en arrière-plan sans consommer de CPU.

### Modes de flux et de latence (barre supérieure)

- **Partagé** (par défaut) : compatible avec tous les périphériques. En « Basse latence », le moteur utilise `IAudioClient3` pour obtenir la période minimale du moteur audio ; repli automatique sur le mode partagé classique sinon.
- **Exclusif** : le format 48 kHz stéréo f32 (ou i16) est négocié directement avec la carte, sans mélangeur Windows. Toutes les cartes n'acceptent pas l'exclusif ; en cas de refus, la sortie est signalée et ses réglages conservés pour « Réessayer ».
- **Latence** : Basse (marge 24 ms), Équilibré (48 ms) ou Stable (96 ms). Changer de mode redémarre les sorties actives sans perdre leurs réglages. Chaque sortie affiche sa période WASAPI, la taille de son tampon et la marge moteur.

## Entrée virtuelle : ce qu'il faut savoir

Windows n'autorise pas une application ordinaire à créer un pilote audio noyau. DFW Audio Router ne fabrique donc pas de nouveau câble virtuel ; il s'appuie sur ceux déjà installés sur le PC :

- les **entrées virtuelles** (Patchd Bus, Voicemod, VB-Cable…) sont détectées et listées dans « Entrée live » ;
- le **loopback WASAPI** de n'importe quelle sortie permet de récupérer le mix Windows d'un périphérique sans câble supplémentaire ;
- **« Tout le PC »** utilise la **capture par processus** de Windows (`ActivateAudioInterfaceAsync` en mode loopback de processus, `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`) : il capte l'audio de toutes les applications rendu vers la sortie de lecture par défaut, **sauf DFW Audio Router et ses processus enfants**. Sa propre sortie n'est donc jamais recapturée, même en diffusant vers la sortie par défaut. La sortie par défaut est suivie automatiquement (sondée toutes les ~0,9 s) ; si Windows refuse la capture par processus (version ancienne ou pilote), l'application se replie automatiquement sur le loopback classique de la sortie par défaut.

## Architecture

- Format interne unique **48 kHz stéréo f32**.
- `Hub` : tampon circulaire partagé de 2 s ; un curseur de lecture par sortie (les horloges des cartes ne se bloquent jamais entre elles). Le décodeur de fichier cale sa production sur la sortie la plus lente. En entrée live, une marge absorbe la gigue.
- Une thread WASAPI par sortie, en mode événementiel, priorité MMCSS « Pro Audio » et `AVRT_PRIORITY_HIGH`. Chaîne par sortie : passe-haut → EQ → passe-bas → délai → polarité → gain. En mode partagé, le moteur remplit tout l'espace libre ; en mode exclusif événementiel (`GetCurrentPadding` y renvoie toujours la taille du tampon), il pré-remplit le tampon puis réécrit une période à chaque événement.
- Fichiers : décodage Symphonia, rééchantillonnage Catmull-Rom à état vers 48 kHz.
- Entrées live : capture WASAPI (périphérique ou loopback), rééchantillonnage, gain d'entrée, poussée dans le `Hub`. En mode « Tout le PC », la capture par processus exclut le PID courant et son arbre, et la session est recréée sans interruption visible dès que la sortie par défaut change.
- Volume master : gain linéaire 0..1 (`Engine::master_gain`, un `AtomicU32` partagé) lu par chaque thread de sortie et multiplié au gain de la sortie après filtres, délai et polarité (0 = muet). Il n'agit jamais sur le volume Windows. Pour suivre les touches clavier et potentiomètres, un thread COM (MTA) surveille l'`IAudioEndpointVolume` de la sortie de lecture par défaut : il mémorise le volume/mute de référence, s'abonne aux changements par `RegisterControlChangeNotify` (sondage de repli à 40 ms si l'abonnement échoue, filet de sécurité et suivi de la sortie par défaut toutes les 1 s), reporte chaque variation externe sur le volume master puis remet l'endpoint à sa valeur de référence. Le mute externe bascule le mute master.
- Zone de notification : `Shell_NotifyIconW` sur un thread dédié (fenêtre cachée, recréation de l'icône si l'explorateur redémarre), menu Ouvrir / Quitter. La croix réduit la fenêtre (`ShowWindow(SW_MINIMIZE)`) puis la retire de la barre des tâches avec `ITaskbarList::DeleteTab` (`AddTab` avant restauration) ; en arrière-plan, l'application ne demande plus de repaint, eframe se met en attente et le CPU reste quasi nul, tandis que le moteur audio continue dans ses threads.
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
  tray.rs            icône de la zone de notification, menu Ouvrir / Quitter, réduction
  icon.rs            pixel art 32×32 (icône de fenêtre et de la zone de notification)
  audio/
    devices.rs       énumération WASAPI, détection des périphériques virtuels, sortie par défaut
    output.rs        thread de sortie, modes partagé/exclusif, traitements
    capture.rs       capture micro / entrée virtuelle / loopback / « Tout le PC » (par processus)
    system_volume.rs volume master (atténuation des sorties), touches de volume suivies via IAudioEndpointVolume
    format.rs        formats WAVEFORMATEX, conversions f32/i16
  ui/                interface egui (thème, widgets, vues)
examples/            sondes de diagnostic (list_devices, exclusive_probe)
.github/workflows/
  release.yml        CI : tests, build Windows et publication de la release
```

## Tests et autotest

```powershell
cargo test --lib                 # 31 tests unitaires (filtres, hub, rééchantillonnage, formats, réglages, gain master)
cargo run -- --self-test         # autotest audio réel (build debug : sortie console)
```

L'autotest utilise de préférence trois câbles virtuels (par ex. Patchd Cable 1–3) et vérifie : multi-sorties avec gains indépendants, passe-haut appliqué à une seule sortie, informations de latence, boucle loopback → hub → sortie, **capture « Tout le PC » → hub → sortie** (le processus de l'autotest joue une sinusoïde sur la sortie par défaut, un processus auxiliaire capture « Tout le PC » et rediffuse — nécessaire puisque la capture exclut le processus de capture et ses descendants), décodage d'un WAV 44,1 kHz mono, et tente le mode exclusif (informatif). Il écrit son rapport dans `selftest-report.txt` et retourne 0 si les tests bloquants passent.

> En build **release**, l'exécutable est compilé en sous-système Windows (pas de console) : `dfw-audio.exe --self-test` travaille sans rien afficher mais écrit toujours `selftest-report.txt` et renvoie le code de sortie. Utilisez le build debug pour voir le détail à l'écran.

Dernier résultat sur le PC de développement (sorties Patchd Cable 1–3, sortie par défaut Patchd Desktop) : volumes indépendants, passe-haut, loopback, « Tout le PC » (crête 0,400 captée et rediffusée, le processus de capture étant exclu), décodage 44,1 kHz et mode exclusif (période 2 ms, crête 0.315) validés. Côté réglages : restauration vérifiée au lancement (sorties, gains, EQ, HPF, latence, capture relancée), sauvegarde automatique après arrêt de la capture, et interrupteur « Démarrer avec Windows » testé dans les deux sens (valeur `Run` ajoutée puis retirée).

Volume master et arrière-plan vérifiés en réel : un pas de volume Windows (`VolumeStepDown`/`VolumeStepUp` sur l'endpoint, ce que font les touches clavier) est reporté sur le volume master (−2 % par pas) et le volume Windows est aussitôt restauré à sa valeur de départ (0,94) ; un mute externe bascule le mute master puis remet le mute Windows ; le volume master est enregistré dans `settings.json` et restauré au redémarrage ; un pas de volume effectué fenêtre réduite continue de régler le master et « Quitter » depuis l'icône l'enregistre. Côté fenêtre : croix et bouton de réduction natif → fenêtre réduite, **bouton absent de la barre des tâches** (vérifié via UI Automation), icône dans la zone de notification, **0,000 à 0,016 s de CPU sur 3 s** (thread principal au repos, moteur audio actif), clic sur l'icône → fenêtre restaurée et bouton de retour dans la barre des tâches, « Quitter » (fenêtre réduite) → arrêt propre, icône retirée. L'icône et le retrait de la barre des tâches sont réappliqués si l'explorateur redémarre (message `TaskbarCreated`).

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
- « Tout le PC » capte le son rendu vers la **sortie par défaut** de Windows, en excluant DFW Audio Router lui-même : un son forcé en mode exclusif par une autre application, ou envoyé vers une autre sortie, n'en fait pas partie (choisissez alors le loopback de cette sortie précise). Sans périphérique de lecture par défaut, la capture affiche une erreur explicite.
- Le volume master n'atténue que les sorties de DFW Audio Router : le volume Windows de la sortie par défaut reste à sa valeur (les touches système sont suivies puis le volume Windows est remis en place). Les volumes propres à chaque sortie (0–150 %) restent disponibles pour équilibrer les enceintes, le caisson, etc.
- Une variation du volume Windows faite pendant que l'application est fermée n'est pas rattrapée au lancement : le volume master reprend la valeur enregistrée, et la valeur Windows courante devient la nouvelle référence suivie.
- Une seule source à la fois : un fichier **ou** une entrée live, pas les deux simultanément. La lecture d'un fichier n'est pas reprise au redémarrage (seuls les réglages et la capture le sont) ; un fichier s'ouvre à nouveau via « Ouvrir un fichier… » ou le glisser-déposer.
- Les réglages sont liés aux identifiants des périphériques : un périphérique débranché au lancement reste dans « À réessayer » jusqu'à un clic sur « Réessayer » après rebranchement.
- « Démarrer avec Windows » ouvre la fenêtre à l'ouverture de session (pas de démarrage en arrière-plan) ; les réglages sont restaurés et la capture relancée si elle était active. La réduire ensuite la met en arrière-plan sans consommer de CPU.
- La fenêtre réduite en arrière-plan ne rafraîchit plus l'interface : un éventuel message d'erreur du moteur (sortie perdue, capture interrompue) n'est affiché qu'à la réouverture de la fenêtre ; le moteur audio, lui, continue de tourner.
- Les fréquences de l'égaliseur sont fixes (120 Hz / 1 kHz / 8 kHz) ; le décalage est limité à 200 ms.
- Le mode exclusif dépend du pilote de la carte ; en cas de refus, le mode partagé reste disponible.
- L'« entrée virtuelle » repose sur les câbles virtuels déjà installés ou sur le loopback ; l'application n'installe aucun pilote.
