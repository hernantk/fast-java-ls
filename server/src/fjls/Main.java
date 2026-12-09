package fjls;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.PrintStream;
import java.nio.file.Path;

/** Entry point: `java -jar fast-java-ls.jar` speaks LSP over stdio. */
public final class Main {
    public static final String VERSION = "0.1.0";
    public static final boolean WINDOWS = System.getProperty("os.name", "").toLowerCase().startsWith("windows");

    public static void main(String[] args) throws Exception {
        for (String a : args) {
            if (a.equals("--version")) {
                System.out.println("fast-java-ls " + VERSION + " (Java " + Runtime.version() + ")");
                return;
            }
        }
        // The protocol owns the real stdout. Anything else printing to System.out
        // (annotation processors, libraries) would corrupt the framing, so send it to stderr.
        PrintStream err = new PrintStream(new FileOutputStream(FileDescriptor.err), true, "UTF-8");
        BufferedOutputStream out = new BufferedOutputStream(new FileOutputStream(FileDescriptor.out), 1 << 16);
        System.setOut(err);
        System.setErr(err);
        Log.err = err;
        Log.info("fast-java-ls " + VERSION + " on Java " + Runtime.version() + " (" + System.getProperty("java.home") + ")");
        Server server = new Server(new BufferedInputStream(new FileInputStream(FileDescriptor.in), 1 << 16), out);
        server.run();
    }

    /** %LOCALAPPDATA%\fast-java-ls (Windows), ~/.cache/fast-java-ls elsewhere; FJLS_CACHE overrides. */
    public static Path cacheHome() {
        String env = System.getenv("FJLS_CACHE");
        if (env != null && !env.isBlank()) return Path.of(env);
        if (WINDOWS) {
            String local = System.getenv("LOCALAPPDATA");
            if (local != null) return Path.of(local, "fast-java-ls");
        }
        return Path.of(System.getProperty("user.home"), ".cache", "fast-java-ls");
    }
}
