package mvq.ext;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.lang.management.ManagementFactory;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicBoolean;
import javax.inject.Inject;
import javax.inject.Named;
import javax.inject.Singleton;
import org.apache.maven.artifact.Artifact;
import org.apache.maven.execution.MavenSession;
import org.apache.maven.execution.MojoExecutionEvent;
import org.apache.maven.execution.MojoExecutionListener;
import org.apache.maven.plugin.Mojo;
import org.apache.maven.plugin.MojoExecution;
import org.apache.maven.plugin.MojoExecutionException;
import org.apache.maven.plugin.logging.Log;
import org.apache.maven.project.MavenProject;
import org.apache.maven.rtinfo.RuntimeInformation;
import org.apache.maven.toolchain.ToolchainManager;

/**
 * Maven extension listener for mvq. Reports maven-compiler-plugin compile/testCompile facts
 * to the mvq server and applies its decision (skip, compile, pass).
 */
@Named("mvq")
@Singleton
public class MvqMojoListener implements MojoExecutionListener {

    private static final String COMPILER_GROUP_ID = "org.apache.maven.plugins";
    private static final String COMPILER_ARTIFACT_ID = "maven-compiler-plugin";
    private static final String PROTOCOL_VERSION = "1";
    private static final int CONNECT_TIMEOUT_MS = 5000;
    private static final int MAX_POOLED_CONNS = 16;

    @Inject
    private RuntimeInformation runtimeInformation;

    @Inject
    private ToolchainManager injectedToolchainManager;

    private final ConcurrentHashMap<IdentityKey, Pending> pendingMap = new ConcurrentHashMap<IdentityKey, Pending>();

    /** A Maven daemon runs many builds in one JVM and replaces its environment for each, so this is looked up every time. */
    private volatile Link current;

    private Link link() {
        String addr = System.getenv("MVQ_ADDR");
        String tok = System.getenv("MVQ_TOKEN");
        if (addr == null || addr.isEmpty() || tok == null || tok.isEmpty()) {
            return null;
        }
        Link l = current;
        if (l == null || !l.token.equals(tok) || !l.addr.equals(addr)) {
            synchronized (this) {
                l = current;
                if (l == null || !l.token.equals(tok) || !l.addr.equals(addr)) {
                    if (l != null) {
                        l.closePool();
                    }
                    l = new Link(addr, tok);
                    current = l;
                }
            }
        }
        return l;
    }

    @Override
    public void beforeMojoExecution(MojoExecutionEvent event) throws MojoExecutionException {
        MojoExecution exec = event.getExecution();
        if (exec == null
                || !COMPILER_GROUP_ID.equals(exec.getGroupId())
                || !COMPILER_ARTIFACT_ID.equals(exec.getArtifactId())) {
            return;
        }
        String goal = exec.getGoal();
        boolean isTest;
        if ("compile".equals(goal)) {
            isTest = false;
        } else if ("testCompile".equals(goal)) {
            isTest = true;
        } else {
            return;
        }

        Link link = link();
        if (link == null) {
            return;
        }
        Mojo mojo = event.getMojo();
        Log log = mojo != null ? mojo.getLog() : null;

        if (link.disabled) {
            if (link.host == null) {
                link.warnOnce(log, "mvq: invalid MVQ_ADDR; continuing as stock Maven");
            }
            return;
        }

        MojoInspector.MojoHandle handle = MojoInspector.inspect(mojo, isTest);
        if (handle == null) {
            return;
        }

        if (!link.ensureHello(log)) {
            return;
        }

        MojoInspector.Facts facts;
        try {
            facts = MojoInspector.collectFacts(event, handle, isTest, injectedToolchainManager);
        } catch (Exception e) {
            link.warnOnce(log, "mvq: failed to inspect compiler mojo (" + e + "); continuing as stock Maven");
            return;
        }

        List<String> req = new ArrayList<String>(2 + facts.decideArgs.size());
        req.add(link.token);
        req.add("decide");
        req.addAll(facts.decideArgs);

        List<String> resp = link.sendRequest(req, log);
        if (resp == null) {
            return;
        }
        if (resp.isEmpty()) {
            link.warnOnce(log, "mvq: empty response from server; continuing as stock Maven");
            return;
        }

        String verb = resp.get(0);
        try {
            if ("skip".equals(verb) && resp.size() == 3 && ("0".equals(resp.get(2)) || "1".equals(resp.get(2)))) {
                String message = resp.get(1);
                boolean registerGenerated = "1".equals(resp.get(2));
                boolean origSkip = MojoInspector.getBoolean(handle.skipField, mojo);
                if (log != null) {
                    log.info(message);
                }
                MojoInspector.setBoolean(handle.skipField, mojo, true);
                pendingMap.put(
                        new IdentityKey(mojo),
                        Pending.forSkip(
                                link,
                                handle,
                                origSkip,
                                isTest,
                                facts.rawOutputDirectory,
                                facts.generatedSourcesDirectory,
                                registerGenerated,
                                facts.hasExistingSourceRoot,
                                event.getProject(),
                                facts.projectArtifact));
            } else if ("compile".equals(verb) && resp.size() == 4
                    && ("0".equals(resp.get(3)) || "1".equals(resp.get(3)))) {
                String id = resp.get(1);
                String shimPath = resp.get(2);
                boolean force = "1".equals(resp.get(3));

                boolean origFork = MojoInspector.getBoolean(handle.forkField, mojo);
                String origExecutable = (String) handle.executableField.get(mojo);
                boolean changedUseIncr = false;
                boolean origUseIncr = true;

                if (force) {
                    if (facts.statusDirectory != null) {
                        File inputFilesLst = new File(facts.statusDirectory, "inputFiles.lst");
                        try {
                            Files.deleteIfExists(inputFilesLst.toPath());
                        } catch (IOException ignored) {
                            // Best effort; plugin will still run
                        }
                    }
                    if (handle.useIncrementalCompilationField != null) {
                        origUseIncr = MojoInspector.getBoolean(handle.useIncrementalCompilationField, mojo);
                        if (!origUseIncr) {
                            MojoInspector.setBoolean(handle.useIncrementalCompilationField, mojo, true);
                            changedUseIncr = true;
                        }
                    }
                }

                MojoInspector.setBoolean(handle.forkField, mojo, true);
                handle.executableField.set(mojo, shimPath);

                pendingMap.put(
                        new IdentityKey(mojo),
                        Pending.forCompile(link, handle, id, origFork, origExecutable, changedUseIncr, origUseIncr));
            } else if ("pass".equals(verb) && resp.size() >= 2) {
                // Leave mojo completely untouched.
            } else {
                link.warnOnce(log, "mvq: unexpected server response " + resp + "; continuing as stock Maven");
            }
        } catch (Exception e) {
            link.warnOnce(log, "mvq: failed to apply decision (" + e + "); continuing as stock Maven");
        }
    }

    @Override
    public void afterMojoExecutionSuccess(MojoExecutionEvent event) throws MojoExecutionException {
        Mojo mojo = event.getMojo();
        if (mojo == null) {
            return;
        }
        Pending p = pendingMap.remove(new IdentityKey(mojo));
        if (p == null) {
            return;
        }
        Log log = mojo.getLog();
        if (p.isSkip) {
            try {
                MojoInspector.setBoolean(p.handle.skipField, mojo, p.origSkip);
            } catch (Exception ignored) {
                // Best effort restore
            }
            applySkipSideEffects(p, log);
        } else {
            restoreCompileFields(mojo, p);
            p.link.sendDone(p.compileId, "ok", log);
        }
    }

    @Override
    public void afterExecutionFailure(MojoExecutionEvent event) {
        Mojo mojo = event.getMojo();
        if (mojo == null) {
            return;
        }
        Pending p = pendingMap.remove(new IdentityKey(mojo));
        if (p == null) {
            return;
        }
        Log log = mojo.getLog();
        if (p.isSkip) {
            try {
                MojoInspector.setBoolean(p.handle.skipField, mojo, p.origSkip);
            } catch (Exception ignored) {
                // Best effort restore
            }
        } else {
            restoreCompileFields(mojo, p);
            p.link.sendDone(p.compileId, "fail", log);
        }
    }

    private void applySkipSideEffects(Pending p, Log log) {
        // 1. Main artifact file: CompilerMojo sets projectArtifact.setFile(outputDirectory) when outputDirectory is a directory.
        if (!p.isTest && p.rawOutputDir != null && p.rawOutputDir.isDirectory()) {
            Artifact artifact = p.projectArtifact != null
                    ? p.projectArtifact
                    : (p.project != null ? p.project.getArtifact() : null);
            if (artifact != null) {
                File prev = artifact.getFile();
                if (prev != null && !prev.equals(p.rawOutputDir) && log != null) {
                    log.warn("Overwriting artifact's file from " + prev + " to " + p.rawOutputDir);
                }
                artifact.setFile(p.rawOutputDir);
            }
        }

        // 2. Generated sources directory: create when source roots exist and register as compile/test source root.
        if (p.registerGenerated && p.generatedDir != null) {
            if (p.hasExistingSourceRoot && !p.generatedDir.exists()) {
                p.generatedDir.mkdirs();
            }
            if (p.project != null) {
                String genPath = p.generatedDir.getAbsolutePath();
                if (p.isTest) {
                    p.project.addTestCompileSourceRoot(genPath);
                } else {
                    p.project.addCompileSourceRoot(genPath);
                }
            }
        }
    }

    private void restoreCompileFields(Mojo mojo, Pending p) {
        try {
            MojoInspector.setBoolean(p.handle.forkField, mojo, p.origFork);
        } catch (Exception ignored) {
            // Best effort restore
        }
        try {
            p.handle.executableField.set(mojo, p.origExecutable);
        } catch (Exception ignored) {
            // Best effort restore
        }
        if (p.changedUseIncremental && p.handle.useIncrementalCompilationField != null) {
            try {
                MojoInspector.setBoolean(p.handle.useIncrementalCompilationField, mojo, p.origUseIncremental);
            } catch (Exception ignored) {
                // Best effort restore
            }
        }
    }

    /** The conversation with one mvq process, which serves exactly one build. */
    private final class Link {
        final String addr;
        final String token;
        final String host;
        final int port;
        private volatile boolean disabled;
        private volatile boolean helloDone;
        private final Object helloLock = new Object();
        private final AtomicBoolean warned = new AtomicBoolean(false);
        private final ConcurrentLinkedQueue<Conn> pool = new ConcurrentLinkedQueue<Conn>();

        Link(String addr, String token) {
            this.addr = addr;
            this.token = token;
            int colon = addr.lastIndexOf(':');
            int p = -1;
            try {
                p = Integer.parseInt(addr.substring(colon + 1));
            } catch (NumberFormatException ignored) {
                // Reported on first use
            }
            boolean valid = colon > 0 && p > 0 && p <= 65535;
            this.host = valid ? addr.substring(0, colon) : null;
            this.port = p;
            this.disabled = !valid;
        }

        private void sendDone(String id, String status, Log log) {
            if (disabled) {
                return;
            }
            List<String> resp = sendRequest(Arrays.asList(token, "done", id, status), log);
            if (resp != null && (resp.size() != 1 || !"ok".equals(resp.get(0)))) {
                warnOnce(log, "mvq: unexpected server response to done: " + resp);
            }
        }

        private boolean ensureHello(Log log) {
            if (helloDone) {
                return !disabled;
            }
            synchronized (helloLock) {
                if (helloDone) {
                    return !disabled;
                }
                List<String> hello = new ArrayList<String>();
                hello.add(token);
                hello.add("hello");
                hello.add(PROTOCOL_VERSION);
                hello.add(resolveMavenVersion());
                hello.add(System.getProperty("java.home", ""));
                hello.add(System.getProperty("java.vm.version", ""));
                hello.add(System.getProperty("user.dir", ""));
                try {
                    List<String> inputArgs = ManagementFactory.getRuntimeMXBean().getInputArguments();
                    if (inputArgs != null) {
                        hello.addAll(inputArgs);
                    }
                } catch (Exception ignored) {
                    // Continue without JVM input args if unavailable
                }

                List<String> resp = sendRequest(hello, log);
                if (resp == null) {
                    helloDone = true;
                    return false;
                }
                if (resp.size() != 1 || !"ok".equals(resp.get(0))) {
                    disabled = true;
                    helloDone = true;
                    warnOnce(log, "mvq: unexpected server response to hello: " + resp + "; continuing as stock Maven");
                    return false;
                }
                helloDone = true;
                return true;
            }
        }

        private String resolveMavenVersion() {
            if (runtimeInformation != null) {
                String v = runtimeInformation.getMavenVersion();
                if (v != null && !v.isEmpty()) {
                    return v;
                }
            }
            try (InputStream is = MavenSession.class.getResourceAsStream(
                    "/META-INF/maven/org.apache.maven/maven-core/pom.properties")) {
                if (is != null) {
                    Properties props = new Properties();
                    props.load(is);
                    String v = props.getProperty("version");
                    if (v != null && !v.isEmpty()) {
                        return v;
                    }
                }
            } catch (Exception ignored) {
                // Fall through
            }
            Package pkg = MavenSession.class.getPackage();
            if (pkg != null && pkg.getImplementationVersion() != null) {
                return pkg.getImplementationVersion();
            }
            return "";
        }

        private List<String> sendRequest(List<String> msg, Log log) {
            if (disabled) {
                return null;
            }
            // Try one pooled connection first; if stale/closed, fall back to a fresh connection.
            Conn pooled = pool.poll();
            if (pooled != null) {
                try {
                    List<String> resp = pooled.exchange(msg);
                    if (resp != null) {
                        returnToPool(pooled);
                        return resp;
                    }
                    pooled.closeQuietly();
                } catch (IOException ignored) {
                    pooled.closeQuietly();
                }
            }

            Conn fresh = null;
            try {
                fresh = Conn.connect(host, port);
                List<String> resp = fresh.exchange(msg);
                if (resp == null) {
                    fresh.closeQuietly();
                    disabled = true;
                    warnOnce(log, "mvq: server closed connection; continuing as stock Maven");
                    return null;
                }
                returnToPool(fresh);
                return resp;
            } catch (IOException e) {
                if (fresh != null) {
                    fresh.closeQuietly();
                }
                disabled = true;
                warnOnce(log, "mvq: cannot reach server at " + host + ":" + port + " (" + e.getMessage() + "); continuing as stock Maven");
                return null;
            }
        }

        private void returnToPool(Conn conn) {
            if (disabled || pool.size() >= MAX_POOLED_CONNS) {
                conn.closeQuietly();
                return;
            }
            pool.offer(conn);
        }

        private void closePool() {
            Conn c;
            while ((c = pool.poll()) != null) {
                c.closeQuietly();
            }
        }

        private void warnOnce(Log log, String message) {
            if (warned.compareAndSet(false, true)) {
                if (log != null) {
                    log.warn(message);
                } else {
                    System.err.println("[WARNING] " + message);
                }
            }
        }
    }

    private static final class Conn {
        private final Socket socket;
        private final BufferedInputStream in;
        private final BufferedOutputStream out;

        private Conn(Socket socket) throws IOException {
            this.socket = socket;
            this.in = new BufferedInputStream(socket.getInputStream());
            this.out = new BufferedOutputStream(socket.getOutputStream());
        }

        static Conn connect(String host, int port) throws IOException {
            Socket s = new Socket();
            s.connect(new InetSocketAddress(host, port), CONNECT_TIMEOUT_MS);
            s.setTcpNoDelay(true);
            return new Conn(s);
        }

        List<String> exchange(List<String> msg) throws IOException {
            Wire.send(out, msg);
            return Wire.recv(in);
        }

        void closeQuietly() {
            try {
                socket.close();
            } catch (IOException ignored) {
                // ignore
            }
        }
    }

    private static final class IdentityKey {
        private final Object ref;

        IdentityKey(Object ref) {
            this.ref = ref;
        }

        @Override
        public int hashCode() {
            return System.identityHashCode(ref);
        }

        @Override
        public boolean equals(Object obj) {
            return obj instanceof IdentityKey && ((IdentityKey) obj).ref == this.ref;
        }
    }

    private static final class Pending {
        final Link link;
        final boolean isSkip;
        final MojoInspector.MojoHandle handle;
        // Skip fields
        final boolean origSkip;
        final boolean isTest;
        final File rawOutputDir;
        final File generatedDir;
        final boolean registerGenerated;
        final boolean hasExistingSourceRoot;
        final MavenProject project;
        final Artifact projectArtifact;
        // Compile fields
        final String compileId;
        final boolean origFork;
        final String origExecutable;
        final boolean changedUseIncremental;
        final boolean origUseIncremental;

        private Pending(
                Link link,
                boolean isSkip,
                MojoInspector.MojoHandle handle,
                boolean origSkip,
                boolean isTest,
                File rawOutputDir,
                File generatedDir,
                boolean registerGenerated,
                boolean hasExistingSourceRoot,
                MavenProject project,
                Artifact projectArtifact,
                String compileId,
                boolean origFork,
                String origExecutable,
                boolean changedUseIncremental,
                boolean origUseIncremental) {
            this.link = link;
            this.isSkip = isSkip;
            this.handle = handle;
            this.origSkip = origSkip;
            this.isTest = isTest;
            this.rawOutputDir = rawOutputDir;
            this.generatedDir = generatedDir;
            this.registerGenerated = registerGenerated;
            this.hasExistingSourceRoot = hasExistingSourceRoot;
            this.project = project;
            this.projectArtifact = projectArtifact;
            this.compileId = compileId;
            this.origFork = origFork;
            this.origExecutable = origExecutable;
            this.changedUseIncremental = changedUseIncremental;
            this.origUseIncremental = origUseIncremental;
        }

        static Pending forSkip(
                Link link,
                MojoInspector.MojoHandle handle,
                boolean origSkip,
                boolean isTest,
                File rawOutputDir,
                File generatedDir,
                boolean registerGenerated,
                boolean hasExistingSourceRoot,
                MavenProject project,
                Artifact projectArtifact) {
            return new Pending(
                    link, true, handle, origSkip, isTest, rawOutputDir, generatedDir, registerGenerated,
                    hasExistingSourceRoot, project, projectArtifact,
                    null, false, null, false, true);
        }

        static Pending forCompile(
                Link link,
                MojoInspector.MojoHandle handle,
                String compileId,
                boolean origFork,
                String origExecutable,
                boolean changedUseIncremental,
                boolean origUseIncremental) {
            return new Pending(
                    link, false, handle, false, false, null, null, false,
                    false, null, null,
                    compileId, origFork, origExecutable, changedUseIncremental, origUseIncremental);
        }
    }
}
