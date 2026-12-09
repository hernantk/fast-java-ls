package fjls;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.PriorityBlockingQueue;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

/**
 * LSP over stdio. One reader thread, one analysis thread (javac work is serialized and
 * prioritized: what the user waits for first, diagnostics after), plus background threads for
 * the classpath, the class index and the full build.
 */
public final class Server {
    // ---------------------------------------------------------------- documents

    static final class Doc {
        final Path path;
        final String uri;
        volatile String text;
        volatile int version;

        Doc(Path path, String uri, String text, int version) {
            this.path = path;
            this.uri = uri;
            this.text = text;
            this.version = version;
        }
    }

    private final Map<String, Doc> docs = new ConcurrentHashMap<>();
    /** client's spelling of URIs, so answers point at the same documents */
    private final Map<String, String> clientUris = new ConcurrentHashMap<>();

    // ---------------------------------------------------------------- jobs

    private static final class Job implements Comparable<Job> {
        static final AtomicLong SEQ = new AtomicLong();
        final int priority;
        final long seq = SEQ.incrementAndGet();
        final Object id;
        final String method;
        final String uri;
        final Runnable run;
        volatile boolean cancelled;

        Job(int priority, Object id, String method, String uri, Runnable run) {
            this.priority = priority;
            this.id = id;
            this.method = method;
            this.uri = uri;
            this.run = run;
        }

        @Override
        public int compareTo(Job o) {
            return priority != o.priority ? Integer.compare(priority, o.priority) : Long.compare(seq, o.seq);
        }
    }

    private static final int P_INTERACTIVE = 0, P_NAVIGATION = 1, P_SAVE = 2, P_DIAGNOSTICS = 3;
    private final PriorityBlockingQueue<Job> queue = new PriorityBlockingQueue<>();
    private final Map<Object, Job> pending = new ConcurrentHashMap<>();
    private final ScheduledExecutorService timers = Executors.newSingleThreadScheduledExecutor(r -> daemon(r, "fjls-timers"));
    private final Map<String, ScheduledFuture<?>> diagTimers = new ConcurrentHashMap<>();

    // ---------------------------------------------------------------- state

    private final InputStream in;
    private final OutputStream out;
    private Project project;
    private Analyzer analyzer;
    private Features features;
    private Builder builder;
    private final ClassIndex index = new ClassIndex();
    private volatile boolean classpathReady;
    private volatile boolean firstBuildDone;
    private volatile boolean shutdown;
    private boolean workDoneProgress;
    private boolean watchRegistration;
    private final AtomicLong requestIds = new AtomicLong();

    public Server(InputStream in, OutputStream out) {
        this.in = in;
        this.out = out;
    }

    static Thread daemon(Runnable r, String name) {
        Thread t = new Thread(r, name);
        t.setDaemon(true);
        return t;
    }

    // ---------------------------------------------------------------- transport

    public void run() throws IOException {
        Thread worker = daemon(this::workLoop, "fjls-analysis");
        worker.setPriority(Thread.NORM_PRIORITY + 1);
        worker.start();
        while (true) {
            String body = readMessage();
            if (body == null) {
                Log.info("stdin closed, exiting");
                System.exit(0);
            }
            Object msg;
            try {
                msg = Json.parse(body);
            } catch (Exception e) {
                Log.warn("bad message: " + e);
                continue;
            }
            try {
                dispatch(msg);
            } catch (Throwable t) {
                Log.error("dispatch", t);
            }
        }
    }

    private String readMessage() throws IOException {
        int length = -1;
        StringBuilder line = new StringBuilder();
        while (true) {
            int c = in.read();
            if (c < 0) return null;
            if (c == '\n') {
                String l = line.toString().trim();
                line.setLength(0);
                if (l.isEmpty()) {
                    if (length >= 0) break;
                    continue;
                }
                int colon = l.indexOf(':');
                if (colon > 0 && l.substring(0, colon).trim().equalsIgnoreCase("Content-Length")) {
                    length = Integer.parseInt(l.substring(colon + 1).trim());
                }
            } else if (c != '\r') {
                line.append((char) c);
            }
        }
        byte[] buf = in.readNBytes(length);
        if (buf.length < length) return null;
        return new String(buf, StandardCharsets.UTF_8);
    }

    private void send(Object msg) {
        byte[] body = Json.write(msg).getBytes(StandardCharsets.UTF_8);
        byte[] head = ("Content-Length: " + body.length + "\r\n\r\n").getBytes(StandardCharsets.US_ASCII);
        synchronized (out) {
            try {
                out.write(head);
                out.write(body);
                out.flush();
            } catch (IOException e) {
                Log.warn("write failed: " + e);
                System.exit(1);
            }
        }
    }

    private void respond(Object id, Object result) {
        Map<String, Object> m = Json.obj("jsonrpc", "2.0", "id", id);
        m.put("result", result);
        send(m);
    }

    private void error(Object id, int code, String message) {
        send(Json.obj("jsonrpc", "2.0", "id", id, "error", Json.obj("code", code, "message", message)));
    }

    private void notify(String method, Object params) {
        send(Json.obj("jsonrpc", "2.0", "method", method, "params", params));
    }

    private void request(String method, Object params) {
        send(Json.obj("jsonrpc", "2.0", "id", "fjls-" + requestIds.incrementAndGet(), "method", method, "params", params));
    }

    // ---------------------------------------------------------------- dispatch

    @SuppressWarnings("unchecked")
    private void dispatch(Object msg) {
        String method = Json.str(msg, "method");
        Object id = Json.get(msg, "id");
        Object params = Json.get(msg, "params");
        if (method == null) return; // a response to one of our requests
        Log.debug("<- " + method);
        switch (method) {
            case "initialize" -> respond(id, initialize(params));
            case "initialized" -> initialized();
            case "shutdown" -> {
                shutdown = true;
                respond(id, null);
            }
            case "exit" -> System.exit(shutdown ? 0 : 1);
            case "$/cancelRequest" -> {
                Job j = pending.get(Json.get(params, "id"));
                if (j != null) j.cancelled = true;
            }
            case "textDocument/didOpen" -> didOpen(params);
            case "textDocument/didChange" -> didChange(params);
            case "textDocument/didSave" -> didSave(params);
            case "textDocument/didClose" -> didClose(params);
            case "workspace/didChangeWatchedFiles" -> watchedFilesChanged(params);
            case "workspace/didChangeConfiguration", "$/setTrace", "window/workDoneProgress/cancel" -> { }
            case "textDocument/completion" -> docRequest(P_INTERACTIVE, id, method, params, true, (d, off) -> features.completion(d.path, d.text, off));
            case "textDocument/hover" -> docRequest(P_INTERACTIVE, id, method, params, true, (d, off) -> analyzed(d, c -> features.hover(c, off)));
            case "textDocument/signatureHelp" -> docRequest(P_INTERACTIVE, id, method, params, true, (d, off) -> analyzed(d, c -> features.signatureHelp(c, off)));
            case "textDocument/documentHighlight" -> docRequest(P_INTERACTIVE, id, method, params, true, (d, off) -> analyzed(d, c -> features.highlights(c, off)));
            case "textDocument/definition", "textDocument/declaration" -> docRequest(P_INTERACTIVE, id, method, params, false, (d, off) -> analyzed(d, c -> features.definition(c, off)));
            case "textDocument/references" -> docRequest(P_NAVIGATION, id, method, params, false,
                    (d, off) -> analyzed(d, c -> features.references(c, off, Json.bool(params, "context", "includeDeclaration"))));
            case "textDocument/rename" -> docRequest(P_NAVIGATION, id, method, params, false,
                    (d, off) -> analyzed(d, c -> features.rename(c, off, Json.str(params, "newName"))));
            case "textDocument/documentSymbol" -> docRequest(P_INTERACTIVE, id, method, params, true,
                    (d, off) -> analyzer.withParse(d.path, d.text, features::documentSymbols));
            case "textDocument/codeAction" -> docRequest(P_INTERACTIVE, id, method, params, true, (d, off) -> {
                Object ctx = Json.get(params, "context");
                return analyzed(d, c -> features.codeActions(c, Json.map(params, "range"), (List<Object>) Json.get(ctx, "diagnostics"), (List<Object>) Json.get(ctx, "only")));
            });
            case "workspace/symbol" -> enqueue(new Job(P_INTERACTIVE, id, method, null, () -> respond(id, workspaceSymbols(Json.str(params, "query")))));
            default -> {
                if (id != null) error(id, -32601, "Unsupported: " + method);
            }
        }
    }

    interface DocFn {
        Object apply(Doc d, int offset) throws Exception;
    }

    private void docRequest(int priority, Object id, String method, Object params, boolean supersede, DocFn fn) {
        String uri = Json.str(params, "textDocument", "uri");
        Object position = Json.get(params, "position");
        if (supersede) {
            // only the newest completion / hover / ... of a document matters
            for (Job j : pending.values()) {
                if (j.method.equals(method) && uri != null && uri.equals(j.uri)) j.cancelled = true;
            }
        }
        enqueue(new Job(priority, id, method, uri, () -> {
            Doc d = doc(uri);
            if (d == null) {
                respond(id, null);
                return;
            }
            int off = position == null ? 0 : new Text.Lines(d.text).offset(position);
            long t0 = System.nanoTime();
            try {
                Object r = fn.apply(d, off);
                respond(id, r);
            } catch (LspException e) {
                error(id, e.code, e.getMessage());
            } catch (Throwable t) {
                Log.error(method + " failed", t);
                error(id, -32603, method + " failed: " + t);
            }
            Log.debug(method + " " + (System.nanoTime() - t0) / 1_000_000 + "ms");
        }));
    }

    private void enqueue(Job j) {
        if (j.id != null) pending.put(j.id, j);
        queue.add(j);
    }

    /** After this long without work, a full GC shrinks the heap and gives the memory back to the OS. */
    private static final long IDLE_GC_MS = 15_000;
    private volatile boolean busySinceGc = true;

    /** Marks work done outside the queue (the background build) so the next idle period collects. */
    void markBusy() {
        busySinceGc = true;
    }

    private void workLoop() {
        while (true) {
            Job j;
            try {
                j = queue.poll(IDLE_GC_MS, TimeUnit.MILLISECONDS);
            } catch (InterruptedException e) {
                return;
            }
            if (j == null) {
                if (busySinceGc) {
                    busySinceGc = false;
                    long t0 = System.nanoTime();
                    System.gc();
                    Log.debug("idle gc " + (System.nanoTime() - t0) / 1_000_000 + "ms");
                }
                continue;
            }
            busySinceGc = true;
            if (j.id != null) pending.remove(j.id);
            if (j.cancelled) {
                if (j.id != null) error(j.id, -32800, "cancelled");
                continue;
            }
            long t0 = System.nanoTime();
            try {
                j.run.run();
            } catch (Throwable t) {
                Log.error("job " + j.method, t);
                if (j.id != null) error(j.id, -32603, String.valueOf(t));
            }
            Log.debug("job " + j.method + " " + (System.nanoTime() - t0) / 1_000_000 + "ms, queued " + queue.size());
        }
    }

    private Doc doc(String uri) {
        Path p = Text.path(uri);
        if (p == null) return null;
        Doc d = docs.get(Text.key(p));
        if (d != null) return d;
        try {
            return new Doc(p, uri, Files.readString(p), -1);
        } catch (IOException e) {
            return null;
        }
    }

    private <T> T analyzed(Doc d, java.util.function.Function<Analyzer.Compiled, T> fn) {
        return analyzer.withAnalysis(d.path, d.text, d.version, true, true, fn);
    }

    String uriOf(Path p) {
        String u = clientUris.get(Text.key(p));
        return u != null ? u : Text.uri(p);
    }

    String openText(Path p) {
        Doc d = docs.get(Text.key(p));
        return d == null ? null : d.text;
    }

    // ---------------------------------------------------------------- lifecycle

    private Map<String, Object> initialize(Object params) {
        String rootUri = Json.str(params, "rootUri");
        if (rootUri == null) {
            Object folders = Json.get(params, "workspaceFolders");
            if (folders instanceof List<?> l && !l.isEmpty()) rootUri = Json.str(l.get(0), "uri");
        }
        Path root = rootUri != null ? Text.path(rootUri) : null;
        if (root == null && Json.str(params, "rootPath") != null) root = Text.normalize(Path.of(Json.str(params, "rootPath")));
        if (root == null) root = Text.normalize(Path.of("."));
        Log.info("root " + root);
        project = new Project(root);
        analyzer = new Analyzer(project);
        builder = new Builder(project);
        features = new Features(analyzer, index, project, this::openText, this::uriOf);
        Object caps = Json.get(params, "capabilities");
        features.snippets = Json.get(caps, "textDocument", "completion", "completionItem", "snippetSupport") == null
                || Json.bool(caps, "textDocument", "completion", "completionItem", "snippetSupport");
        workDoneProgress = Json.bool(caps, "window", "workDoneProgress");
        watchRegistration = Json.bool(caps, "workspace", "didChangeWatchedFiles", "dynamicRegistration");
        watchParent(Json.get(params, "processId"));

        // a build of an earlier session makes the first answers right before the new build ends
        Path previous = builder.previous();
        if (previous != null) {
            analyzer.buildDir = previous;
            analyzer.buildComplete = builder.previousComplete();
        }

        Map<String, Object> capabilities = Json.obj(
                "textDocumentSync", Json.obj("openClose", true, "change", 2, "save", Json.obj("includeText", false)),
                "completionProvider", Json.obj("triggerCharacters", List.of(".", "@", ":"), "resolveProvider", false),
                "hoverProvider", true,
                "signatureHelpProvider", Json.obj("triggerCharacters", List.of("(", ","), "retriggerCharacters", List.of(")")),
                "definitionProvider", true,
                "declarationProvider", true,
                "referencesProvider", true,
                "documentHighlightProvider", true,
                "documentSymbolProvider", true,
                "workspaceSymbolProvider", true,
                "renameProvider", true,
                "codeActionProvider", Json.obj("codeActionKinds", List.of("quickfix", "source.organizeImports")));
        return Json.obj("capabilities", capabilities, "serverInfo", Json.obj("name", "fast-java-ls", "version", Main.VERSION));
    }

    private void watchParent(Object pid) {
        List<ProcessHandle> watch = new ArrayList<>();
        ProcessHandle.current().parent().ifPresent(watch::add);
        if (pid instanceof Number n) ProcessHandle.of(n.longValue()).ifPresent(watch::add);
        if (watch.isEmpty()) return;
        timers.scheduleAtFixedRate(() -> {
            for (ProcessHandle h : watch) {
                if (!h.isAlive()) {
                    Log.info("parent process " + h.pid() + " is gone, exiting");
                    System.exit(0);
                }
            }
        }, 3, 3, TimeUnit.SECONDS);
    }

    private void initialized() {
        if (watchRegistration) {
            request("client/registerCapability", Json.obj("registrations", List.of(Json.obj("id", "fjls-watch", "method", "workspace/didChangeWatchedFiles",
                    "registerOptions", Json.obj("watchers", List.of(Json.obj("globPattern", "**/*.java"), Json.obj("globPattern", "**/pom.xml"),
                            Json.obj("globPattern", "**/build.gradle*")))))));
        }
        daemon(this::startup, "fjls-startup").start();
    }

    private void startup() {
        long t0 = System.nanoTime();
        String token = progressBegin("Java: loading project");
        project.resolveClasspath();
        enqueue(new Job(P_INTERACTIVE, null, "configure", null, () -> analyzer.configure()));
        classpathReady = true;
        progressReport(token, "classpath ready (" + project.dependencies.size() + " jars)");
        rediagnoseAll();
        Log.info("ready in " + (System.nanoTime() - t0) / 1_000_000 + "ms");
        Thread idx = daemon(() -> index.build(project), "fjls-index");
        idx.setPriority(Thread.MIN_PRIORITY + 1);
        idx.start();
        if (builder.upToDate()) {
            // same sources, classpath and release as the build of the last session
            Log.info("build " + builder.previous().getFileName() + " is up to date");
        } else {
            progressReport(token, "compiling project");
            rebuild();
        }
        markBusy();
        if (!firstBuildDone) {
            firstBuildDone = true;
            rediagnoseAll(); // also when the build produced nothing
        }
        progressEnd(token, "Java project ready");
    }

    private final Object buildLock = new Object();

    /**
     * Brings the build folder up to date (incrementally when the builder can). One build at a
     * time, and each waits until the analysis thread has applied it, so the next one starts from
     * the folder and manifest as they really are.
     */
    private void rebuild() {
        synchronized (buildLock) {
            java.util.concurrent.CompletableFuture<Void> applied = new java.util.concurrent.CompletableFuture<>();
            boolean[] called = {false};
            builder.build((dir, complete, apply) -> {
                called[0] = true;
                enqueue(new Job(P_INTERACTIVE, null, "setBuildDir", null, () -> {
                    try {
                        if (apply != null) apply.run();
                        analyzer.setBuildDir(dir, complete);
                        rediagnoseAll();
                    } finally {
                        applied.complete(null);
                    }
                }));
            });
            if (called[0]) applied.join();
            markBusy();
        }
    }

    private String progressBegin(String title) {
        if (!workDoneProgress) return null;
        String token = "fjls-" + requestIds.incrementAndGet();
        request("window/workDoneProgress/create", Json.obj("token", token));
        notify("$/progress", Json.obj("token", token, "value", Json.obj("kind", "begin", "title", title, "cancellable", false)));
        return token;
    }

    private void progressReport(String token, String message) {
        if (token != null) notify("$/progress", Json.obj("token", token, "value", Json.obj("kind", "report", "message", message)));
    }

    private void progressEnd(String token, String message) {
        if (token != null) notify("$/progress", Json.obj("token", token, "value", Json.obj("kind", "end", "message", message)));
    }

    // ---------------------------------------------------------------- documents

    private void didOpen(Object params) {
        Object td = Json.get(params, "textDocument");
        String uri = Json.str(td, "uri");
        Path p = Text.path(uri);
        if (p == null) return;
        clientUris.put(Text.key(p), uri);
        docs.put(Text.key(p), new Doc(p, uri, Json.str(td, "text"), Json.integer(td, "version")));
        scheduleDiagnostics(uri, 0);
    }

    @SuppressWarnings("unchecked")
    private void didChange(Object params) {
        String uri = Json.str(params, "textDocument", "uri");
        Path p = Text.path(uri);
        if (p == null) return;
        Doc d = docs.get(Text.key(p));
        if (d == null) return;
        d.text = Text.applyChanges(d.text, (List<Object>) Json.get(params, "contentChanges"));
        d.version = Json.integer(params, "textDocument", "version");
        scheduleDiagnostics(uri, 250);
    }

    private void didSave(Object params) {
        String uri = Json.str(params, "textDocument", "uri");
        Path p = Text.path(uri);
        if (p == null) return;
        Doc d = docs.get(Text.key(p));
        if (d == null || !project.isSource(p)) return;
        String text = d.text;
        enqueue(new Job(P_SAVE, null, "save", uri, () -> {
            analyzer.compileToBuild(p, text);
            analyzer.withParse(p, text, parsed -> {
                if (parsed.unit != null) index.update(parsed.task, parsed.unit, p);
                return null;
            });
            // files that use this one may have changed meaning
            for (Doc other : docs.values()) if (!other.path.equals(p)) scheduleDiagnostics(other.uri, 50);
        }));
    }

    private void didClose(Object params) {
        String uri = Json.str(params, "textDocument", "uri");
        Path p = Text.path(uri);
        if (p == null) return;
        docs.remove(Text.key(p));
        ScheduledFuture<?> f = diagTimers.remove(uri);
        if (f != null) f.cancel(false);
        notify("textDocument/publishDiagnostics", Json.obj("uri", uri, "diagnostics", List.of()));
    }

    private ScheduledFuture<?> rebuildTimer;

    @SuppressWarnings("unchecked")
    private synchronized void watchedFilesChanged(Object params) {
        boolean pom = false, java = false;
        for (Object ch : (List<Object>) Json.get(params, "changes")) {
            String u = Json.str(ch, "uri");
            if (u == null) continue;
            if (u.endsWith("pom.xml") || u.contains("build.gradle")) pom = true;
            else if (u.endsWith(".java")) {
                Path p = Text.path(u);
                // edits of open files arrive through didChange / didSave
                if (p != null && !docs.containsKey(Text.key(p))) java = true;
            }
        }
        if (!pom && !java) return;
        boolean reloadClasspath = pom;
        if (rebuildTimer != null) rebuildTimer.cancel(false);
        rebuildTimer = timers.schedule(() -> daemon(() -> {
            if (reloadClasspath) {
                project.resolveClasspath();
                enqueue(new Job(P_INTERACTIVE, null, "configure", null, () -> analyzer.configure()));
                index.build(project);
            }
            rebuild();
        }, "fjls-rebuild").start(), pom ? 1500 : 3000, TimeUnit.MILLISECONDS);
    }

    private void rediagnoseAll() {
        for (Doc d : docs.values()) scheduleDiagnostics(d.uri, 0);
    }

    private void scheduleDiagnostics(String uri, long delayMs) {
        ScheduledFuture<?> old = diagTimers.get(uri);
        if (old != null) old.cancel(false);
        diagTimers.put(uri, timers.schedule(() -> enqueue(new Job(P_DIAGNOSTICS, null, "diagnostics", uri, () -> publishDiagnostics(uri))),
                delayMs, TimeUnit.MILLISECONDS));
    }

    private void publishDiagnostics(String uri) {
        if (!classpathReady) return; // everything would be red; we come back once it is known
        // Without a build, other project classes come from source without Lombok's members:
        // wait for the first build rather than show false errors.
        if (analyzer.buildDir == null && !firstBuildDone && project.lombokJar() != null) return;
        Path p = Text.path(uri);
        if (p == null) return;
        Doc d = docs.get(Text.key(p));
        if (d == null) return;
        int version = d.version;
        List<Object> diags = analyzed(d, c -> features.diagnostics(c));
        if (d.version != version) return; // changed meanwhile: a newer run is scheduled
        notify("textDocument/publishDiagnostics", Json.obj("uri", uri, "version", version, "diagnostics", diags));
    }

    private List<Object> workspaceSymbols(String query) {
        List<Object> out = new ArrayList<>();
        if (query == null) query = "";
        for (ClassIndex.Sym s : index.workspaceSymbols(query, 300)) {
            out.add(Json.obj("name", s.name(), "kind", s.kind(), "containerName", s.container(),
                    "location", Json.obj("uri", uriOf(s.file()), "range", Json.obj("start", Json.obj("line", s.line(), "character", s.col()),
                            "end", Json.obj("line", s.endLine(), "character", s.endCol())))));
        }
        return out;
    }
}
