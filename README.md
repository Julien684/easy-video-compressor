# Easy Video Compressor

Ré-encodeur vidéo simple — clone de [tinyvid](https://github.com/pedromxavier/tinyvid) en Rust / Qt6.

![Onglet Compresser](assets/screenshot-compresser.png)
![Onglet Couper](assets/screenshot-couper.png)

*Les captures utilisent **Big Buck Bunny** © 2008 [Blender Foundation](https://peach.blender.org/),
mis à disposition selon les termes de la [Creative Commons Attribution 3.0](https://creativecommons.org/licenses/by/3.0/).*

Deux fonctions, deux onglets :

- **Compresser** — visez une **taille de fichier cible** (en Mo ou en Go, au choix) : le débit vidéo est
  calculé automatiquement à partir de la durée. Vous pouvez aussi **forcer la
  résolution** (largeur), **forcer les FPS**, et choisir de **conserver le ratio
  d'origine** (la hauteur est alors déduite et arrondie au pair, requis par h264).
  Préréglage de qualité (ultrafast → veryslow) et débit audio réglables.
  La case **« Découpe »** permet de ne ré-encoder que les **passages à conserver**
  définis dans l'onglet Couper — la taille cible est alors calculée sur la durée
  conservée (découpe et encodage en une seule passe, audio inclus).
- **Couper** — **lecteur vidéo embarqué** (lecture/pause/stop, slider de position
  responsive, timecode à droite, volume à côté des boutons de navigation) avec
  des boutons **⏱ Début / ⏱ Fin** pour borner une scène depuis la position du
  lecteur. Une **barre verte au-dessus du slider de position** montre d'un coup
  d'œil les parties à conserver, et les boutons **⏮ Précédent / Suivant ⏭**
  permettent de sauter d'un point de repère (début ou fin de segment) au point
  précédent ou suivant. Ajoutez les passages à conserver, puis découpez : le
  fichier de sortie
  ne contient que les passages retenus. **Si possible, la découpe est lossless**
  (copie des flux `-c copy`, sans réencodage — dès qu'aucune conversion n'est
  demandée et que les codecs de la source tiennent dans le conteneur de sortie) ;
  sinon les segments sont ré-encodés proprement (`trim` + `concat`, précis à la
  seconde près).

Le **dossier de sortie** est configurable (bouton « Parcourir… ») ; à défaut, la
sortie est écrite dans le dossier du fichier d'origine. Le **format de sortie**
est sélectionnable (menu « Format : ») : **Original** par défaut — l'extension du
fichier source est conservée — ou **MP4, MKV, MOV, AVI, TS ou WebM** (WebM impose
l'encodage logiciel VP9 + Opus) ; la sortie est
nommée `<nom>-compresser.<ext>` / `<nom>-decoupe.<ext>`.

Dès qu'une valeur est saisie dans **taille cible**, **résolution** ou **FPS**, la
case du paramètre se coche automatiquement ; elle reste décochable manuellement
(tant que le champ n'est pas modifié à nouveau).

**Glisser-déposer** : déposez un fichier vidéo sur la fenêtre pour l'ouvrir.
Pendant un encodage, la progression affiche le temps écoulé et une estimation
du temps restant ; fermer la fenêtre pendant une tâche propose d'interrompre
l'encodage et de quitter, ou d'annuler.

Le traitement média s'appuie sur `ffmpeg` / `ffprobe` (détection automatique,
aucune configuration). L'interface est 100 % Qt6 (crate `qtrs`), avec un
micro-bridge cxx pour le lecteur vidéo (qtrs n'expose pas Qt Multimedia).

## Prérequis

- `ffmpeg` et `ffprobe` (paquet `ffmpeg` sur Solus/Debian/Arch)
- Bibliothèques Qt6 : `qt6-base-gui` et `qt6-multimedia` (lecteur vidéo)

## Installation (Solus)

### Via le dépôt eopkg

```bash
sudo eopkg add-repo linuxon https://raw.githubusercontent.com/Julien684/eopkg-repo/main/eopkg-index.xml
sudo eopkg update-repo
sudo eopkg install easy-video-compressor
```

### Paquet `.eopkg` direct (release `v0.3.10`)

```bash
sudo eopkg install https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-0.3.10-10-1-x86_64.eopkg
```

### Paquets `.deb` et `.rpm` (release `v0.3.10`)

```bash
# Debian / Ubuntu
curl -LO https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor_0.3.10-1_amd64.deb
sudo apt install ./easy-video-compressor_0.3.10-1_amd64.deb

# Fedora / openSUSE
curl -LO https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-0.3.10-1.x86_64.rpm
sudo dnf install ./easy-video-compressor-0.3.10-1.x86_64.rpm   # ou: sudo zypper install ./easy-video-compressor-0.3.10-1.x86_64.rpm
```

### Binaire nu

(sans installation, dépend de Qt6 + Multimedia + ffmpeg présents) :

```bash
curl -L -o easy-video-compressor https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-x86_64-linux-gnu
chmod +x easy-video-compressor
./easy-video-compressor
```

## Compilation depuis les sources

```bash
cargo build --release
./target/release/easy-video-compressor
```

Le projet compile hors-ligne dès que `qtrs`, `cxx` et les en-têtes Qt6 sont
présents (cache cargo local).

## Licence

GPL-3.0-or-later — voir [LICENSE](LICENSE).

---

# Easy Video Compressor (English)

Simple video re-encoder — a Rust / Qt6 clone of [tinyvid](https://github.com/pedromxavier/tinyvid).

![Compress tab](assets/screenshot-compresser.png)
![Cut tab](assets/screenshot-couper.png)

*The screenshots feature **Big Buck Bunny** © 2008 [Blender Foundation](https://peach.blender.org/),
made available under the [Creative Commons Attribution 3.0](https://creativecommons.org/licenses/by/3.0/) license.*

Two features, two tabs:

- **Compress** — target a **file size** (in MB or GB, your choice): the video bitrate is computed
  automatically from the duration. You can also **force the resolution** (width),
  **force the FPS**, and choose to **keep the original aspect ratio** (the height
  is then derived and rounded to even, as required by h264). Quality preset
  (ultrafast → veryslow) and audio bitrate are adjustable. The **« Découpe » (cut)
  checkbox** re-encodes only the **segments to keep** defined in the Cut tab — the
  target size is then computed over the kept duration (cut and encode in a single
  pass, audio included).
- **Cut** — **embedded video player** (play/pause/stop, responsive seek slider,
  timecode on the right, volume next to the navigation buttons) with **⏱ Start /
  ⏱ End** mark buttons to bound a scene from the player position. A **green bar
  above the seek slider** shows the kept parts at a glance, and **⏮ Previous /
  Next ⏭** buttons jump between marker points (segment start or end). Add
  the segments to keep, then cut: the output contains only the kept segments.
  **When possible the cut is lossless** (stream copy `-c copy`, no re-encode —
  whenever no conversion is requested and the source codecs fit the output
  container); otherwise segments are cleanly re-encoded (`trim` + `concat`
  filter, frame-accurate).

The **output folder** is configurable (« Browse… » button); by default the output
is written next to the source file. The **output format** is selectable (« Format: »
combo): **Original** by default — the source file's extension is kept — or **MP4,
MKV, MOV, AVI, TS or WebM** (WebM forces software VP9 + Opus encoding); the output
is named `<name>-compresser.<ext>` / `<name>-decoupe.<ext>`.

As soon as a value is typed into **target size**, **resolution** or **FPS**, the
corresponding checkbox ticks automatically; it can be unticked again manually
(it only re-ticks if the field is changed afterwards).

**Drag & drop**: drop a video file onto the window to open it. During an
encode the progress bar shows elapsed time and an estimated time remaining;
closing the window mid-task offers to stop the encode and quit, or cancel.

Media processing relies on `ffmpeg` / `ffprobe` (auto-detected, no configuration).
The UI is 100% Qt6 (the `qtrs` crate), with a tiny cxx bridge for the video player
(qtrs does not expose Qt Multimedia).

## Requirements

- `ffmpeg` and `ffprobe` (`ffmpeg` package on Solus/Debian/Arch)
- Qt6 libraries: `qt6-base-gui` and `qt6-multimedia` (video player)

## Installation (Solus)

### Via the eopkg repository

```bash
sudo eopkg add-repo linuxon https://raw.githubusercontent.com/Julien684/eopkg-repo/main/eopkg-index.xml
sudo eopkg update-repo
sudo eopkg install easy-video-compressor
```

### Direct `.eopkg` package (release `v0.3.10`)

```bash
sudo eopkg install https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-0.3.10-10-1-x86_64.eopkg
```

### `.deb` and `.rpm` packages (release `v0.3.10`)

```bash
# Debian / Ubuntu
curl -LO https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor_0.3.10-1_amd64.deb
sudo apt install ./easy-video-compressor_0.3.10-1_amd64.deb

# Fedora / openSUSE
curl -LO https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-0.3.10-1.x86_64.rpm
sudo dnf install ./easy-video-compressor-0.3.10-1.x86_64.rpm   # or: sudo zypper install ./easy-video-compressor-0.3.10-1.x86_64.rpm
```

### Bare binary

(no install, needs Qt6 + Multimedia + ffmpeg present):

```bash
curl -L -o easy-video-compressor https://github.com/Julien684/easy-video-compressor/releases/download/v0.3.10/easy-video-compressor-x86_64-linux-gnu
chmod +x easy-video-compressor
./easy-video-compressor
```

## Build from sources

```bash
cargo build --release
./target/release/easy-video-compressor
```

The project builds offline as long as `qtrs`, `cxx` and the Qt6 headers are
available (local cargo cache).

## License

GPL-3.0-or-later — see [LICENSE](LICENSE).