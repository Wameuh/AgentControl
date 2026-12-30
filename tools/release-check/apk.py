"""Lecture d'un APK sans SDK Android : signataire et version.

Ni `apksigner` ni `aapt` sur un serveur : on lit le bloc de signature v2/v3
(entre les entrées et le répertoire central du zip) et le manifeste binaire.
"""
from __future__ import annotations

import hashlib
import struct
import zipfile
from pathlib import Path

MAGIC = b"APK Sig Block 42"
SCHEMES = (0xF05368C0, 0x7109871A)  # v3, v2
ATTRS = {0x0101021B: "versionCode", 0x0101021C: "versionName", 0x0101020C: "minSdkVersion"}


def _chunks(b: bytes) -> list[bytes]:
    """Suite d'éléments préfixés par leur taille (u32)."""
    out, i = [], 0
    while i + 4 <= len(b):
        n = struct.unpack_from("<I", b, i)[0]
        out.append(b[i + 4:i + 4 + n])
        i += 4 + n
    return out


def signer(path: Path) -> str:
    """SHA-256 du certificat signataire : Android refuse d'installer
    par-dessus une application signée par un autre."""
    with zipfile.ZipFile(path) as z:
        end = z.start_dir
    data = path.read_bytes()
    if data[end - 16:end] != MAGIC:
        raise ValueError(f"{path.name} : pas de signature v2/v3")
    size = struct.unpack_from("<Q", data, end - 24)[0]
    i, blocks = end - size, {}
    while i < end - 24:
        n, kind = struct.unpack_from("<QI", data, i)
        blocks[kind] = data[i + 12:i + 8 + n]
        i += 8 + n
    block = next(blocks[s] for s in SCHEMES if s in blocks)
    signed = _chunks(_chunks(_chunks(block)[0])[0])[0]
    cert = _chunks(_chunks(signed)[1])[0]
    return hashlib.sha256(cert).hexdigest()


def manifest(path: Path) -> dict[str, int | str]:
    """versionCode, versionName et minSdkVersion du manifeste binaire."""
    with zipfile.ZipFile(path) as z:
        b = z.read("AndroidManifest.xml")
    strings: list[str] = []
    ids: list[int] = []
    out: dict[str, int | str] = {}
    i = struct.unpack_from("<H", b, 2)[0]
    while i < len(b):
        kind, head, size = struct.unpack_from("<HHI", b, i)
        if kind == 0x0001:
            strings = _strings(b, i, head)
        elif kind == 0x0180:
            ids = list(struct.unpack_from(f"<{(size - head) // 4}I", b, i + head))
        elif kind == 0x0102:  # début d'élément
            start, width, count = struct.unpack_from("<HHH", b, i + head + 8)
            for k in range(count):
                _, name, _, _, _, typ, val = struct.unpack_from(
                    "<IIIHBBI", b, i + head + start + k * width)
                key = ATTRS.get(ids[name]) if name < len(ids) else None
                if key:
                    out.setdefault(key, strings[val] if typ == 0x03 else val)
        i += size
    return out


def _strings(b: bytes, at: int, head: int) -> list[str]:
    count, _, flags, start, _ = struct.unpack_from("<IIIII", b, at + 8)
    out = []
    for off in struct.unpack_from(f"<{count}I", b, at + head):
        p = at + start + off
        if flags & 0x100:  # UTF-8 : longueur en caractères, puis en octets
            p += 2 if b[p] & 0x80 else 1
            n, p = (((b[p] & 0x7F) << 8) | b[p + 1], p + 2) if b[p] & 0x80 else (b[p], p + 1)
            out.append(b[p:p + n].decode(errors="replace"))
        else:
            n = struct.unpack_from("<H", b, p)[0]
            out.append(b[p + 2:p + 2 + 2 * n].decode("utf-16-le", errors="replace"))
    return out
