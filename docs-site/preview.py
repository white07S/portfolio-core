"""Serve the built site on 127.0.0.1, under DOCS_BASE_PATH if the build had one."""

from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path

BASE = os.environ.get("DOCS_BASE_PATH", "")
PORT = int(os.environ.get("PORT", "3000"))


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *args, base, **kwargs):
        self.base = base  # set first: the parent handles the request while it is constructed
        super().__init__(*args, **kwargs)

    def send_head(self):
        if not self.path.startswith(f"{self.base}/"):
            self.send_error(404, f"the site is under {self.base}/")
            return None
        self.path = self.path.removeprefix(self.base)
        return super().send_head()


if __name__ == "__main__":
    handler = partial(Handler, base=BASE,
                      directory=Path(__file__).resolve().parent / "out")
    print(f"http://127.0.0.1:{PORT}{BASE}/")
    ThreadingHTTPServer(("127.0.0.1", PORT), handler).serve_forever()
