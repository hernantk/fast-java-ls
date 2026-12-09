"""Compares Java language servers on one file of a real project.

usage: python bench.py <label> <project-root> <java-file> <needle> -- <server command...>

Measures, from process start:
  - initialize round trip
  - time until completion after `<needle>` first lists a member (the server is useful)
  - median latency of completion, hover and definition once warm
  - resident memory of the server process tree once warm
The file is never written: edits only go to the server.
"""
import json
import os
import statistics
import sys
import time
from pathlib import Path

import psutil

from lsp_client import Client, pos


def tree_rss(pid):
    try:
        p = psutil.Process(pid)
        procs = [p] + p.children(recursive=True)
        return sum(x.memory_info().rss for x in procs if x.is_running()) / (1024 * 1024)
    except psutil.Error:
        return float("nan")


def java_pid(pid):
    try:
        procs = [psutil.Process(pid)] + psutil.Process(pid).children(recursive=True)
        return next((p.pid for p in procs if p.name().lower().startswith("java")), None)
    except psutil.Error:
        return None


def live_heap_mb(pid):
    """Heap still used after a full GC (jcmd GC.run, then GC.heap_info), or None."""
    jp = java_pid(pid)
    jcmd = os.environ.get("BENCH_JCMD")
    if not jp or not jcmd:
        return None
    import re
    import subprocess
    subprocess.run([jcmd, str(jp), "GC.run"], capture_output=True, timeout=60)
    info = subprocess.run([jcmd, str(jp), "GC.heap_info"], capture_output=True, text=True, timeout=60).stdout
    if os.environ.get("BENCH_NMT"):
        nmt = subprocess.run([jcmd, str(jp), "VM.native_memory", "summary"], capture_output=True, text=True, timeout=60).stdout
        Path(os.environ["BENCH_NMT"]).write_text(info + "\n" + nmt, encoding="utf-8")
    # G1: "garbage-first heap total 123K, used 45K"; Serial: one "used" per generation
    used = [int(x) for x in re.findall(r"used (\d+)K", info)]
    m = re.search(r"used (\d+)K", info)
    if used and "garbage-first" not in info:
        return round(sum(used[:2]) / 1024)
    return round(int(m.group(1)) / 1024) if m else None


peak = [0.0]


def watch_peak(pid):
    while True:
        r = tree_rss(pid)
        if r == r:  # not NaN
            peak[0] = max(peak[0], r)
        time.sleep(0.25)


def main():
    sep = sys.argv.index("--")
    label, root, file, needle = sys.argv[1:sep]
    cmd = sys.argv[sep + 1:]
    root, file = Path(root), Path(file)
    text = file.read_text(encoding="utf-8")
    uri = file.as_uri()

    t0 = time.time()
    c = Client(cmd, str(root))
    import threading
    threading.Thread(target=watch_peak, args=(c.p.pid,), daemon=True).start()
    caps = {"textDocument": {"completion": {"completionItem": {"snippetSupport": True}},
                             "hover": {"contentFormat": ["markdown", "plaintext"]},
                             "publishDiagnostics": {}},
            "workspace": {"configuration": True, "workspaceFolders": True}}
    # BENCH_SERVER=<name> uses that server's initialization-options from the IDE's java.toml
    # (for jdtls: no Eclipse metadata files written into the project).
    init_options = None
    if os.environ.get("BENCH_SERVER"):
        import tomllib
        toml = Path(os.environ["APPDATA"]) / "ai.l0ng.openidea" / "languages" / "java.toml"
        for s in tomllib.loads(toml.read_text(encoding="utf-8"))["language-servers"]:
            if s["name"] == os.environ["BENCH_SERVER"]:
                init_options = s.get("initialization-options")
        assert init_options is not None, "no initialization-options for " + os.environ["BENCH_SERVER"]
    _, init_ms = c.request("initialize", {"processId": None, "rootUri": root.as_uri(),
                                          "initializationOptions": init_options,
                                          "workspaceFolders": [{"uri": root.as_uri(), "name": root.name}],
                                          "capabilities": caps}, timeout=300)
    c.notify("initialized", {})
    c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}})

    # edit: a bare `needle` line at the start of the first method body that uses it
    i = text.index(needle)
    i = text.rfind("\n", 0, i) + 1
    edited = text[:i] + "        " + needle + "\n" + text[i:]
    c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": 2},
                                        "contentChanges": [{"text": edited}]})
    cpos = pos(edited, "        " + needle + "\n", 8 + len(needle))

    def complete():
        r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": cpos}, timeout=300)
        items = r.get("items", []) if isinstance(r, dict) else (r or [])
        return items, ms

    useful = None
    deadline = time.time() + 600
    while time.time() < deadline:
        items, _ = complete()
        if len(items) > 3:
            useful = time.time() - t0
            break
        time.sleep(0.5)

    comp = [complete()[1] for _ in range(10)]
    hpos = pos(edited, "        " + needle + "\n", 9)
    hov_results = [c.request("textDocument/hover", {"textDocument": {"uri": uri}, "position": hpos}) for _ in range(10)]
    dfn_results = [c.request("textDocument/definition", {"textDocument": {"uri": uri}, "position": hpos}) for _ in range(10)]
    hov = [ms for _, ms in hov_results]
    dfn = [ms for _, ms in dfn_results]
    labels = [i.get("label", "") for i in complete()[0]]
    checks = {
        "completion_has_getId": any(l.startswith("getId") for l in labels),  # Lombok getter
        "hover_ok": all(isinstance(r, dict) and r.get("contents") for r, _ in hov_results),
        "definition_ok": all(isinstance(r, (list, dict)) and r and "code" not in r for r, _ in dfn_results),
    }
    # a references search touches many files: closer to a real session than one file
    rpos = pos(edited, "        " + needle + "\n", 9)
    refs, refs_ms = c.request("textDocument/references", {"textDocument": {"uri": uri}, "position": rpos,
                                                         "context": {"includeDeclaration": True}}, timeout=300)
    time.sleep(float(os.environ.get("BENCH_SETTLE", "20")))
    rss = tree_rss(c.p.pid)
    live = live_heap_mb(c.p.pid)

    out = {
        "server": label,
        "initialize_ms": round(init_ms),
        "first_useful_completion_s": round(useful, 1) if useful else None,
        "completion_median_ms": round(statistics.median(comp)),
        "hover_median_ms": round(statistics.median(hov)),
        "definition_median_ms": round(statistics.median(dfn)),
        "references_ms": round(refs_ms),
        "rss_mb": round(rss),
        "peak_rss_mb": round(peak[0]),
        "live_heap_mb": live,
        "completion_items": len(labels),
        **checks,
    }
    print(json.dumps(out))
    try:
        c.request("shutdown", None, timeout=20)
        c.notify("exit", None)
        c.p.wait(20)
    except Exception:
        c.p.kill()


if __name__ == "__main__":
    main()
