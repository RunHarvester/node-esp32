"""Copies the board's USB console to a file for a fixed time.

`espflash monitor` sometimes hangs on "Connecting..." (and keeps the port when killed); reading the port directly
does not. Opening the port resets the board once (USB-Serial-JTAG), so the log starts with a boot.

    python serial_log.py <serial port, COM<n> or /dev/ttyACM0> 300 run.log

Needs pyserial: `python -m pip install --target <dir> pyserial` and `--pylib <dir>`, or a normal install.
"""

import argparse
import sys
import time


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("port")
    parser.add_argument("seconds", type=float)
    parser.add_argument("out")
    parser.add_argument("--pylib", help="directory with pyserial when it is not installed")
    args = parser.parse_args()

    if args.pylib:
        sys.path.insert(0, args.pylib)

    import serial

    end = time.time() + args.seconds

    with serial.Serial(args.port, 115200, timeout=1) as port, open(args.out, "wb") as out:
        while time.time() < end:
            out.write(port.read(4096))
            out.flush()


if __name__ == "__main__":
    main()
