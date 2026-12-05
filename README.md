# Easy Video Compressor

Ré-encodeur vidéo simple — clone de [tinyvid](https://github.com/pedromxavier/tinyvid) en Rust / Qt6.

Deux fonctions, deux onglets :

- **Compresser** — visez une **taille de fichier cible** (en Mo) : le débit vidéo est
  calculé automatiquement à partir de la durée. Vous pouvez aussi **forcer la
  résolution** (largeur) et **forcer les FPS**. Préréglage de qualité
  (ultrafast → veryslow) et débit audio réglables.
- **Couper** — sélectionnez des **passages à conserver** (début/fin), naviguez dans
  un **aperçu image par image** de la vidéo, puis découpez : le fichier de sortie
  ne contient que les passages retenus, ré-encodés proprement (filtre `trim` +
  `concat`, précis à la seconde près).

Le traitement média s'appuie sur `ffmpeg` / `ffprobe` (détection automatique,
aucune configuration). L'interface est 100 % Qt6 (crate `qtrs`).

## Prérequis

- `ffmpeg` et `ffprobe` (paquet `ffmpeg` sur Solus/Debian/Arch)
- Bibliothèques Qt6 (paquet `qt6-base-gui` sur Solus)

## Installation (Solus)

Paquet `.eopkg` (release `v0.1.0`) :

```bash
sudo eopkg install https://depoa.julien68.fr/Linuxon/easy-video-compressor/releases/download/v0.1.0/easy-video-compressor-0.1.0-1-1-x86_64.eopkg
```

Ou le binaire nu (sans installation, dépend de Qt6 + ffmpeg présents) :

```bash
curl -L -o easy-video-compressor https://depoa.julien68.fr/Linuxon/easy-video-compressor/releases/download/v0.1.0/easy-video-compressor-x86_64-linux-gnu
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

Two features, two tabs:

- **Compress** — target a **file size** (in MB): the video bitrate is computed
  automatically from the duration. You can also **force the resolution** (width)
  and **force the FPS**. Quality preset (ultrafast → veryslow) and audio bitrate
  are adjustable.
- **Cut** — select **segments to keep** (start/end), browse an **image-by-image
  preview** of the video, then cut: the output contains only the kept segments,
  cleanly re-encoded (`trim` + `concat` filter, frame-accurate).

Media processing relies on `ffmpeg` / `ffprobe` (auto-detected, no configuration).
The UI is 100% Qt6 (the `qtrs` crate).

## Requirements

- `ffmpeg` and `ffprobe` (`ffmpeg` package on Solus/Debian/Arch)
- Qt6 libraries (`qt6-base-gui` package on Solus)

## Installation (Solus)

`.eopkg` package (release `v0.1.0`):

```bash
sudo eopkg install https://depoa.julien68.fr/Linuxon/easy-video-compressor/releases/download/v0.1.0/easy-video-compressor-0.1.0-1-1-x86_64.eopkg
```

Or the bare binary (no install, needs Qt6 + ffmpeg present):

```bash
curl -L -o easy-video-compressor https://depoa.julien68.fr/Linuxon/easy-video-compressor/releases/download/v0.1.0/easy-video-compressor-x86_64-linux-gnu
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