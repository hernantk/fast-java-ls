package fjls;

import com.sun.source.tree.BlockTree;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.ErroneousTree;
import com.sun.source.tree.IdentifierTree;
import com.sun.source.tree.ImportTree;
import com.sun.source.tree.MemberReferenceTree;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodInvocationTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.NewClassTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.tree.Scope;
import com.sun.source.util.TreePath;
import com.sun.source.util.TreePathScanner;
import com.sun.source.util.TreeScanner;

import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.PackageElement;
import javax.lang.model.element.TypeElement;
import javax.lang.model.type.ArrayType;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.type.TypeVariable;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import javax.tools.JavaFileObject;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.Function;

/** The language features, computed from javac trees on the analysis thread. */
public final class Features {
    final Analyzer an;
    final ClassIndex index;
    final Project project;
    final Sources sources;
    final Function<Path, String> openText;
    final Function<Path, String> uriOf;
    volatile boolean snippets = true;

    public Features(Analyzer an, ClassIndex index, Project project, Function<Path, String> openText, Function<Path, String> uriOf) {
        this.an = an;
        this.index = index;
        this.project = project;
        this.openText = openText;
        this.uriOf = uriOf;
        this.sources = new Sources(index, openText);
    }

    String textOf(Path p) {
        String t = openText.apply(p);
        if (t != null) return t;
        try {
            return Files.readString(p);
        } catch (Exception e) {
            return null;
        }
    }

    static final String SOURCE = "fast-java-ls";

    // ================================================================ diagnostics

    public List<Object> diagnostics(Analyzer.Compiled c) {
        List<Object> out = new ArrayList<>();
        for (Diagnostic<? extends JavaFileObject> d : c.diagnostics) {
            long s = d.getStartPosition();
            long e = d.getEndPosition();
            if (s < 0) s = d.getPosition();
            if (s < 0) {
                long line = Math.max(1, d.getLineNumber());
                s = c.lines.lineStart((int) line - 1);
                e = s;
            }
            if (e < s) e = s;
            if (e == s) {
                int x = (int) s;
                while (x < c.text.length() && Text.isIdentPart(c.text.charAt(x))) x++;
                e = x == s ? Math.min(c.text.length(), s + 1) : x;
            }
            int sev = switch (d.getKind()) {
                case ERROR -> 1;
                case WARNING, MANDATORY_WARNING -> 2;
                default -> 3;
            };
            String code = d.getCode();
            Map<String, Object> m = Json.obj("range", c.lines.range((int) s, (int) e), "severity", sev, "source", SOURCE,
                    "message", d.getMessage(null), "code", code);
            if (code != null && code.contains("deprecat")) m.put("tags", List.of(2));
            out.add(m);
        }
        for (int[] u : unusedImports(c)) {
            out.add(Json.obj("range", c.lines.range(u[0], u[1]), "severity", 4, "source", SOURCE, "message", "Unused import",
                    "code", "fjls.unused.import", "tags", List.of(1)));
        }
        return out;
    }

    /** Ranges of imports whose name never appears in the rest of the file. */
    List<int[]> unusedImports(Analyzer.Compiled c) {
        List<int[]> out = new ArrayList<>();
        if (c.unit == null || c.unit.getImports().isEmpty()) return out;
        long lastImportEnd = 0;
        for (ImportTree it : c.unit.getImports()) lastImportEnd = Math.max(lastImportEnd, Trees2.end(c, it));
        if (lastImportEnd <= 0) return out;
        String rest = c.text.substring((int) Math.min(lastImportEnd, c.text.length()));
        for (ImportTree it : c.unit.getImports()) {
            String q = it.getQualifiedIdentifier().toString();
            if (q.endsWith(".*")) continue;
            String name = q.substring(q.lastIndexOf('.') + 1);
            if (!Text.containsWord(rest, name)) {
                long s = Trees2.start(c, it), e = Trees2.end(c, it);
                if (s >= 0 && e > s) out.add(new int[] {(int) s, (int) e});
            }
        }
        return out;
    }

    // ================================================================ hover

    public Map<String, Object> hover(Analyzer.Compiled c, int offset) {
        Trees2.Ref r = Trees2.refAt(c, offset);
        if (r == null) return null;
        Element e = r.element();
        Types types = c.task.getTypes();
        TypeMirror asMember = null;
        // generic members show with the receiver's type arguments: List<String>.get -> String get(int)
        if (r.path().getLeaf() instanceof MemberSelectTree ms && (e instanceof ExecutableElement || e.getKind().isField())) {
            TypeMirror recv = c.trees.getTypeMirror(new TreePath(r.path(), ms.getExpression()));
            if (recv instanceof DeclaredType dt) {
                try {
                    asMember = types.asMemberOf(dt, e);
                } catch (IllegalArgumentException ignored) {
                }
            }
        }
        if (asMember == null && Trees2.isLocal(e)) {
            TypeMirror t = c.trees.getTypeMirror(r.path());
            if (t != null && t.getKind() != TypeKind.ERROR) asMember = t;
        }
        StringBuilder md = new StringBuilder("```java\n");
        Element owner = e.getEnclosingElement();
        if (!(e instanceof TypeElement) && !Trees2.isLocal(e) && owner instanceof TypeElement ot) md.append(ot.getQualifiedName()).append('\n');
        String mods = modifiers(e);
        md.append(mods).append(Trees2.signature(e, asMember)).append("\n```");
        String doc = javadoc(c, e);
        if (doc != null && !doc.isBlank()) md.append("\n\n---\n\n").append(doc);
        return Json.obj("contents", Json.obj("kind", "markdown", "value", md.toString()), "range", c.lines.range(r.start(), r.end()));
    }

    static String modifiers(Element e) {
        StringBuilder b = new StringBuilder();
        for (Modifier m : e.getModifiers()) {
            if (m == Modifier.PUBLIC || m == Modifier.PROTECTED || m == Modifier.PRIVATE || m == Modifier.STATIC
                    || m == Modifier.ABSTRACT || m == Modifier.FINAL || m == Modifier.DEFAULT || m == Modifier.SEALED) {
                if (e instanceof TypeElement || !Trees2.isLocal(e)) b.append(m).append(' ');
            }
        }
        return b.toString();
    }

    String javadoc(Analyzer.Compiled c, Element e) {
        if (Trees2.isLocal(e)) return null;
        TreePath decl = c.trees.getPath(e);
        if (decl != null && decl.getCompilationUnit() == c.unit) {
            long s = Trees2.start(c, decl.getLeaf());
            return s >= 0 ? Trees2.javadocBefore(c.text, (int) s) : null;
        }
        TypeElement top = Trees2.topLevel(e);
        if (top != null && c.trees.getPath(top) != null) return null; // generated into this file (Lombok): no source
        Sources.Found f = findSource(c, e);
        if (f == null) return null;
        int[] r = declarationIn(f.file(), f.text(), e);
        return r == null ? null : Trees2.javadocBefore(f.text(), r[2]);
    }

    /** Where e is declared in another file's text (parsed in a pooled context: ~15ms). */
    int[] declarationIn(Path file, String text, Element e) {
        return an.withParse(file, text, p -> Sources.findDeclaration(p, e));
    }

    Sources.Found findSource(Analyzer.Compiled c, Element e) {
        TypeElement top = Trees2.topLevel(e);
        if (top == null) return null;
        return sources.sourceOf(top, c.task.getElements());
    }

    // ================================================================ definition

    public List<Object> definition(Analyzer.Compiled c, int offset) {
        Trees2.Ref r = Trees2.refAt(c, offset);
        if (r == null) return List.of();
        Element e = r.element();
        if (e instanceof PackageElement) return List.of();
        TreePath decl = c.trees.getPath(e);
        if (decl != null && decl.getCompilationUnit() == c.unit) {
            int[] n = Trees2.declName(c, decl.getLeaf());
            if (n == null) {
                long s = Trees2.start(c, decl.getLeaf());
                if (s < 0) return List.of();
                n = new int[] {(int) s, (int) s};
            }
            return List.of(Json.obj("uri", uriOf.apply(c.file), "range", c.lines.range(n[0], n[1])));
        }
        Sources.Found f = findSource(c, e);
        if (f == null) return List.of();
        int[] n = declarationIn(f.file(), f.text(), e);
        Text.Lines lines = new Text.Lines(f.text());
        Map<String, Object> range = n == null ? lines.range(0, 0) : lines.range(n[0], n[1]);
        return List.of(Json.obj("uri", uriOf.apply(f.file()), "range", range));
    }

    // ================================================================ references, highlight, rename

    record Hit(Path file, Text.Lines lines, int start, int end, boolean declaration) {}

    private Element normalizeTarget(Element e, boolean forRename) {
        if (forRename && e.getKind() == ElementKind.CONSTRUCTOR) return e.getEnclosingElement();
        return e;
    }

    private static boolean same(Element el, Element target, String targetKey, Types types) {
        if (el.equals(target)) return true;
        if (targetKey == null) return false;
        String k = Trees2.key(el, types);
        if (targetKey.equals(k)) return true;
        // a type's usages include `new Type()` and its constructors' names
        return target instanceof TypeElement && el.getKind() == ElementKind.CONSTRUCTOR && targetKey.equals(Trees2.key(el.getEnclosingElement(), types));
    }

    List<Hit> findReferences(Analyzer.Compiled c, int offset, boolean includeDeclaration, boolean forRename) {
        List<Hit> hits = new ArrayList<>();
        Trees2.Ref r = Trees2.refAt(c, offset);
        if (r == null) return hits;
        Element target = normalizeTarget(r.element(), forRename);
        Types types = c.task.getTypes();
        String key = Trees2.key(target, types);
        for (Trees2.Ref x : Trees2.refs(c)) {
            if ((includeDeclaration || !x.declaration()) && same(x.element(), target, key, types)) {
                hits.add(new Hit(c.file, c.lines, x.start(), x.end(), x.declaration()));
            }
        }
        if (key == null) return hits; // local variable: this file only
        boolean privateHere = target.getModifiers().contains(Modifier.PRIVATE);
        TypeElement top = Trees2.topLevel(target);
        if (privateHere && top != null && c.trees.getPath(top) != null) return hits;
        String name = target.getKind() == ElementKind.CONSTRUCTOR ? target.getEnclosingElement().getSimpleName().toString() : target.getSimpleName().toString();
        long t0 = System.nanoTime();
        int scanned = 0;
        for (Path f : project.sourceFiles()) {
            if (f.equals(c.file)) continue;
            String text = textOf(f);
            if (text == null || !Text.containsWord(text, name)) continue;
            scanned++;
            boolean type = target instanceof TypeElement;
            hits.addAll(an.withAnalysis(f, text, -1, false, false, o -> {
                List<Hit> found = new ArrayList<>();
                Types ot = o.task.getTypes();
                for (Trees2.Ref x : Trees2.refs(o)) {
                    if ((includeDeclaration || !x.declaration()) && sameKey(x.element(), key, type, ot)) {
                        found.add(new Hit(f, o.lines, x.start(), x.end(), x.declaration()));
                    }
                    else if (Log.debug && x.element().getSimpleName().contentEquals(name)) Log.debug("  not a match: " + Trees2.key(x.element(), ot) + " vs " + key);
                }
                return found;
            }));
        }
        Log.info("references to " + name + ": " + hits.size() + " in " + scanned + " candidate files, " + (System.nanoTime() - t0) / 1_000_000 + "ms");
        return hits;
    }

    private static boolean sameKey(Element el, String key, boolean type, Types types) {
        String k = Trees2.key(el, types);
        if (key.equals(k)) return true;
        return type && el.getKind() == ElementKind.CONSTRUCTOR && key.equals(Trees2.key(el.getEnclosingElement(), types));
    }

    public List<Object> references(Analyzer.Compiled c, int offset, boolean includeDeclaration) {
        List<Object> out = new ArrayList<>();
        for (Hit h : findReferences(c, offset, includeDeclaration, false)) {
            out.add(Json.obj("uri", uriOf.apply(h.file()), "range", h.lines().range(h.start(), h.end())));
        }
        return out;
    }

    public List<Object> highlights(Analyzer.Compiled c, int offset) {
        List<Object> out = new ArrayList<>();
        Trees2.Ref r = Trees2.refAt(c, offset);
        if (r == null) return out;
        Types types = c.task.getTypes();
        String key = Trees2.key(r.element(), types);
        for (Trees2.Ref x : Trees2.refs(c)) {
            if (same(x.element(), r.element(), key, types)) {
                out.add(Json.obj("range", c.lines.range(x.start(), x.end()), "kind", x.declaration() ? 3 : 2));
            }
        }
        return out;
    }

    public Map<String, Object> rename(Analyzer.Compiled c, int offset, String newName) {
        if (newName == null || !javax.lang.model.SourceVersion.isIdentifier(newName) || javax.lang.model.SourceVersion.isKeyword(newName)) {
            throw new LspException(-32602, "'" + newName + "' is not a valid Java name");
        }
        Trees2.Ref r = Trees2.refAt(c, offset);
        if (r == null) throw new LspException(-32602, "Nothing to rename here");
        Element target = normalizeTarget(r.element(), true);
        TypeElement top = Trees2.topLevel(target);
        if (!Trees2.isLocal(target) && top != null && index.projectSource(top.getQualifiedName().toString()) == null && c.trees.getPath(top) == null) {
            throw new LspException(-32602, "'" + target.getSimpleName() + "' is declared in a library and cannot be renamed");
        }
        Map<String, List<Object>> changes = new LinkedHashMap<>();
        Set<String> seen = new HashSet<>();
        for (Hit h : findReferences(c, offset, true, true)) {
            String uri = uriOf.apply(h.file());
            if (!seen.add(uri + ":" + h.start())) continue;
            changes.computeIfAbsent(uri, k -> new ArrayList<>()).add(Json.obj("range", h.lines().range(h.start(), h.end()), "newText", newName));
        }
        return Json.obj("changes", changes);
    }

    // ================================================================ document symbols

    public List<Object> documentSymbols(Analyzer.Compiled c) {
        List<Object> out = new ArrayList<>();
        if (c.unit == null) return out;
        for (Tree t : c.unit.getTypeDecls()) {
            Map<String, Object> s = symbol(c, t, "");
            if (s != null) out.add(s);
        }
        return out;
    }

    private Map<String, Object> symbol(Analyzer.Compiled c, Tree t, String className) {
        long s = Trees2.start(c, t), e = Trees2.end(c, t);
        if (s < 0) return null;
        if (e < s) e = s;
        int[] n = Trees2.declName(c, t);
        Map<String, Object> range = c.lines.range((int) s, (int) e);
        Map<String, Object> sel = n == null ? c.lines.range((int) s, (int) s) : c.lines.range(n[0], n[1]);
        if (t instanceof ClassTree ct) {
            String name = ct.getSimpleName().toString();
            List<Object> kids = new ArrayList<>();
            for (Tree m : ct.getMembers()) {
                Map<String, Object> k = symbol(c, m, name);
                if (k != null) kids.add(k);
            }
            return Json.obj("name", name, "kind", ClassIndex.kind(ct), "range", range, "selectionRange", sel, "children", kids);
        }
        if (t instanceof MethodTree mt) {
            boolean ctor = mt.getName().contentEquals("<init>");
            String name = ctor ? className : mt.getName().toString();
            String detail = "(" + ClassIndex.params(mt) + ")" + (ctor || mt.getReturnType() == null ? "" : " : " + mt.getReturnType());
            return Json.obj("name", name, "detail", detail, "kind", ctor ? 9 : 6, "range", range, "selectionRange", sel);
        }
        if (t instanceof VariableTree vt) {
            boolean constant = vt.getModifiers().getFlags().containsAll(Set.of(Modifier.STATIC, Modifier.FINAL));
            return Json.obj("name", vt.getName().toString(), "detail", String.valueOf(vt.getType()), "kind", constant ? 14 : 8, "range", range, "selectionRange", sel);
        }
        return null;
    }

    // ================================================================ completion

    static final List<String> KEYWORDS = List.of("abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "continue",
            "default", "do", "double", "else", "enum", "extends", "final", "finally", "float", "for", "if", "implements", "import", "instanceof",
            "int", "interface", "long", "new", "null", "package", "private", "protected", "public", "record", "return", "short", "static",
            "super", "switch", "synchronized", "this", "throw", "throws", "transient", "true", "false", "try", "var", "void", "volatile",
            "while", "yield", "sealed", "permits");

    private static final String PLACEHOLDER = "fjlsZz";

    /** Blanks the bodies of methods that do not contain the cursor: javac then attributes far less. */
    String prune(Path file, String text, int cursor) {
        return an.withParse(file, text, p -> pruneParsed(p, text, cursor));
    }

    private static String pruneParsed(Analyzer.Compiled p, String text, int cursor) {
        if (p.unit == null) return text;
        char[] cs = text.toCharArray();
        new TreeScanner<Void, Void>() {
            @Override
            public Void visitMethod(MethodTree t, Void v) {
                BlockTree body = t.getBody();
                if (body != null) {
                    long s = Trees2.start(p, body), e = Trees2.end(p, body);
                    if (s >= 0 && e > s + 1 && !(s < cursor && cursor < e)) {
                        for (int i = (int) s + 1; i < e - 1 && i < cs.length; i++) {
                            if (cs[i] != '\n' && cs[i] != '\r') cs[i] = ' ';
                        }
                        return null;
                    }
                }
                return super.visitMethod(t, v);
            }
        }.scan(p.unit, null);
        return new String(cs);
    }

    public Map<String, Object> completion(Path file, String text, int offset) {
        long t0 = System.nanoTime();
        int p0 = offset;
        while (p0 > 0 && Text.isIdentPart(text.charAt(p0 - 1))) p0--;
        final int p = p0;
        String prefix = text.substring(p, offset);
        int q = p;
        while (q > 0 && Character.isWhitespace(text.charAt(q - 1))) q--;
        char before = q > 0 ? text.charAt(q - 1) : 0;
        boolean member = before == '.';
        boolean methodRef = before == ':' && q > 1 && text.charAt(q - 2) == ':';
        int lineStart = text.lastIndexOf('\n', Math.max(0, p - 1)) + 1;
        String line = text.substring(lineStart, p).strip();
        Completions out = new Completions(prefix, p, offset);
        if (line.startsWith("import ") || line.startsWith("package ")) {
            importCompletion(line.startsWith("import static ") ? line.substring(14) : line.substring(line.indexOf(' ') + 1), out);
            return out.result(text, null);
        }
        // a dot after a number literal or inside a comment/string is not ours
        if (member && q > 1 && Character.isDigit(text.charAt(q - 2)) && !Text.isIdentPart(text.charAt(Math.max(0, q - 3)))) return out.result(text, null);
        // the name javac must see at the cursor: the identifier around it, or a placeholder
        int suffixEnd = offset;
        while (suffixEnd < text.length() && Text.isIdentPart(text.charAt(suffixEnd))) suffixEnd++;
        String ph = prefix.isEmpty() && suffixEnd == offset ? PLACEHOLDER : "";
        int nameEnd = ph.isEmpty() ? suffixEnd : offset + PLACEHOLDER.length();
        // `user.` alone on its line would join the next line (`user.x log.info(..)` reads as a declaration)
        int eol = text.indexOf('\n', suffixEnd);
        String semi = member && text.substring(suffixEnd, eol < 0 ? text.length() : eol).isBlank() ? "();" : "";
        String src = text.substring(0, offset) + ph + text.substring(offset, suffixEnd) + semi + text.substring(suffixEnd);
        long tPrune = System.nanoTime();
        src = prune(file, src, nameEnd);
        long tCompile = System.nanoTime();
        final String pruned = src;
        if ((member || methodRef) && Analyzer.usesLombok(text)) {
            // `x.`: x's type comes from other classes, compiled with Lombok already; the fast
            // pooled path (no processors) answers unless x is one of this file's Lombok members
            Map<String, Object> fast = an.withAnalysis(file, pruned, -1, false, false,
                    c -> completeIn(c, text, out, member, methodRef, p, nameEnd, t0, tPrune, tCompile, true));
            if (fast != null) return fast;
        }
        Completions full = new Completions(prefix, p, offset);
        return an.withAnalysis(file, pruned, -1, false, true, c -> completeIn(c, text, full, member, methodRef, p, nameEnd, t0, tPrune, tCompile, false));
    }

    /** Completion items from an analysed text; with requireResolved, null when the receiver did not resolve. */
    private Map<String, Object> completeIn(Analyzer.Compiled c, String text, Completions out, boolean member, boolean methodRef, int p, int nameEnd,
            long t0, long tPrune, long tCompile, boolean requireResolved) {
        long tAfter = System.nanoTime();
        if (c.unit == null) return out.result(text, null);
        TreePath[] found = {null};
        new TreePathScanner<Void, Void>() {
            @Override
            public Void visitMemberSelect(MemberSelectTree t, Void v) {
                if (member && Trees2.end(c, t) == nameEnd) found[0] = getCurrentPath();
                return super.visitMemberSelect(t, v);
            }

            @Override
            public Void visitIdentifier(IdentifierTree t, Void v) {
                if (!member && !methodRef && Trees2.end(c, t) == nameEnd && Trees2.start(c, t) == p) found[0] = getCurrentPath();
                return super.visitIdentifier(t, v);
            }

            @Override
            public Void visitMemberReference(MemberReferenceTree t, Void v) {
                if (methodRef && Trees2.end(c, t) == nameEnd) found[0] = getCurrentPath();
                return super.visitMemberReference(t, v);
            }

            @Override
            public Void visitErroneous(ErroneousTree t, Void v) {
                return scan(t.getErrorTrees(), v);
            }
        }.scan(c.unit, null);
        TreePath path = found[0] != null ? found[0] : Trees2.pathAt(c, Math.min(nameEnd, c.text.length()));
        if (path == null) return out.result(text, null);
        Elements elements = c.task.getElements();
        Types types = c.task.getTypes();
        Scope scope;
        try {
            scope = c.trees.getScope(path);
        } catch (Throwable t) {
            scope = null;
        }
        if (requireResolved && found[0] == null) return null;
        if ((member || methodRef) && found[0] != null) {
            Tree leaf = found[0].getLeaf();
            Tree exprTree = leaf instanceof MemberSelectTree ms ? ms.getExpression() : ((MemberReferenceTree) leaf).getQualifierExpression();
            TreePath exprPath = new TreePath(found[0], exprTree);
            Element exprEl = c.trees.getElement(exprPath);
            TypeMirror type = c.trees.getTypeMirror(exprPath);
            boolean thisOrSuper = exprTree instanceof IdentifierTree id && (id.getName().contentEquals("this") || id.getName().contentEquals("super"));
            // `this.` lists this file's members: Lombok's included only on the full path
            if (requireResolved && (thisOrSuper || type == null || type.getKind() == TypeKind.ERROR
                    || exprEl instanceof TypeElement te0 && te0.asType().getKind() == TypeKind.ERROR)) return null;
            // an unresolved `log` before a dot reads as a package to javac
            if (requireResolved && exprEl instanceof PackageElement pe0 && !index.isPackage(pe0.getQualifiedName().toString())) return null;
            if (exprEl instanceof PackageElement pe) {
                packageCompletion(pe.getQualifiedName().toString(), out);
            } else if (exprEl instanceof TypeElement te && !thisOrSuper) {
                members(c, scope, te, (DeclaredType) te.asType(), true, methodRef, out);
                if (!methodRef) {
                    out.keyword("class", "0");
                    out.keyword("this", "0");
                }
            } else if (exprEl == null && (type == null || type.getKind() == TypeKind.ERROR || type.getKind() == TypeKind.PACKAGE)) {
                // unresolved: maybe a package typed so far (`java.ut`)
                String qual = exprTree.toString();
                if (index.isPackage(qual)) packageCompletion(qual, out);
            } else if (type != null) {
                instanceMembers(c, scope, type, methodRef, out);
            }
        } else {
            identifiers(c, scope, path, text, out);
        }
        Log.debug("completion " + out.items.size() + " items in " + (System.nanoTime() - t0) / 1_000_000 + "ms (prune " + (tCompile - tPrune) / 1_000_000
                + "ms, javac " + (tAfter - tCompile) / 1_000_000 + "ms, items " + (System.nanoTime() - tAfter) / 1_000_000 + "ms)");
        return out.result(text, c);
    }

    private void instanceMembers(Analyzer.Compiled c, Scope scope, TypeMirror type, boolean methodRef, Completions out) {
        Types types = c.task.getTypes();
        if (type instanceof TypeVariable tv) type = tv.getUpperBound();
        if (type.getKind() == TypeKind.INTERSECTION) type = types.directSupertypes(type).get(0);
        if (type instanceof ArrayType) {
            out.add("length", 5, "int", "length", "int", "1");
            TypeElement obj = c.task.getElements().getTypeElement("java.lang.Object");
            if (obj != null) members(c, scope, obj, (DeclaredType) obj.asType(), false, methodRef, out);
            return;
        }
        if (!(type instanceof DeclaredType dt)) return;
        members(c, scope, (TypeElement) dt.asElement(), dt, false, methodRef, out);
    }

    private void members(Analyzer.Compiled c, Scope scope, TypeElement te, DeclaredType site, boolean statics, boolean methodRef, Completions out) {
        Elements elements = c.task.getElements();
        Types types = c.task.getTypes();
        for (Element m : elements.getAllMembers(te)) {
            ElementKind k = m.getKind();
            if (k == ElementKind.CONSTRUCTOR || k == ElementKind.STATIC_INIT || k == ElementKind.INSTANCE_INIT) continue;
            boolean isStatic = m.getModifiers().contains(Modifier.STATIC);
            if (statics && !isStatic && !(m instanceof TypeElement)) continue;
            if (methodRef && !(m instanceof ExecutableElement)) continue;
            String name = m.getSimpleName().toString();
            if (!out.wants(name)) continue;
            if (scope != null) {
                try {
                    if (!c.trees.isAccessible(scope, m, site)) continue;
                } catch (Throwable ignored) {
                }
            }
            Element owner = m.getEnclosingElement();
            String depth = owner.equals(te) ? "1" : owner.getSimpleName().contentEquals("Object") ? "4" : "2";
            if (!statics && isStatic) depth = "3";
            TypeMirror asMember = null;
            try {
                asMember = types.asMemberOf(site, m);
            } catch (Throwable ignored) {
            }
            out.element(m, asMember, depth, methodRef, null);
        }
    }

    private void identifiers(Analyzer.Compiled c, Scope scope, TreePath path, String originalText, Completions out) {
        Elements elements = c.task.getElements();
        Types types = c.task.getTypes();
        Set<String> classesSeen = new HashSet<>();
        boolean typeOnly = isTypePosition(path, originalText, out.replaceStart);
        if (scope != null && !typeOnly) {
            Set<TypeElement> done = new HashSet<>();
            for (Scope s = scope; s != null; s = s.getEnclosingScope()) {
                for (Element e : s.getLocalElements()) {
                    String n = e.getSimpleName().toString();
                    if (n.equals(PLACEHOLDER) || !out.wants(n)) continue;
                    out.element(e, null, "0", false, null);
                }
                TypeElement cls = s.getEnclosingClass();
                if (cls != null && done.add(cls)) {
                    for (Element m : elements.getAllMembers(cls)) {
                        ElementKind k = m.getKind();
                        if (k == ElementKind.CONSTRUCTOR || k == ElementKind.STATIC_INIT || k == ElementKind.INSTANCE_INIT) continue;
                        String n = m.getSimpleName().toString();
                        if (!out.wants(n)) continue;
                        String depth = m.getEnclosingElement().equals(cls) ? "1" : m.getEnclosingElement().getSimpleName().contentEquals("Object") ? "4" : "2";
                        out.element(m, null, depth, false, null);
                        if (m instanceof TypeElement t) classesSeen.add(t.getQualifiedName().toString());
                    }
                }
                if (s.getEnclosingScope() == s) break;
            }
        }
        // types visible without an import: imports, same package, java.lang
        Map<String, String> visible = new HashMap<>();
        String pkg = c.unit.getPackageName() == null ? "" : c.unit.getPackageName().toString();
        for (ImportTree it : c.unit.getImports()) {
            String qn = it.getQualifiedIdentifier().toString();
            if (it.isStatic()) {
                if (!qn.endsWith(".*") && !typeOnly) {
                    String n = qn.substring(qn.lastIndexOf('.') + 1);
                    if (out.wants(n)) out.add(n, 3, qn, n, qn.substring(0, qn.lastIndexOf('.')), "2");
                }
                continue;
            }
            if (qn.endsWith(".*")) {
                for (String m : index.packageMembers(qn.substring(0, qn.length() - 2))) visibleType(m, visible);
            } else {
                visibleType(qn, visible);
            }
        }
        for (String m : index.packageMembers(pkg)) visibleType(m, visible);
        for (String m : index.packageMembers("java.lang")) visibleType(m, visible);
        for (Map.Entry<String, String> e : visible.entrySet()) {
            if (out.wants(e.getKey()) && classesSeen.add(e.getValue())) out.type(e.getValue(), "5", null);
        }
        // everything else on the class path, with an import
        if (!out.prefix.isEmpty()) {
            ImportPlace imports = new ImportPlace(originalText);
            Set<String> importedNames = visible.keySet();
            int added = 0;
            for (String fqn : index.search(out.prefix, 80)) {
                if (classesSeen.contains(fqn) || ClassIndex.hidden(fqn)) continue;
                String simple = fqn.substring(fqn.lastIndexOf('.') + 1);
                if (importedNames.contains(simple)) continue; // would clash with what is imported
                if (!out.wants(simple)) continue;
                classesSeen.add(fqn);
                out.type(fqn, fqn.startsWith("java.") ? "6" : "7", imports.edit(fqn));
                if (++added >= 80) {
                    out.incomplete = true;
                    break;
                }
            }
            if (!typeOnly) for (String k : KEYWORDS) if (k.startsWith(out.prefix) && !k.equals(out.prefix)) out.keyword(k, "8");
        } else {
            out.incomplete = true;
        }
    }

    private static void visibleType(String fqn, Map<String, String> visible) {
        String n = fqn.substring(fqn.lastIndexOf('.') + 1);
        if (!n.isEmpty() && Character.isUpperCase(n.charAt(0))) visible.putIfAbsent(n, fqn);
    }

    private static boolean isTypePosition(TreePath path, String text, int start) {
        int q = start;
        while (q > 0 && Character.isWhitespace(text.charAt(q - 1))) q--;
        if (q > 0 && text.charAt(q - 1) == '@') return true;
        int w = q;
        while (w > 0 && Character.isLetter(text.charAt(w - 1))) w--;
        String word = text.substring(w, q);
        return word.equals("new") || word.equals("extends") || word.equals("implements") || word.equals("throws") || word.equals("instanceof");
    }

    private void packageCompletion(String pkg, Completions out) {
        for (String m : index.packageMembers(pkg)) {
            String n = m.substring(m.lastIndexOf('.') + 1);
            if (!out.wants(n)) continue;
            if (index.isPackage(m)) out.add(n, 9, m, n, null, "1");
            else out.type(m, "0", null);
        }
    }

    private void importCompletion(String typed, Completions out) {
        int dot = typed.lastIndexOf('.');
        if (dot < 0) {
            for (String root : List.of("java", "javax", "jakarta", "org", "com", "io", "net", "lombok")) {
                if (out.wants(root) && index.isPackage(root)) out.add(root, 9, root, root, null, "1");
            }
            return;
        }
        packageCompletion(typed.substring(0, dot), out);
    }

    /** Where imports go in a file, computed once for many candidates. */
    static final class ImportPlace {
        final String text;
        final Text.Lines lines;
        int lastImport = -1, packageLine = -1;
        String filePkg = "";
        final Set<String> imported = new HashSet<>();

        ImportPlace(String text) {
            this.text = text;
            this.lines = new Text.Lines(text);
            int n = Math.min(lines.lineCount(), 400);
            for (int i = 0; i < n; i++) {
                int s = lines.lineStart(i);
                int e = i + 1 < lines.lineCount() ? lines.lineStart(i + 1) : text.length();
                String l = text.substring(s, e).strip();
                if (l.startsWith("package ")) {
                    packageLine = i;
                    filePkg = l.substring(8).replace(";", "").strip();
                } else if (l.startsWith("import ")) {
                    lastImport = i;
                    imported.add(l.substring(7).replace(";", "").strip());
                } else if (l.startsWith("public ") || l.startsWith("class ") || l.startsWith("@") || l.startsWith("final ") || l.startsWith("abstract ")
                        || l.startsWith("interface ") || l.startsWith("enum ") || l.startsWith("record ")) {
                    break;
                }
            }
        }

        Map<String, Object> edit(String fqn) {
            String pkgOfFqn = fqn.substring(0, Math.max(0, fqn.lastIndexOf('.')));
            if (pkgOfFqn.equals("java.lang") || filePkg.equals(pkgOfFqn) || imported.contains(fqn) || imported.contains(pkgOfFqn + ".*")) return null;
            String newText;
            int at;
            if (lastImport >= 0) {
                at = lastImport + 1 < lines.lineCount() ? lines.lineStart(lastImport + 1) : text.length();
                newText = "import " + fqn + ";\n";
            } else if (packageLine >= 0) {
                at = packageLine + 1 < lines.lineCount() ? lines.lineStart(packageLine + 1) : text.length();
                newText = "\nimport " + fqn + ";\n";
            } else {
                at = 0;
                newText = "import " + fqn + ";\n\n";
            }
            return Json.obj("range", lines.range(at, at), "newText", newText);
        }
    }

    /** Edit that adds `import fqn;` in the right place, or null when not needed. */
    static Map<String, Object> importEdit(String text, String fqn) {
        return new ImportPlace(text).edit(fqn);
    }


    /** Collected completion items. */
    final class Completions {
        final String prefix;
        final int replaceStart, replaceEnd;
        final List<Object> items = new ArrayList<>();
        final Set<String> keys = new HashSet<>();
        boolean incomplete;

        Completions(String prefix, int replaceStart, int replaceEnd) {
            this.prefix = prefix;
            this.replaceStart = replaceStart;
            this.replaceEnd = replaceEnd;
        }

        boolean wants(String name) {
            return !name.isEmpty() && !name.equals(PLACEHOLDER) && !name.startsWith("<") && Text.matches(name, prefix);
        }

        void add(String label, int kind, String detail, String insert, String description, String sort) {
            if (!keys.add(label + "|" + kind + "|" + detail)) return;
            Map<String, Object> it = Json.obj("label", label, "kind", kind, "detail", detail, "sortText", sort + rank(label) + label,
                    "filterText", label, "insertText", insert);
            if (description != null) it.put("labelDetails", Json.obj("description", description));
            it.put("_insert", insert);
            items.add(it);
        }

        void keyword(String k, String sort) {
            add(k, 14, null, k, null, sort);
        }

        String rank(String label) {
            return label.startsWith(prefix) ? "0" : "1";
        }

        void type(String fqn, String sort, Map<String, Object> importEdit) {
            String simple = fqn.substring(fqn.lastIndexOf('.') + 1);
            String pkg = fqn.substring(0, Math.max(0, fqn.lastIndexOf('.')));
            if (!keys.add(simple + "|T|" + fqn)) return;
            Map<String, Object> it = Json.obj("label", simple, "kind", 7, "detail", fqn, "sortText", sort + rank(simple) + simple,
                    "filterText", simple, "labelDetails", Json.obj("description", pkg));
            it.put("_insert", simple);
            if (importEdit != null) it.put("additionalTextEdits", List.of(importEdit));
            items.add(it);
        }

        void element(Element e, TypeMirror asMember, String sort, boolean methodRef, Map<String, Object> importEdit) {
            String name = e.getSimpleName().toString();
            int kind;
            String insert = name;
            String detailsParams = null;
            String description;
            boolean snippet = false;
            if (e instanceof ExecutableElement m) {
                kind = 2;
                List<? extends TypeMirror> pts = asMember instanceof javax.lang.model.type.ExecutableType et ? et.getParameterTypes() : null;
                TypeMirror ret = asMember instanceof javax.lang.model.type.ExecutableType et ? et.getReturnType() : m.getReturnType();
                detailsParams = "(" + Trees2.params(m, pts) + ")";
                description = Trees2.simple(ret);
                if (!methodRef && snippets) {
                    insert = m.getParameters().isEmpty() ? name + "()$0" : name + "($0)";
                    snippet = true;
                }
            } else if (e instanceof TypeElement t) {
                type(t.getQualifiedName().toString(), sort, importEdit);
                return;
            } else if (e.getKind() == ElementKind.ENUM_CONSTANT) {
                kind = 20;
                description = e.getEnclosingElement().getSimpleName().toString();
            } else if (e.getKind().isField()) {
                kind = e.getModifiers().containsAll(Set.of(Modifier.STATIC, Modifier.FINAL)) ? 21 : 5;
                description = Trees2.simple(asMember != null ? asMember : e.asType());
            } else {
                kind = 6;
                description = Trees2.simple(e.asType());
            }
            String sig = detailsParams != null ? name + detailsParams : name;
            if (!keys.add(sig + "|" + kind)) return;
            Map<String, Object> it = Json.obj("label", name, "kind", kind, "detail", description + " " + sig, "sortText", sort + rank(name) + name,
                    "filterText", name);
            Map<String, Object> ld = Json.obj("detail", detailsParams, "description", description);
            if (!ld.isEmpty()) it.put("labelDetails", ld);
            if (snippet) it.put("insertTextFormat", 2);
            if (e.getAnnotation(Deprecated.class) != null) it.put("tags", List.of(1));
            it.put("_insert", insert);
            if (importEdit != null) it.put("additionalTextEdits", List.of(importEdit));
            items.add(it);
        }

        @SuppressWarnings("unchecked")
        Map<String, Object> result(String text, Analyzer.Compiled c) {
            Text.Lines lines = new Text.Lines(text);
            Map<String, Object> range = lines.range(replaceStart, replaceEnd);
            // a call already has its parentheses: insert only the name
            boolean parenFollows = replaceEnd < text.length() && text.charAt(replaceEnd) == '(';
            List<Object> list = items;
            if (list.size() > 400) {
                list.sort((a, b) -> ((String) ((Map<String, Object>) a).get("sortText")).compareTo((String) ((Map<String, Object>) b).get("sortText")));
                list = new ArrayList<>(list.subList(0, 400));
                incomplete = true;
            }
            for (Object o : list) {
                Map<String, Object> it = (Map<String, Object>) o;
                String ins = (String) it.remove("_insert");
                if (parenFollows && Integer.valueOf(2).equals(it.get("insertTextFormat"))) {
                    ins = (String) it.get("label");
                    it.remove("insertTextFormat");
                }
                it.remove("insertText");
                it.put("textEdit", Json.obj("range", range, "newText", ins));
            }
            return Json.obj("isIncomplete", incomplete, "items", list);
        }
    }

    // ================================================================ signature help

    public Map<String, Object> signatureHelp(Analyzer.Compiled c, int offset) {
        if (c.unit == null) return null;
        Tree[] best = {null};
        TreePath[] bestPath = {null};
        int[] bestParen = {-1};
        new TreePathScanner<Void, Void>() {
            @Override
            public Void visitMethodInvocation(MethodInvocationTree t, Void v) {
                consider(t, Trees2.end(c, t.getMethodSelect()));
                return super.visitMethodInvocation(t, v);
            }

            @Override
            public Void visitNewClass(NewClassTree t, Void v) {
                consider(t, Trees2.end(c, t.getIdentifier()));
                return super.visitNewClass(t, v);
            }

            void consider(Tree t, long afterName) {
                if (afterName < 0) return;
                int paren = c.text.indexOf('(', (int) afterName);
                if (paren < 0 || paren >= offset) return;
                long e = Trees2.end(c, t);
                boolean closed = e > 0 && e <= c.text.length() && c.text.charAt((int) e - 1) == ')';
                if (closed && offset >= e) return;
                if (paren > bestParen[0]) {
                    bestParen[0] = paren;
                    best[0] = t;
                    bestPath[0] = getCurrentPath();
                }
            }
        }.scan(c.unit, null);
        if (best[0] == null) return null;
        int active = activeParameter(c.text, bestParen[0] + 1, offset);
        Element resolved = c.trees.getElement(bestPath[0]);
        List<ExecutableElement> candidates = new ArrayList<>();
        Types types = c.task.getTypes();
        Elements elements = c.task.getElements();
        DeclaredType site = null;
        if (best[0] instanceof NewClassTree nc) {
            TypeMirror t = c.trees.getTypeMirror(new TreePath(bestPath[0], nc.getIdentifier()));
            if (t instanceof DeclaredType dt) {
                site = dt;
                for (Element m : ((TypeElement) dt.asElement()).getEnclosedElements()) {
                    if (m.getKind() == ElementKind.CONSTRUCTOR) candidates.add((ExecutableElement) m);
                }
            }
        } else if (best[0] instanceof MethodInvocationTree mi) {
            Tree sel = mi.getMethodSelect();
            String name;
            List<TypeElement> owners = new ArrayList<>();
            if (sel instanceof MemberSelectTree ms) {
                name = ms.getIdentifier().toString();
                TreePath ep = new TreePath(new TreePath(bestPath[0], sel), ms.getExpression());
                Element ee = c.trees.getElement(ep);
                TypeMirror t = ee instanceof TypeElement te ? te.asType() : c.trees.getTypeMirror(ep);
                if (t instanceof TypeVariable tv) t = tv.getUpperBound();
                if (t instanceof DeclaredType dt) {
                    site = dt;
                    owners.add((TypeElement) dt.asElement());
                }
            } else {
                name = sel.toString();
                if (name.equals("this") || name.equals("super")) name = "<init>";
                try {
                    Scope s = c.trees.getScope(bestPath[0]);
                    for (; s != null; s = s.getEnclosingScope()) {
                        if (s.getEnclosingClass() != null && !owners.contains(s.getEnclosingClass())) owners.add(s.getEnclosingClass());
                        if (s.getEnclosingScope() == s) break;
                    }
                } catch (Throwable ignored) {
                }
            }
            for (TypeElement o : owners) {
                for (Element m : elements.getAllMembers(o)) {
                    if (m instanceof ExecutableElement ex && m.getSimpleName().contentEquals(name)) candidates.add(ex);
                }
            }
        }
        if (candidates.isEmpty() && resolved instanceof ExecutableElement ex) candidates.add(ex);
        if (candidates.isEmpty()) return null;
        candidates.sort((a, b) -> Integer.compare(a.getParameters().size(), b.getParameters().size()));
        List<Object> sigs = new ArrayList<>();
        int activeSig = -1;
        for (int i = 0; i < candidates.size(); i++) {
            ExecutableElement m = candidates.get(i);
            List<? extends TypeMirror> pts = null;
            if (site != null) {
                try {
                    pts = ((javax.lang.model.type.ExecutableType) types.asMemberOf(site, m)).getParameterTypes();
                } catch (Throwable ignored) {
                }
            }
            List<Object> params = new ArrayList<>();
            StringBuilder label = new StringBuilder(m.getKind() == ElementKind.CONSTRUCTOR ? m.getEnclosingElement().getSimpleName().toString() : m.getSimpleName().toString()).append('(');
            for (int k = 0; k < m.getParameters().size(); k++) {
                if (k > 0) label.append(", ");
                String t = Trees2.simple(pts != null && k < pts.size() ? pts.get(k) : m.getParameters().get(k).asType());
                if (m.isVarArgs() && k == m.getParameters().size() - 1 && t.endsWith("[]")) t = t.substring(0, t.length() - 2) + "...";
                int s = label.length();
                label.append(t).append(' ').append(m.getParameters().get(k).getSimpleName());
                params.add(Json.obj("label", List.of(s, label.length())));
            }
            label.append(')');
            if (m.getKind() != ElementKind.CONSTRUCTOR) label.append(" : ").append(Trees2.simple(m.getReturnType()));
            sigs.add(Json.obj("label", label.toString(), "parameters", params));
            if (resolved != null && resolved.equals(m)) activeSig = i;
        }
        if (activeSig < 0) {
            for (int i = 0; i < candidates.size(); i++) {
                ExecutableElement m = candidates.get(i);
                if (m.getParameters().size() > active || m.isVarArgs()) {
                    activeSig = i;
                    break;
                }
            }
        }
        if (activeSig < 0) activeSig = candidates.size() - 1;
        return Json.obj("signatures", sigs, "activeSignature", activeSig, "activeParameter", active);
    }

    static int activeParameter(String text, int from, int to) {
        int depth = 0, commas = 0;
        boolean str = false, chr = false;
        for (int i = from; i < to && i < text.length(); i++) {
            char ch = text.charAt(i);
            if (str) {
                if (ch == '\\') i++;
                else if (ch == '"') str = false;
                continue;
            }
            if (chr) {
                if (ch == '\\') i++;
                else if (ch == '\'') chr = false;
                continue;
            }
            switch (ch) {
                case '"' -> str = true;
                case '\'' -> chr = true;
                case '(', '[', '{' -> depth++;
                case ')', ']', '}' -> depth--;
                case ',' -> { if (depth == 0) commas++; }
                default -> { }
            }
        }
        return commas;
    }

    // ================================================================ code actions

    public List<Object> codeActions(Analyzer.Compiled c, Map<String, Object> range, List<Object> diagnostics, List<Object> only) {
        List<Object> out = new ArrayList<>();
        String uri = uriOf.apply(c.file);
        boolean wantQuickFix = only == null || only.stream().anyMatch(o -> String.valueOf(o).startsWith("quickfix"));
        boolean wantOrganize = only == null || only.stream().anyMatch(o -> String.valueOf(o).startsWith("source"));
        if (wantQuickFix && diagnostics != null) {
            Set<String> offered = new HashSet<>();
            for (Object d : diagnostics) {
                String code = Json.str(d, "code");
                if (code == null) continue;
                if (code.startsWith("compiler.err.cant.resolve") || code.equals("compiler.err.cant.apply.symbol")) {
                    int s = c.lines.offset(Json.get(d, "range", "start"));
                    int e = c.lines.offset(Json.get(d, "range", "end"));
                    String name = c.text.substring(Math.min(s, c.text.length()), Math.min(Math.max(s, e), c.text.length())).strip();
                    if (name.isEmpty() || !Character.isUpperCase(name.charAt(0)) || !javax.lang.model.SourceVersion.isIdentifier(name)) continue;
                    int n = 0;
                    for (String fqn : index.classesNamed(name)) {
                        if (ClassIndex.hidden(fqn) || !offered.add(fqn)) continue;
                        Map<String, Object> edit = importEdit(c.text, fqn);
                        if (edit == null) continue;
                        out.add(Json.obj("title", "Import '" + fqn + "'", "kind", "quickfix", "diagnostics", List.of(d), "isPreferred", n == 0,
                                "edit", Json.obj("changes", Map.of(uri, List.of(edit)))));
                        if (++n >= 10) break;
                    }
                } else if (code.equals("fjls.unused.import")) {
                    int s = c.lines.offset(Json.get(d, "range", "start"));
                    int e = c.lines.offset(Json.get(d, "range", "end"));
                    out.add(Json.obj("title", "Remove unused import", "kind", "quickfix", "diagnostics", List.of(d),
                            "edit", Json.obj("changes", Map.of(uri, List.of(removeLine(c, s, e))))));
                }
            }
        }
        if (wantOrganize) {
            List<int[]> unused = unusedImports(c);
            if (!unused.isEmpty()) {
                List<Object> edits = new ArrayList<>();
                for (int[] u : unused) edits.add(removeLine(c, u[0], u[1]));
                out.add(Json.obj("title", "Remove unused imports", "kind", "source.organizeImports", "edit", Json.obj("changes", Map.of(uri, edits))));
            }
        }
        return out;
    }

    private static Map<String, Object> removeLine(Analyzer.Compiled c, int s, int e) {
        int ls = c.lines.lineStart(c.lines.line(s));
        int le = e;
        while (le < c.text.length() && c.text.charAt(le) != '\n') le++;
        if (le < c.text.length()) le++;
        boolean onlyImport = c.text.substring(ls, s).isBlank();
        return Json.obj("range", c.lines.range(onlyImport ? ls : s, onlyImport ? le : e), "newText", "");
    }
}
