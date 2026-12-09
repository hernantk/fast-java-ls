package fjls;

import java.net.URI;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/** Text, position and URI helpers. LSP positions are UTF-16 based, like Java strings. */
public final class Text {
    private Text() {}

    /** Line start offsets of a text; immutable snapshot. */
    public static final class Lines {
        final String text;
        final int[] starts;

        public Lines(String text) {
            this.text = text;
            int n = 1;
            for (int i = 0; i < text.length(); i++) if (text.charAt(i) == '\n') n++;
            int[] s = new int[n];
            int k = 1;
            for (int i = 0; i < text.length(); i++) if (text.charAt(i) == '\n') s[k++] = i + 1;
            this.starts = s;
        }

        public int offset(int line, int character) {
            if (line < 0) return 0;
            if (line >= starts.length) return text.length();
            int lineEnd = line + 1 < starts.length ? starts[line + 1] - 1 : text.length();
            return Math.min(starts[line] + Math.max(0, character), lineEnd);
        }

        public int offset(Object position) {
            return offset(Json.integer(position, "line"), Json.integer(position, "character"));
        }

        public int line(int offset) {
            int i = Arrays.binarySearch(starts, Math.max(0, Math.min(offset, text.length())));
            return i >= 0 ? i : -i - 2;
        }

        public Map<String, Object> position(int offset) {
            offset = Math.max(0, Math.min(offset, text.length()));
            int l = line(offset);
            return Json.obj("line", l, "character", offset - starts[l]);
        }

        public Map<String, Object> range(int start, int end) {
            return Json.obj("start", position(start), "end", position(Math.max(start, end)));
        }

        public int lineCount() { return starts.length; }

        public int lineStart(int line) { return starts[Math.max(0, Math.min(line, starts.length - 1))]; }
    }

    /** Applies LSP incremental content changes. */
    public static String applyChanges(String text, List<Object> changes) {
        for (Object c : changes) {
            Object range = Json.get(c, "range");
            String newText = Json.str(c, "text");
            if (newText == null) newText = "";
            if (range == null) {
                text = newText;
            } else {
                Lines lines = new Lines(text);
                int s = lines.offset(Json.get(range, "start"));
                int e = lines.offset(Json.get(range, "end"));
                text = text.substring(0, s) + newText + text.substring(Math.max(s, e));
            }
        }
        return text;
    }

    // ---------------------------------------------------------------- URIs

    /** file URI (any client spelling, e.g. file:///d%3A/x) to a normalized absolute path. */
    public static Path path(String uri) {
        if (uri == null) return null;
        try {
            if (uri.startsWith("file:")) {
                String p = uri.substring(5);
                while (p.startsWith("//")) p = p.substring(1);
                p = URLDecoder.decode(p.replace("+", "%2B"), StandardCharsets.UTF_8);
                // "/d:/x" -> "d:/x" on Windows
                if (p.length() > 2 && p.charAt(0) == '/' && p.charAt(2) == ':') p = p.substring(1);
                return normalize(Path.of(p));
            }
            return normalize(Path.of(URI.create(uri)));
        } catch (Exception e) {
            return null;
        }
    }

    public static Path normalize(Path p) {
        p = p.toAbsolutePath().normalize();
        String s = p.toString();
        if (s.length() > 1 && s.charAt(1) == ':' && Character.isLowerCase(s.charAt(0))) {
            p = Path.of(Character.toUpperCase(s.charAt(0)) + s.substring(1));
        }
        return p;
    }

    /** Key used for maps: case-insensitive on Windows. */
    public static String key(Path p) {
        String s = p.toString().replace('\\', '/');
        return Main.WINDOWS ? s.toLowerCase() : s;
    }

    public static String uri(Path p) {
        return p.toUri().toString();
    }

    public static boolean isIdentPart(char c) {
        return Character.isJavaIdentifierPart(c) && c != '\u0000';
    }

    /** Whether word occurs at index i as a whole identifier. */
    public static boolean wordAt(String text, int i, String word) {
        if (!text.startsWith(word, i)) return false;
        if (i > 0 && isIdentPart(text.charAt(i - 1))) return false;
        int e = i + word.length();
        return e >= text.length() || !isIdentPart(text.charAt(e));
    }

    public static int indexOfWord(String text, String word, int from, int to) {
        to = Math.min(to, text.length());
        int i = from;
        while (true) {
            i = text.indexOf(word, i);
            if (i < 0 || i + word.length() > to) return -1;
            if (wordAt(text, i, word)) return i;
            i += word.length();
        }
    }

    public static boolean containsWord(String text, String word) {
        return indexOfWord(text, word, 0, text.length()) >= 0;
    }

    /** Camel-hump / prefix match used by completion and symbol search. */
    public static boolean matches(String name, String query) {
        if (query.isEmpty()) return true;
        if (name.regionMatches(true, 0, query, 0, query.length())) return true;
        // camel humps: "NPE" matches "NullPointerException", "gNa" matches "getName"
        if (name.isEmpty() || Character.toLowerCase(name.charAt(0)) != Character.toLowerCase(query.charAt(0))) return false;
        int qi = 1, prev = 0;
        for (int i = 1; i < name.length() && qi < query.length(); i++) {
            char c = name.charAt(i);
            if (Character.toLowerCase(c) == Character.toLowerCase(query.charAt(qi))
                    && (Character.isUpperCase(c) || name.charAt(i - 1) == '_' || i == prev + 1)) {
                qi++;
                prev = i;
            }
        }
        return qi == query.length();
    }
}
