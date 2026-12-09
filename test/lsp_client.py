"""Scripted LSP client: drives a Java language server over stdio and times each answer.

usage: python lsp_client.py <project-root> <java-file> -- <server command...>
"""
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path


class Client:
    def __init__(self, cmd, cwd):
        self.p = subprocess.Popen(cmd, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(os.environ["LSP_STDERR"], "a") if os.environ.get("LSP_STDERR") else open(os.devnull, "w") if os.environ.get("QUIET") else None)
        self.next_id = 0
        self.responses = {}
        self.notifications = []
        self.cv = threading.Condition()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        f = self.p.stdout
        while True:
            headers = {}
            while True:
                line = f.readline()
                if not line:
                    return
                line = line.decode("ascii").strip()
                if not line:
                    break
                k, v = line.split(":", 1)
                headers[k.lower()] = v.strip()
            body = json.loads(f.read(int(headers["content-length"])).decode("utf-8"))
            with self.cv:
                if "id" in body and "method" not in body:
                    self.responses[body["id"]] = body
                elif "id" in body and "method" in body:
                    # server -> client request: answer with null (one per item for configuration)
                    result = None
                    if body["method"] == "workspace/configuration":
                        result = [None] * len(body.get("params", {}).get("items", []))
                    self._send({"jsonrpc": "2.0", "id": body["id"], "result": result})
                else:
                    self.notifications.append((time.time(), body))
                self.cv.notify_all()

    def _send(self, msg):
        data = json.dumps(msg).encode("utf-8")
        self.p.stdin.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)
        self.p.stdin.flush()

    def request(self, method, params, timeout=120):
        self.next_id += 1
        i = self.next_id
        t0 = time.time()
        self._send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        with self.cv:
            ok = self.cv.wait_for(lambda: i in self.responses, timeout)
        if not ok:
            raise TimeoutError(method)
        r = self.responses.pop(i)
        return r.get("result", r.get("error")), (time.time() - t0) * 1000

    def notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def wait_diagnostics(self, uri, after, timeout=180, version=None):
        """The first diagnostics for `uri` published after `after` (and for `version`, if given)."""
        def match(t, n):
            return (t >= after and n.get("method") == "textDocument/publishDiagnostics"
                    and n["params"]["uri"].lower() == uri.lower()
                    and (version is None or n["params"].get("version") == version))
        with self.cv:
            ok = self.cv.wait_for(lambda: any(match(t, n) for t, n in self.notifications), timeout)
            if not ok:
                return None, None
            for t, n in self.notifications:
                if match(t, n):
                    return n["params"]["diagnostics"], t
        return None, None


def pos(text, needle, delta=0, nth=0):
    i = -1
    for _ in range(nth + 1):
        i = text.index(needle, i + 1)
    i += delta
    line = text.count("\n", 0, i)
    col = i - (text.rfind("\n", 0, i) + 1)
    return {"line": line, "character": col}


def main():
    sep = sys.argv.index("--")
    root, file = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    cmd = sys.argv[sep + 1:]
    uri = file.as_uri()
    text = file.read_text(encoding="utf-8")
    t0 = time.time()
    c = Client(cmd, str(root))
    res, ms = c.request("initialize", {"processId": os.getpid(), "rootUri": root.as_uri(), "capabilities": {
        "textDocument": {"completion": {"completionItem": {"snippetSupport": True}}},
        "window": {"workDoneProgress": True}}})
    print(f"initialize: {ms:.0f}ms  server={res.get('serverInfo')}")
    c.notify("initialized", {})
    t_open = time.time()
    c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}})
    diags, t = c.wait_diagnostics(uri, t_open)
    print(f"first diagnostics: {(t - t0) * 1000:.0f}ms after start, {len(diags)} items")
    for d in diags[:8]:
        print("   ", d["range"]["start"], d["severity"], d["message"][:100])
    return c, uri, text


if __name__ == "__main__":
    main()
