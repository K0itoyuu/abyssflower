import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Base64;
import java.util.List;
import java.util.stream.Collectors;

/** Runs the official box() entry point in an isolated fixture class loader. */
public final class BoxRunner {
    public static void main(String[] args) throws Exception {
        Path root = Paths.get(args[0]).toAbsolutePath();
        String entryPoint = args.length > 1 ? args[1] : "box";
        List<Path> classes;
        try (java.util.stream.Stream<Path> files = Files.walk(root)) {
            classes = files.filter(path -> path.toString().endsWith(".class"))
                    .sorted().collect(Collectors.toList());
        }
        try (URLClassLoader loader = new URLClassLoader(
                new URL[] {root.toUri().toURL()}, BoxRunner.class.getClassLoader())) {
            Method box = null;
            for (Path path : classes) {
                String name = root.relativize(path).toString()
                        .replace(java.io.File.separatorChar, '.');
                Class<?> type = Class.forName(name.substring(0, name.length() - 6), false, loader);
                for (Method method : type.getDeclaredMethods()) {
                    if (method.getName().equals(entryPoint) && Modifier.isStatic(method.getModifiers())
                            && method.getParameterCount() == 0 && method.getReturnType() == String.class) {
                        if (box != null) {
                            throw new IllegalStateException("Multiple " + entryPoint + "() entry points");
                        }
                        box = method;
                    }
                }
            }
            if (box == null) {
                throw new IllegalStateException("Missing " + entryPoint + "() entry point");
            }
            String result = (String) box.invoke(null);
            System.out.println("ABYSSFLOWER_BOX:" + Base64.getEncoder()
                    .encodeToString(result.getBytes(StandardCharsets.UTF_8)));
        }
    }
}
