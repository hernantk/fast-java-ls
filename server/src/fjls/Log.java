package fjls;

import java.io.PrintStream;
import java.time.LocalTime;
import java.time.format.DateTimeFormatter;

/** Logs to stderr (the IDE keeps it in its log). stdout carries the protocol only. */
public final class Log {
    private Log() {}

    static volatile PrintStream err = System.err;
    static volatile boolean debug = System.getenv("FJLS_DEBUG") != null;
    private static final DateTimeFormatter T = DateTimeFormatter.ofPattern("HH:mm:ss.SSS");

    public static void info(String m) { print("INFO", m); }

    public static void warn(String m) { print("WARN", m); }

    public static void debug(String m) { if (debug) print("DEBUG", m); }

    public static void error(String m, Throwable t) {
        print("ERROR", m + ": " + t);
        if (t != null) {
            synchronized (Log.class) {
                t.printStackTrace(err);
            }
        }
    }

    private static synchronized void print(String level, String m) {
        err.println("[fast-java-ls " + LocalTime.now().format(T) + " " + level + "] " + m);
        err.flush();
    }
}
