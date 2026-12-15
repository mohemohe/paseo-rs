"""Regenerate Paseo.rs's checked-in macOS icon with Python 3 and macOS tools."""

from pathlib import Path
import struct
import subprocess
import tempfile
import zlib


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def draw(path):
    rows = bytearray()
    # Four samples per axis near the rounded tile and letter edges.
    def coverage(distance, x, y):
        d = distance(x, y)
        if abs(d) > 1:
            return int(d < 0)
        return sum(distance(x + i / 8, y + j / 8) <= 0
                   for i in (-3, -1, 1, 3) for j in (-3, -1, 1, 3)) / 16

    def tile(x, y):
        return (max(abs(x - 512) - 228, 0)**2 + max(abs(y - 512) - 228, 0)**2)**0.5 - 182

    def letter(x, y):
        # A circular bowl flowing into a stem with a round foot.
        ring = abs(((x - 525)**2 + (y - 449)**2)**0.5 - 151) - 54
        stem = ((x - 374)**2 + max(449 - y, y - 731, 0)**2)**0.5 - 54
        dot = ((x - 657)**2 + (y - 731)**2)**0.5 - 54
        return min(ring, stem, dot)

    for y in range(1024):
        rows.append(0)
        for x in range(1024):
            alpha = coverage(tile, x + .5, y + .5)
            if not alpha:
                rows.extend(bytes(4))
                continue
            white = coverage(letter, x + .5, y + .5)
            t = (x + y - 204) / 1640
            for channel in (12 + 85*t, 205 - 160*t, 193 + 53*t):
                rows.append(round(channel + (255 - channel)*white))
            rows.append(round(255*alpha))
    header = struct.pack(">IIBBBBB", 1024, 1024, 8, 6, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
                     + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def main():
    output = Path(__file__).resolve().parents[1] / "crates/desktop/assets/AppIcon.icns"
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        icons = Path(tmp) / "AppIcon.iconset"
        icons.mkdir()
        source = icons / "icon_512x512@2x.png"
        draw(source)
        for size in (16, 32, 128, 256, 512):
            for scale, suffix in ((1, ""), (2, "@2x")):
                target = icons / f"icon_{size}x{size}{suffix}.png"
                if target != source:
                    subprocess.run(["/usr/bin/sips", "-Z", str(size * scale), source,
                                    "--out", target], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(["/usr/bin/iconutil", "-c", "icns", icons, "-o", output], check=True)


if __name__ == "__main__":
    main()
