"""Runs a firmware flash image in Espressif QEMU, logs the serial console and types commands into it.

  python qemu_run.py --image flash.bin --log run.log --until "tunnel online" --hostfwd 8080:80 \
      --step "setup: network=api http://10.0.2.2:<API_PORT>" \
      --step "api url: http://10.0.2.2=!!curl -s -d month_gb=0 http://127.0.0.1:8080/save"

(the portal form and the device-flow approval are in README.md, "First start")

The serial console is a TCP socket (QEMU waits for us, so no boot line is lost). Each --step "PATTERN=COMMAND" sends
COMMAND (plus a newline) once, the first time PATTERN shows up in the output after the previous step fired. A COMMAND
that starts with "!" is not typed: the rest runs on the host as a shell command (in the background; "!!" waits for
it before the console is read again), e.g. a load generator or the file that makes the fake gateway go down.
--hostfwd HOST:GUEST forwards a host port to a guest TCP port (the portal on 80). --until PATTERN stops the run successfully when it shows up; --until-file PATH does the same when the file exists (a
host command signals "finished" that way). A timeout is a failure (exit code 1).
The image file is opened read-write by QEMU, so NVS contents survive between runs on the same file.

The virtual RGB panel of the screen is on by default: -display sdl with SDL_VIDEODRIVER=dummy, a headless SDL (a
firmware with a screen spins in the first flush of the panel without a display backend), and the QEMU monitor on
--monitor-port; --no-graphics is for images without a screen. A step like
"screen: main=!!python qemu_shot.py 5567 main.png" then takes a snapshot of the panel (see qemu_shot.py).
"""

import argparse
import os
import shutil
import socket
import subprocess
import sys
import time


def find_qemu() -> str:
    """Espressif's QEMU fork: `--qemu`, else the RH_FW_QEMU environment variable, else `qemu-system-xtensa` on PATH."""
    path = os.environ.get("RH_FW_QEMU") or shutil.which("qemu-system-xtensa")

    if not path:
        raise SystemExit("qemu-system-xtensa not found: put Espressif's QEMU on PATH, set RH_FW_QEMU to its full path, or pass --qemu")

    return path


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--image", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument("--until", default=None)
    parser.add_argument("--until-file", default=None)
    parser.add_argument("--step", action="append", default=[])
    parser.add_argument("--port", type=int, default=5566)
    parser.add_argument("--qemu", default=None, help="path of qemu-system-xtensa (default: RH_FW_QEMU or PATH)")
    parser.add_argument("--no-graphics", action="store_true")
    parser.add_argument("--monitor-port", type=int, default=5567)
    # --hostfwd 8080:80 reaches the guest's port 80 (the setup portal) as 127.0.0.1:8080 on the host.
    parser.add_argument("--hostfwd", action="append", default=[], metavar="HOST:GUEST")
    args = parser.parse_args()
    args.graphics = not args.no_graphics
    args.qemu = args.qemu or find_qemu()

    steps = [tuple(step.split("=", 1)) for step in args.step]
    display = (
        ["-display", "sdl", "-monitor", f"tcp:127.0.0.1:{args.monitor_port},server,nowait"]
        if args.graphics else ["-display", "none", "-monitor", "none"]
    )
    qemu = subprocess.Popen(
        [
            args.qemu, *display,
            "-serial", f"tcp:127.0.0.1:{args.port},server=on,wait=on",
            "-machine", "esp32s3,graphics=on" if args.graphics else "esp32s3", "-m", "8M",
            "-global", "driver=ssi_psram,property=is_octal,value=true",
            "-nic", "user,model=open_eth" + "".join(
                f",hostfwd=tcp:127.0.0.1:{host}-:{guest}" for host, guest in (f.split(":") for f in args.hostfwd)
            ),
            "-drive", f"file={args.image},if=mtd,format=raw",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        env={**os.environ, "SDL_VIDEODRIVER": "dummy"} if args.graphics else None,
    )
    code = 1

    try:
        deadline = time.time() + args.timeout
        sock = None

        while sock is None:
            try:
                sock = socket.create_connection(("127.0.0.1", args.port), timeout=1)
            except OSError:
                if qemu.poll() is not None or time.time() > deadline:
                    print("cannot reach the QEMU serial port", file=sys.stderr)
                    return 1
                time.sleep(0.2)

        sock.settimeout(0.5)
        pending = b""
        window = ""

        with open(args.log, "w", encoding="utf-8", errors="replace") as log:
            while time.time() < deadline and qemu.poll() is None:
                if args.until_file and os.path.exists(args.until_file):
                    code = 0
                    break

                try:
                    data = sock.recv(4096)
                except socket.timeout:
                    continue

                if not data:
                    break

                pending += data
                *lines, pending = pending.split(b"\n")

                for raw in lines:
                    line = raw.decode("utf-8", errors="replace").rstrip("\r")
                    log.write(line + "\n")
                    log.flush()
                    window += line + "\n"

                    if steps and steps[0][0] in window:
                        _, command = steps.pop(0)
                        window = ""

                        if command.startswith("!!"):
                            subprocess.run(command[2:], shell=True)
                        elif command.startswith("!"):
                            subprocess.Popen(command[1:], shell=True)
                        else:
                            sock.sendall(command.encode() + b"\n")

                    if args.until and args.until in line:
                        code = 0
                        deadline = 0
    finally:
        qemu.kill()

    return code if (args.until or args.until_file) else 0


if __name__ == "__main__":
    sys.exit(main())
