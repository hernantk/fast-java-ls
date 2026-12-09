"""End-to-end feature test on a Lombok file (AuthService.java of the sample project in test/sample).

usage: python test_features.py <server command...>

FJLS_TEST_ROOT and FJLS_TEST_FILE point it at another project and file with the same shape.
"""
import os
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from lsp_client import Client, pos  # noqa: E402

ROOT = Path(os.environ.get("FJLS_TEST_ROOT", Path(__file__).parent / "sample")).resolve()
FILE = ROOT / os.environ.get("FJLS_TEST_FILE", "src/main/java/com/example/shop/auth/usecase/AuthService.java")

fails = []


def check(name, ok, info=""):
    print(("PASS " if ok else "FAIL ") + name + (f"  [{info}]" if info else ""))
    if not ok:
        fails.append(name)


def main():
    cmd = sys.argv[1:]
    text = FILE.read_text(encoding="utf-8")
    uri = FILE.as_uri()
    t0 = time.time()
    c = Client(cmd, str(ROOT))
    res, ms = c.request("initialize", {"processId": None, "rootUri": ROOT.as_uri(), "capabilities": {
        "textDocument": {"completion": {"completionItem": {"snippetSupport": True}}}}})
    print(f"initialize {ms:.0f}ms")
    c.notify("initialized", {})
    c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}})
    diags, t = c.wait_diagnostics(uri, t0)
    errors = [d for d in diags if d["severity"] == 1]
    print(f"first diagnostics {(t - t0) * 1000:.0f}ms after start: {len(diags)} ({len(errors)} errors)")
    for d in errors[:5]:
        print("    ", d["range"]["start"], d["message"][:120])
    check("no false errors (Lombok @Slf4j/@Getter)", not errors)

    r, ms = c.request("textDocument/hover", {"textDocument": {"uri": uri}, "position": pos(text, "log.warn", 1)})
    v = (r or {}).get("contents", {}).get("value", "")
    check("hover on Lombok log field", "Logger" in v, f"{ms:.0f}ms {v[:80]!r}")

    p = pos(text, "user.getId()", 5)
    r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": p})
    labels = [i["label"] for i in r["items"]]
    check("completion after `user.` has Lombok getter getId", "getId" in labels, f"{ms:.0f}ms {len(labels)} items")

    r, ms = c.request("textDocument/definition", {"textDocument": {"uri": uri}, "position": pos(text, "user.getId()", 6)})
    check("definition of getId -> AppUser", bool(r) and "AppUser" in r[0]["uri"], f"{ms:.0f}ms {r[0]['uri'][-40:] if r else r}")

    r, ms = c.request("textDocument/definition", {"textDocument": {"uri": uri}, "position": pos(text, "UUID", 1)})
    check("definition of JDK UUID -> src.zip", bool(r) and "UUID.java" in r[0]["uri"], f"{ms:.0f}ms")

    r, ms = c.request("textDocument/hover", {"textDocument": {"uri": uri}, "position": pos(text, "UUID", 1)})
    v = (r or {}).get("contents", {}).get("value", "")
    check("hover JDK class has javadoc", "immutable" in v.lower() or "universally" in v.lower(), f"{ms:.0f}ms")

    r, ms = c.request("textDocument/signatureHelp", {"textDocument": {"uri": uri}, "position": pos(text, 'log.info("Login: user={}", ', 27)})
    check("signature help in log.info(", bool(r) and r["signatures"], f"{ms:.0f}ms active={r and r.get('activeParameter')}")

    r, ms = c.request("textDocument/references", {"textDocument": {"uri": uri}, "position": pos(text, "public Session login", 16),
                                                  "context": {"includeDeclaration": False}})
    check("references of login()", r is not None and len(r) >= 1, f"{ms:.0f}ms {len(r or [])} refs")

    r, ms = c.request("textDocument/documentSymbol", {"textDocument": {"uri": uri}})
    check("document symbols", bool(r) and r[0]["name"] == "AuthService", f"{ms:.0f}ms {len(r[0].get('children', [])) if r else 0} members")

    # ---- edits: incomplete code, error, quick fix
    i = text.index("        log.info(\"Login: user={}\"")
    edited = text[:i] + "        user.\n" + text[i:]
    c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": edited}]})
    r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": pos(edited, "        user.\n", 13)})
    labels = [i["label"] for i in r["items"]]
    check("completion on incomplete `user.` line", "getEmail" in labels or "getId" in labels, f"{ms:.0f}ms {len(labels)} items")

    times = []
    for _ in range(10):
        r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": pos(edited, "        user.\n", 13)})
        times.append(ms)
    check("repeated `user.` completion keeps answering", any(i["label"] == "getId" for i in r["items"]))

    edited_log = text[:i] + "        log.\n" + text[i:]
    c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": 20}, "contentChanges": [{"text": edited_log}]})
    r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": pos(edited_log, "        log.\n", 12)})
    labels = [i["label"] for i in r["items"]]
    check("completion on `log.` (Lombok @Slf4j field of this file)", "info" in labels, f"{ms:.0f}ms {len(labels)} items")
    print(f"member completion `user.` latency: median {statistics.median(times):.0f}ms, min {min(times):.0f}ms")

    edited2 = text[:i] + "        Fooo x = null;\n        ArrayList<String> l = null;\n" + text[i:]
    t1 = time.time()
    c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": 3}, "contentChanges": [{"text": edited2}]})
    diags, t = c.wait_diagnostics(uri, t1)
    errs = [d for d in diags if d["severity"] == 1]
    check("diagnostics after edit report unknown types", len(errs) >= 2, f"{(t - t1) * 1000:.0f}ms incl. 250ms debounce, {len(errs)} errors")
    al = [d for d in errs if "ArrayList" in edited2.splitlines()[d["range"]["start"]["line"]]]
    if al:
        r, ms = c.request("textDocument/codeAction", {"textDocument": {"uri": uri}, "range": al[0]["range"], "context": {"diagnostics": [al[0]]}})
        titles = [a["title"] for a in r]
        check("quick fix imports java.util.ArrayList", any("java.util.ArrayList" in t for t in titles), f"{ms:.0f}ms {titles[:3]}")

    # ---- latency: identifier completion with auto-import, repeated
    edited3 = text[:i] + "        Opti\n" + text[i:]
    c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": 4}, "contentChanges": [{"text": edited3}]})
    times = []
    for _ in range(15):
        r, ms = c.request("textDocument/completion", {"textDocument": {"uri": uri}, "position": pos(edited3, "        Opti\n", 12)})
        times.append(ms)
    opt = [i for i in r["items"] if i["label"] == "Optional"]
    check("completion `Opti` offers Optional", bool(opt), f"median {statistics.median(times):.0f}ms, min {min(times):.0f}ms")
    times = []
    for k in range(15):
        r, ms = c.request("textDocument/hover", {"textDocument": {"uri": uri}, "position": pos(text, "log.warn", 1)})
        times.append(ms)
    print(f"hover latency (cached compile): median {statistics.median(times):.0f}ms")

    c.request("shutdown", None)
    c.notify("exit", None)
    print("\n%d failures: %s" % (len(fails), fails))


if __name__ == "__main__":
    main()
