"""Incremental build test on a throwaway copy of a project (the original is only read).

usage: python test_incremental.py <work-dir> -- <server command...>   (copies test/sample)

Session 1 builds the copy from scratch. Then one file is edited (a new method), one deleted and
one added (with a nested class). Session 2 must build incrementally, see the new method in
completion, drop the deleted file's classes and add the new ones. Session 3 must find the build
up to date. Prints peak memory of each session.
"""
import os
import re
import shutil
import sys
import threading
import time
from pathlib import Path

import psutil

from lsp_client import Client, pos

SAMPLE = Path(__file__).parent / "sample"
EDITED = "src/main/java/com/example/shop/auth/entity/AppUser.java"
DELETED = "src/main/java/com/example/shop/catalog/dto/ProductDtos.java"
ADDED = "src/main/java/com/example/shop/auth/FjlsProbe.java"
USER = "src/main/java/com/example/shop/auth/usecase/AuthService.java"

failures = []


def check(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (f"  [{detail}]" if detail else ""))
    if not ok:
        failures.append(name)


def rss(pid):
    try:
        p = psutil.Process(pid)
        return sum(x.memory_info().rss for x in [p] + p.children(recursive=True)) / 2**20
    except psutil.Error:
        return 0


def session(cmd, root, log, wait_for, timeout=240, then=None):
    """Runs the server until `wait_for` appears in its log; returns (peak MB, log text, then())."""
    log.write_text("", encoding="utf-8")
    os.environ["LSP_STDERR"] = str(log)
    c = Client(cmd, str(root))
    peak = [0.0]
    stop = []

    def watch():
        while not stop:
            peak[0] = max(peak[0], rss(c.p.pid))
            time.sleep(0.2)

    threading.Thread(target=watch, daemon=True).start()
    c.request("initialize", {"processId": None, "rootUri": root.as_uri(), "capabilities": {}}, timeout=120)
    c.notify("initialized", {})
    deadline = time.time() + timeout
    text = ""
    while time.time() < deadline:
        text = log.read_text(encoding="utf-8", errors="replace")
        if re.search(wait_for, text):
            break
        time.sleep(0.5)
    time.sleep(2)  # let the analysis thread apply the build
    result = then(c) if then else None
    stop.append(1)
    try:
        c.request("shutdown", None, timeout=20)
        c.notify("exit", None)
        c.p.wait(20)
    except Exception:
        c.p.kill()
    return peak[0], log.read_text(encoding="utf-8", errors="replace"), result


def main():
    sep = sys.argv.index("--")
    src, work = SAMPLE, Path(sys.argv[1])
    cmd = sys.argv[sep + 1:]
    root = work / "proj"
    cache = work / "cache"
    shutil.rmtree(work, ignore_errors=True)
    root.mkdir(parents=True)
    for name in ["src", ".mvn", "pom.xml", "mvnw", "mvnw.cmd"]:
        s = src / name
        if s.is_dir():
            shutil.copytree(s, root / name)
        elif s.exists():
            shutil.copy2(s, root / name)
    os.environ["FJLS_CACHE"] = str(cache)

    peak1, log1, _ = session(cmd, root, work / "s1.log", r"build \d+: \d+ files")
    m = re.search(r"build (\d+): (\d+) files in (\d+)ms", log1)
    check("session 1: full build", m is not None, m.group(0) if m else log1[-300:])
    gen = m.group(1) if m else "1"
    classes = next(cache.glob("projects/*")) / f"classes-{gen}"
    check("deleted file's classes exist before", any(classes.rglob("ProductDtos*.class")))

    # edit, delete, add
    edited = root / EDITED
    t = edited.read_text(encoding="utf-8")
    i = t.rindex("}")
    edited.write_text(t[:i] + "    public String fjlsProbeMethod() { return \"x\"; }\n}\n", encoding="utf-8")
    (root / DELETED).unlink()
    (root / ADDED).write_text("package com.example.shop.auth;\n\npublic class FjlsProbe {\n"
                              "    public static class Inner {}\n}\n", encoding="utf-8")
    time.sleep(1.1)

    def complete(c):
        f = root / USER
        text = f.read_text(encoding="utf-8")
        uri = f.as_uri()
        i = text.index("user.")
        i = text.rfind("\n", 0, i) + 1
        edited_text = text[:i] + "        user.\n" + text[i:]
        c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": edited_text}})
        r, _ = c.request("textDocument/completion", {"textDocument": {"uri": uri},
                                                      "position": pos(edited_text, "        user.\n", 13)})
        return [x["label"] for x in (r.get("items", []) if isinstance(r, dict) else r or [])]

    peak2, log2, labels = session(cmd, root, work / "s2.log", r"incremental build|build \d+: \d+ files", then=complete)
    m2 = re.search(r"incremental build \d+: (\d+) changed, (\d+) deleted in (\d+)ms.*", log2)
    check("session 2: incremental build", m2 is not None and m2.group(1) == "2" and m2.group(2) == "1",
          m2.group(0) if m2 else log2[-400:])
    check("completion sees the new method of the edited class", any(l.startswith("fjlsProbeMethod") for l in labels),
          f"{len(labels)} items")
    check("deleted file's classes are gone", not any(classes.rglob("ProductDtos*.class")))
    check("added file's classes exist", (classes / "com/example/shop/auth/FjlsProbe.class").exists()
          and (classes / "com/example/shop/auth/FjlsProbe$Inner.class").exists())
    check("no scratch folder left", not (next(cache.glob("projects/*")) / "incremental").exists())

    peak3, log3, _ = session(cmd, root, work / "s3.log", r"is up to date|build \d+", timeout=120)
    check("session 3: up to date", "is up to date" in log3)

    print(f"peak RSS: full build {peak1:.0f} MB, incremental {peak2:.0f} MB, up to date {peak3:.0f} MB")
    print(f"{len(failures)} failures: {failures}")
    shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
