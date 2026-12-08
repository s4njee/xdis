# Writes calibration/texture-rgba.png: python3 texture.py texture-rgba.png 256 rgba
# A synthetic texture (gradients, noise, hard lines, an alpha ramp) big enough that encoder
# versions which agree on the tiny images still differ on it (aom 3.15.2 and 3.15.3 do).
import struct, zlib, sys
W = H = int(sys.argv[2])
alpha = sys.argv[3] == "rgba"
seed = 12345
def rnd():
    global seed
    seed = (seed * 1103515245 + 12345) & 0x7fffffff
    return seed >> 16
rows = []
for y in range(H):
    row = bytearray([0])
    for x in range(W):
        n = rnd() & 63
        r = (x * 255 // W + n) & 255
        g = (y * 255 // H + (n >> 1)) & 255
        b = ((x ^ y) & 255)
        if (x // 16 + y // 16) % 7 == 0 or abs(x - y) < 2 or (x * x + y * y) % 4099 < 40:
            r = g = b = 10
        px = [r, g, b] + ([(x + y) * 255 // (W + H)] if alpha else [])
        row += bytes(px)
    rows.append(bytes(row))
raw = b"".join(rows)
def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
ct = 6 if alpha else 2
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, ct, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
