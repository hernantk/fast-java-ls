"""Hovers every identifier of the lines that contain a text, to see what resolves.

usage: python probe.py <project> <file under it> <text> [<text>...] -- <server command...>
"""
import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from lsp_client import Client  # noqa: E402


def main():
    args = sys.argv[1:]
    sep = args.index("--")
    root, rel, needles, cmd = Path(args[0]).resolve(), args[1], args[2:sep], args[sep + 1:]
    f = root / rel if (root / rel).exists() else next(root.rglob(rel))
    text = f.read_text(encoding="utf-8")
    c = Client(cmd, str(root))
    c.request("initialize", {"processId": None, "rootUri": root.as_uri(), "capabilities": {}})
    c.notify("initialized", {})
    t = time.time()
    c.notify("textDocument/didOpen", {"textDocument": {"uri": f.as_uri(), "languageId": "java", "version": 1, "text": text}})
    c.wait_diagnostics(f.as_uri(), t)
    lines = text.splitlines()
    for needle in needles:
        for ln, line in enumerate(lines):
            if needle not in line:
                continue
            print(f"--- {ln + 1}: {line.strip()[:140]}")
            for m in re.finditer(r"[A-Za-z_]\w*", line):
                r, _ = c.request("textDocument/hover", {"textDocument": {"uri": f.as_uri()}, "position": {"line": ln, "character": m.start()}})
                v = (r or {}).get("contents", {}).get("value", "") if isinstance(r, dict) else ""
                v = v.replace("```java\n", "").split("```")[0].strip().replace("\n", " | ")
                print(f"   {m.group(0):24s} {v[:150] if v else '-'}")
            break
    c.request("shutdown", None)
    c.notify("exit", None)


if __name__ == "__main__":
    main()
