"""Serves a folder with `manifest.json`, `manifest.json.sig` and the firmware images over plain HTTP, for the OTA
scenarios in QEMU (the guest reaches the host as 10.0.2.2).

  python ota_serve.py --dir <site dir> --port 18099 [--cut-at 100000]

--cut-at N: files ending in `.bin` announce their full Content-Length, send N bytes and close the connection, the way
a dropped link does. Requests are logged to stdout without the client address.
"""

import argparse
import functools
import http.server
import os


class Handler(http.server.SimpleHTTPRequestHandler):
    cut_at = None

    def log_message(self, fmt, *args):
        print("OTA_HTTP", fmt % args, flush=True)

    def do_GET(self):
        path = self.translate_path(self.path)

        if self.cut_at is None or not path.endswith(".bin") or not os.path.isfile(path):
            return super().do_GET()

        size = os.path.getsize(path)

        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(size))
        self.end_headers()

        with open(path, "rb") as file:
            self.wfile.write(file.read(self.cut_at))

        self.wfile.flush()
        self.close_connection = True


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", required=True)
    parser.add_argument("--port", type=int, default=18099)
    parser.add_argument("--cut-at", type=int)
    args = parser.parse_args()

    Handler.cut_at = args.cut_at
    handler = functools.partial(Handler, directory=args.dir)

    print("OTA_SERVE_READY", flush=True)
    http.server.ThreadingHTTPServer(("0.0.0.0", args.port), handler).serve_forever()


if __name__ == "__main__":
    main()
