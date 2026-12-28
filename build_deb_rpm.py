#!/usr/bin/env python3
"""build_deb_rpm.py — Construit les paquets .deb et .rpm de easy-video-compressor.

À lancer APRÈS `cargo build --release`. Sortie dans dist/.
Le .rpm est écrit en Python pur (lead + signature + header + cpio.gz) : aucun
rpmbuild/rpm requis sur la machine de build.
"""
import gzip
import hashlib
import io
import os
import shutil
import struct
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
NAME = "easy-video-compressor"
APPID = "fr.julien68.EasyVideoCompressor"
VERSION = "0.3.10"
DEB_REV = "1"
RPM_RELEASE = "1"
ARCH_DEB = "amd64"
ARCH_RPM = "x86_64"
MAINTAINER = "Julien <julien_solus@use.startmail.com>"
HOMEPAGE = "https://depoa.julien68.fr/Linuxon/easy-video-compressor"
SUMMARY = ("Simple video re-encoder: target file size, resolution presets, "
           "FPS, GPU encoding, embedded player and scene cutting (tinyvid clone)")
DESCRIPTION = (
    "Easy Video Compressor is a simple video re-encoder (Rust / Qt6), a clone "
    "of tinyvid. Compress targets a file size in MB or GB and computes the "
    "video bitrate from the duration, with optional forced resolution, FPS, "
    "GPU encoding and quality preset; output format selectable (MP4, MKV, "
    "MOV, AVI, TS, WebM). Cut provides an embedded video player with a green "
    "segment bar and marker navigation arrows, and cuts losslessly (stream "
    "copy) when possible. Media processing uses ffmpeg/ffprobe."
)

BIN = os.path.join(ROOT, "target", "release", NAME)
DIST = os.path.join(ROOT, "dist")

# Debian: the Qt6 modules the binary links against, plus ffmpeg at runtime.
DEB_DEPENDS = ("libqt6widgets6, libqt6multimedia6, libqt6multimediawidgets6, "
               "libqt6dbus6, libqt6network6, ffmpeg")
# RPM: Fedora names (qt6-qtbase-gui / qt6-qtmultimedia) vs openSUSE names
# (libQt6Widgets6 / libQt6Multimedia6); rich deps cover both families.
RPM_REQUIRES = [
    "(qt6-qtbase-gui or libQt6Widgets6)",
    "(qt6-qtmultimedia or libQt6Multimedia6)",
    "(ffmpeg or ffmpeg-free)",
]


def payload():
    """Chemin destination -> (source, mode, type pisi)."""
    assets = os.path.join(ROOT, "assets")
    files = {
        f"usr/bin/{NAME}": (BIN, 0o755, "executable"),
        f"usr/share/applications/{NAME}.desktop": (
            os.path.join(ROOT, f"{NAME}.desktop"), 0o644, "data"),
        f"usr/share/metainfo/{APPID}.metainfo.xml": (
            os.path.join(ROOT, f"{APPID}.metainfo.xml"), 0o644, "data"),
        f"usr/share/doc/{NAME}/README.md": (
            os.path.join(ROOT, "README.md"), 0o644, "data"),
        f"usr/share/doc/{NAME}/assets/screenshot.png": (
            os.path.join(assets, "screenshot.png"), 0o644, "data"),
        f"usr/share/licenses/{NAME}/LICENSE": (
            os.path.join(ROOT, "LICENSE"), 0o644, "data"),
    }
    for px in (24, 48, 128):
        files[f"usr/share/icons/hicolor/{px}x{px}/apps/{NAME}.png"] = (
            os.path.join(assets, f"{NAME}-{px}.png"), 0o644, "data")
    files[f"usr/share/pixmaps/{NAME}.png"] = (
        os.path.join(assets, f"{NAME}-128.png"), 0o644, "data")
    return files


def _wrap(text, width=70):
    words, line, lines = text.split(), "", []
    for w in words:
        if len(line) + len(w) + 1 > width:
            lines.append(line)
            line = w
        else:
            line = (line + " " + w).strip()
    if line:
        lines.append(line)
    return lines


def build_deb(files):
    stage = os.path.join(DIST, "deb-root")
    shutil.rmtree(stage, ignore_errors=True)
    for dest, (src, mode, _t) in files.items():
        out = os.path.join(stage, dest)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        shutil.copy2(src, out)
        os.chmod(out, mode)
    debian = os.path.join(stage, "DEBIAN")
    os.makedirs(debian, exist_ok=True)
    control = (
        f"Package: {NAME}\n"
        f"Version: {VERSION}-{DEB_REV}\n"
        "Section: video\n"
        "Priority: optional\n"
        f"Architecture: {ARCH_DEB}\n"
        f"Depends: {DEB_DEPENDS}\n"
        f"Maintainer: {MAINTAINER}\n"
        f"Homepage: {HOMEPAGE}\n"
        f"Description: {SUMMARY}\n"
        " " + "\n ".join(_wrap(DESCRIPTION)) + "\n"
    )
    with open(os.path.join(debian, "control"), "w") as f:
        f.write(control)
    out_deb = os.path.join(DIST, f"{NAME}_{VERSION}-{DEB_REV}_{ARCH_DEB}.deb")
    subprocess.run(
        ["dpkg-deb", "--root-owner-group", "--build", stage, out_deb],
        check=True,
    )
    return out_deb


# --------------------------------------------------------------------------- #
# RPM (.rpm = lead + signature header + header + cpio.gz)                      #
# --------------------------------------------------------------------------- #
_RPM_INT16, _RPM_INT32 = 3, 4
_RPM_STRING, _RPM_BIN, _RPM_STRING_ARRAY, _RPM_I18NSTRING = 6, 7, 8, 9

_RPM_SENSE_GREATER, _RPM_SENSE_EQUAL = 0x04, 0x08
_RPM_SENSE_GE = _RPM_SENSE_GREATER | _RPM_SENSE_EQUAL

RPM_MTIME = 1732838400              # horodatage fixe (reproductibilité)
RPM_FILEDIGEST_ALGO = 8             # SHA256


def _pad(n, align):
    return (-n) % align


def _rpm_header(entries, region_tag):
    store = bytearray()
    index = []
    for tag, typ, value in sorted(entries, key=lambda e: e[0]):
        if typ == _RPM_INT16:
            store += b"\0" * _pad(len(store), 2)
            off = len(store)
            vals = value if isinstance(value, list) else [value]
            for v in vals:
                store += struct.pack(">H", v)
            index.append((tag, typ, off, len(vals)))
        elif typ == _RPM_INT32:
            store += b"\0" * _pad(len(store), 4)
            off = len(store)
            vals = value if isinstance(value, list) else [value]
            for v in vals:
                store += struct.pack(">I", v & 0xFFFFFFFF)
            index.append((tag, typ, off, len(vals)))
        elif typ == _RPM_BIN:
            off = len(store)
            store += value
            index.append((tag, typ, off, len(value)))
        elif typ in (_RPM_STRING, _RPM_I18NSTRING):
            off = len(store)
            store += value.encode() + b"\0"
            index.append((tag, typ, off, 1))
        elif typ == _RPM_STRING_ARRAY:
            off = len(store)
            for s in value:
                store += s.encode() + b"\0"
            index.append((tag, typ, off, len(value)))
        else:
            raise ValueError(f"unsupported rpm header type {typ}")

    nindex = len(index) + 1
    trailer_off = len(store)
    store += struct.pack(">IIiI", region_tag, _RPM_BIN, -nindex * 16, 16)
    index.insert(0, (region_tag, _RPM_BIN, trailer_off, 16))

    head = (b"\x8e\xad\xe8\x01" + b"\0\0\0\0"
            + struct.pack(">II", nindex, len(store)))
    idx = b"".join(struct.pack(">IIII", *e) for e in index)
    return head + idx + bytes(store)


def _cpio_newc(entries):
    out = bytearray()
    for ino, (path, mode, data) in enumerate(entries, start=1):
        name = path.encode() + b"\0"
        fields = (ino, mode, 0, 0, 1, RPM_MTIME, len(data), 0, 0, 0, 0, len(name), 0)
        out += b"070701" + b"".join(b"%08X" % (f & 0xFFFFFFFF) for f in fields)
        out += name
        out += b"\0" * _pad(110 + len(name), 4)
        out += data
        out += b"\0" * _pad(len(data), 4)
    trailer = b"TRAILER!!!\0"
    fields = (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(trailer), 0)
    out += b"070701" + b"".join(b"%08X" % (f & 0xFFFFFFFF) for f in fields)
    out += trailer
    out += b"\0" * _pad(110 + len(trailer), 4)
    return bytes(out)


def _rpm_entries(files):
    """Fichiers réguliers seulement ; rpm crée les dossiers parents lui-même."""
    out = []
    for dest, (src, mode, _t) in sorted(files.items()):
        data = open(src, "rb").read()
        dirname, base = ("/" + dest).rsplit("/", 1)
        out.append((dirname + "/", base, 0o100000 | mode, data))
    return out


def build_rpm(files):
    entries = _rpm_entries(files)
    payload_files = [("." + dirname + base, mode, data)
                     for dirname, base, mode, data in entries]
    cpio = _cpio_newc(payload_files)
    payload = gzip.compress(cpio, 9)
    installed_size = sum(len(data) for _d, _b, _m, data in entries)

    dirnames = sorted({dirname for dirname, _b, _m, _d in entries})
    dirindex = {d: i for i, d in enumerate(dirnames)}

    n_app = len(RPM_REQUIRES)
    req_flags = [0] * n_app + [_RPM_SENSE_EQUAL, _RPM_SENSE_EQUAL]
    req_versions = [""] * n_app + ["3.0.4-1", "4.6.0-1"]

    header = [
        (100, _RPM_STRING_ARRAY, ["C"]),
        (1000, _RPM_STRING, NAME),
        (1001, _RPM_STRING, VERSION),
        (1002, _RPM_STRING, RPM_RELEASE),
        (1004, _RPM_I18NSTRING, SUMMARY),
        (1005, _RPM_I18NSTRING, DESCRIPTION),
        (1006, _RPM_INT32, int(time.time())),
        (1007, _RPM_STRING, "linuxon-build"),
        (1009, _RPM_INT32, installed_size),
        (1014, _RPM_STRING, "GPL-3.0-or-later"),
        (1015, _RPM_STRING, MAINTAINER),
        (1016, _RPM_I18NSTRING, "Applications/Multimedia"),
        (1020, _RPM_STRING, HOMEPAGE),
        (1021, _RPM_STRING, "linux"),
        (1022, _RPM_STRING, ARCH_RPM),
        (1044, _RPM_STRING, f"{NAME}-{VERSION}-{RPM_RELEASE}.src.rpm"),
        (1064, _RPM_STRING, "4.20.1"),
        (1122, _RPM_STRING, ""),
        (5062, _RPM_STRING, "utf-8"),
        # self-provides
        (1047, _RPM_STRING_ARRAY, [NAME, f"{NAME}({ARCH_RPM})"]),
        (1112, _RPM_INT32, [_RPM_SENSE_EQUAL, _RPM_SENSE_EQUAL]),
        (1113, _RPM_STRING_ARRAY, [f"{VERSION}-{RPM_RELEASE}"] * 2),
        # requires (dépendances applicatives + rpmlib)
        (1048, _RPM_INT32, req_flags),
        (1049, _RPM_STRING_ARRAY,
         list(RPM_REQUIRES) + ["rpmlib(CompressedFileNames)", "rpmlib(FileDigests)"]),
        (1050, _RPM_STRING_ARRAY, req_versions),
        # payload / fichiers
        (5011, _RPM_INT32, RPM_FILEDIGEST_ALGO),
        (5092, _RPM_STRING_ARRAY, [hashlib.sha256(payload).hexdigest()]),
        (5093, _RPM_INT32, RPM_FILEDIGEST_ALGO),
        (5097, _RPM_STRING_ARRAY, [hashlib.sha256(cpio).hexdigest()]),
        (1028, _RPM_INT32, [len(e[3]) for e in entries]),
        (1030, _RPM_INT16, [e[2] for e in entries]),
        (1031, _RPM_INT32, [0] * len(entries)),
        (1032, _RPM_INT32, [0] * len(entries)),
        (1033, _RPM_INT16, [0] * len(entries)),
        (1034, _RPM_INT32, [RPM_MTIME] * len(entries)),
        (1035, _RPM_STRING_ARRAY,
         [hashlib.sha256(data).hexdigest() for _d, _b, _m, data in entries]),
        (1036, _RPM_STRING_ARRAY, [""] * len(entries)),
        (1037, _RPM_INT32, [0] * len(entries)),
        (1039, _RPM_STRING_ARRAY, ["root"] * len(entries)),
        (1040, _RPM_STRING_ARRAY, ["root"] * len(entries)),
        (1045, _RPM_INT32, [0xFFFFFFFF] * len(entries)),
        (1095, _RPM_INT32, [0] * len(entries)),
        (1096, _RPM_INT32, list(range(1, len(entries) + 1))),
        (1116, _RPM_INT32, [dirindex[e[0]] for e in entries]),
        (1117, _RPM_STRING_ARRAY, [e[1] for e in entries]),
        (1118, _RPM_STRING_ARRAY, dirnames),
        (1124, _RPM_STRING, "cpio"),
        (1125, _RPM_STRING, "gzip"),
        (1126, _RPM_STRING, "9"),
        (1132, _RPM_STRING, f"{ARCH_RPM}-linux"),
    ]
    main_header = _rpm_header(header, 63)

    signed = main_header + payload
    signature = _rpm_header([
        (269, _RPM_STRING, hashlib.sha1(main_header).hexdigest()),
        (273, _RPM_STRING, hashlib.sha256(main_header).hexdigest()),
        (1000, _RPM_INT32, len(signed)),
        (1004, _RPM_BIN, hashlib.md5(signed).digest()),
        (1007, _RPM_INT32, len(cpio)),
        (1008, _RPM_BIN, b"\0" * 4128),
    ], 62)
    signature += b"\0" * _pad(len(signature), 8)

    lead = (
        b"\xed\xab\xee\xdb"
        + b"\x03\x00"
        + struct.pack(">H", 0)
        + struct.pack(">H", 1)
        + f"{NAME}-{VERSION}-{RPM_RELEASE}".encode()[:65].ljust(66, b"\0")
        + struct.pack(">H", 1)
        + struct.pack(">H", 5)
        + b"\0" * 16
    )
    out_rpm = os.path.join(DIST, f"{NAME}-{VERSION}-{RPM_RELEASE}.{ARCH_RPM}.rpm")
    with open(out_rpm, "wb") as f:
        f.write(lead + signature + signed)
    return out_rpm, installed_size


def main():
    if not os.path.exists(BIN):
        sys.exit(f"binaire absent : {BIN} (lancer cargo build --release)")
    os.makedirs(DIST, exist_ok=True)
    files = payload()
    for dest, (src, _m, _t) in files.items():
        if not os.path.exists(src):
            sys.exit(f"source manquante pour {dest} : {src}")
    deb = build_deb(files)
    rpm, installed = build_rpm(files)
    for path in (deb, rpm):
        size = os.path.getsize(path)
        print(f"  ✓ {path}  ({size} octets)")
    print(f"taille installée : {installed}")


if __name__ == "__main__":
    main()
