"""Snapshot of the QEMU panel as PNG, through the QEMU monitor (qemu_run.py opens the monitor).

  python qemu_shot.py <monitor port> <out.png>

`screendump` writes a PPM; this script turns it into a PNG (stdlib only) and removes the PPM.
"""

import os
import socket
import struct
import sys
import time
import zlib


def read_ppm(path: str) -> tuple[int, int, bytes]:
    data = open(path, "rb").read()
    fields, at = [], 0

    while len(fields) < 4:  # magic, width, height, maxval
        while data[at:at + 1].isspace():
            at += 1
        end = at
        while not data[end:end + 1].isspace():
            end += 1
        fields.append(data[at:end])
        at = end

    assert fields[0] == b"P6" and fields[3] == b"255", fields
    width, height, body = int(fields[1]), int(fields[2]), data[at + 1:]
    # QEMU 9.2 pads every row of the dump to a multiple of 4 bytes of the pixel row it holds (e.g. 170 px -> 512 bytes):
    # take the pixels of each row from the start of its padded stride.
    stride = len(body) // height
    assert stride >= width * 3 and len(body) == stride * height, (len(body), width, height)
    return width, height, b"".join(body[y * stride:y * stride + width * 3] for y in range(height))


def write_png(path: str, width: int, height: int, rgb: bytes) -> None:
    rows = b"".join(b"\x00" + rgb[y * width * 3:(y + 1) * width * 3] for y in range(height))

    def chunk(kind: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    with open(path, "wb") as out:
        out.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
                  + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def main() -> int:
    port, out = int(sys.argv[1]), sys.argv[2]
    ppm = out + ".ppm"

    time.sleep(0.5)  # the screen thread flushes five times a second: let the last frame land
    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    sock.settimeout(5)
    sock.recv(4096)  # banner and prompt
    sock.sendall(f"screendump {ppm}\n".encode())
    time.sleep(0.5)
    sock.sendall(b"quit-monitor-noop\n")
    sock.close()

    width, height, rgb = read_ppm(ppm)
    write_png(out, width, height, rgb)
    os.remove(ppm)
    print(f"{out}: {width}x{height}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
