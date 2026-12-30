package mvq.worker;

import java.util.Map;
import javax.tools.FileObject;
import javax.tools.ForwardingFileObject;
import javax.tools.ForwardingJavaFileObject;
import javax.tools.JavaFileObject;
import com.sun.tools.javac.file.JavacFileManager;
import com.sun.tools.javac.util.Context;
import java.io.File;
import java.io.FilterOutputStream;
import java.io.FilterWriter;
import java.io.IOException;
import java.io.OutputStream;
import java.io.UncheckedIOException;
import java.io.Writer;
import java.net.MalformedURLException;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.Charset;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import javax.tools.StandardLocation;

/**
 * JavacFileManager extension that optionally caches the ANNOTATION_PROCESSOR_PATH classloader
 * keyed by ordered path entries plus each entry's size and last-modified time, and ensures all
 * non-cached URLClassLoaders are closed when the compile ends so jars are not locked on Windows.
 */
final class WorkerFileManager extends JavacFileManager {

    private static final ConcurrentHashMap<String, CachedClassLoader> PROCESSOR_CACHE = new ConcurrentHashMap<>();

    private final boolean cacheProcessorClassLoader;
    private final List<URLClassLoader> uncachedLoaders = new ArrayList<>();
    /** Every file written, with its length and {@link Fnv} hash. */
    private final Map<String, String> wrote;

    WorkerFileManager(Context context, boolean register, Charset charset, boolean cacheProcessorClassLoader, Map<String, String> wrote) {
        super(context, register, charset);
        this.cacheProcessorClassLoader = cacheProcessorClassLoader;
        this.wrote = wrote;
    }

    private String name(FileObject f) {
        return asPath(f).toAbsolutePath().normalize().toString();
    }

    /** Classes and resources count once their stream is opened: processors also get such an object only to read an old file. */
    private FileObject note(FileObject f) {
        return f == null || original(f) != f ? f : new NotedFile(f);
    }

    private JavaFileObject note(JavaFileObject f) {
        // Some of the methods below call each other in the superclass, so f may already be wrapped.
        if (f == null || original(f) != f) {
            return f;
        }
        if (f.getKind() == JavaFileObject.Kind.CLASS) {
            return new NotedClass(f);
        }
        // javac compiles a generated source through this same object and wants its own type then. Hashed in noteSources.
        wrote.put(name(f), "");
        return f;
    }

    /** Call when the compile has ended. ponytail: a generated source replaced meanwhile by another program goes unnoticed. */
    void noteSources() {
        wrote.replaceAll((path, hash) -> {
            try {
                return hash.isEmpty() ? new Fnv().add(Files.readAllBytes(Path.of(path))).toString() : hash;
            } catch (IOException e) {
                return hash;
            }
        });
    }

    static final class Fnv {
        private long size;
        private long hash = 0xcbf29ce484222325L;

        Fnv add(byte[] b) {
            return add(b, 0, b.length);
        }

        Fnv add(byte[] b, int off, int len) {
            for (int i = off; i < off + len; i++) {
                hash = (hash ^ (b[i] & 0xff)) * 0x100000001b3L;
            }
            size += len;
            return this;
        }

        @Override
        public String toString() {
            return size + ":" + Long.toHexString(hash);
        }
    }

    private OutputStream noted(FileObject f, OutputStream out) {
        String name = name(f);
        wrote.put(name, "unfinished");
        Fnv sum = new Fnv();
        return new FilterOutputStream(out) {
            @Override
            public void write(int b) throws IOException {
                write(new byte[] {(byte) b}, 0, 1);
            }

            @Override
            public void write(byte[] b, int off, int len) throws IOException {
                out.write(b, off, len);
                sum.add(b, off, len);
            }

            @Override
            public void close() throws IOException {
                super.close();
                wrote.put(name, sum.toString());
            }
        };
    }

    /** Text is encoded by javac's own object, so this hashes the file as soon as it is closed. */
    private Writer noted(FileObject f, Writer out) {
        String name = name(f);
        wrote.put(name, "unfinished");
        return new FilterWriter(out) {
            @Override
            public void close() throws IOException {
                super.close();
                wrote.put(name, new Fnv().add(Files.readAllBytes(Path.of(name))).toString());
            }
        };
    }

    private final class NotedFile extends ForwardingFileObject<FileObject> {
        NotedFile(FileObject f) {
            super(f);
        }

        FileObject original() {
            return fileObject;
        }

        @Override
        public OutputStream openOutputStream() throws IOException {
            return noted(fileObject, super.openOutputStream());
        }

        @Override
        public Writer openWriter() throws IOException {
            return noted(fileObject, super.openWriter());
        }
    }

    private final class NotedClass extends ForwardingJavaFileObject<JavaFileObject> {
        NotedClass(JavaFileObject f) {
            super(f);
        }

        FileObject original() {
            return fileObject;
        }

        @Override
        public OutputStream openOutputStream() throws IOException {
            return noted(fileObject, super.openOutputStream());
        }

        @Override
        public Writer openWriter() throws IOException {
            return noted(fileObject, super.openWriter());
        }
    }

    private static FileObject original(FileObject f) {
        return f instanceof NotedFile ? ((NotedFile) f).original() : f instanceof NotedClass ? ((NotedClass) f).original() : f;
    }

    @Override
    public boolean isSameFile(FileObject a, FileObject b) {
        return super.isSameFile(original(a), original(b));
    }

    @Override
    public boolean contains(Location l, FileObject f) throws IOException {
        return super.contains(l, original(f));
    }

    @Override
    public String inferBinaryName(Location l, JavaFileObject f) {
        return super.inferBinaryName(l, (JavaFileObject) original(f));
    }

    @Override
    public Path asPath(FileObject f) {
        return super.asPath(original(f));
    }

    @Override
    public FileObject getFileForOutput(Location l, String pkg, String name, FileObject sibling) throws IOException {
        return note(super.getFileForOutput(l, pkg, name, sibling));
    }

    @Override
    public JavaFileObject getJavaFileForOutput(Location l, String cls, JavaFileObject.Kind kind, FileObject sibling)
            throws IOException {
        return note(super.getJavaFileForOutput(l, cls, kind, sibling));
    }

    // The next two exist and are called only since JDK 18, so there is no @Override: this also runs on JDK 11.
    public FileObject getFileForOutputForOriginatingFiles(Location l, String pkg, String name, FileObject... origins)
            throws IOException {
        return note(super.getFileForOutputForOriginatingFiles(l, pkg, name, origins));
    }

    public JavaFileObject getJavaFileForOutputForOriginatingFiles(
            Location l, String cls, JavaFileObject.Kind kind, FileObject... origins) throws IOException {
        return note(super.getJavaFileForOutputForOriginatingFiles(l, cls, kind, origins));
    }

    @Override
    public ClassLoader getClassLoader(Location location) {
        if (cacheProcessorClassLoader && location == StandardLocation.ANNOTATION_PROCESSOR_PATH) {
            Iterable<? extends File> files = getLocation(location);
            if (files == null) {
                return null;
            }
            StringBuilder key = new StringBuilder();
            List<URL> urls = new ArrayList<>();
            for (File f : files) {
                Path p = f.toPath().toAbsolutePath().normalize();
                key.append(p.toString()).append('\0');
                try {
                    BasicFileAttributes attrs = Files.readAttributes(p, BasicFileAttributes.class);
                    key.append(attrs.isDirectory() ? 'D' : 'F')
                            .append('|')
                            .append(attrs.size())
                            .append('|')
                            .append(attrs.lastModifiedTime().toInstant())
                            .append('\0');
                } catch (IOException e) {
                    key.append("M\0");
                }
                try {
                    urls.add(f.toURI().toURL());
                } catch (MalformedURLException e) {
                    throw new UncheckedIOException(e);
                }
            }
            URL[] urlArray = urls.toArray(new URL[0]);
            return PROCESSOR_CACHE.computeIfAbsent(
                    key.toString(),
                    k -> new CachedClassLoader(urlArray, JavacFileManager.class.getClassLoader()));
        }

        ClassLoader cl = super.getClassLoader(location);
        if (cl instanceof URLClassLoader && !(cl instanceof CachedClassLoader)) {
            synchronized (uncachedLoaders) {
                uncachedLoaders.add((URLClassLoader) cl);
            }
        }
        return cl;
    }

    @Override
    public void close() throws IOException {
        IOException firstError = null;
        try {
            super.close();
        } catch (IOException e) {
            firstError = e;
        } finally {
            List<URLClassLoader> toClose;
            synchronized (uncachedLoaders) {
                toClose = new ArrayList<>(uncachedLoaders);
                uncachedLoaders.clear();
            }
            for (URLClassLoader cl : toClose) {
                try {
                    cl.close();
                } catch (IOException e) {
                    if (firstError == null) {
                        firstError = e;
                    }
                }
            }
        }
        if (firstError != null) {
            throw firstError;
        }
    }

    static void closeCachedLoaders() {
        List<String> keys = new ArrayList<>(PROCESSOR_CACHE.keySet());
        for (String key : keys) {
            CachedClassLoader cl = PROCESSOR_CACHE.remove(key);
            if (cl != null) {
                try {
                    cl.realClose();
                } catch (IOException ignored) {
                    // Best effort on shutdown
                }
            }
        }
    }

    static final class CachedClassLoader extends URLClassLoader {
        static {
            ClassLoader.registerAsParallelCapable();
        }

        CachedClassLoader(URL[] urls, ClassLoader parent) {
            super(urls, parent);
        }

        @Override
        public void close() {
            // Intentionally keep cached processor classloader open across compiles.
        }

        void realClose() throws IOException {
            super.close();
        }
    }
}
