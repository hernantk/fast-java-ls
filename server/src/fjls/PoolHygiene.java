package fjls;

import com.sun.source.util.JavacTask;
import com.sun.tools.javac.api.BasicJavacTask;
import com.sun.tools.javac.code.ClassFinder;
import com.sun.tools.javac.code.Symbol.ClassSymbol;
import com.sun.tools.javac.code.Symbol.PackageSymbol;
import com.sun.tools.javac.code.Symtab;
import com.sun.tools.javac.util.Context;

import javax.tools.JavaFileObject;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

/**
 * Keeps a reused javac context free of project classes.
 *
 * JavacTaskPool drops the classes a task compiled from source, but not the packages that listed
 * them, nor the class-file classes (from the build folder) that point at them. A later task in the
 * same context then fails to load those classes ("AuthService" turns into an error type), or sees
 * two different symbols for the same class. So after every task, every class of a project package
 * leaves the symbol table and those packages are listed again on next use. Library and JDK classes,
 * the bulk of the work, stay cached.
 *
 * Needs --add-exports for jdk.compiler/com.sun.tools.javac.{api,code,util}.
 */
final class PoolHygiene {
    private PoolHygiene() {}

    static int purge(JavacTask task) {
        Context ctx = ((BasicJavacTask) task).getContext();
        Symtab syms = Symtab.instance(ctx);
        Set<PackageSymbol> projectPackages = new HashSet<>();
        List<ClassSymbol> all = new ArrayList<>();
        for (ClassSymbol c : syms.getAllClasses()) {
            all.add(c);
            if (fromProject(c.classfile)) projectPackages.add(c.packge());
        }
        if (projectPackages.isEmpty()) return 0;
        int dropped = 0;
        for (ClassSymbol c : all) {
            if (projectPackages.contains(c.packge())) {
                syms.removeClass(c.packge().modle, c.flatname);
                dropped++;
            }
        }
        ClassFinder finder = ClassFinder.instance(ctx);
        for (PackageSymbol p : projectPackages) {
            p.members_field = null;
            p.completer = finder.getCompleter();
        }
        return dropped;
    }

    /**
     * Library and JDK classes come from jars, jrt or ct.sym; project classes from the build folder
     * (plain files) or from the text being compiled. (A class file's SourceFile attribute also
     * makes a "source" file object, so only the class file decides.)
     */
    private static boolean fromProject(JavaFileObject f) {
        if (f == null) return false;
        if (f.getKind() == JavaFileObject.Kind.SOURCE) return true;
        switch (f.getClass().getSimpleName()) {
            case "JarFileObject", "JRTFileObject", "SigJavaFileObject": return false;
            case "DirectoryFileObject", "SimpleFileObject": return true;
            default:
                String scheme = f.toUri().getScheme();
                return scheme == null || "file".equals(scheme);
        }
    }
}
