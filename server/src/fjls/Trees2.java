package fjls;

import com.sun.source.tree.ClassTree;
import com.sun.source.tree.ErroneousTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.IdentifierTree;
import com.sun.source.tree.MemberReferenceTree;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.NewClassTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.SourcePositions;
import com.sun.source.util.TreePath;
import com.sun.source.util.TreePathScanner;

import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.PackageElement;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.Types;
import java.util.ArrayList;
import java.util.List;
import java.util.regex.Pattern;

/** Tree position helpers shared by the features. */
public final class Trees2 {
    private Trees2() {}

    /** A name occurrence in a file: the element it refers to and where the name is. */
    public record Ref(Element element, TreePath path, int start, int end, boolean declaration) {}

    public static long start(Analyzer.Compiled c, Tree t) {
        return c.trees.getSourcePositions().getStartPosition(c.unit, t);
    }

    public static long end(Analyzer.Compiled c, Tree t) {
        return c.trees.getSourcePositions().getEndPosition(c.unit, t);
    }

    /** Innermost tree path containing the offset. */
    public static TreePath pathAt(Analyzer.Compiled c, int offset) {
        if (c.unit == null) return null;
        SourcePositions sp = c.trees.getSourcePositions();
        TreePath[] best = {new TreePath(c.unit)};
        new TreePathScanner<Void, Void>() {
            @Override
            public Void scan(Tree tree, Void v) {
                if (tree == null) return null;
                long s = sp.getStartPosition(c.unit, tree);
                long e = sp.getEndPosition(c.unit, tree);
                if (s >= 0 && e >= 0 && (s > offset || e < offset)) return null;
                TreePath parent = getCurrentPath();
                if (s >= 0 && e >= s) best[0] = new TreePath(parent, tree);
                return super.scan(tree, v);
            }

            @Override
            public Void visitErroneous(ErroneousTree t, Void v) {
                return scan(t.getErrorTrees(), v);
            }
        }.scan(c.unit, null);
        return best[0];
    }

    /** Where a declaration's name is (javac only knows where the whole declaration starts). */
    public static int[] declName(Analyzer.Compiled c, Tree t) {
        String name;
        long from = start(c, t);
        long to = end(c, t);
        if (from < 0) return null;
        if (t instanceof ClassTree ct) {
            name = ct.getSimpleName().toString();
            if (ct.getModifiers() != null) from = Math.max(from, end(c, ct.getModifiers()));
        } else if (t instanceof MethodTree mt) {
            name = mt.getName().toString();
            if (mt.getModifiers() != null) from = Math.max(from, end(c, mt.getModifiers()));
            if (mt.getReturnType() != null) from = Math.max(from, end(c, mt.getReturnType()));
            if (name.equals("<init>")) {
                TreePath p = c.trees.getPath(c.unit, t);
                name = p != null && p.getParentPath().getLeaf() instanceof ClassTree ct2 ? ct2.getSimpleName().toString() : "";
            }
        } else if (t instanceof VariableTree vt) {
            name = vt.getName().toString();
            if (vt.getModifiers() != null) from = Math.max(from, end(c, vt.getModifiers()));
            if (vt.getType() != null && end(c, vt.getType()) > 0) from = Math.max(from, end(c, vt.getType()));
        } else {
            return null;
        }
        if (name.isEmpty()) return null;
        if (to < from) to = c.text.length();
        int i = Text.indexOfWord(c.text, name, (int) Math.max(0, from), (int) Math.min(c.text.length(), Math.max(to, from + name.length())));
        if (i < 0) return null;
        // name start, name end, declaration start (before modifiers: where its javadoc ends)
        return new int[] {i, i + name.length(), (int) start(c, t)};
    }

    /** Every name in the file with the element it resolves to. */
    public static List<Ref> refs(Analyzer.Compiled c) {
        List<Ref> out = new ArrayList<>();
        if (c.unit == null) return out;
        new TreePathScanner<Void, Void>() {
            @Override
            public Void visitIdentifier(IdentifierTree t, Void v) {
                long s = start(c, t), e = end(c, t);
                if (s >= 0 && e > s) {
                    TreePath p = getCurrentPath();
                    Element el = c.trees.getElement(p);
                    // `new Foo()`: the name stands for the constructor
                    if (p.getParentPath().getLeaf() instanceof NewClassTree nc && nc.getIdentifier() == t) {
                        Element ctor = c.trees.getElement(p.getParentPath());
                        if (ctor != null) el = ctor;
                    }
                    if (el != null) out.add(new Ref(el, p, (int) s, (int) e, false));
                }
                return super.visitIdentifier(t, v);
            }

            @Override
            public Void visitMemberSelect(MemberSelectTree t, Void v) {
                long e = end(c, t);
                String n = t.getIdentifier().toString();
                if (e > 0) {
                    int s = (int) e - n.length();
                    if (s >= 0 && c.text.startsWith(n, s)) {
                        Element el = c.trees.getElement(getCurrentPath());
                        if (el != null) out.add(new Ref(el, getCurrentPath(), s, (int) e, false));
                    }
                }
                return super.visitMemberSelect(t, v);
            }

            @Override
            public Void visitMemberReference(MemberReferenceTree t, Void v) {
                long e = end(c, t);
                String n = t.getName().toString();
                if (e > 0 && !n.equals("<init>")) {
                    int s = (int) e - n.length();
                    if (s >= 0 && c.text.startsWith(n, s)) {
                        Element el = c.trees.getElement(getCurrentPath());
                        if (el != null) out.add(new Ref(el, getCurrentPath(), s, (int) e, false));
                    }
                }
                return super.visitMemberReference(t, v);
            }

            @Override
            public Void visitClass(ClassTree t, Void v) {
                decl(t);
                return super.visitClass(t, v);
            }

            @Override
            public Void visitMethod(MethodTree t, Void v) {
                decl(t);
                return super.visitMethod(t, v);
            }

            @Override
            public Void visitVariable(VariableTree t, Void v) {
                decl(t);
                return super.visitVariable(t, v);
            }

            @Override
            public Void visitErroneous(ErroneousTree t, Void v) {
                return scan(t.getErrorTrees(), v);
            }

            void decl(Tree t) {
                int[] r = declName(c, t);
                if (r == null) return;
                Element el = c.trees.getElement(getCurrentPath());
                if (el != null) out.add(new Ref(el, getCurrentPath(), r[0], r[1], true));
            }
        }.scan(c.unit, null);
        return out;
    }

    /** The name under the cursor (the innermost one). */
    public static Ref refAt(Analyzer.Compiled c, int offset) {
        Ref best = null;
        for (Ref r : refs(c)) {
            if (r.start <= offset && offset <= r.end) {
                if (best == null || r.end - r.start < best.end - best.start) best = r;
            }
        }
        return best;
    }

    // ---------------------------------------------------------------- element identity across compilations

    /** A stable key for an element, comparable between separate javac runs. */
    public static String key(Element e, Types types) {
        if (e == null) return null;
        ElementKind k = e.getKind();
        if (e instanceof PackageElement p) return "P:" + p.getQualifiedName();
        if (e instanceof TypeElement t) return "T:" + t.getQualifiedName();
        Element owner = e.getEnclosingElement();
        if (k == ElementKind.LOCAL_VARIABLE || k == ElementKind.PARAMETER || k == ElementKind.EXCEPTION_PARAMETER
                || k == ElementKind.RESOURCE_VARIABLE || k == ElementKind.BINDING_VARIABLE || k == ElementKind.TYPE_PARAMETER) {
            return null; // local: compared by position instead
        }
        String o = owner instanceof TypeElement t ? t.getQualifiedName().toString() : String.valueOf(owner);
        if (e instanceof ExecutableElement m) {
            StringBuilder b = new StringBuilder("M:").append(o).append('#').append(m.getSimpleName()).append('(');
            for (VariableElement p : m.getParameters()) b.append(types.erasure(p.asType())).append(',');
            return b.append(')').toString();
        }
        return "F:" + o + "#" + e.getSimpleName();
    }

    public static boolean isLocal(Element e) {
        ElementKind k = e.getKind();
        return k == ElementKind.LOCAL_VARIABLE || k == ElementKind.PARAMETER || k == ElementKind.EXCEPTION_PARAMETER
                || k == ElementKind.RESOURCE_VARIABLE || k == ElementKind.BINDING_VARIABLE || k == ElementKind.TYPE_PARAMETER;
    }

    public static TypeElement topLevel(Element e) {
        Element cur = e;
        TypeElement last = null;
        while (cur != null && !(cur instanceof PackageElement)) {
            if (cur instanceof TypeElement t) last = t;
            cur = cur.getEnclosingElement();
        }
        return last;
    }

    // ---------------------------------------------------------------- printing

    private static final Pattern QUALIFIED = Pattern.compile("\\b(?:[a-z_$][\\w$]*\\.)+([A-Z_$][\\w$]*)");

    /** java.util.List<java.lang.String> -> List<String> */
    public static String simple(TypeMirror t) {
        return simple(String.valueOf(t));
    }

    public static String simple(String s) {
        return QUALIFIED.matcher(s).replaceAll("$1");
    }

    public static String signature(Element e, TypeMirror asMember) {
        StringBuilder b = new StringBuilder();
        if (e instanceof ExecutableElement m) {
            ExecutableElement em = m;
            List<? extends TypeMirror> paramTypes = null;
            TypeMirror ret = em.getReturnType();
            if (asMember instanceof javax.lang.model.type.ExecutableType et) {
                paramTypes = et.getParameterTypes();
                ret = et.getReturnType();
            }
            if (!em.getTypeParameters().isEmpty()) b.append('<').append(String.join(", ", em.getTypeParameters().stream().map(Object::toString).toList())).append("> ");
            if (em.getKind() == ElementKind.CONSTRUCTOR) b.append(em.getEnclosingElement().getSimpleName());
            else b.append(simple(ret)).append(' ').append(em.getSimpleName());
            b.append('(').append(params(em, paramTypes)).append(')');
            if (!em.getThrownTypes().isEmpty()) b.append(" throws ").append(String.join(", ", em.getThrownTypes().stream().map(Trees2::simple).toList()));
            return b.toString();
        }
        if (e instanceof VariableElement v) {
            b.append(simple(asMember != null ? asMember : v.asType())).append(' ').append(v.getSimpleName());
            Object cv = v.getConstantValue();
            if (cv != null) b.append(" = ").append(cv instanceof String ? "\"" + cv + "\"" : cv);
            return b.toString();
        }
        if (e instanceof TypeElement t) {
            String kind = switch (t.getKind()) {
                case INTERFACE -> "interface";
                case ENUM -> "enum";
                case ANNOTATION_TYPE -> "@interface";
                case RECORD -> "record";
                default -> "class";
            };
            b.append(kind).append(' ').append(t.getQualifiedName());
            if (!t.getTypeParameters().isEmpty()) b.append('<').append(String.join(", ", t.getTypeParameters().stream().map(Object::toString).toList())).append('>');
            if (t.getSuperclass() != null && t.getSuperclass().getKind() != javax.lang.model.type.TypeKind.NONE
                    && !t.getSuperclass().toString().equals("java.lang.Object") && t.getKind() == ElementKind.CLASS) {
                b.append(" extends ").append(simple(t.getSuperclass()));
            }
            if (!t.getInterfaces().isEmpty()) {
                b.append(t.getKind() == ElementKind.INTERFACE ? " extends " : " implements ");
                b.append(String.join(", ", t.getInterfaces().stream().map(Trees2::simple).toList()));
            }
            return b.toString();
        }
        if (e instanceof PackageElement p) return "package " + p.getQualifiedName();
        return e.toString();
    }

    public static String params(ExecutableElement m, List<? extends TypeMirror> types) {
        StringBuilder b = new StringBuilder();
        List<? extends VariableElement> ps = m.getParameters();
        for (int i = 0; i < ps.size(); i++) {
            if (i > 0) b.append(", ");
            String t = simple(types != null && i < types.size() ? types.get(i) : ps.get(i).asType());
            if (m.isVarArgs() && i == ps.size() - 1 && t.endsWith("[]")) t = t.substring(0, t.length() - 2) + "...";
            b.append(t).append(' ').append(ps.get(i).getSimpleName());
        }
        return b.toString();
    }

    /** Raw javadoc before a declaration in source text, as Markdown. */
    public static String javadocBefore(String text, int declStart) {
        int i = declStart;
        // skip back over annotations and whitespace to the comment end
        int end = text.lastIndexOf("*/", i);
        if (end < 0) return null;
        String between = text.substring(end + 2, i).replaceAll("@[\\w.]+(\\((?:[^()]|\\([^()]*\\))*\\))?", "");
        if (!between.isBlank()) return null;
        int start = text.lastIndexOf("/**", end);
        if (start < 0) return null;
        return javadocToMarkdown(text.substring(start + 3, end));
    }

    public static String javadocToMarkdown(String raw) {
        StringBuilder body = new StringBuilder();
        StringBuilder tags = new StringBuilder();
        boolean inTags = false;
        for (String line : raw.split("\r?\n")) {
            String l = line.strip();
            if (l.startsWith("*")) l = l.substring(1);
            if (l.startsWith(" ")) l = l.substring(1);
            if (l.startsWith("@")) inTags = true;
            if (inTags) {
                if (l.startsWith("@param ")) {
                    String rest = l.substring(7).strip();
                    int sp = rest.indexOf(' ');
                    l = "- `" + (sp < 0 ? rest : rest.substring(0, sp)) + "` " + (sp < 0 ? "" : rest.substring(sp + 1));
                } else if (l.startsWith("@return")) l = "- **Returns** " + l.substring(7).strip();
                else if (l.startsWith("@throws ") || l.startsWith("@exception ")) l = "- **Throws** " + l.substring(l.indexOf(' ') + 1);
                else if (l.startsWith("@see ")) l = "- **See** " + l.substring(5);
                else if (l.startsWith("@since ")) l = "- **Since** " + l.substring(7);
                else if (l.startsWith("@deprecated")) l = "- **Deprecated** " + l.substring(11);
                else if (l.startsWith("@")) continue;
                tags.append(l).append('\n');
            } else {
                body.append(l).append('\n');
            }
        }
        String s = body.toString().strip() + (tags.length() > 0 ? "\n\n" + tags.toString().strip() : "");
        s = s.replaceAll("\\{@(?:code|literal) ([^}]*)}", "`$1`")
                .replaceAll("\\{@(?:link|linkplain) ([^} ]*)(?: [^}]*)?}", "`$1`")
                .replaceAll("\\{@inheritDoc}", "")
                .replaceAll("(?i)<p>\\s*", "\n\n").replaceAll("(?i)</p>", "")
                .replaceAll("(?i)<li>", "\n- ").replaceAll("(?i)</?(ul|ol|li)>", "")
                .replaceAll("(?i)<pre>", "\n```java\n").replaceAll("(?i)</pre>", "\n```\n")
                .replaceAll("(?i)</?(code|tt)>", "`").replaceAll("(?i)</?(b|strong)>", "**").replaceAll("(?i)</?(i|em)>", "_")
                .replaceAll("(?i)<br\\s*/?>", "\n").replaceAll("<[^>]+>", "")
                .replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").replace("&nbsp;", " ").replace("&#64;", "@");
        return s.strip();
    }
}
