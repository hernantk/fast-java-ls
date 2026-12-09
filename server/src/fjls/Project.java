package fjls;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.attribute.BasicFileAttributes;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HexFormat;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;

/** What we know about the workspace: source roots, dependency classpath, Java release, cache folder. */
public final class Project {
    public final Path root;
    public final Path cacheDir;
    public final List<Path> modules = new ArrayList<>();
    public final List<Path> sourceRoots = new ArrayList<>();
    /** target/classes, target/test-classes of the modules: used until our own build exists. */
    public final List<Path> buildOutputs = new ArrayList<>();
    public volatile List<Path> dependencies = List.of();
    public volatile int release;
    public volatile String classpathOrigin = "none";

    private static final Set<String> SKIP_DIRS = Set.of("target", "build", "out", "bin", "node_modules", ".git", ".idea", ".mvn", ".gradle", ".svn", "dist");

    public Project(Path root) {
        this.root = root;
        this.cacheDir = Main.cacheHome().resolve("projects").resolve(sha1(Text.key(root)).substring(0, 16));
        try {
            Files.createDirectories(cacheDir);
            Files.writeString(cacheDir.resolve("root.txt"), root.toString());
        } catch (IOException ignored) {
        }
        findModules();
        this.release = detectRelease();
    }

    // ---------------------------------------------------------------- layout

    private void findModules() {
        try {
            Files.walkFileTree(root, Set.of(), 5, new SimpleFileVisitor<>() {
                @Override
                public FileVisitResult preVisitDirectory(Path dir, BasicFileAttributes attrs) {
                    String n = dir.getFileName() == null ? "" : dir.getFileName().toString();
                    if (!dir.equals(root) && (SKIP_DIRS.contains(n) || n.startsWith("."))) return FileVisitResult.SKIP_SUBTREE;
                    if (Files.isRegularFile(dir.resolve("pom.xml")) || Files.isRegularFile(dir.resolve("build.gradle"))
                            || Files.isRegularFile(dir.resolve("build.gradle.kts"))) {
                        modules.add(dir);
                    }
                    // a module's own sources are not modules
                    if (n.equals("src")) return FileVisitResult.SKIP_SUBTREE;
                    return FileVisitResult.CONTINUE;
                }
            });
        } catch (IOException e) {
            Log.warn("module scan failed: " + e);
        }
        if (modules.isEmpty()) modules.add(root);
        for (Path m : modules) {
            for (String s : List.of("src/main/java", "src/test/java", "src/main/kotlin-java", "src/integrationTest/java")) {
                Path p = m.resolve(s);
                if (Files.isDirectory(p)) sourceRoots.add(p);
            }
            for (String s : List.of("target/classes", "target/test-classes", "build/classes/java/main", "build/classes/java/test")) {
                Path p = m.resolve(s);
                if (Files.isDirectory(p)) buildOutputs.add(p);
            }
        }
        if (sourceRoots.isEmpty()) {
            Path src = root.resolve("src");
            sourceRoots.add(Files.isDirectory(src) ? src : root);
        }
        Log.info("modules=" + modules.size() + " sourceRoots=" + sourceRoots);
    }

    public boolean isMaven() {
        return modules.stream().anyMatch(m -> Files.isRegularFile(m.resolve("pom.xml")));
    }

    /** All Java source files of the project. */
    public List<Path> sourceFiles() {
        List<Path> out = new ArrayList<>();
        for (Path r : sourceRoots) {
            try {
                Files.walkFileTree(r, new SimpleFileVisitor<>() {
                    @Override
                    public FileVisitResult preVisitDirectory(Path dir, BasicFileAttributes attrs) {
                        String n = dir.getFileName() == null ? "" : dir.getFileName().toString();
                        if (!dir.equals(r) && (SKIP_DIRS.contains(n) || n.startsWith("."))) return FileVisitResult.SKIP_SUBTREE;
                        return FileVisitResult.CONTINUE;
                    }

                    @Override
                    public FileVisitResult visitFile(Path file, BasicFileAttributes attrs) {
                        if (file.getFileName().toString().endsWith(".java")) out.add(Text.normalize(file));
                        return FileVisitResult.CONTINUE;
                    }
                });
            } catch (IOException e) {
                Log.warn("walk " + r + ": " + e);
            }
        }
        return out;
    }

    public boolean isSource(Path file) {
        String k = Text.key(file);
        for (Path r : sourceRoots) if (k.startsWith(Text.key(r) + "/")) return true;
        return false;
    }

    // ---------------------------------------------------------------- release

    private static final Pattern PROP = Pattern.compile("<(maven\\.compiler\\.release|maven\\.compiler\\.target|maven\\.compiler\\.source|java\\.version|release)>\\s*([^<\\s]+)\\s*<");

    private int detectRelease() {
        int host = Runtime.version().feature();
        int best = -1;
        for (Path m : modules) {
            Path pom = m.resolve("pom.xml");
            if (!Files.isRegularFile(pom)) continue;
            try {
                String xml = Files.readString(pom);
                java.util.Map<String, String> props = new java.util.HashMap<>();
                Matcher mt = PROP.matcher(xml);
                while (mt.find()) props.putIfAbsent(mt.group(1), mt.group(2));
                for (String k : List.of("maven.compiler.release", "release", "maven.compiler.target", "maven.compiler.source", "java.version")) {
                    String v = props.get(k);
                    if (v == null) continue;
                    if (v.startsWith("${")) v = props.get(v.substring(2, v.length() - 1));
                    int r = parseRelease(v);
                    if (r > 0) { best = Math.max(best, r); break; }
                }
            } catch (IOException ignored) {
            }
        }
        if (best <= 0) best = host;
        if (best > host) {
            Log.warn("project targets Java " + best + " but the server runs on " + host + "; analysing with " + host);
            best = host;
        }
        return Math.max(best, 8);
    }

    private static int parseRelease(String v) {
        if (v == null) return -1;
        v = v.trim();
        if (v.startsWith("1.")) v = v.substring(2);
        try {
            return Integer.parseInt(v);
        } catch (NumberFormatException e) {
            return -1;
        }
    }

    // ---------------------------------------------------------------- classpath

    /** Fills {@link #dependencies}: from the cache when the build files did not change, else by asking Maven. */
    public void resolveClasspath() {
        String stamp = buildFilesStamp();
        Path cpFile = cacheDir.resolve("classpath.txt");
        Path stampFile = cacheDir.resolve("classpath.stamp");
        try {
            if (Files.isRegularFile(cpFile) && Files.isRegularFile(stampFile) && Files.readString(stampFile).equals(stamp)) {
                List<Path> cached = parseClasspath(Files.readString(cpFile));
                if (cached.stream().allMatch(Files::exists)) {
                    dependencies = cached;
                    classpathOrigin = "cache";
                    Log.info("classpath from cache: " + cached.size() + " entries");
                    return;
                }
            }
        } catch (IOException ignored) {
        }
        List<Path> cp = null;
        if (isMaven()) {
            cp = mavenClasspath(true);
            if (cp == null) cp = mavenClasspath(false);
            if (cp != null) classpathOrigin = "maven";
        }
        if (cp == null) {
            cp = libJars();
            classpathOrigin = "lib";
        }
        dependencies = cp;
        try {
            Files.writeString(cpFile, String.join(java.io.File.pathSeparator, cp.stream().map(Path::toString).toList()));
            Files.writeString(stampFile, stamp);
        } catch (IOException ignored) {
        }
        Log.info("classpath (" + classpathOrigin + "): " + cp.size() + " entries");
    }

    private static List<Path> parseClasspath(String s) {
        List<Path> out = new ArrayList<>();
        for (String p : s.trim().split(java.io.File.pathSeparator)) {
            if (!p.isBlank()) out.add(Path.of(p.trim()));
        }
        return out;
    }

    private String buildFilesStamp() {
        StringBuilder b = new StringBuilder();
        for (Path m : modules) {
            for (String f : List.of("pom.xml", "build.gradle", "build.gradle.kts")) {
                Path p = m.resolve(f);
                try {
                    if (Files.isRegularFile(p)) b.append(p).append(Files.size(p)).append(Files.getLastModifiedTime(p).toMillis()).append('\n');
                } catch (IOException ignored) {
                }
            }
        }
        try (Stream<Path> s = Files.list(root)) {
            s.filter(p -> p.getFileName().toString().equals("lib")).forEach(p -> b.append(p));
        } catch (IOException ignored) {
        }
        return sha1(b.toString());
    }

    private List<Path> libJars() {
        List<Path> out = new ArrayList<>();
        for (Path m : modules) {
            Path lib = m.resolve("lib");
            if (!Files.isDirectory(lib)) continue;
            try (Stream<Path> s = Files.walk(lib)) {
                s.filter(p -> p.toString().endsWith(".jar")).forEach(out::add);
            } catch (IOException ignored) {
            }
        }
        return out;
    }

    private List<Path> mavenClasspath(boolean offline) {
        List<String> mvn = mavenCommand();
        if (mvn == null) {
            Log.warn("no Maven found (mvnw.cmd, ~/.m2/wrapper/dists or mvn on PATH)");
            return null;
        }
        List<String> cmd = new ArrayList<>(mvn);
        if (offline) cmd.add("-o");
        cmd.addAll(List.of("-B", "-fae", "-Dstyle.color=never", "-DincludeScope=test", "-Dmdep.includeScope=test",
                "dependency:build-classpath"));
        Log.info("running " + String.join(" ", cmd));
        long t0 = System.nanoTime();
        try {
            ProcessBuilder pb = new ProcessBuilder(cmd).directory(root.toFile()).redirectErrorStream(true);
            pb.environment().put("JAVA_HOME", System.getProperty("java.home"));
            pb.environment().put("MAVEN_OPTS", "-XX:+UseSerialGC -XX:TieredStopAtLevel=1");
            Process p = pb.start();
            p.getOutputStream().close();
            Set<Path> cp = new LinkedHashSet<>();
            boolean next = false;
            StringBuilder tail = new StringBuilder();
            try (BufferedReader r = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = r.readLine()) != null) {
                    if (next) {
                        next = false;
                        if (!line.startsWith("[")) {
                            cp.addAll(parseClasspath(line));
                            continue;
                        }
                    }
                    if (line.contains("Dependencies classpath:")) next = true;
                    if (line.contains("ERROR")) tail.append(line).append('\n');
                }
            }
            if (!p.waitFor(10, TimeUnit.MINUTES)) p.destroyForcibly();
            Log.info("maven " + (offline ? "offline " : "") + "finished in " + (System.nanoTime() - t0) / 1_000_000 + "ms, exit " + p.exitValue() + ", " + cp.size() + " entries");
            if (cp.isEmpty() && p.exitValue() != 0) {
                Log.warn("maven failed:\n" + tail);
                return null;
            }
            // reactor modules show up as their own target/classes; keep only existing entries
            List<Path> out = new ArrayList<>();
            for (Path x : cp) if (Files.exists(x)) out.add(x);
            return out;
        } catch (Exception e) {
            Log.warn("maven failed: " + e);
            return null;
        }
    }

    private List<String> mavenCommand() {
        if (Main.WINDOWS) {
            Path w = root.resolve("mvnw.cmd");
            if (Files.isRegularFile(w)) return List.of("cmd.exe", "/c", w.toString());
            Path dists = Path.of(System.getProperty("user.home"), ".m2", "wrapper", "dists");
            if (Files.isDirectory(dists)) {
                try (Stream<Path> s = Files.walk(dists, 5)) {
                    Path best = s.filter(p -> p.getFileName().toString().equals("mvn.cmd") && p.getParent().getFileName().toString().equals("bin"))
                            .max(Comparator.comparing(p -> versionKey(p.toString()))).orElse(null);
                    if (best != null) return List.of("cmd.exe", "/c", best.toString());
                } catch (IOException ignored) {
                }
            }
            String path = System.getenv("PATH");
            if (path != null) {
                for (String d : path.split(";")) {
                    Path c = Path.of(d.trim(), "mvn.cmd");
                    if (Files.isRegularFile(c)) return List.of("cmd.exe", "/c", c.toString());
                }
            }
            return null;
        }
        Path w = root.resolve("mvnw");
        if (Files.isRegularFile(w)) return List.of("sh", w.toString());
        return List.of("mvn");
    }

    /** "apache-maven-3.9.16" sorts after "apache-maven-3.9.9". */
    private static String versionKey(String s) {
        Matcher m = Pattern.compile("(\\d+)\\.(\\d+)\\.(\\d+)").matcher(s);
        if (!m.find()) return "";
        return String.format("%05d%05d%05d", Integer.parseInt(m.group(1)), Integer.parseInt(m.group(2)), Integer.parseInt(m.group(3)));
    }

    /** The Lombok jar of the dependencies, if the project uses Lombok. */
    public Path lombokJar() {
        for (Path p : dependencies) {
            String n = p.getFileName().toString();
            if (n.startsWith("lombok-") && n.endsWith(".jar") && !n.startsWith("lombok-mapstruct")) return p;
        }
        return null;
    }

    public static String sha1(String s) {
        try {
            return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-1").digest(s.getBytes(StandardCharsets.UTF_8)));
        } catch (Exception e) {
            return Integer.toHexString(s.hashCode());
        }
    }
}
