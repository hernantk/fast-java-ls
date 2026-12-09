package fjls;

import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.SourcePositions;
import com.sun.source.util.TreeScanner;
import com.sun.source.util.Trees;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileSystem;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;

/**
 * Names of every top-level class the project can see (JDK, dependencies, project sources), for
 * completion with auto-import and "add import" fixes, plus the project's own symbols for workspace/symbol.
 */
public final class ClassIndex {
    /** Where a class comes from: a jar, the JDK (module name) or a project source file. */
    public record Origin(Path jar, String module, Path source) {}

    public record Sym(String name, int kind, String container, Path file, int line, int col, int endLine, int endCol) {}

    private volatile Map<String, List<String>> bySimple = Map.of();
    private volatile Map<String, Origin> origins = Map.of();
    private volatile Set<String> packages = Set.of();
    /** package -> direct sub-packages and classes */
    private volatile Map<String, List<String>> byPackage = Map.of();
    private final Map<String, List<Sym>> symbolsByFile = new ConcurrentHashMap<>();
    /** project types: fqn -> source file (kept up to date on save) */
    private final Map<String, Path> projectTypes = new ConcurrentHashMap<>();
    public volatile boolean ready;

    private static final List<String> HIDDEN = List.of("sun.", "com.sun.", "jdk.", "java.awt.List", "org.graalvm.", "io.micrometer.shaded.",
            "org.apache.xerces.", "org.apache.xml.", "org.apache.xalan.", "org.apache.bcel.", "javax.swing.text.html.parser.");

    public static boolean hidden(String fqn) {
        for (String h : HIDDEN) if (fqn.startsWith(h)) return true;
        return fqn.contains(".internal.") || fqn.contains(".shaded.") || fqn.contains(".impl.") && fqn.startsWith("com.sun");
    }

    public void build(Project project) {
        long t0 = System.nanoTime();
        Map<String, List<String>> simple = new HashMap<>(1 << 16);
        Map<String, Origin> orig = new HashMap<>(1 << 16);
        Set<String> pkgs = new java.util.HashSet<>(1 << 12);
        indexJdk(simple, orig, pkgs);
        long t1 = System.nanoTime();
        for (Path jar : project.dependencies) {
            if (Files.isDirectory(jar)) indexDir(jar, simple, orig, pkgs);
            else indexJar(jar, simple, orig, pkgs);
        }
        long t2 = System.nanoTime();
        List<Path> files = project.sourceFiles();
        indexSources(files, simple, orig, pkgs);
        long t3 = System.nanoTime();
        Map<String, List<String>> members = new HashMap<>(pkgs.size() * 2);
        for (String p : pkgs) {
            int d = p.lastIndexOf('.');
            if (d > 0) members.computeIfAbsent(p.substring(0, d), k -> new ArrayList<>()).add(p);
        }
        for (String c : orig.keySet()) {
            int d = c.lastIndexOf('.');
            members.computeIfAbsent(d > 0 ? c.substring(0, d) : "", k -> new ArrayList<>()).add(c);
        }
        bySimple = simple;
        origins = orig;
        packages = pkgs;
        byPackage = members;
        ready = true;
        Log.info(String.format("class index: %d classes (jdk %dms, jars %dms, sources %d files %dms)", orig.size(),
                (t1 - t0) / 1_000_000, (t2 - t1) / 1_000_000, files.size(), (t3 - t2) / 1_000_000));
    }

    private static void add(String fqn, Origin o, Map<String, List<String>> simple, Map<String, Origin> orig, Set<String> pkgs) {
        if (orig.putIfAbsent(fqn, o) != null) return;
        int dot = fqn.lastIndexOf('.');
        String s = fqn.substring(dot + 1);
        simple.computeIfAbsent(s, k -> new ArrayList<>(2)).add(fqn);
        if (dot > 0) {
            String p = fqn.substring(0, dot);
            while (pkgs.add(p)) {
                int d = p.lastIndexOf('.');
                if (d < 0) break;
                p = p.substring(0, d);
            }
        }
    }

    private void indexJdk(Map<String, List<String>> simple, Map<String, Origin> orig, Set<String> pkgs) {
        try {
            FileSystem jrt = FileSystems.getFileSystem(URI.create("jrt:/"));
            Path modules = jrt.getPath("/modules");
            try (Stream<Path> mods = Files.list(modules)) {
                for (Path m : (Iterable<Path>) mods::iterator) {
                    String mod = m.getFileName().toString().replace("/", "");
                    if (!(mod.startsWith("java.") || mod.equals("jdk.httpserver") || mod.equals("jdk.jfr") || mod.equals("jdk.management"))) continue;
                    Origin o = new Origin(null, mod, null);
                    try (Stream<Path> s = Files.walk(m)) {
                        s.forEach(p -> {
                            String n = p.toString();
                            if (!n.endsWith(".class") || n.indexOf('$') >= 0 || n.endsWith("module-info.class") || n.endsWith("package-info.class")) return;
                            String rel = n.substring(m.toString().length() + 1, n.length() - 6).replace('/', '.');
                            if (!hidden(rel)) add(rel, o, simple, orig, pkgs);
                        });
                    }
                }
            }
        } catch (Exception e) {
            Log.warn("jdk index: " + e);
        }
    }

    private static void indexJar(Path jar, Map<String, List<String>> simple, Map<String, Origin> orig, Set<String> pkgs) {
        if (!Files.isRegularFile(jar)) return;
        Origin o = new Origin(jar, null, null);
        try (ZipFile z = new ZipFile(jar.toFile())) {
            Enumeration<? extends ZipEntry> en = z.entries();
            while (en.hasMoreElements()) {
                String n = en.nextElement().getName();
                if (!n.endsWith(".class") || n.indexOf('$') >= 0 || n.startsWith("META-INF/") || n.endsWith("module-info.class")
                        || n.endsWith("package-info.class")) continue;
                String fqn = n.substring(0, n.length() - 6).replace('/', '.');
                if (!hidden(fqn)) add(fqn, o, simple, orig, pkgs);
            }
        } catch (Exception e) {
            Log.debug("jar index " + jar + ": " + e);
        }
    }

    private static void indexDir(Path dir, Map<String, List<String>> simple, Map<String, Origin> orig, Set<String> pkgs) {
        Origin o = new Origin(dir, null, null);
        try (Stream<Path> s = Files.walk(dir)) {
            s.forEach(p -> {
                String n = dir.relativize(p).toString().replace('\\', '/');
                if (!n.endsWith(".class") || n.indexOf('$') >= 0 || n.endsWith("module-info.class") || n.endsWith("package-info.class")) return;
                add(n.substring(0, n.length() - 6).replace('/', '.'), o, simple, orig, pkgs);
            });
        } catch (Exception e) {
            Log.debug("dir index " + dir + ": " + e);
        }
    }

    // ---------------------------------------------------------------- project sources

    private void indexSources(List<Path> files, Map<String, List<String>> simple, Map<String, Origin> orig, Set<String> pkgs) {
        if (files.isEmpty()) return;
        JavaCompiler jc = ToolProvider.getSystemJavaCompiler();
        try (StandardJavaFileManager fm = jc.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            // parse in chunks: memory stays flat on big projects
            for (int i = 0; i < files.size(); i += 400) {
                List<Path> chunk = files.subList(i, Math.min(files.size(), i + 400));
                JavacTask task = (JavacTask) jc.getTask(null, fm, d -> {}, List.of("-proc:none"), null, fm.getJavaFileObjectsFromPaths(chunk));
                for (CompilationUnitTree cu : task.parse()) {
                    Path file = Text.normalize(Path.of(cu.getSourceFile().toUri()));
                    for (Sym s : symbols(task, cu, file)) {
                        if (s.kind == 5 || s.kind == 11 || s.kind == 10 || s.kind == 23) { // class, interface, enum, struct(record)
                            String fqn = s.container.isEmpty() ? s.name : s.container + "." + s.name;
                            if (fqnIsTopLevel(cu, s)) {
                                projectTypes.put(fqn, file);
                                add(fqn, new Origin(null, null, file), simple, orig, pkgs);
                            }
                        }
                    }
                }
            }
        } catch (Exception e) {
            Log.warn("source index: " + e);
        }
    }

    private static boolean fqnIsTopLevel(CompilationUnitTree cu, Sym s) {
        String pkg = cu.getPackageName() == null ? "" : cu.getPackageName().toString();
        return s.container.equals(pkg);
    }

    /** Re-reads a project file's symbols (after save). */
    public void update(JavacTask task, CompilationUnitTree cu, Path file) {
        List<Sym> syms = symbols(task, cu, file);
        String pkg = cu.getPackageName() == null ? "" : cu.getPackageName().toString();
        for (Sym s : syms) {
            if ((s.kind == 5 || s.kind == 11 || s.kind == 10 || s.kind == 23) && s.container.equals(pkg)) {
                String fqn = pkg.isEmpty() ? s.name : pkg + "." + s.name;
                if (projectTypes.put(fqn, file) == null) {
                    Map<String, List<String>> simple = new HashMap<>(bySimple);
                    simple.computeIfAbsent(s.name, k -> new ArrayList<>(2)).add(fqn);
                    bySimple = simple;
                    Map<String, Origin> o = new HashMap<>(origins);
                    o.put(fqn, new Origin(null, null, file));
                    origins = o;
                    Map<String, List<String>> bp = new HashMap<>(byPackage);
                    List<String> l = new ArrayList<>(bp.getOrDefault(pkg, List.of()));
                    l.add(fqn);
                    bp.put(pkg, l);
                    byPackage = bp;
                }
            }
        }
    }

    /** Symbols of one compilation unit, in LSP SymbolKind numbers. */
    public List<Sym> symbols(JavacTask task, CompilationUnitTree cu, Path file) {
        List<Sym> out = new ArrayList<>();
        SourcePositions sp = Trees.instance(task).getSourcePositions();
        LineMap lm = cu.getLineMap();
        String pkg = cu.getPackageName() == null ? "" : cu.getPackageName().toString();
        new TreeScanner<Void, String>() {
            @Override
            public Void visitClass(ClassTree t, String container) {
                String name = t.getSimpleName().toString();
                if (name.isEmpty()) return null; // anonymous
                emit(t, name, kind(t), container);
                String inner = container.isEmpty() ? name : container + "." + name;
                for (Tree m : t.getMembers()) scan(m, inner);
                return null;
            }

            @Override
            public Void visitMethod(MethodTree t, String container) {
                String name = t.getName().toString();
                boolean ctor = name.equals("<init>");
                if (ctor) name = container.substring(container.lastIndexOf('.') + 1);
                emit(t, name + "(" + params(t) + ")", ctor ? 9 : 6, container);
                return null;
            }

            @Override
            public Void visitVariable(VariableTree t, String container) {
                emit(t, t.getName().toString(), 8, container);
                return null;
            }

            void emit(Tree t, String name, int kind, String container) {
                long s = sp.getStartPosition(cu, t);
                long e = sp.getEndPosition(cu, t);
                if (s < 0) return;
                out.add(new Sym(name, kind, container, file, (int) lm.getLineNumber(s) - 1, (int) lm.getColumnNumber(s) - 1,
                        (int) lm.getLineNumber(Math.max(s, e)) - 1, (int) lm.getColumnNumber(Math.max(s, e)) - 1));
            }
        }.scan(cu.getTypeDecls(), pkg);
        symbolsByFile.put(Text.key(file), out);
        return out;
    }

    static int kind(ClassTree t) {
        switch (t.getKind()) {
            case INTERFACE: case ANNOTATION_TYPE: return 11;
            case ENUM: return 10;
            case RECORD: return 23;
            default: return 5;
        }
    }

    static String params(MethodTree t) {
        StringBuilder b = new StringBuilder();
        for (VariableTree p : t.getParameters()) {
            if (b.length() > 0) b.append(", ");
            b.append(p.getType());
        }
        return b.toString();
    }

    // ---------------------------------------------------------------- queries

    public List<String> classesNamed(String simpleName) {
        List<String> l = bySimple.get(simpleName);
        return l == null ? List.of() : l;
    }

    /** Classes whose simple name matches the prefix (prefix or camel humps). */
    public List<String> search(String prefix, int limit) {
        List<String> out = new ArrayList<>();
        if (prefix.isEmpty()) return out;
        char first = Character.toLowerCase(prefix.charAt(0));
        for (Map.Entry<String, List<String>> e : bySimple.entrySet()) {
            String n = e.getKey();
            if (Character.toLowerCase(n.charAt(0)) != first || !Text.matches(n, prefix)) continue;
            out.addAll(e.getValue());
            if (out.size() >= limit * 4) break;
        }
        return out;
    }

    public Origin origin(String fqn) {
        return origins.get(fqn);
    }

    public Path projectSource(String fqn) {
        return projectTypes.get(fqn);
    }

    public boolean isPackage(String name) {
        return packages.contains(name);
    }

    /** Direct sub-packages and classes of a package, for `java.util.` completion. */
    public List<String> packageMembers(String pkg) {
        List<String> l = byPackage.get(pkg);
        return l == null ? List.of() : l;
    }

    public List<Sym> workspaceSymbols(String query, int limit) {
        List<Sym> out = new ArrayList<>();
        for (List<Sym> l : symbolsByFile.values()) {
            for (Sym s : l) {
                String n = s.name;
                int paren = n.indexOf('(');
                if (paren >= 0) n = n.substring(0, paren);
                if (Text.matches(n, query)) {
                    out.add(s);
                    if (out.size() >= limit) return out;
                }
            }
        }
        return out;
    }

}
