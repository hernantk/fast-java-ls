package fjls;

import com.sun.source.util.JavacTask;
import com.sun.source.util.TaskEvent;
import com.sun.source.util.TaskListener;

import javax.lang.model.element.TypeElement;
import javax.lang.model.util.Elements;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticCollector;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.stream.Stream;

/**
 * Compiles the project, with its annotation processors, into the cache folder (never into the
 * project). Single-file analysis then reads the other classes from there: fast and correct with
 * Lombok and generated code. Runs on its own thread with its own file manager.
 *
 * Each build writes a manifest: the classpath stamp, every source file's size and time, and the
 * classes each source produced. The next build then compiles only the sources that changed and
 * deletes the classes of removed ones, which takes a fraction of the time and memory of a full
 * build. A full build runs when there is no complete earlier build, when the classpath or release
 * changed, or when many files changed.
 *
 * Classes of unchanged files that use a changed one are not recompiled: they still describe
 * their own members correctly, and the editor checks a file from its source when it is opened.
 */
public final class Builder {
    /** Callback: the build folder is ready once {@code apply} (if any) ran on the analysis thread. */
    public interface Done {
        void accept(Path dir, boolean complete, Runnable apply);
    }

    private static final String MANIFEST = ".manifest";
    /** More changed files than this share of the project: a full build costs about the same. */
    private static final double FULL_BUILD_SHARE = 0.3;

    private final Project project;
    private int generation;

    public Builder(Project project) {
        this.project = project;
        try (Stream<Path> s = Files.list(project.cacheDir)) {
            generation = s.map(p -> p.getFileName().toString()).filter(n -> n.startsWith("classes-"))
                    .mapToInt(n -> { try { return Integer.parseInt(n.substring(8)); } catch (Exception e) { return 0; } }).max().orElse(0);
        } catch (IOException e) {
            generation = 0;
        }
    }

    /** The newest build of an earlier session, usable right away while a new one runs. */
    public Path previous() {
        Path p = project.cacheDir.resolve("classes-" + generation);
        return Files.isRegularFile(p.resolve(".complete")) ? p : null;
    }

    public boolean previousComplete() {
        try {
            return Files.readString(project.cacheDir.resolve("classes-" + generation).resolve(".complete")).equals("all");
        } catch (IOException e) {
            return false;
        }
    }

    // ---------------------------------------------------------------- manifest

    private record Manifest(String classpath, Map<String, String> files, Map<String, Set<String>> outputs) {
        static Manifest read(Path dir) {
            try {
                List<String> lines = Files.readAllLines(dir.resolve(MANIFEST), StandardCharsets.UTF_8);
                if (lines.isEmpty()) return null;
                Map<String, String> files = new HashMap<>();
                Map<String, Set<String>> outputs = new HashMap<>();
                for (String line : lines.subList(1, lines.size())) {
                    String[] f = line.split("\t", 3);
                    if (f.length < 3) continue;
                    if (f[0].equals("F")) files.put(f[1], f[2]);
                    else if (f[0].equals("O")) outputs.put(f[1], new TreeSet<>(List.of(f[2].split(","))));
                }
                return new Manifest(lines.get(0), files, outputs);
            } catch (IOException e) {
                return null;
            }
        }

        void write(Path dir) throws IOException {
            StringBuilder b = new StringBuilder(classpath).append('\n');
            files.forEach((k, v) -> b.append("F\t").append(k).append('\t').append(v).append('\n'));
            outputs.forEach((k, v) -> {
                if (!v.isEmpty()) b.append("O\t").append(k).append('\t').append(String.join(",", v)).append('\n');
            });
            Files.writeString(dir.resolve(MANIFEST), b, StandardCharsets.UTF_8);
        }
    }

    private String classpathStamp() {
        StringBuilder b = new StringBuilder().append(project.release).append('|');
        for (Path d : project.dependencies) b.append(d).append(';');
        return Project.sha1(b.toString());
    }

    private static Map<String, String> signatures(List<Path> files) {
        Map<String, String> m = new LinkedHashMap<>();
        for (Path f : files) {
            try {
                m.put(f.toString(), Files.size(f) + ":" + Files.getLastModifiedTime(f).toMillis());
            } catch (IOException e) {
                m.put(f.toString(), "?");
            }
        }
        return m;
    }

    /** Whether the newest complete build was made from the sources and classpath as they are now. */
    public boolean upToDate() {
        Path p = previous();
        if (p == null || !previousComplete()) return false;
        Manifest m = Manifest.read(p);
        return m != null && m.classpath.equals(classpathStamp()) && m.files.equals(signatures(project.sourceFiles()));
    }

    // ---------------------------------------------------------------- builds

    /** Brings the build up to date, incrementally when it can; calls back when something compiled. */
    public void build(Done done) {
        List<Path> files = project.sourceFiles();
        if (files.isEmpty()) return;
        String cp = classpathStamp();
        Map<String, String> now = signatures(files);
        Path prev = previous();
        // a partial build works too: the files it left out have no entry, so they count as changed
        Manifest m = prev != null ? Manifest.read(prev) : null;
        if (m != null && m.classpath.equals(cp)) {
            Set<Path> changed = new LinkedHashSet<>();
            for (Path f : files) if (!now.get(f.toString()).equals(m.files.get(f.toString()))) changed.add(f);
            Set<String> deleted = new HashSet<>(m.files.keySet());
            deleted.removeAll(now.keySet());
            if (changed.isEmpty() && deleted.isEmpty()) return;
            if (changed.size() <= Math.max(20, files.size() * FULL_BUILD_SHARE)) {
                incremental(prev, m, changed, deleted, now, done);
                return;
            }
        }
        full(files, cp, now, done);
    }

    private void full(List<Path> files, String cp, Map<String, String> now, Done done) {
        long t0 = System.nanoTime();
        generation++;
        Path out = project.cacheDir.resolve("classes-" + generation);
        Path gen = project.cacheDir.resolve("generated-" + generation);
        try {
            Files.createDirectories(out);
            Files.createDirectories(gen);
        } catch (IOException e) {
            Log.error("build dirs", e);
            return;
        }
        List<Path> cpPaths = new ArrayList<>();
        cpPaths.add(out);
        cpPaths.addAll(project.buildOutputs); // classes we had to leave out come from the last Maven build
        cpPaths.addAll(project.dependencies);
        Result r = compile(new LinkedHashSet<>(files), out, gen, cpPaths);
        long ms = (System.nanoTime() - t0) / 1_000_000;
        Log.info("build " + generation + ": " + files.size() + " files in " + ms + "ms"
                + (r.failed.isEmpty() ? "" : ", " + r.failed.size() + " left out"));
        if (!hasClasses(out)) return;
        try {
            // failed files keep no signature, so the next build retries them
            Map<String, String> sigs = new LinkedHashMap<>(now);
            for (Path f : r.failed) sigs.remove(f.toString());
            new Manifest(cp, sigs, r.outputs).write(out);
            Files.writeString(out.resolve(".complete"), r.failed.isEmpty() ? "all" : "partial");
        } catch (IOException e) {
            Log.error("build manifest", e);
        }
        done.accept(out, r.failed.isEmpty(), null);
        cleanOld();
    }

    /**
     * Compiles the changed files into a scratch folder against the previous build; the returned
     * apply step (run when no analysis reads the folder) moves them in and drops stale classes.
     */
    private void incremental(Path prev, Manifest m, Set<Path> changed, Set<String> deleted,
                             Map<String, String> now, Done done) {
        long t0 = System.nanoTime();
        Path tmp = project.cacheDir.resolve("incremental");
        Path gen = project.cacheDir.resolve("generated-" + generation);
        delete(tmp);
        try {
            Files.createDirectories(tmp);
            Files.createDirectories(gen);
        } catch (IOException e) {
            Log.error("build dirs", e);
            return;
        }
        List<Path> cpPaths = new ArrayList<>();
        cpPaths.add(tmp);
        cpPaths.add(prev);
        cpPaths.addAll(project.dependencies);
        Result r = changed.isEmpty() ? new Result(Set.of(), Map.of()) : compile(new LinkedHashSet<>(changed), tmp, gen, cpPaths);
        long ms = (System.nanoTime() - t0) / 1_000_000;
        Log.info("incremental build " + generation + ": " + changed.size() + " changed, " + deleted.size() + " deleted in "
                + ms + "ms" + (r.failed.isEmpty() ? "" : ", " + r.failed.size() + " failed"));

        Runnable apply = () -> {
            Map<String, String> files = new LinkedHashMap<>(m.files);
            Map<String, Set<String>> outputs = new HashMap<>(m.outputs);
            // removed sources, and classes a recompiled source no longer produces
            for (String d : deleted) {
                deleteClasses(prev, outputs.remove(d));
                files.remove(d);
            }
            for (Path f : changed) {
                String k = f.toString();
                if (r.failed.contains(f)) {
                    files.remove(k); // retried next time; its old classes stay meanwhile
                    continue;
                }
                Set<String> gone = new HashSet<>(outputs.getOrDefault(k, Set.of()));
                Set<String> fresh = r.outputs.getOrDefault(k, Set.of());
                gone.removeAll(fresh);
                deleteClasses(prev, gone);
                outputs.put(k, fresh);
                files.put(k, now.get(k));
            }
            // processor output (generated sources) keeps its own entries
            r.outputs.forEach((k, v) -> { if (!now.containsKey(k)) outputs.put(k, v); });
            moveClasses(tmp, prev);
            delete(tmp);
            try {
                new Manifest(m.classpath, files, outputs).write(prev);
                Files.writeString(prev.resolve(".complete"), r.failed.isEmpty() ? "all" : "partial");
            } catch (IOException e) {
                Log.error("build manifest", e);
            }
        };
        done.accept(prev, r.failed.isEmpty(), apply);
    }

    private record Result(Set<Path> failed, Map<String, Set<String>> outputs) {}

    /**
     * Compiles the files, leaving out those with errors (up to 4 attempts), and records which
     * classes each source file produced.
     */
    private Result compile(Set<Path> remaining, Path out, Path gen, List<Path> classpath) {
        JavaCompiler javac = ToolProvider.getSystemJavaCompiler();
        Set<Path> failed = new LinkedHashSet<>();
        Map<String, Set<String>> outputs = new HashMap<>();
        try (StandardJavaFileManager fm = javac.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            for (int attempt = 0; attempt < 4 && !remaining.isEmpty(); attempt++) {
                List<String> o = new ArrayList<>(List.of(
                        "--release", Integer.toString(project.release),
                        "-d", out.toString(), "-s", gen.toString(),
                        "-nowarn", "-Xlint:none", "-XDsuppressNotes", "-Xmaxerrs", "10000",
                        "-proc:full", "-parameters", "-g",
                        // processors come from the dependencies, as in Maven without annotationProcessorPaths
                        "-processorpath", joinPaths(project.dependencies),
                        "-classpath", joinPaths(classpath)));
                DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
                Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromPaths(remaining);
                Map<String, Set<String>> attemptOutputs = new HashMap<>();
                boolean ok;
                try {
                    JavacTask task = (JavacTask) javac.getTask(null, fm, dc, o, null, units);
                    Elements elements = task.getElements();
                    task.addTaskListener(new TaskListener() {
                        @Override
                        public void finished(TaskEvent e) {
                            TypeElement te = e.getTypeElement();
                            if (e.getKind() != TaskEvent.Kind.GENERATE || te == null || e.getSourceFile() == null) return;
                            String src = Text.normalize(Path.of(e.getSourceFile().toUri())).toString();
                            attemptOutputs.computeIfAbsent(src, k -> new TreeSet<>()).add(elements.getBinaryName(te).toString());
                        }
                    });
                    ok = task.call();
                } catch (Throwable t) {
                    Log.warn("build crashed: " + t);
                    ok = false;
                }
                outputs.putAll(attemptOutputs);
                if (ok) {
                    remaining.clear();
                    break;
                }
                Set<Path> bad = new HashSet<>();
                int errors = 0;
                for (Diagnostic<? extends JavaFileObject> d : dc.getDiagnostics()) {
                    if (d.getKind() == Diagnostic.Kind.ERROR && d.getSource() != null) {
                        bad.add(Text.normalize(Path.of(d.getSource().toUri())));
                        errors++;
                    }
                }
                Log.info("build attempt " + (attempt + 1) + ": " + errors + " errors in " + bad.size() + " files; retrying without them");
                if (bad.isEmpty() || !remaining.removeAll(bad)) break;
                failed.addAll(bad);
            }
        } catch (IOException e) {
            Log.error("build", e);
        }
        failed.addAll(remaining);
        return new Result(failed, outputs);
    }

    // ---------------------------------------------------------------- files

    private static boolean hasClasses(Path dir) {
        try (Stream<Path> s = Files.walk(dir)) {
            return s.anyMatch(p -> p.toString().endsWith(".class"));
        } catch (IOException e) {
            return false;
        }
    }

    private static void deleteClasses(Path dir, Set<String> binaryNames) {
        if (binaryNames == null) return;
        for (String n : binaryNames) {
            try {
                Files.deleteIfExists(dir.resolve(n.replace('.', '/') + ".class"));
            } catch (IOException ignored) {
            }
        }
    }

    private static void moveClasses(Path from, Path to) {
        try (Stream<Path> s = Files.walk(from)) {
            for (Path p : (Iterable<Path>) s::iterator) {
                if (!Files.isRegularFile(p)) continue;
                Path target = to.resolve(from.relativize(p).toString());
                Files.createDirectories(target.getParent());
                Files.move(p, target, StandardCopyOption.REPLACE_EXISTING);
            }
        } catch (IOException e) {
            Log.error("moving incremental build", e);
        }
    }

    private void cleanOld() {
        try (Stream<Path> s = Files.list(project.cacheDir)) {
            for (Path p : (Iterable<Path>) s::iterator) {
                String n = p.getFileName().toString();
                // the analysis thread may still read the previous build: keep it until the next one
                if ((n.startsWith("classes-") || n.startsWith("generated-")) && !n.endsWith("-" + generation)
                        && !n.endsWith("-" + (generation - 1))) delete(p);
            }
        } catch (IOException ignored) {
        }
    }

    static void delete(Path dir) {
        if (!Files.exists(dir)) return;
        try (Stream<Path> s = Files.walk(dir)) {
            s.sorted(Comparator.reverseOrder()).forEach(p -> {
                try {
                    Files.deleteIfExists(p);
                } catch (IOException ignored) {
                }
            });
        } catch (IOException ignored) {
        }
    }

    static String joinPaths(List<Path> paths) {
        StringBuilder b = new StringBuilder();
        for (Path p : paths) {
            if (b.length() > 0) b.append(java.io.File.pathSeparatorChar);
            b.append(p);
        }
        return b.toString();
    }
}
