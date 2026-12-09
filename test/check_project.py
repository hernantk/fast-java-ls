"""Opens every Java file of a project that compiles and reports:

- errors (a compiling project should have none: every one is a false error);
- typing coverage: at each call `x.name(`, whether completion after the dot offers `name`.

usage: python check_project.py <project> [--calls N] [--dump out.json] -- <server command...>

--dump writes every call checked (file, offset, name, hit) and every diagnostic, to compare servers.
"""
import collections
import json
import os
import re
import threading
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from lsp_client import Client  # noqa: E402
from bench import tree_rss  # noqa: E402

CALL = re.compile(r"(?<=[\w)\]>])\.([a-zA-Z_]\w*)\s*\(")


def position(text, offset):
    line = text.count("\n", 0, offset)
    col = offset - (text.rfind("\n", 0, offset) + 1)
    return {"line": line, "character": len(text[offset - col:offset].encode("utf-16-le")) // 2}


def main():
    args = sys.argv[1:]
    sep = args.index("--")
    opts, cmd = args[:sep], args[sep + 1:]
    root = Path(opts[0]).resolve()
    calls_per_file = int(opts[opts.index("--calls") + 1]) if "--calls" in opts else 15
    dump_path = opts[opts.index("--dump") + 1] if "--dump" in opts else None
    dump = {"calls": [], "diagnostics": {}}
    files = sorted(p for p in root.rglob("*.java") if "target" not in p.parts)
    c = Client(cmd, str(root))
    c.request("initialize", {"processId": None, "rootUri": root.as_uri(), "capabilities": {}})
    c.notify("initialized", {})
    peak = [0.0]
    done = threading.Event()

    def sample():
        while not done.is_set():
            peak[0] = max(peak[0], tree_rss(c.p.pid))
            done.wait(0.2)

    threading.Thread(target=sample, daemon=True).start()
    errors = collections.Counter()
    samples = []
    hit = miss = 0
    missed = collections.Counter()
    t0 = time.time()
    for i, f in enumerate(files):
        text = f.read_text(encoding="utf-8", errors="replace")
        uri = f.as_uri()
        t = time.time()
        c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}})
        diags, _ = c.wait_diagnostics(uri, t, timeout=300)
        rel = f.relative_to(root).as_posix()
        dump["diagnostics"][rel] = [{"line": d["range"]["start"]["line"], "severity": d.get("severity"), "code": d.get("code"), "message": d["message"]} for d in diags or []]
        for d in diags or []:
            if d["severity"] == 1:
                msg = d["message"].splitlines()[0] + " " + d["message"].splitlines()[-1].strip() if "\n" in d["message"] else d["message"]
                errors[msg] += 1
                if len(samples) < 40:
                    line = text.splitlines()[d["range"]["start"]["line"]].strip()
                    samples.append(f"{f.name}:{d['range']['start']['line'] + 1}: {msg} | {line[:100]}")
        for m in list(CALL.finditer(text))[:calls_per_file]:
            dot = m.start()
            r, _ = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": position(text, dot + 1)})
            labels = {i["label"] for i in (r or {}).get("items", [])} if isinstance(r, dict) else set()
            dump["calls"].append([rel, dot, m.group(1), m.group(1) in labels])
            if m.group(1) in labels:
                hit += 1
            else:
                miss += 1
                line_start = text.rfind("\n", 0, dot) + 1
                missed[text[line_start:dot + len(m.group(0))].strip()[-70:]] += 1
        c.notify("textDocument/didClose", {"textDocument": {"uri": uri}})
    elapsed = time.time() - t0
    end_rss = tree_rss(c.p.pid)
    time.sleep(float(os.environ.get("CHECK_SETTLE", "20")))
    idle_rss = tree_rss(c.p.pid)
    done.set()
    print(f"memory: peak {peak[0]:.0f} MB, after the run {end_rss:.0f} MB, idle {idle_rss:.0f} MB")
    total = sum(errors.values())
    print(f"{len(files)} files in {elapsed:.1f}s; {total} errors")
    for msg, n in errors.most_common(15):
        print(f"  {n:4d}  {msg}")
    for s in samples:
        print("   ", s)
    print(f"typing coverage: {hit}/{hit + miss} calls ({100 * hit / max(1, hit + miss):.1f}%)")
    for s, n in missed.most_common(40):
        print(f"  miss {n:3d}  {s}")
    if dump_path:
        Path(dump_path).write_text(json.dumps(dump), encoding="utf-8")
    c.request("shutdown", None)
    c.notify("exit", None)


if __name__ == "__main__":
    main()
