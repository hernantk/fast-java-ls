package fjls;

import com.sun.source.tree.ClassTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;

import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.ModuleElement;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.util.Elements;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.List;
import java.util.function.Function;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;

/** Finds the source of classes outside the open file: project, -sources.jar, the JDK's src.zip, or a stub. */
public final class Sources {
    public record Found(Path file, String text, boolean library) {}

    private final ClassIndex index;
    private final Function<Path, String> openText;
    private final Path cache = Main.cacheHome().resolve("sources");

    public Sources(ClassIndex index, Function<Path, String> openText) {
        this.index = index;
        this.openText = openText;
    }

    public Found sourceOf(TypeElement top, Elements elements) {
        String fqn = top.getQualifiedName().toString();
        Path p = index.projectSource(fqn);
        if (p != null) {
            String t = read(p);
            if (t != null) return new Found(p, t, false);
        }
        String rel = fqn.replace('.', '/') + ".java";
        ClassIndex.Origin o = index.origin(fqn);
        if (o != null && o.jar() != null && Files.isRegularFile(o.jar())) {
            String jar = o.jar().getFileName().toString();
            Path srcJar = o.jar().resolveSibling(jar.substring(0, jar.length() - 4) + "-sources.jar");
            Found f = extract(srcJar, rel, cache.resolve(jar.substring(0, jar.length() - 4)).resolve(rel));
            if (f != null) return f;
        }
        ModuleElement mod = elements.getModuleOf(top);
        if (mod != null && !mod.isUnnamed()) {
            Path srcZip = Path.of(System.getProperty("java.home"), "lib", "src.zip");
            String entry = mod.getQualifiedName() + "/" + rel;
            Found f = extract(srcZip, entry, cache.resolve("jdk-" + Runtime.version().feature()).resolve(entry));
            if (f != null) return f;
        }
        return stub(top, o);
    }

    private String read(Path p) {
        String t = openText.apply(p);
        if (t != null) return t;
        try {
            return Files.readString(p);
        } catch (IOException e) {
            try {
                return new String(Files.readAllBytes(p), StandardCharsets.ISO_8859_1);
            } catch (IOException e2) {
                return null;
            }
        }
    }

    private Found extract(Path zip, String entry, Path target) {
        try {
            if (Files.isRegularFile(target)) return new Found(target, Files.readString(target), true);
            if (!Files.isRegularFile(zip)) return null;
            try (ZipFile z = new ZipFile(zip.toFile())) {
                ZipEntry e = z.getEntry(entry);
                if (e == null) return null;
                byte[] bytes;
                try (InputStream in = z.getInputStream(e)) {
                    bytes = in.readAllBytes();
                }
                Files.createDirectories(target.getParent());
                Files.write(target, bytes);
                target.toFile().setReadOnly();
                return new Found(target, new String(bytes, StandardCharsets.UTF_8), true);
            }
        } catch (IOException e) {
            Log.debug("extract " + entry + " from " + zip + ": " + e);
            return null;
        }
    }

    /** No sources: a declaration-only view generated from the class file. */
    private Found stub(TypeElement top, ClassIndex.Origin origin) {
        Path target = Main.cacheHome().resolve("stubs").resolve(top.getQualifiedName().toString().replace('.', '/') + ".java");
        StringBuilder b = new StringBuilder();
        String fqn = top.getQualifiedName().toString();
        int dot = fqn.lastIndexOf('.');
        if (dot > 0) b.append("package ").append(fqn, 0, dot).append(";\n\n");
        b.append("// fast-java-ls: no sources found");
        if (origin != null && origin.jar() != null) b.append(" for ").append(origin.jar().getFileName());
        b.append("; declarations only.\n\n");
        stubType(b, top, "");
        try {
            Files.createDirectories(target.getParent());
            target.toFile().setWritable(true);
            Files.writeString(target, b);
            target.toFile().setReadOnly();
        } catch (IOException e) {
            Log.debug("stub: " + e);
        }
        return new Found(target, b.toString(), true);
    }

    private void stubType(StringBuilder b, TypeElement t, String indent) {
        b.append(indent).append(mods(t)).append(Trees2.signature(t, null).replace(" " + t.getQualifiedName(), " " + t.getSimpleName())).append(" {\n");
        for (Element m : t.getEnclosedElements()) {
            if (m.getModifiers().contains(Modifier.PRIVATE)) continue;
            String in = indent + "    ";
            if (m instanceof TypeElement nested) {
                stubType(b, nested, in);
            } else if (m.getKind() == ElementKind.ENUM_CONSTANT) {
                b.append(in).append(m.getSimpleName()).append(",\n");
            } else if (m instanceof VariableElement) {
                b.append(in).append(mods(m)).append(Trees2.signature(m, null)).append(";\n");
            } else if (m instanceof ExecutableElement ex && ex.getKind() != ElementKind.STATIC_INIT && ex.getKind() != ElementKind.INSTANCE_INIT) {
                b.append(in).append(mods(m)).append(Trees2.signature(m, null)).append(ex.getModifiers().contains(Modifier.ABSTRACT) ? ";" : " { }").append('\n');
            }
        }
        b.append(indent).append("}\n");
    }

    private static String mods(Element e) {
        StringBuilder b = new StringBuilder();
        for (Modifier m : e.getModifiers()) b.append(m).append(' ');
        return b.toString();
    }

    /** Range of the declaration of `target` in a parsed source of its top-level class. */
    public static int[] findDeclaration(Analyzer.Compiled parsed, Element target) {
        if (parsed.unit == null) return null;
        Deque<String> chain = new ArrayDeque<>();
        Element member = target instanceof TypeElement ? null : target;
        Element cur = target instanceof TypeElement ? target : target.getEnclosingElement();
        while (cur instanceof TypeElement t) {
            chain.push(t.getSimpleName().toString());
            cur = cur.getEnclosingElement();
        }
        List<? extends Tree> level = parsed.unit.getTypeDecls();
        ClassTree cls = null;
        for (String name : chain) {
            ClassTree found = null;
            for (Tree t : level) {
                if (t instanceof ClassTree ct && ct.getSimpleName().contentEquals(name)) {
                    found = ct;
                    break;
                }
            }
            if (found == null) break;
            cls = found;
            level = found.getMembers();
        }
        if (cls == null) return null;
        if (member == null) return Trees2.declName(parsed, cls);
        Tree best = null;
        int bestScore = -1;
        for (Tree t : cls.getMembers()) {
            if (member instanceof ExecutableElement ex && t instanceof MethodTree mt) {
                String n = ex.getKind() == ElementKind.CONSTRUCTOR ? "<init>" : ex.getSimpleName().toString();
                if (!mt.getName().contentEquals(n)) continue;
                int score = 0;
                if (mt.getParameters().size() == ex.getParameters().size()) {
                    score = 10;
                    for (int i = 0; i < ex.getParameters().size(); i++) {
                        String want = Trees2.simple(ex.getParameters().get(i).asType()).replaceAll("<.*>", "");
                        String have = mt.getParameters().get(i).getType().toString().replaceAll("<.*>", "");
                        if (have.endsWith(want) || want.endsWith(have)) score++;
                    }
                }
                if (score > bestScore) {
                    bestScore = score;
                    best = t;
                }
            } else if (member instanceof VariableElement && t instanceof VariableTree vt && vt.getName().contentEquals(member.getSimpleName())) {
                best = t;
                break;
            }
        }
        if (best == null && member instanceof ExecutableElement) {
            // generated by Lombok (getName, setName, isActive, builder...): go to the field
            String n = member.getSimpleName().toString();
            String field = n.matches("(get|set)[A-Z].*") ? n.substring(3) : n.matches("is[A-Z].*") ? n.substring(2) : n;
            field = Character.toLowerCase(field.charAt(0)) + field.substring(1);
            for (Tree t : cls.getMembers()) {
                if (t instanceof VariableTree vt && (vt.getName().contentEquals(field) || vt.getName().contentEquals(n))) {
                    best = t;
                    break;
                }
            }
        }
        if (best == null) return Trees2.declName(parsed, cls);
        return Trees2.declName(parsed, best);
    }
}
