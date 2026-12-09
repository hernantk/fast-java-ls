"""Differential diagnostics: plants known mistakes in real files and compares two servers.

  python mutants.py run <project> <files> <out.json> -- <server command...>
  python mutants.py compare <reference.json> <candidate.json>

`run` picks <files> files of the project (deterministic), makes one mutant per kind that
applies to each file, opens each mutant (only in the server, the files are never written)
and records the diagnostics of the mutant and of the original text. `compare` reports, per
kind, how many planted problems the candidate also reports (by line and severity), and
every diagnostic of the candidate on a line where the reference has none (false reports).
"""
import json
import random
import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from lsp_client import Client  # noqa: E402

METHOD_HEADER = re.compile(r"^([ \t]*)(public|private|protected|static|final|synchronized|void|[A-Z][\w<>, ?\[\]]*\s+\w+\s*\()[^;=]*\)[ \t]*(throws [\w., ]+)?[ \t]*\{[ \t]*$", re.M)
CALL = re.compile(r"(?<=[\w)])\.([a-z]\w*)\(")
SIMPLE_CALL_2 = re.compile(r"(?<=[\w)])\.([a-z]\w*)\(([\w.\"]+), ([\w.\"]+)\)")
IMPORT = re.compile(r"^import ([\w.]+\.([A-Z]\w*));\s*$", re.M)

STATEMENTS = {
    "unknown_variable": "int zzA = undefinedVar1;",
    "unknown_method": "undefinedCall1();",
    "int_from_string": "int zzB = \"x\";",
    "string_from_int": "String zzC = 1;",
    "deprecated_call": "int zzD = new java.util.Date().getYear();",
    "divzero": "int zzE = 1 / 0;",
    "empty_if": "if (System.nanoTime() > 0);",
    "fallthrough": "switch ((int) System.nanoTime()) { case 1: System.gc(); case 2: break; default: break; }",
    "static_via_instance": "String zzF = \"\".valueOf(1);",
    "redundant_cast": "String zzG = (String) \"x\";",
    "unknown_member_of_jdk": "String zzH = \"x\".noSuchMethod1();",
    "wrong_arity_jdk": "String zzI = \"x\".substring();",
    "unreachable": "while (System.nanoTime() > 0) { break; System.gc(); }",
    "abstract_new": "Runnable zzK = new Runnable();",
    "final_assign": "final int zzL = 1; zzL = 2;",
    "argument_mismatch": "String zzN = \"x\".repeat(\"y\");",
    "checked_exception": "Thread.sleep(1);",
    "checked_ctor": "java.io.Reader zzR = new java.io.FileReader(\"x\");",
    "duplicate_local": "int zzD = 1; int zzD = 2;",
}


def mutants(text):
    out = []
    m = METHOD_HEADER.search(text)
    if m and "interface " not in text[: m.start()].split("{")[0]:
        at = m.end() + 1
        indent = m.group(1) + "    "
        line = text.count("\n", 0, at)
        for kind, stmt in STATEMENTS.items():
            out.append((kind, line, 1, text[:at] + indent + stmt + "\n" + text[at:]))
        # a member right before the method
        hs = m.start()
        out.append(("missing_return", line - 1, 1, text[:hs] + m.group(1) + "int zzMissing() { System.gc(); }\n" + text[hs:]))
    calls = [c for c in CALL.finditer(text) if not text[text.rfind("\n", 0, c.start()):c.start()].lstrip().startswith(("*", "//", "import", "package", "@"))]
    if calls:
        c = calls[len(calls) // 2]
        out.append(("renamed_method", text.count("\n", 0, c.start()), 0, text[:c.start(1)] + c.group(1) + "Zz" + text[c.end(1):]))
    two = list(SIMPLE_CALL_2.finditer(text))
    if two:
        c = two[0]
        out.append(("dropped_argument", text.count("\n", 0, c.start()), 0, text[:c.start(2)] + c.group(2) + ")" + text[c.end():]))
    imports = list(IMPORT.finditer(text))
    rest = text[imports[-1].end():] if imports else ""
    used = [i for i in imports if re.search(r"\b" + re.escape(i.group(2)) + r"\b", rest)]
    if used:
        i = used[0]
        # deleting the import line shifts later lines up by one
        out.append(("deleted_import", text.count("\n", 0, i.start()), -1, text[:i.start()] + text[i.end() + 1:]))
    if imports:
        at = imports[0].start()
        out.append(("unused_import", text.count("\n", 0, at), 1, text[:at] + "import java.util.BitSet;\n" + text[at:]))
    return out


def run(root, nfiles, out_path, cmd):
    root = Path(root).resolve()
    files = sorted(p for p in root.rglob("*.java") if "target" not in p.parts and "test" not in p.relative_to(root).parts[:2])
    random.Random(7).shuffle(files)
    files = files[:nfiles]
    c = Client(cmd, str(root))
    c.request("initialize", {"processId": None, "rootUri": root.as_uri(), "capabilities": {}}, timeout=300)
    c.notify("initialized", {})
    result = []
    for f in files:
        text = f.read_text(encoding="utf-8")
        uri = f.as_uri()
        cases = [("original", -1, 0, text)] + mutants(text)
        start = time.time()
        c.notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}})
        c.wait_diagnostics(uri, start, timeout=300, version=1)
        version = 1
        for kind, line, delta, t in cases:
            version += 1
            start = time.time()
            c.notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": t}]})
            diags, _ = c.wait_diagnostics(uri, start, timeout=300, version=version)
            result.append({"file": f.relative_to(root).as_posix(), "kind": kind, "line": line, "delta": delta,
                           "diagnostics": [{"line": d["range"]["start"]["line"], "severity": d.get("severity"), "code": d.get("code"),
                                            "message": d["message"].splitlines()[0]} for d in diags or []]})
        c.notify("textDocument/didClose", {"textDocument": {"uri": uri}})
        print(f.name, len(cases), file=sys.stderr)
    Path(out_path).write_text(json.dumps(result, indent=0), encoding="utf-8")
    c.request("shutdown", None)
    c.notify("exit", None)


def compare(ref_path, cand_path):
    ref = {(r["file"], r["kind"]): r for r in json.loads(Path(ref_path).read_text(encoding="utf-8"))}
    cand = {(r["file"], r["kind"]): r for r in json.loads(Path(cand_path).read_text(encoding="utf-8"))}

    def lines(r):
        return {(d["line"], d["severity"] if d["severity"] in (1, 2) else 4) for d in r["diagnostics"] if d["severity"] in (1, 2, 4)}

    per_kind = {}
    false_reports = []
    for key, r in ref.items():
        c = cand.get(key)
        if c is None:
            continue
        kind = key[1]
        ref_l, cand_l = lines(r), lines(c)
        if kind != "original":
            orig = ref.get((key[0], "original"))
            at, delta = r["line"], r["delta"]
            base = {(l + delta if l >= at + (1 if delta < 0 else 0) else l, s) for l, s in lines(orig)} if orig else set()
            planted = ref_l - base
            k = per_kind.setdefault(kind, [0, 0, 0])
            if planted:
                k[0] += 1
                if planted & cand_l:
                    k[1] += 1
            elif cand_l - base:
                k[2] += 1
        ref_lines = {l for l, s in ref_l}
        for d in c["diagnostics"]:
            if d["severity"] in (1, 2) and d["line"] not in ref_lines:
                false_reports.append((key[0].rsplit("/", 1)[-1], kind, d["line"] + 1, d["severity"], d["code"], d["message"]))
    print(f"{'kind':24s} reference  candidate-found  candidate-only")
    tot = [0, 0]
    for kind, (n, found, extra) in sorted(per_kind.items()):
        tot[0] += n
        tot[1] += found
        print(f"{kind:24s} {n:9d}  {found:15d}  {extra:14d}")
    print(f"total: {tot[1]}/{tot[0]} planted problems found ({100 * tot[1] / max(1, tot[0]):.0f}%)")
    print(f"{len(false_reports)} candidate errors/warnings on lines where the reference has none:")
    for f in false_reports[:40]:
        print("  ", *f)


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[0] == "run":
        sep = a.index("--")
        run(a[1], int(a[2]), a[3], a[sep + 1:])
    else:
        compare(a[1], a[2])
