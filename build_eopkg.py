#!/usr/bin/env python3
"""
build_eopkg.py — Builds a .eopkg for easy-video-compressor in the exact Solus
binary format (ZIP with metadata.xml + files.xml + install.tar.xz).

Pure file package — no COMAR scripts.
"""
import hashlib
import io
import sys
import tarfile
import zipfile
from datetime import date
from pathlib import Path

# ──────────────────────────────────────────────────────────────────────────────
# Configuration
# ──────────────────────────────────────────────────────────────────────────────
SRC_DIR = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(".")
OUT_DIR = Path(sys.argv[2]) if len(sys.argv) > 2 else SRC_DIR

PACKAGE_NAME   = "easy-video-compressor"
VERSION        = "0.3.10"   # must match version in Cargo.toml
RELEASE        = 10         # bump on every republish — pisi compares ONLY the release
DIST_RELEASE   = 1
ARCH           = "x86_64"
DIST_NAME      = "Solus"
BUILD_HOST     = "solus-local"
HOME_PAGE      = "https://depoa.julien68.fr/Linuxon/easy-video-compressor"
PACKAGER_NAME  = "Julien"
PACKAGER_EMAIL = "julien_solus@use.startmail.com"
PART_OF        = "audiovideo"

# Files to include in the package.
# Each entry: (relative_path_in_root, source_path_relative_to_SRC_DIR, mode)
FILE_LIST = [
    ("usr/bin/easy-video-compressor",                        "target/release/easy-video-compressor", 0o755),
    ("usr/share/applications/easy-video-compressor.desktop", "easy-video-compressor.desktop",         0o644),
    ("usr/share/icons/hicolor/128x128/apps/easy-video-compressor.png", "assets/easy-video-compressor-128.png", 0o644),
    ("usr/share/icons/hicolor/48x48/apps/easy-video-compressor.png",   "assets/easy-video-compressor-48.png",  0o644),
    ("usr/share/icons/hicolor/24x24/apps/easy-video-compressor.png",   "assets/easy-video-compressor-24.png",  0o644),
    ("usr/share/doc/easy-video-compressor/README.md",        "README.md",                            0o644),
    ("usr/share/doc/easy-video-compressor/assets/easy-video-compressor-128.png", "assets/easy-video-compressor-128.png", 0o644),
    ("usr/share/doc/easy-video-compressor/assets/screenshot.png", "assets/screenshot.png", 0o644),
    ("usr/share/licenses/easy-video-compressor/LICENSE",     "LICENSE",                              0o644),
    ("usr/share/metainfo/fr.julien68.EasyVideoCompressor.metainfo.xml", "fr.julien68.EasyVideoCompressor.metainfo.xml", 0o644),
]

# Real runtime deps: the app links Qt6 dynamically (incl. Multimedia for the
# embedded player) and shells out to ffmpeg/ffprobe. Resolvable when the
# installer has repo access (the user's Solus VM does); prerequisites are also
# documented in README.md.
RUNTIME_DEPS = ["qt6-base-gui", "qt6-multimedia", "ffmpeg"]

OUT_FILENAME = f"{PACKAGE_NAME}-{VERSION}-{RELEASE}-{DIST_RELEASE}-{ARCH}.eopkg"

# English metadata — ASCII only (eopkg info crashes on non-ASCII under a
# POSIX locale).
_EN_SUMMARY = ("Simple video re-encoder: target file size, resolution presets, "
               "FPS, GPU encoding, embedded player and scene cutting (tinyvid clone)")
_EN_DESCRIPTION = """easy-video-compressor is a simple video re-encoder, a Rust / Qt6
clone of tinyvid. Two tabs: Compress targets a file size in MB and computes
the video bitrate automatically from the duration, with optional forced
resolution (width), resolution presets (4K, 1080p, 720p, 480p), a keep-aspect-
ratio option with a dynamically updated height, forced FPS, GPU encoding
(VAAPI, NVENC, QSV) or CPU (libx264), adjustable quality preset and audio
bitrate, and a configurable output folder (defaults to the source folder).
The output format is selectable (Original by default, or MP4, MKV, MOV, AVI,
TS, WebM - WebM forces software VP9 + Opus encoding). Cut provides an
embedded video player (play/pause/stop, responsive seek slider, timecode on
the right, volume next to the navigation buttons) with mark start/end
buttons, a green segment bar above the seek slider showing the kept parts,
previous/next marker buttons to jump between segment start/end points, a
segment list, and produces a file containing only the kept segments.
When possible the cut is lossless (stream copy, no re-encode); otherwise
segments are re-encoded frame-accurately (trim + concat filter), on CPU or
GPU. Media processing relies on ffmpeg / ffprobe (auto-detected). The UI is
100% Qt6 (qtrs crate). Requires ffmpeg and Qt6 (qt6-base-gui and
qt6-multimedia on Solus)."""

# French metadata — accents preserved (template encodes UTF-8; never passed
# through an ascii-replace helper).
_FR_SUMMARY = ("Ré-encodeur vidéo simple : taille de fichier cible, préréglages "
               "de résolution, FPS, GPU, lecteur embarqué et découpe de scènes")
_FR_DESCRIPTION = """easy-video-compressor est un ré-encodeur vidéo simple, clone de
tinyvid en Rust / Qt6. Deux onglets : Compresser vise une taille de fichier en
Mo et calcule tout seul le débit vidéo à partir de la durée, avec en option une
résolution imposée (largeur), des préréglages de résolution (4K, 1080p, 720p,
480p), une option de conservation du ratio avec hauteur mise à jour
dynamiquement, des FPS imposés, un encodage GPU (VAAPI, NVENC, QSV) ou CPU
(libx264), un préréglage de qualité et un débit audio réglables, plus un
dossier de sortie configurable (par défaut celui du fichier source). Le format
de sortie est sélectionnable (Original par défaut, ou MP4, MKV, MOV, AVI, TS,
WebM — WebM impose l'encodage logiciel VP9 + Opus). Couper fournit un lecteur
vidéo embarqué (lecture/pause/stop, slider de position responsive, timecode à
droite, volume à côté des boutons de navigation) avec des boutons de marquage
début/fin, une barre verte au-dessus du slider de position montrant les
parties à conserver, des boutons précédent/suivant pour sauter d'un point de
repère (début ou fin de segment) au point précédent ou suivant, une liste de
segments, et produit un fichier contenant uniquement les passages retenus.
Si possible la découpe est
lossless (copie des flux, sans réencodage) ; sinon les segments sont
ré-encodés avec précision (filtre trim + concat), sur CPU ou GPU. Le
traitement média s'appuie sur ffmpeg / ffprobe (détection automatique).
L'interface est 100 % Qt6 (crate qtrs). Nécessite ffmpeg et Qt6
(qt6-base-gui et qt6-multimedia sur Solus)."""


# ──────────────────────────────────────────────────────────────────────────────
# Helpers
# ──────────────────────────────────────────────────────────────────────────────
def sha1_hex(data: bytes) -> str:
    return hashlib.sha1(data).hexdigest()


def file_type_for(path: str) -> str:
    """Return the eopkg file type for a given absolute path (no leading /)."""
    if path.startswith("usr/bin/") or path.startswith("usr/local/bin/") or path.startswith("bin/"):
        return "executable"
    if path.startswith("usr/libexec/") or path.startswith("usr/sbin/") or path.startswith("sbin/"):
        return "executable"
    if path.startswith("usr/include/"):
        return "header"
    if path.startswith("usr/lib/"):
        return "library"
    if path.startswith("usr/share/man/"):
        return "man"
    if path.startswith("usr/share/info/"):
        return "info"
    if path.startswith("usr/share/locale/"):
        return "localedata"
    if path.startswith("usr/share/doc/") or path.startswith("usr/share/gtk-doc/") or path.startswith("usr/share/help/"):
        return "doc"
    if path.startswith("usr/lib/pkgconfig/") or path.startswith("usr/lib32/pkgconfig/") or path.startswith("usr/lib64/pkgconfig/"):
        return "data"
    if path.startswith("etc/"):
        return "config"
    return "data"


# ──────────────────────────────────────────────────────────────────────────────
# Build
# ──────────────────────────────────────────────────────────────────────────────
def build():
    out_path = OUT_DIR / OUT_FILENAME
    print(f"Building: {out_path}")

    # ── Collect file contents ────────────────────────────────────────────────
    file_entries = []  # list of (dest_path, bytes, mode)
    for dest_path, src_rel, mode in FILE_LIST:
        src = SRC_DIR / src_rel
        if not src.exists():
            print(f"  ERROR: source file not found: {src}", file=sys.stderr)
            sys.exit(1)
        data = src.read_bytes()
        file_entries.append((dest_path, data, mode))
        print(f"  + {dest_path}  ({len(data)} bytes, mode {oct(mode)})")

    # ── Build install.tar.xz ─────────────────────────────────────────────────
    # Only regular files, no directory entries, paths relative (no ./).
    # Do NOT set info.type (shadows TarInfo.copy and breaks tarfile).
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w:xz") as tar:
        for dest_path, data, mode in file_entries:
            info = tarfile.TarInfo(name=dest_path)
            info.size = len(data)
            info.mode = mode
            info.uid = 0
            info.gid = 0
            info.mtime = 0
            tar.addfile(info, io.BytesIO(data))
    install_tar_xz = tar_buf.getvalue()
    print(f"  install.tar.xz: {len(install_tar_xz)} bytes")

    # ── Build files.xml ──────────────────────────────────────────────────────
    files_parts = ['<Files>']
    for dest_path, data, mode in file_entries:
        ftype = file_type_for(dest_path)
        mode_str = f"{mode:04o}"
        h = sha1_hex(data)
        files_parts.append("  <File>")
        files_parts.append(f"    <Path>{dest_path}</Path>")
        files_parts.append(f"    <Type>{ftype}</Type>")
        files_parts.append(f"    <Size>{len(data)}</Size>")
        files_parts.append(f"    <Uid>0</Uid>")
        files_parts.append(f"    <Gid>0</Gid>")
        files_parts.append(f"    <Mode>{mode_str}</Mode>")
        files_parts.append(f"    <Hash>{h}</Hash>")
        files_parts.append("  </File>")
    files_parts.append("</Files>")
    files_xml = "\n".join(files_parts).encode("utf-8")
    print(f"  files.xml: {len(files_xml)} bytes")

    # ── Build metadata.xml ───────────────────────────────────────────────────
    today = date.today().isoformat()
    installed_size = sum(len(data) for _, data, _ in file_entries)

    deps_xml = ""
    if RUNTIME_DEPS:
        deps_xml = "        <RuntimeDependencies>\n"
        for dep in RUNTIME_DEPS:
            deps_xml += f"            <Dependency>{dep}</Dependency>\n"
        deps_xml += "        </RuntimeDependencies>\n"

    def a(s: str) -> str:
        return s.encode("ascii", "replace").decode("ascii")

    metadata_xml = f"""<PISI>
    <Source>
        <Name>{PACKAGE_NAME}</Name>
        <Homepage>{HOME_PAGE}</Homepage>
        <Packager>
            <Name>{PACKAGER_NAME}</Name>
            <Email>{PACKAGER_EMAIL}</Email>
        </Packager>
    </Source>
    <Package>
        <Name>{PACKAGE_NAME}</Name>
        <Summary xml:lang="en">{a(_EN_SUMMARY)}</Summary>
        <Description xml:lang="en">{a(_EN_DESCRIPTION)}</Description>
        <Summary xml:lang="fr">{_FR_SUMMARY}</Summary>
        <Description xml:lang="fr">{_FR_DESCRIPTION}</Description>
        <PartOf>{PART_OF}</PartOf>
        <License>GPL-3.0-or-later</License>
{deps_xml}        <History>
            <Update release="{RELEASE}">
                <Date>{today}</Date>
                <Version>{VERSION}</Version>
                <Comment>{PACKAGE_NAME} {VERSION} initial package</Comment>
                <Name>{PACKAGER_NAME}</Name>
                <Email>{PACKAGER_EMAIL}</Email>
            </Update>
        </History>
        <BuildHost>{BUILD_HOST}</BuildHost>
        <Distribution>{DIST_NAME}</Distribution>
        <DistributionRelease>{DIST_RELEASE}</DistributionRelease>
        <Architecture>{ARCH}</Architecture>
        <InstalledSize>{installed_size}</InstalledSize>
        <PackageFormat>1.2</PackageFormat>
        <Source>
            <Name>{PACKAGE_NAME}</Name>
            <Homepage>{HOME_PAGE}</Homepage>
            <Packager>
                <Name>{PACKAGER_NAME}</Name>
                <Email>{PACKAGER_EMAIL}</Email>
            </Packager>
        </Source>
    </Package>
</PISI>""".encode("utf-8")
    print(f"  metadata.xml: {len(metadata_xml)} bytes")

    # ── Assemble ZIP ─────────────────────────────────────────────────────────
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("metadata.xml", metadata_xml)
        zf.writestr("files.xml", files_xml)
        zf.writestr("install.tar.xz", install_tar_xz)

    size = out_path.stat().st_size
    print(f"\n  ✓ {out_path}  ({size} bytes)")
    print(f"  SHA1: {sha1_hex(out_path.read_bytes())}")
    return str(out_path)


if __name__ == "__main__":
    build()