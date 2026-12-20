"""Regenerate Paseo.rs's checked-in app icons from assets/icon.png using Python 3 stdlib only."""

import math
from pathlib import Path
import struct
import zlib

MACOS_CANVAS = 1024
MACOS_TILE = 824
MACOS_RADIUS = 185.4
FULL_BLEED_MASTER = 512
FULL_BLEED_RADIUS = FULL_BLEED_MASTER * MACOS_RADIUS / MACOS_TILE
WINDOWS_DIB_SIZES = (16, 24, 32, 48, 64, 128)
PNG_ICON_SIZE = 256


def png_chunk(kind: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(kind + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)


def read_png_rgba(path: Path) -> tuple[int, int, bytearray]:
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG file")
    pos = 8
    idat = bytearray()
    width = height = bit_depth = color_type = None
    while pos < len(data):
        if pos + 8 > len(data):
            raise ValueError(f"{path}: truncated PNG chunk header")
        length = struct.unpack(">I", data[pos : pos + 4])[0]
        ctype = data[pos + 4 : pos + 8]
        chunk_end = pos + 8 + length
        if chunk_end + 4 > len(data):
            raise ValueError(f"{path}: truncated PNG chunk {ctype!r}")
        cdata = data[pos + 8 : chunk_end]
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, comp, filt, interlace = struct.unpack(
                ">IIBBBBB", cdata
            )
            if bit_depth != 8 or color_type not in (2, 6) or comp != 0 or filt != 0 or interlace != 0:
                raise ValueError(
                    f"{path}: unsupported PNG format (bit_depth={bit_depth}, color_type={color_type}, "
                    f"compression={comp}, filter={filt}, interlace={interlace}); expected 8-bit "
                    "non-interlaced RGB or RGBA"
                )
            if width <= 0 or height <= 0 or width != height:
                raise ValueError(f"{path}: expected positive square PNG, got {width}x{height}")
        elif ctype == b"IDAT":
            idat.extend(cdata)
        elif ctype == b"IEND":
            break
        pos = chunk_end + 4

    if width is None or height is None or color_type is None:
        raise ValueError(f"{path}: missing IHDR chunk")

    raw = zlib.decompress(bytes(idat))
    bpp = 3 if color_type == 2 else 4
    stride = width * bpp
    expected = height * (stride + 1)
    if len(raw) != expected:
        raise ValueError(f"{path}: unexpected decompressed size {len(raw)} (expected {expected})")

    out = bytearray(width * height * 4)
    prev = bytearray(stride)
    idx = 0
    for y in range(height):
        filter_type = raw[idx]
        idx += 1
        row = bytearray(raw[idx : idx + stride])
        idx += stride
        if filter_type == 0:
            pass
        elif filter_type == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 255
        elif filter_type == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 255
        elif filter_type == 3:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 255
        elif filter_type == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa = abs(p - a)
                pb = abs(p - b)
                pc = abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                row[i] = (row[i] + pr) & 255
        else:
            raise ValueError(f"{path}: unsupported PNG filter type {filter_type}")
        prev = row
        base = y * width * 4
        if bpp == 3:
            out[base : base + width * 4 : 4] = row[0::3]
            out[base + 1 : base + width * 4 : 4] = row[1::3]
            out[base + 2 : base + width * 4 : 4] = row[2::3]
            out[base + 3 : base + width * 4 : 4] = b"\xff" * width
        else:
            out[base : base + width * 4] = row

    return width, height, out


def encode_png_rgba(width: int, height: int, rgba: bytes | bytearray) -> bytes:
    rows = bytearray()
    stride = width * 4
    for y in range(height):
        rows.append(0)
        rows.extend(rgba[y * stride : (y + 1) * stride])
    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", header)
        + png_chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        + png_chunk(b"IEND", b"")
    )


def box_weights(src_n: int, dst_n: int) -> list[list[tuple[int, float]]]:
    scale = src_n / dst_n
    table: list[list[tuple[int, float]]] = []
    for i in range(dst_n):
        x0 = i * scale
        x1 = (i + 1) * scale
        s0 = int(math.floor(x0))
        s1 = min(int(math.ceil(x1)), src_n)
        total = x1 - x0
        weights = []
        for s in range(s0, s1):
            w = (min(s + 1.0, x1) - max(float(s), x0)) / total
            if w > 0.0:
                weights.append((s, w))
        table.append(weights)
    return table


def resize_rgba(sw: int, sh: int, rgba: bytes | bytearray, dw: int, dh: int) -> bytearray:
    if (sw, sh) == (dw, dh):
        return bytearray(rgba)
    xw = box_weights(sw, dw)
    yw = box_weights(sh, dh)
    tmp = [0.0] * (sh * dw * 4)
    for y in range(sh):
        rbase = y * sw * 4
        tbase = y * dw * 4
        for dx, ws in enumerate(xw):
            r = g = b = a = 0.0
            for sx, w in ws:
                si = rbase + sx * 4
                wa = w * (rgba[si + 3] / 255.0)
                r += rgba[si] * wa
                g += rgba[si + 1] * wa
                b += rgba[si + 2] * wa
                a += wa
            ti = tbase + dx * 4
            tmp[ti] = r
            tmp[ti + 1] = g
            tmp[ti + 2] = b
            tmp[ti + 3] = a
    out = bytearray(dw * dh * 4)
    for dy, ws in enumerate(yw):
        obase = dy * dw * 4
        for dx in range(dw):
            r = g = b = a = 0.0
            for sy, w in ws:
                ti = (sy * dw + dx) * 4
                r += tmp[ti] * w
                g += tmp[ti + 1] * w
                b += tmp[ti + 2] * w
                a += tmp[ti + 3] * w
            ab = round(min(max(a, 0.0), 1.0) * 255.0)
            if ab == 0 or a <= 0.0:
                continue
            oi = obase + dx * 4
            out[oi] = min(max(round(r / a), 0), 255)
            out[oi + 1] = min(max(round(g / a), 0), 255)
            out[oi + 2] = min(max(round(b / a), 0), 255)
            out[oi + 3] = ab
    return out


def rounded_coverage(x: float, y: float, cx: float, cy: float, half: float, radius: float) -> float:
    inner = half - radius
    dx = max(abs(x - cx) - inner, 0.0)
    dy = max(abs(y - cy) - inner, 0.0)
    d = math.hypot(dx, dy) - radius
    if d <= -1.0:
        return 1.0
    if d >= 1.0:
        return 0.0
    hits = 0
    for i in (-3, -1, 1, 3):
        sx = x + i / 8.0
        sdx = max(abs(sx - cx) - inner, 0.0)
        for j in (-3, -1, 1, 3):
            sy = y + j / 8.0
            sdy = max(abs(sy - cy) - inner, 0.0)
            if math.hypot(sdx, sdy) <= radius:
                hits += 1
    return hits / 16.0


def render_rounded(
    sw: int,
    sh: int,
    src_rgba: bytes | bytearray,
    canvas: int,
    tile: int,
    radius: float,
) -> bytearray:
    trgba = resize_rgba(sw, sh, src_rgba, tile, tile)
    margin = (canvas - tile) // 2
    cx = cy = canvas / 2.0
    half = tile / 2.0
    out = bytearray(canvas * canvas * 4)
    for y in range(margin, margin + tile):
        ty = y - margin
        for x in range(margin, margin + tile):
            cov = rounded_coverage(x + 0.5, y + 0.5, cx, cy, half, radius)
            if cov <= 0.0:
                continue
            tx = x - margin
            si = (ty * tile + tx) * 4
            a = round(trgba[si + 3] * cov)
            if a:
                di = (y * canvas + x) * 4
                out[di] = trgba[si]
                out[di + 1] = trgba[si + 1]
                out[di + 2] = trgba[si + 2]
                out[di + 3] = a
    return out


def encode_icns(mac_1024: bytearray) -> bytes:
    pngs: dict[int, bytes] = {MACOS_CANVAS: encode_png_rgba(MACOS_CANVAS, MACOS_CANVAS, mac_1024)}
    for px in (512, 256, 128, 64, 32, 16):
        scaled = resize_rgba(MACOS_CANVAS, MACOS_CANVAS, mac_1024, px, px)
        pngs[px] = encode_png_rgba(px, px, scaled)
    chunks = (
        (b"icp4", pngs[16]),    # 16x16
        (b"ic11", pngs[32]),    # 16x16@2x
        (b"icp5", pngs[32]),    # 32x32
        (b"ic12", pngs[64]),    # 32x32@2x
        (b"ic07", pngs[128]),   # 128x128
        (b"ic13", pngs[256]),   # 128x128@2x
        (b"ic08", pngs[256]),   # 256x256
        (b"ic14", pngs[512]),   # 256x256@2x
        (b"ic09", pngs[512]),   # 512x512
        (b"ic10", pngs[1024]),  # 512x512@2x
    )
    body = b"".join(struct.pack(">4sI", tag, len(payload) + 8) + payload for tag, payload in chunks)
    return struct.pack(">4sI", b"icns", len(body) + 8) + body


def encode_dib_ico_entry(size: int, rgba: bytearray) -> bytes:
    xor_bytes = bytearray(size * size * 4)
    and_stride = ((size + 31) // 32) * 4
    and_bytes = bytearray(and_stride * size)
    for y in range(size):
        src_y = size - 1 - y
        for x in range(size):
            si = (src_y * size + x) * 4
            di = (y * size + x) * 4
            r = rgba[si]
            g = rgba[si + 1]
            b = rgba[si + 2]
            a = rgba[si + 3]
            xor_bytes[di] = b
            xor_bytes[di + 1] = g
            xor_bytes[di + 2] = r
            xor_bytes[di + 3] = a
            if a == 0:
                and_bytes[y * and_stride + (x >> 3)] |= 0x80 >> (x & 7)
    bi_size_image = len(xor_bytes) + len(and_bytes)
    bih = struct.pack("<IIIHHIIIIII", 40, size, size * 2, 1, 32, 0, bi_size_image, 0, 0, 0, 0)
    return bih + bytes(xor_bytes) + bytes(and_bytes)


def encode_ico(full_bleed_512: bytearray, png_256: bytes) -> bytes:
    entries: list[tuple[int, bytes]] = []
    for size in WINDOWS_DIB_SIZES:
        scaled = resize_rgba(FULL_BLEED_MASTER, FULL_BLEED_MASTER, full_bleed_512, size, size)
        entries.append((size, encode_dib_ico_entry(size, scaled)))
    entries.append((PNG_ICON_SIZE, png_256))

    offset = 6 + 16 * len(entries)
    directory = bytearray(struct.pack("<HHH", 0, 1, len(entries)))
    body = bytearray()
    for size, payload in entries:
        dim = 0 if size >= 256 else size
        directory.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        body.extend(payload)
        offset += len(payload)
    return bytes(directory) + bytes(body)


def main() -> None:
    repo_root = Path(__file__).resolve().parents[1]
    source = repo_root / "assets/icon.png"
    out_dir = repo_root / "crates/desktop/assets"
    out_dir.mkdir(parents=True, exist_ok=True)

    sw, sh, src_rgba = read_png_rgba(source)

    mac_1024 = render_rounded(sw, sh, src_rgba, MACOS_CANVAS, MACOS_TILE, MACOS_RADIUS)
    icns_path = out_dir / "AppIcon.icns"
    icns_path.write_bytes(encode_icns(mac_1024))

    full_bleed_512 = render_rounded(
        sw, sh, src_rgba, FULL_BLEED_MASTER, FULL_BLEED_MASTER, FULL_BLEED_RADIUS
    )
    png_256_rgba = resize_rgba(
        FULL_BLEED_MASTER, FULL_BLEED_MASTER, full_bleed_512, PNG_ICON_SIZE, PNG_ICON_SIZE
    )
    png_256 = encode_png_rgba(PNG_ICON_SIZE, PNG_ICON_SIZE, png_256_rgba)
    png_path = out_dir / "AppIcon.png"
    png_path.write_bytes(png_256)

    ico_path = out_dir / "AppIcon.ico"
    ico_path.write_bytes(encode_ico(full_bleed_512, png_256))

    print(f"Wrote {icns_path} ({icns_path.stat().st_size} bytes)")
    print(f"Wrote {png_path} ({png_path.stat().st_size} bytes)")
    print(f"Wrote {ico_path} ({ico_path.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
