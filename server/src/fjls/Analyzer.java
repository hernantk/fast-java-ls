package fjls;

import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.Trees;

import javax.annotation.processing.Processor;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticCollector;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.io.IOException;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;

/**
 * Runs javac in-process on one file at a time against compiled classes of the rest of the
 * project. Used only from the server's single analysis thread.
 */
public final class Analyzer {
    /** One analysed version of one file; valid until the analysis thread is done with it. */
    public static final class Compiled {
        public final Path file;
        public final String text;
        public final int version;
        public final JavacTask task;
        public final CompilationUnitTree unit;
        public final Trees trees;
        public final List<Diagnostic<? extends JavaFileObject>> diagnostics;
        public final Text.Lines lines;
        public final long millis;

        Compiled(Path file, String text, int version, JavacTask task, CompilationUnitTree unit, List<Diagnostic<? extends JavaFileObject>> d, long millis) {
            this.file = file;
            this.text = text;
            this.version = version;
            this.task = task;
            this.unit = unit;
            this.trees = Trees.instance(task);
            this.diagnostics = d;
            this.lines = new Text.Lines(text);
            this.millis = millis;
        }
    }

    /** A source held in memory (the editor's unsaved text). */
    public static final class Source extends SimpleJavaFileObject {
        final String text;

        public Source(Path file, String text) {
            super(file.toUri(), Kind.SOURCE);
            this.text = text;
        }

        @Override
        public CharSequence getCharContent(boolean ignoreEncodingErrors) {
            return text;
        }
    }

    final Project project;
    final JavaCompiler javac = ToolProvider.getSystemJavaCompiler();
    StandardJavaFileManager fm;
    volatile Path buildDir;
    volatile boolean buildComplete;
    private Class<?> lombokProcessor;
    private Compiled last;
    private boolean configured;

    public Analyzer(Project project) {
        this.project = project;
        this.fm = javac.getStandardFileManager(null, null, StandardCharsets.UTF_8);
    }

    /** (Re)applies class path and source path; call after the classpath or build folder changed. */
    public void configure() {
        long t0 = System.nanoTime();
        try {
            List<Path> cp = new ArrayList<>();
            if (buildDir != null) cp.add(buildDir);
            // the Maven output only stands in until our build exists, or for files the build left out
            if (buildDir == null || !buildComplete) cp.addAll(project.buildOutputs);
            for (Path p : project.dependencies) if (Files.exists(p)) cp.add(p);
            fm.setLocationFromPaths(StandardLocation.CLASS_PATH, cp);
            // With our build present, classes come from it. A source path would make javac compare
            // every class with its source (and re-attribute newer sources): several times slower.
            fm.setLocationFromPaths(StandardLocation.SOURCE_PATH, buildDir != null ? List.of() : project.sourceRoots);
            Path lombok = project.lombokJar();
            lombokProcessor = null;
            if (lombok != null) {
                try {
                    ClassLoader cl = new URLClassLoader(new URL[] {lombok.toUri().toURL()}, Analyzer.class.getClassLoader());
                    lombokProcessor = Class.forName("lombok.launch.AnnotationProcessorHider$AnnotationProcessor", true, cl);
                } catch (Throwable t) {
                    Log.warn("cannot load Lombok from " + lombok + ": " + t);
                }
            }
            last = null;
            resetPool();
            configured = true;
            Log.info("analyzer configured: " + cp.size() + " classpath entries, release " + project.release + (lombokProcessor != null ? ", Lombok" : "")
                    + (buildDir != null ? ", build " + buildDir.getFileName() : "") + " (" + (System.nanoTime() - t0) / 1_000_000 + "ms)");
        } catch (IOException e) {
            Log.error("configure", e);
        }
    }

    List<String> options(boolean lint) {
        return options(lint, true);
    }

    List<String> options(boolean lint, boolean processors) {
        List<String> o = new ArrayList<>();
        o.add("--release");
        o.add(Integer.toString(project.release));
        o.add(processors && lombokProcessor != null ? "-proc:full" : "-proc:none");
        o.add("-implicit:none");
        o.add("-Xmaxerrs");
        o.add("500");
        o.add("-Xmaxwarns");
        o.add("200");
        o.add(lint ? "-Xlint:cast,divzero,empty,fallthrough,finally,removal,deprecation,unchecked,static" : "-Xlint:none");
        o.add("-XDsuppressNotes");
        return o;
    }

    void addProcessors(JavacTask task) {
        if (lombokProcessor == null) return;
        try {
            task.setProcessors(List.of((Processor) lombokProcessor.getDeclaredConstructor().newInstance()));
        } catch (Throwable t) {
            Log.warn("Lombok processor: " + t);
        }
    }

    /** Parses and attributes one file. Reuses the last result when file and version match. */
    public Compiled compile(Path file, String text, int version) {
        if (!configured) configure();
        if (last != null && version >= 0 && last.version == version && last.file.equals(file) && last.text.equals(text)) return last;
        Compiled c = compileText(file, text, version, true);
        last = c;
        return c;
    }

    /** Compiles text that is not the editor's (e.g. pruned for completion); never cached. */
    public Compiled compileText(Path file, String text, int version, boolean lint) {
        return compileText(file, text, version, lint, true);
    }

    /**
     * Without processors the file's own Lombok members are missing, but everything it uses from
     * other classes (compiled with Lombok) resolves: enough to find references, much faster.
     */
    public Compiled compileText(Path file, String text, int version, boolean lint, boolean processors) {
        if (!configured) configure();
        long t0 = System.nanoTime();
        DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
        Source src = new Source(file, text);
        JavacTask task = (JavacTask) javac.getTask(null, fm, dc, options(lint, processors), null, List.of(src));
        if (processors) addProcessors(task);
        CompilationUnitTree unit = null;
        try {
            for (CompilationUnitTree cu : task.parse()) unit = cu;
            task.analyze();
        } catch (Throwable t) {
            // javac can throw on very broken code or a processor crash; keep what we have
            Log.warn("javac failed on " + file.getFileName() + ": " + t);
        }
        List<Diagnostic<? extends JavaFileObject>> mine = new ArrayList<>();
        for (Diagnostic<? extends JavaFileObject> d : dc.getDiagnostics()) {
            if (d.getSource() == src) mine.add(d);
        }
        long ms = (System.nanoTime() - t0) / 1_000_000;
        Log.debug("compiled " + file.getFileName() + " in " + ms + "ms" + (processors ? "" : " (no processors)"));
        return new Compiled(file, text, version, task, unit, mine, ms);
    }

    /** Parses only (no attribution): outline, symbols, quick queries on other files. */
    public Compiled parse(Path file, String text) {
        if (!configured) configure();
        long t0 = System.nanoTime();
        Source src = new Source(file, text);
        JavacTask task = (JavacTask) javac.getTask(null, fm, d -> {}, List.of("-proc:none", "--release", Integer.toString(project.release)), null, List.of(src));
        CompilationUnitTree unit = null;
        try {
            for (CompilationUnitTree cu : task.parse()) unit = cu;
        } catch (Throwable t) {
            Log.warn("parse failed on " + file.getFileName() + ": " + t);
        }
        return new Compiled(file, text, -1, task, unit, List.of(), (System.nanoTime() - t0) / 1_000_000);
    }

    // ---------------------------------------------------------------- reusable javac contexts

    /*
     * A new javac context costs ~50ms before it reads a line (symbol table, module graph, platform
     * classes) and then reloads every class the file uses. The JDK's JavacTaskPool (made for
     * JShell) keeps contexts and their loaded classes between tasks: parse ~15ms, attribution
     * ~20ms. It cannot run annotation processors, so files that use Lombok keep the plain path.
     * Its tasks only live inside the callback.
     */
    private com.sun.tools.javac.api.JavacTaskPool pool;
    private boolean poolBroken = System.getenv("FJLS_NO_POOL") != null;

    /** Classes loaded by pooled contexts are cached: drop them when class files change. */
    void resetPool() {
        pool = null;
    }

    public static boolean usesLombok(String text) {
        return text.contains("lombok");
    }

    /** Runs fn on an attributed version of the text: pooled when possible, else the plain (cached) path. */
    public <T> T withAnalysis(Path file, String text, int version, boolean lint, boolean wantProcessors, Function<Compiled, T> fn) {
        if (!configured) configure();
        boolean procs = wantProcessors && lombokProcessor != null && usesLombok(text);
        if (procs || poolBroken) {
            Compiled c = version >= 0 && lint ? compile(file, text, version) : compileText(file, text, version, lint, procs);
            return fn.apply(c);
        }
        return pooled(file, text, version, options(lint, false), true, fn);
    }

    /** Runs fn on a parse (no attribution) of the text. */
    public <T> T withParse(Path file, String text, Function<Compiled, T> fn) {
        if (!configured) configure();
        if (poolBroken) return fn.apply(parse(file, text));
        return pooled(file, text, -1, List.of("-proc:none", "--release", Integer.toString(project.release)), false, fn);
    }

    private <T> T pooled(Path file, String text, int version, List<String> options, boolean analyze, Function<Compiled, T> fn) {
        try {
            if (pool == null) pool = new com.sun.tools.javac.api.JavacTaskPool(6);
            long t0 = System.nanoTime();
            DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
            Source src = new Source(file, text);
            return pool.getTask(null, fm, dc, options, null, List.of(src), task -> {
                CompilationUnitTree unit = null;
                try {
                    for (CompilationUnitTree cu : task.parse()) unit = cu;
                    if (analyze) task.analyze();
                } catch (Throwable t) {
                    Log.warn("javac failed on " + file.getFileName() + ": " + t);
                }
                List<Diagnostic<? extends JavaFileObject>> mine = new ArrayList<>();
                for (Diagnostic<? extends JavaFileObject> d : dc.getDiagnostics()) {
                    if (d.getSource() == src) mine.add(d);
                }
                long ms = (System.nanoTime() - t0) / 1_000_000;
                if (analyze) Log.debug("compiled " + file.getFileName() + " in " + ms + "ms (pooled)");
                try {
                    return fn.apply(new Compiled(file, text, version, task, unit, mine, ms));
                } finally {
                    if (analyze) {
                        try {
                            int n = PoolHygiene.purge(task);
                            Log.debug("pool: dropped " + n + " project classes");
                        } catch (Throwable t) {
                            // without the exports the context may keep stale classes: stop pooling
                            Log.warn("javac task pool disabled: " + t);
                            poolBroken = true;
                            pool = null;
                        }
                    }
                }
            });
        } catch (IllegalAccessError | NoClassDefFoundError | UnsupportedOperationException e) {
            // run without --add-exports jdk.compiler/com.sun.tools.javac.api=ALL-UNNAMED
            Log.warn("javac task pool unavailable, using plain javac tasks: " + e);
            poolBroken = true;
            return analyze ? fn.apply(compileText(file, text, version, options.contains("-Xlint:none") ? false : true, false)) : fn.apply(parse(file, text));
        }
    }

    /** Compiles a saved file into the build folder so other files see its new shape. */
    public boolean compileToBuild(Path file, String text) {
        Path out = buildDir;
        if (out == null) return false;
        long t0 = System.nanoTime();
        DiagnosticCollector<JavaFileObject> dc = new DiagnosticCollector<>();
        List<String> o = options(false);
        o.add("-d");
        o.add(out.toString());
        JavacTask task = (JavacTask) javac.getTask(null, fm, dc, o, null, List.of(new Source(file, text)));
        addProcessors(task);
        boolean ok;
        try {
            ok = task.call();
        } catch (Throwable t) {
            ok = false;
        }
        last = null;
        resetPool();
        Log.debug("compiled " + file.getFileName() + " to build in " + (System.nanoTime() - t0) / 1_000_000 + "ms ok=" + ok);
        return ok;
    }

    public void setBuildDir(Path dir, boolean complete) {
        this.buildDir = dir;
        this.buildComplete = complete;
        configure();
    }

    public static URI uri(Path p) {
        return p.toUri();
    }
}
