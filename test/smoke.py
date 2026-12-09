"""Smoke test on any project: opens a few Java files and reports their errors.

usage: python smoke.py <project-root> <seconds> <file.java>... -- <server command...>

Prints the error count of each file at its first diagnostics (before the background build
finishes) and at the end (after it), with the first errors, so false errors stand out.
"""
import sys
import time
from pathlib import Path

from lsp_client import Client


def main():
    sep = sys.argv.index("--")
    root, seconds, *files = sys.argv[1:sep]
    cmd = sys.argv[sep + 1:]
    root = Path(root)
    c = Client(cmd, str(root))
    t0 = time.time()
    c.request("initialize", {"processId": None, "rootUri": root.as_uri(), "capabilities": {}}, timeout=120)
    c.notify("initialized", {})
    uris = []
    for f in files:
        p = (root / f).resolve()
        uris.append(p.as_uri())
        c.notify("textDocument/didOpen", {"textDocument": {"uri": p.as_uri(), "languageId": "java", "version": 1,
                                                           "text": p.read_text(encoding="utf-8")}})
    time.sleep(float(seconds))
    for uri in uris:
        pubs = [(t, n["params"]["diagnostics"]) for t, n in c.notifications
                if n.get("method") == "textDocument/publishDiagnostics" and n["params"]["uri"].lower() == uri.lower()]
        if not pubs:
            print(f"NO DIAGNOSTICS {uri}")
            continue
        errs = lambda d: [x for x in d if x.get("severity") == 1]
        first, last = errs(pubs[0][1]), errs(pubs[-1][1])
        print(f"{Path(uri).name}: first {len(first)} errors at {pubs[0][0] - t0:.1f}s, last {len(last)} errors "
              f"({len(pubs)} publishes)")
        for x in (last or first)[:3]:
            print(f"    line {x['range']['start']['line'] + 1}: {x['message'][:140]}")
    try:
        c.request("shutdown", None, timeout=20)
        c.notify("exit", None)
    except Exception:
        c.p.kill()


if __name__ == "__main__":
    main()
