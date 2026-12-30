import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.attribute.FileTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;

/**
 * End-to-end test driver for mvq-ext.jar and mvq-worker.jar.
 */
public final class MvqJavaTest {

    private static final boolean WINDOWS = System.getProperty("os.name", "").toLowerCase().contains("win");

    private final Path jdkBin;
    private final Path mvnHome;
    private final Path m2Repo;
    private final Path extJar;
    private final Path workerJar;
    private final Path workDir;

    private MvqJavaTest(Path jdkBin, Path mvnHome, Path m2Repo, Path extJar, Path workerJar, Path workDir) {
        this.jdkBin = jdkBin;
        this.mvnHome = mvnHome;
        this.m2Repo = m2Repo;
        this.extJar = extJar;
        this.workerJar = workerJar;
        this.workDir = workDir;
    }

    public static void main(String[] args) throws Exception {
        long startNs = System.nanoTime();
        if (args.length < 6) {
            System.err.println("Usage: MvqJavaTest <jdkBin> <mvnHome> <m2Repo> <extJar> <workerJar> <workDir>");
            System.exit(2);
        }
        MvqJavaTest t = new MvqJavaTest(
                Paths.get(args[0]),
                Paths.get(args[1]),
                Paths.get(args[2]),
                Paths.get(args[3]),
                Paths.get(args[4]),
                Paths.get(args[5]));

        t.testMojoInspector();
        t.testWorker();
        t.testExtension();

        double sec = (System.nanoTime() - startNs) / 1e9;
        System.out.printf(java.util.Locale.ROOT, "ALL TESTS PASSED in %.2fs%n", sec);
    }

    // -------------------------------------------------------------------------
    // Part A: MojoInspector reflective config flattening & opaque detection
    // -------------------------------------------------------------------------

    static final class UnknownObj {
        int x = 42;
    }

    @SuppressWarnings("unused")
    static final class SyntheticMojo {
        private String compilerId = "javac";
        private boolean fork = false;
        private List<Object> annotationProcessorPaths;
        private UnknownObj unknownField = new UnknownObj();
    }

    private void testMojoInspector() throws Exception {
        System.out.println("=== [1/3] Testing MojoInspector reflection & flattening ===");
        Path pluginJar = m2Repo.resolve("org/apache/maven/plugins/maven-compiler-plugin/3.16.0/maven-compiler-plugin-3.16.0.jar");
        check(Files.isRegularFile(pluginJar), "Expected plugin jar at " + pluginJar);

        List<URL> urls = new ArrayList<>();
        urls.add(extJar.toUri().toURL());
        urls.add(pluginJar.toUri().toURL());
        try (var libStream = Files.list(mvnHome.resolve("lib"))) {
            for (Path p : libStream.toList()) {
                if (p.toString().endsWith(".jar")) {
                    urls.add(p.toUri().toURL());
                }
            }
        }

        try (URLClassLoader cl = new URLClassLoader(urls.toArray(new URL[0]), MvqJavaTest.class.getClassLoader())) {
            Class<?> inspectorCls = cl.loadClass("mvq.ext.MojoInspector");
            Method collectConfig = inspectorCls.getDeclaredMethod("collectConfig", Object.class);
            collectConfig.setAccessible(true);

            Class<?> coordCls = cl.loadClass("org.apache.maven.plugin.compiler.DependencyCoordinate");
            Class<?> exclCls = cl.loadClass("org.apache.maven.plugin.compiler.DependencyExclusion");

            Object c1 = makeCoord(coordCls, exclCls, true);
            Object c2 = makeCoord(coordCls, exclCls, false);

            SyntheticMojo m1 = new SyntheticMojo();
            m1.annotationProcessorPaths = Collections.singletonList(c1);
            SyntheticMojo m2 = new SyntheticMojo();
            m2.annotationProcessorPaths = Collections.singletonList(c2);

            @SuppressWarnings("unchecked")
            List<String> cfg1 = (List<String>) collectConfig.invoke(null, m1);
            @SuppressWarnings("unchecked")
            List<String> cfg2 = (List<String>) collectConfig.invoke(null, m2);

            check(cfg1.equals(cfg2), "Flattened cfg must be order-independent for Set<DependencyExclusion>: " + cfg1 + " vs " + cfg2);
            check(cfg1.contains("annotationProcessorPaths[0].groupId=com.example"), "Missing coord groupId: " + cfg1);
            check(cfg1.contains("annotationProcessorPaths[0].exclusions[0].artifactId=alpha"), "Missing sorted excl 0: " + cfg1);
            check(cfg1.contains("annotationProcessorPaths[0].exclusions[1].artifactId=zeta"), "Missing sorted excl 1: " + cfg1);
            check(cfg1.contains("unknownField=<opaque:" + UnknownObj.class.getName() + ">"),
                    "Unknown type must be reported as <opaque:...>: " + cfg1);
            for (String entry : cfg1) {
                if (entry.startsWith("annotationProcessorPaths")) {
                    String val = entry.substring(entry.indexOf('=') + 1);
                    check(!val.contains("["), "Flattened annotationProcessorPaths value must not inject '[': " + entry);
                }
            }
        }
        System.out.println("  PASS: MojoInspector flattening, determinism, and <opaque:...> reporting");
    }

    private static Object makeCoord(Class<?> coordCls, Class<?> exclCls, boolean forwardOrder) throws Exception {
        Object coord = coordCls.getDeclaredConstructor().newInstance();
        coordCls.getMethod("setGroupId", String.class).invoke(coord, "com.example");
        coordCls.getMethod("setArtifactId", String.class).invoke(coord, "my-proc");
        coordCls.getMethod("setVersion", String.class).invoke(coord, "1.2.3");

        Object e1 = exclCls.getDeclaredConstructor().newInstance();
        exclCls.getMethod("setGroupId", String.class).invoke(e1, "org.foo");
        exclCls.getMethod("setArtifactId", String.class).invoke(e1, "alpha");

        Object e2 = exclCls.getDeclaredConstructor().newInstance();
        exclCls.getMethod("setGroupId", String.class).invoke(e2, "org.foo");
        exclCls.getMethod("setArtifactId", String.class).invoke(e2, "zeta");

        Set<Object> excls = new HashSet<>();
        if (forwardOrder) {
            excls.add(e1);
            excls.add(e2);
        } else {
            excls.add(e2);
            excls.add(e1);
        }
        coordCls.getMethod("setExclusions", Set.class).invoke(coord, excls);
        return coord;
    }

    // -------------------------------------------------------------------------
    // Part B: Real worker tests
    // -------------------------------------------------------------------------

    private void testWorker() throws Exception {
        System.out.println("=== [2/3] Testing mvq-worker.jar ===");
        Path wdir = workDir.resolve("worker-test");
        Files.createDirectories(wdir);

        // Build tiny test annotation processor jar (proc.jar)
        Path procJar = buildTestProcessorJar(wdir.resolve("proc-build"), wdir.resolve("proc.jar"));
        Path procJarUncached = wdir.resolve("proc-uncached.jar");
        Files.copy(procJar, procJarUncached);

        String token = "test-worker-token-0123456789abcdef";
        Path addrFile = wdir.resolve("worker.addr");
        Process worker = startWorker(token, addrFile, null);
        try {
            int port = waitForAddrFile(addrFile, worker, 15_000);
            System.out.println("  Worker started on port " + port + " (pid=" + worker.pid() + ")");

            // 1. Ping
            List<String> pingResp = askOnce(port, Arrays.asList(token, "ping"));
            check(pingResp != null && pingResp.size() == 2 && "ok".equals(pingResp.get(0)),
                    "Unexpected ping response: " + pingResp);
            check(Long.toString(worker.pid()).equals(pingResp.get(1)),
                    "Ping PID mismatch: expected " + worker.pid() + ", got " + pingResp.get(1));
            System.out.println("  PASS: atomic addrfile + ping -> " + pingResp);

            // 2. Wrong token (new connection + second message on persistent connection)
            List<String> badPing = askOnce(port, Arrays.asList("wrong-token", "ping"));
            check(badPing == null, "Wrong token on ping must close connection, got: " + badPing);
            List<String> badCompile = askOnce(port, Arrays.asList("wrong-token", "compile", "0", "-version"));
            check(badCompile == null, "Wrong token on compile must close connection, got: " + badCompile);
            try (Socket s = new Socket("127.0.0.1", port)) {
                BufferedInputStream in = new BufferedInputStream(s.getInputStream());
                BufferedOutputStream out = new BufferedOutputStream(s.getOutputStream());
                wireSend(out, Arrays.asList(token, "ping"));
                List<String> r1 = wireRecv(in);
                check(r1 != null && "ok".equals(r1.get(0)), "Valid first message failed: " + r1);
                wireSend(out, Arrays.asList("bad-second-token", "ping"));
                List<String> r2 = wireRecv(in);
                check(r2 == null, "Wrong token on 2nd message must close connection, got: " + r2);
            }
            System.out.println("  PASS: wrong token rejected on every message");

            // 3. Good compile + Windows JAR unlock check
            Path depJar = buildDepJar(wdir.resolve("dep-build"), wdir.resolve("dep.jar"));
            Path goodSrc = wdir.resolve("good-src/UseDep.java");
            Path goodOut = wdir.resolve("good-out");
            Files.createDirectories(goodSrc.getParent());
            Files.createDirectories(goodOut);
            Files.writeString(goodSrc,
                    "public class UseDep { public static int v() { return dep.Dep.VALUE; } }\n",
                    StandardCharsets.UTF_8);

            List<String> goodResp = askOnce(port, Arrays.asList(
                    token, "compile", "0",
                    "-cp", depJar.toString(),
                    "-d", goodOut.toString(),
                    goodSrc.toString()));
            check(goodResp != null && goodResp.size() > 3 && "exit".equals(goodResp.get(0)) && "0".equals(goodResp.get(1)),
                    "Good compile failed: " + goodResp);
            check(Files.isRegularFile(goodOut.resolve("UseDep.class")), "UseDep.class missing");
            check(goodResp.size() == 5 && goodResp.get(3).equals(goodOut.resolve("UseDep.class").toString()) && goodResp.get(4).startsWith(Files.size(goodOut.resolve("UseDep.class")) + ":"), "Wrong list of written files: " + goodResp);
            // Delete dep.jar immediately while worker is alive: fails on Windows if locked!
            Files.delete(depJar);
            check(!Files.exists(depJar), "dep.jar should be deleted without lock");
            System.out.println("  PASS: good compile + dependency jar unlocked on Windows");

            // 4. Encoding (-encoding ISO-8859-1 vs -encoding UTF-8)
            Path encSrc = wdir.resolve("enc-src/Enc.java");
            Path encOut = wdir.resolve("enc-out");
            Files.createDirectories(encSrc.getParent());
            Files.createDirectories(encOut);
            Files.write(encSrc, "public class Enc { public static final String S = \"caf\u00e9\"; }\n"
                    .getBytes(StandardCharsets.ISO_8859_1));

            List<String> encOk = askOnce(port, Arrays.asList(
                    token, "compile", "0",
                    "-encoding", "ISO-8859-1",
                    "-d", encOut.toString(),
                    encSrc.toString()));
            check(encOk != null && "0".equals(encOk.get(1)), "ISO-8859-1 compile failed: " + encOk);
            try (URLClassLoader ecl = new URLClassLoader(new URL[]{encOut.toUri().toURL()})) {
                String val = (String) ecl.loadClass("Enc").getField("S").get(null);
                check("caf\u00e9".equals(val), "Expected 'caf\\u00e9', got: " + val);
            }
            Path encBadOut = wdir.resolve("enc-bad-out");
            Files.createDirectories(encBadOut);
            List<String> encBadArgs = Arrays.asList("-encoding", "UTF-8", "-d", encBadOut.toString(), encSrc.toString());
            CmdResult javacEncBad = runJavac(prepend(Arrays.asList("-J-Dstdout.encoding=UTF-8", "-J-Dstderr.encoding=UTF-8"), encBadArgs));
            List<String> workerEncBad = askOnce(port, prepend(Arrays.asList(token, "compile", "0"), encBadArgs));
            check(workerEncBad != null && Integer.toString(javacEncBad.exitCode).equals(workerEncBad.get(1)),
                    "UTF-8 encoding error exit mismatch: javac=" + javacEncBad.exitCode + " worker=" + workerEncBad);
            check(javacEncBad.output.equals(workerEncBad.get(2)),
                    "UTF-8 encoding error output mismatch:\n--- javac ---\n" + javacEncBad.output + "\n--- worker ---\n" + workerEncBad.get(2));
            System.out.println("  PASS: -encoding respected (ISO-8859-1 ok, UTF-8 error matches javac)");

            // 5. Compile error with exact same exit code & text as javac (+ invalid flag)
            Path badSrc = wdir.resolve("bad-src/Broken.java");
            Path badOutJavac = wdir.resolve("bad-out-javac");
            Path badOutWorker = wdir.resolve("bad-out-worker");
            Files.createDirectories(badSrc.getParent());
            Files.createDirectories(badOutJavac);
            Files.createDirectories(badOutWorker);
            Files.writeString(badSrc,
                    "public class Broken {\n  int x = \"not an int\";\n  void f() { unknownCall(); }\n}\n",
                    StandardCharsets.UTF_8);

            CmdResult jcErr = runJavac(Arrays.asList("-d", badOutJavac.toString(), badSrc.toString()));
            List<String> wkErr = askOnce(port, Arrays.asList(token, "compile", "0", "-d", badOutWorker.toString(), badSrc.toString()));
            check(jcErr.exitCode == 1, "Expected javac exit 1, got " + jcErr.exitCode);
            check(wkErr != null && wkErr.size() == 3 && "exit".equals(wkErr.get(0)) && "1".equals(wkErr.get(1)),
                    "Expected worker exit 1, got " + wkErr);
            check(jcErr.output.equals(wkErr.get(2)),
                    "Compile error output differs from javac!\n--- javac ---\n" + jcErr.output + "\n--- worker ---\n" + wkErr.get(2));

            CmdResult jcFlag = runJavac(Collections.singletonList("--not-a-real-flag"));
            List<String> wkFlag = askOnce(port, Arrays.asList(token, "compile", "0", "--not-a-real-flag"));
            check(jcFlag.exitCode == 2 && wkFlag != null && "2".equals(wkFlag.get(1)),
                    "Expected exit 2 for bad flag: javac=" + jcFlag.exitCode + " worker=" + wkFlag);
            check(jcFlag.output.equals(wkFlag.get(2)),
                    "Bad flag output differs from javac!\n--- javac ---\n" + jcFlag.output + "\n--- worker ---\n" + wkFlag.get(2));
            System.out.println("  PASS: compile error & bad flag match javac exit code and text byte-for-byte");

            // 6. Parallel compiles (8 concurrent requests: 6 ok, 2 errors)
            ExecutorService exec = Executors.newFixedThreadPool(8);
            try {
                List<Future<String>> futures = new ArrayList<>();
                for (int i = 0; i < 8; i++) {
                    final int idx = i;
                    futures.add(exec.submit(() -> {
                        Path pSrc = wdir.resolve("par-" + idx + "/P" + idx + ".java");
                        Path pOut = wdir.resolve("par-" + idx + "/out");
                        Files.createDirectories(pSrc.getParent());
                        Files.createDirectories(pOut);
                        boolean broken = (idx == 2 || idx == 5);
                        String code = broken
                                ? "public class P" + idx + " { int x = \"bad\"; }\n"
                                : "public class P" + idx + " { public int f() { return " + idx + "; } }\n";
                        Files.writeString(pSrc, code, StandardCharsets.UTF_8);
                        List<String> r = askOnce(port, Arrays.asList(token, "compile", "0", "-d", pOut.toString(), pSrc.toString()));
                        if (r == null || r.size() < 3 || !"exit".equals(r.get(0))) {
                            return "bad reply: " + r;
                        }
                        if (broken) {
                            if (!"1".equals(r.get(1))) return "expected 1, got " + r;
                        } else {
                            if (!"0".equals(r.get(1))) return "expected 0, got " + r;
                            if (!Files.isRegularFile(pOut.resolve("P" + idx + ".class"))) return "missing class";
                        }
                        return "ok";
                    }));
                }
                for (int i = 0; i < futures.size(); i++) {
                    String res = futures.get(i).get(30, TimeUnit.SECONDS);
                    check("ok".equals(res), "Parallel compile " + i + " failed: " + res);
                }
            } finally {
                exec.shutdownNow();
            }
            System.out.println("  PASS: 8 parallel compiles (6 ok, 2 errors)");

            // 7. Processor classloader caching + cache invalidation + OOM -> 99
            Path apSrc = wdir.resolve("ap-src/ApTarget.java");
            Path apOut = wdir.resolve("ap-out");
            Files.createDirectories(apSrc.getParent());
            Files.createDirectories(apOut);
            Files.writeString(apSrc, "public class ApTarget {}\n", StandardCharsets.UTF_8);

            // 7a. cache=0 -> NOT cached (both calls report PROC_CALL=1) and procJarUncached unlocked!
            List<String> apU1 = runWithProc(port, token, "0", procJarUncached, apOut, apSrc);
            List<String> apU2 = runWithProc(port, token, "0", procJarUncached, apOut, apSrc);
            check("0".equals(apU1.get(1)) && apU1.get(2).contains("PROC_CALL=1"), "Uncached run 1 failed: " + apU1);
            check("0".equals(apU2.get(1)) && apU2.get(2).contains("PROC_CALL=1"), "Uncached run 2 should be fresh CL: " + apU2);
            Files.delete(procJarUncached);
            check(!Files.exists(procJarUncached), "Uncached processor jar should not remain locked");

            // 7b. cache=1 -> cached (call 1 -> PROC_CALL=1, call 2 -> PROC_CALL=2)
            List<String> apC1 = runWithProc(port, token, "1", procJar, apOut, apSrc);
            List<String> apC2 = runWithProc(port, token, "1", procJar, apOut, apSrc);
            check("0".equals(apC1.get(1)) && apC1.get(2).contains("PROC_CALL=1"), "Cached run 1 failed: " + apC1);
            check("0".equals(apC2.get(1)) && apC2.get(2).contains("PROC_CALL=2"), "Cached run 2 should reuse CL: " + apC2);

            // 7c. Change mtime of a copy proc-mtime.jar -> invalidates cache back to PROC_CALL=1
            Path procJar2 = wdir.resolve("proc-mtime.jar");
            Files.copy(procJar, procJar2);
            List<String> apM1 = runWithProc(port, token, "1", procJar2, apOut, apSrc);
            check("0".equals(apM1.get(1)) && apM1.get(2).contains("PROC_CALL=1"), "Mtime run 1 failed: " + apM1);
            List<String> apM2 = runWithProc(port, token, "1", procJar2, apOut, apSrc);
            check("0".equals(apM2.get(1)) && apM2.get(2).contains("PROC_CALL=2"), "Mtime run 2 failed: " + apM2);
            Files.setLastModifiedTime(procJar2, FileTime.fromMillis(Files.getLastModifiedTime(procJar2).toMillis() + 10_000L));
            List<String> apM3 = runWithProc(port, token, "1", procJar2, apOut, apSrc);
            check("0".equals(apM3.get(1)) && apM3.get(2).contains("PROC_CALL=1"), "Mtime bump must invalidate CL cache: " + apM3);

            // 7d. OOM in a compile -> exit code 99 (never 0) and worker stays healthy
            List<String> oomResp = askOnce(port, Arrays.asList(
                    token, "compile", "0",
                    "-processorpath", procJar.toString(),
                    "-processor", "testproc.TestProc",
                    "-AtriggerOom=true",
                    "-d", apOut.toString(),
                    apSrc.toString()));
            check(oomResp != null && oomResp.size() == 3 && "exit".equals(oomResp.get(0)) && "99".equals(oomResp.get(1)),
                    "OOM compile must return exit 99, got: " + oomResp);
            List<String> pingAfterOom = askOnce(port, Arrays.asList(token, "ping"));
            check(pingAfterOom != null && "ok".equals(pingAfterOom.get(0)), "Worker should stay alive after OOM compile");
            System.out.println("  PASS: processor classloader caching (cache=0/1, mtime invalidation) + OOM -> exit 99");

            // 8. Stop command
            List<String> stopResp = askOnce(port, Arrays.asList(token, "stop"));
            check(stopResp != null && stopResp.size() == 1 && "ok".equals(stopResp.get(0)), "Unexpected stop reply: " + stopResp);
            check(worker.waitFor(10, TimeUnit.SECONDS), "Worker did not exit after stop");
            check(worker.exitValue() == 0, "Worker exit code after stop was " + worker.exitValue());
            System.out.println("  PASS: stop -> ok and clean exit");
        } finally {
            if (worker.isAlive()) {
                worker.destroyForcibly();
                worker.waitFor(5, TimeUnit.SECONDS);
            }
        }

        // 9. Idle exit that never kills a running compile (runs AFTER first worker exited)
        Path idleAddr = wdir.resolve("idle-worker.addr");
        String idleTok = "idle-token-xyz";
        Process idleWorker = startWorker(idleTok, idleAddr, "0.01"); // 600ms idle timeout
        try {
            int idlePort = waitForAddrFile(idleAddr, idleWorker, 15_000);
            Path idleSrc = wdir.resolve("ap-src/ApTarget.java");
            Path idleOut = wdir.resolve("idle-out");
            Files.createDirectories(idleOut);
            List<String> slowResp = askOnce(idlePort, Arrays.asList(
                    idleTok, "compile", "0",
                    "-processorpath", procJar.toString(),
                    "-processor", "testproc.TestProc",
                    "-AsleepMs=900",
                    "-d", idleOut.toString(),
                    idleSrc.toString()));
            check(slowResp != null && "0".equals(slowResp.get(1)),
                    "Running compile longer than idle timeout must not be killed: " + slowResp);
            check(idleWorker.waitFor(5, TimeUnit.SECONDS), "Worker did not exit after going idle");
            check(idleWorker.exitValue() == 0, "Idle worker exit code was " + idleWorker.exitValue());
            System.out.println("  PASS: idle exit preserves running compile then exits cleanly");
        } finally {
            if (idleWorker.isAlive()) {
                idleWorker.destroyForcibly();
                idleWorker.waitFor(5, TimeUnit.SECONDS);
            }
        }
    }

    private List<String> runWithProc(int port, String token, String cacheFlag, Path procJar, Path outDir, Path src) throws IOException {
        List<String> resp = askOnce(port, Arrays.asList(
                token, "compile", cacheFlag,
                "-processorpath", procJar.toString(),
                "-processor", "testproc.TestProc",
                "-d", outDir.toString(),
                src.toString()));
        check(resp != null && resp.size() >= 3 && "exit".equals(resp.get(0)), "Unexpected proc compile reply: " + resp);
        return resp;
    }

    private Path buildDepJar(Path buildDir, Path jarPath) throws Exception {
        Path src = buildDir.resolve("src/dep/Dep.java");
        Path cls = buildDir.resolve("cls");
        Files.createDirectories(src.getParent());
        Files.createDirectories(cls);
        Files.writeString(src, "package dep; public class Dep { public static final int VALUE = 7; }\n", StandardCharsets.UTF_8);
        CmdResult r = runJavac(Arrays.asList("-d", cls.toString(), src.toString()));
        check(r.exitCode == 0, "Dep compile failed: " + r.output);
        jarDir(cls, jarPath);
        return jarPath;
    }

    private Path buildTestProcessorJar(Path buildDir, Path jarPath) throws Exception {
        Path src = buildDir.resolve("src/testproc/TestProc.java");
        Path cls = buildDir.resolve("cls");
        Path svc = cls.resolve("META-INF/services/javax.annotation.processing.Processor");
        Files.createDirectories(src.getParent());
        Files.createDirectories(svc.getParent());
        Files.writeString(src,
                "package testproc;\n"
                + "import java.util.Set;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import javax.annotation.processing.*;\n"
                + "import javax.lang.model.SourceVersion;\n"
                + "import javax.lang.model.element.TypeElement;\n"
                + "import javax.tools.Diagnostic;\n"
                + "@SupportedAnnotationTypes(\"*\")\n"
                + "@SupportedOptions({\"triggerOom\", \"sleepMs\"})\n"
                + "public class TestProc extends AbstractProcessor {\n"
                + "  private static final AtomicInteger CALLS = new AtomicInteger();\n"
                + "  @Override public SourceVersion getSupportedSourceVersion() { return SourceVersion.latestSupported(); }\n"
                + "  @Override public boolean process(Set<? extends TypeElement> a, RoundEnvironment r) {\n"
                + "    if (r.processingOver()) return false;\n"
                + "    String oom = processingEnv.getOptions().get(\"triggerOom\");\n"
                + "    if (\"true\".equals(oom)) throw new OutOfMemoryError(\"simulated OOM\");\n"
                + "    String sl = processingEnv.getOptions().get(\"sleepMs\");\n"
                + "    if (sl != null) { try { Thread.sleep(Long.parseLong(sl)); } catch (InterruptedException ignored) {} }\n"
                + "    processingEnv.getMessager().printMessage(Diagnostic.Kind.NOTE, \"PROC_CALL=\" + CALLS.incrementAndGet());\n"
                + "    return false;\n"
                + "  }\n"
                + "}\n",
                StandardCharsets.UTF_8);
        CmdResult r = runJavac(Arrays.asList("--release", "11", "-d", cls.toString(), src.toString()));
        check(r.exitCode == 0, "TestProc compile failed: " + r.output);
        Files.writeString(svc, "testproc.TestProc\n", StandardCharsets.UTF_8);
        jarDir(cls, jarPath);
        return jarPath;
    }

    private Process startWorker(String token, Path addrFile, String idleMinutes) throws IOException {
        List<String> cmd = new ArrayList<>();
        cmd.add(jdkExe("java").toString());
        cmd.add("-Xmx256m");
        for (String pkg : new String[]{"api", "file", "main", "util"}) {
            cmd.add("--add-exports=jdk.compiler/com.sun.tools.javac." + pkg + "=ALL-UNNAMED");
        }
        cmd.add("-Dmvq.addrfile=" + addrFile.toAbsolutePath());
        if (idleMinutes != null) {
            cmd.add("-Dmvq.idleMinutes=" + idleMinutes);
        }
        cmd.add("-jar");
        cmd.add(workerJar.toAbsolutePath().toString());
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.environment().put("MVQ_WORKER_TOKEN", token);
        pb.redirectErrorStream(true);
        return pb.start();
    }

    private static int waitForAddrFile(Path addrFile, Process proc, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            if (Files.isRegularFile(addrFile)) {
                String txt = Files.readString(addrFile, StandardCharsets.UTF_8);
                if (txt.endsWith("\n")) {
                    return Integer.parseInt(txt.trim());
                }
            }
            if (!proc.isAlive()) {
                String out = new String(proc.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
                throw new AssertionError("Worker exited prematurely with code " + proc.exitValue() + ": " + out);
            }
            Thread.sleep(25);
        }
        throw new AssertionError("Timed out waiting for worker addrfile: " + addrFile);
    }

    // -------------------------------------------------------------------------
    // Part C: Real single-module Maven project through mvq-ext.jar
    // -------------------------------------------------------------------------

    private void testExtension() throws Exception {
        System.out.println("=== [3/3] Testing mvq-ext.jar with real Maven project (3.16.0 & 3.8.1) ===");
        Path extDir = workDir.resolve("ext-test");
        Path projDir = extDir.resolve("demo-project");
        Files.createDirectories(projDir.resolve("src/main/java/demo"));
        Files.createDirectories(projDir.resolve("src/test/java/demo"));

        Files.writeString(projDir.resolve("pom.xml"),
                "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"\n"
                + "         xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"\n"
                + "         xsi:schemaLocation=\"http://maven.apache.org/POM/4.0.0 http://maven.apache.org/xsd/maven-4.0.0.xsd\">\n"
                + "  <modelVersion>4.0.0</modelVersion>\n"
                + "  <groupId>mvq.test</groupId>\n"
                + "  <artifactId>demo</artifactId>\n"
                + "  <version>1.0.0</version>\n"
                + "  <properties>\n"
                + "    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>\n"
                + "    <maven.compiler.release>11</maven.compiler.release>\n"
                + "    <compiler.version>3.16.0</compiler.version>\n"
                + "  </properties>\n"
                + "  <build>\n"
                + "    <plugins>\n"
                + "      <plugin>\n"
                + "        <groupId>org.apache.maven.plugins</groupId>\n"
                + "        <artifactId>maven-resources-plugin</artifactId>\n"
                + "        <version>3.3.1</version>\n"
                + "      </plugin>\n"
                + "      <plugin>\n"
                + "        <groupId>org.apache.maven.plugins</groupId>\n"
                + "        <artifactId>maven-compiler-plugin</artifactId>\n"
                + "        <version>${compiler.version}</version>\n"
                + "      </plugin>\n"
                + "      <plugin>\n"
                + "        <groupId>org.apache.maven.plugins</groupId>\n"
                + "        <artifactId>maven-jar-plugin</artifactId>\n"
                + "        <version>3.4.1</version>\n"
                + "      </plugin>\n"
                + "    </plugins>\n"
                + "  </build>\n"
                + "</project>\n",
                StandardCharsets.UTF_8);

        Files.writeString(projDir.resolve("src/main/java/demo/Hello.java"),
                "package demo;\npublic class Hello { public static String greet() { return \"hi\"; } }\n",
                StandardCharsets.UTF_8);
        Files.writeString(projDir.resolve("src/test/java/demo/HelloTest.java"),
                "package demo;\npublic class HelloTest { public static String check() { return Hello.greet(); } }\n",
                StandardCharsets.UTF_8);

        Path probeJar = buildProbeJar(extDir.resolve("probe-build"), extDir.resolve("probe.jar"));
        Path shimLog = extDir.resolve("shim.log");
        Path shimExe = createFakeJavacShim(extDir, shimLog);
        String extClasspath = extJar.toAbsolutePath() + File.pathSeparator + probeJar.toAbsolutePath();

        // 1. Inactive when MVQ_ADDR/MVQ_TOKEN absent
        deleteTree(projDir.resolve("target"));
        CmdResult inactiveRes = runMaven(projDir, extClasspath, null, null, null, "3.16.0", "test-compile");
        check(inactiveRes.exitCode == 0, "Inactive Maven run failed:\n" + inactiveRes.output);
        check(!inactiveRes.output.contains("mvq:"), "Inactive extension must be silent:\n" + inactiveRes.output);
        check(Files.isRegularFile(projDir.resolve("target/classes/demo/Hello.class")), "Hello.class missing");
        System.out.println("  PASS: extension inactive & silent when MVQ_ADDR/MVQ_TOKEN absent");

        // 2. Server missing (closed loopback port)
        int closedPort;
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            closedPort = ss.getLocalPort();
        }
        deleteTree(projDir.resolve("target"));
        CmdResult missingRes = runMaven(projDir, extClasspath, "127.0.0.1:" + closedPort, "tok", null, "3.16.0", "test-compile");
        check(missingRes.exitCode == 0, "Server-missing Maven run must still succeed:\n" + missingRes.output);
        int warnCount = countOccurrences(missingRes.output, "mvq:");
        check(warnCount == 1, "Expected exactly 1 mvq warning when server missing, got " + warnCount + ":\n" + missingRes.output);
        check(Files.isRegularFile(projDir.resolve("target/classes/demo/Hello.class")), "Hello.class missing");
        System.out.println("  PASS: server missing -> 1 warning, build continues as stock Maven");

        // Start fake server for the remaining scenarios
        String token = "fake-server-token-abc";
        try (FakeServer server = new FakeServer(token)) {
            String addr = "127.0.0.1:" + server.port();

            // 3. pass + nonsense (3.16.0): compile -> pass, testCompile -> nonsense
            deleteTree(projDir.resolve("target"));
            server.resetGoals(
                    Arrays.asList("pass", "fake-pass"),
                    Arrays.asList("bogus-verb", "nonsense"));
            CmdResult passRes = runMaven(projDir, extClasspath, addr, token, null, "3.16.0", "test-compile");
            check(passRes.exitCode == 0, "pass/nonsense Maven run failed:\n" + passRes.output);
            check(server.hellos.size() == 1, "Expected 1 hello, got " + server.hellos.size());
            check("1".equals(server.hellos.get(0).get(2)), "Expected protocol 1 in hello: " + server.hellos.get(0));
            check(!server.hellos.get(0).get(3).isEmpty(), "Expected Maven version in hello: " + server.hellos.get(0));
            check(server.decides.size() == 2, "Expected 2 decides (compile + testCompile), got " + server.decides.size());
            check(server.dones.isEmpty(), "Expected 0 dones on pass/nonsense, got " + server.dones);
            check(countOccurrences(passRes.output, "mvq:") == 1,
                    "Expected 1 warning on nonsense reply:\n" + passRes.output);
            verifyDecidePayload(server.decides.get(0), "compile", "3.16.0");
            verifyDecidePayload(server.decides.get(1), "testCompile", "3.16.0");
            System.out.println("  PASS: pass + nonsense (3.16.0) -> hello & decide verified, 0 dones, 1 warning on nonsense");

            // 4. compile natural (0) on compile + compile force (1) on testCompile (3.16.0, classes already up to date)
            Files.deleteIfExists(shimLog);
            Path probeCmp = extDir.resolve("probe-cmp.properties");
            server.resetGoals(
                    Arrays.asList("compile", "id-nat-316", shimExe.toAbsolutePath().toString(), "0"),
                    Arrays.asList("compile", "id-frc-316", shimExe.toAbsolutePath().toString(), "1"));
            CmdResult cmpRes = runMaven(projDir, extClasspath, addr, token, probeCmp, "3.16.0", "test-compile");
            check(cmpRes.exitCode == 0, "compile natural/force (3.16.0) failed:\n" + cmpRes.output);
            check(Files.isRegularFile(shimLog), "compile force (3.16.0) did not invoke shim!\n" + cmpRes.output);
            List<String> shimLines316 = Files.readAllLines(shimLog, StandardCharsets.UTF_8);
            long atCalls316 = shimLines316.stream().filter(l -> l.contains("@")).count();
            check(atCalls316 == 1, "Expected exactly 1 javac @argfile invocation (natural skipped, force ran), got " + shimLines316);
            check(server.dones.size() == 2 && "ok".equals(server.dones.get(0).get(3)) && "ok".equals(server.dones.get(1).get(3)),
                    "Expected 2 done=ok for compile natural/force (3.16.0), got " + server.dones);
            Properties cmpProps = loadProps(probeCmp);
            check("false".equals(cmpProps.getProperty("compile.fork")), "compile fork not restored: " + cmpProps);
            check("null".equals(cmpProps.getProperty("compile.executable")), "compile executable not restored: " + cmpProps);
            check("false".equals(cmpProps.getProperty("testCompile.fork")), "testCompile fork not restored: " + cmpProps);
            check("null".equals(cmpProps.getProperty("testCompile.executable")), "testCompile executable not restored: " + cmpProps);
            System.out.println("  PASS: compile natural (0) + compile force (1) on 3.16.0 -> natural up-to-date, force ran shim, done ok, fields restored");

            // 5. skip (3.16.0) -> message logged, artifact file set, generated dirs created & registered
            Path genMain = projDir.resolve("target/generated-sources/annotations");
            Path genTest = projDir.resolve("target/generated-test-sources/test-annotations");
            deleteTree(genMain);
            deleteTree(genTest);
            Files.deleteIfExists(shimLog);
            Path probeSkip = extDir.resolve("probe-skip.properties");
            server.resetGoals(
                    Arrays.asList("skip", "MVQ_SKIP_CUSTOM_MESSAGE", "1"),
                    Arrays.asList("skip", "MVQ_SKIP_TEST_MESSAGE", "1"));
            CmdResult skipRes = runMaven(projDir, extClasspath, addr, token, probeSkip, "3.16.0", "test-compile");
            check(skipRes.exitCode == 0, "skip Maven run failed:\n" + skipRes.output);
            check(skipRes.output.contains("MVQ_SKIP_CUSTOM_MESSAGE"), "Skip INFO message missing:\n" + skipRes.output);
            check(skipRes.output.contains("MVQ_SKIP_TEST_MESSAGE"), "Test skip INFO message missing:\n" + skipRes.output);
            check(!Files.exists(shimLog), "Shim must not be invoked on skip");
            check(server.dones.isEmpty(), "Expected 0 dones on skip, got " + server.dones);
            check(Files.isDirectory(genMain), "generated-sources/annotations was not created on skip");
            check(Files.isDirectory(genTest), "generated-test-sources/test-annotations was not created on skip");
            Properties skipProps = loadProps(probeSkip);
            Path expectedOut = projDir.resolve("target/classes").toAbsolutePath().normalize();
            String artFile = skipProps.getProperty("compile.artifactFile", "");
            check(!artFile.isEmpty() && Paths.get(artFile).toAbsolutePath().normalize().equals(expectedOut),
                    "Main artifact file not set to outputDirectory on skip: " + skipProps);
            check(containsPath(skipProps.getProperty("compile.roots", ""), genMain),
                    "generated-sources/annotations not registered in compileSourceRoots: " + skipProps);
            check(containsPath(skipProps.getProperty("testCompile.roots", ""), genTest),
                    "generated-test-sources/test-annotations not registered in testCompileSourceRoots: " + skipProps);
            check("false".equals(skipProps.getProperty("compile.skipMain")), "skipMain not restored: " + skipProps);
            check("false".equals(skipProps.getProperty("testCompile.skip")), "skip not restored: " + skipProps);
            System.out.println("  PASS: skip (3.16.0) -> message logged, artifact file set, generated dirs created & registered");

            // 6. Verify plugin 3.8.1: pass (populate), then compile natural (0) + compile force (1)
            deleteTree(projDir.resolve("target"));
            server.resetGoals(
                    Arrays.asList("pass", "fake-pass-381"),
                    Arrays.asList("pass", "fake-pass-381"));
            CmdResult p381 = runMaven(projDir, extClasspath, addr, token, null, "3.8.1", "test-compile");
            check(p381.exitCode == 0, "3.8.1 pass failed:\n" + p381.output);
            verifyDecidePayload(server.decides.get(0), "compile", "3.8.1");
            verifyDecidePayload(server.decides.get(1), "testCompile", "3.8.1");

            Files.deleteIfExists(shimLog);
            server.resetGoals(
                    Arrays.asList("compile", "id-nat-381", shimExe.toAbsolutePath().toString(), "0"),
                    Arrays.asList("compile", "id-frc-381", shimExe.toAbsolutePath().toString(), "1"));
            CmdResult c381 = runMaven(projDir, extClasspath, addr, token, null, "3.8.1", "test-compile");
            check(c381.exitCode == 0, "3.8.1 compile natural/force failed:\n" + c381.output);
            check(Files.isRegularFile(shimLog), "3.8.1 compile force did not invoke shim!\n" + c381.output);
            List<String> shimLines381 = Files.readAllLines(shimLog, StandardCharsets.UTF_8);
            long atCalls381 = shimLines381.stream().filter(l -> l.contains("@")).count();
            check(atCalls381 == 1, "Expected exactly 1 javac @argfile invocation on 3.8.1 (natural skipped, force ran), got " + shimLines381);
            check(server.dones.size() == 2 && "ok".equals(server.dones.get(0).get(3)) && "ok".equals(server.dones.get(1).get(3)),
                    "Expected 2 done=ok for 3.8.1 natural/force, got " + server.dones);
            System.out.println("  PASS: maven-compiler-plugin 3.8.1 -> decide verified, natural up-to-date, force recompiled via shim");
        }
    }

    private static void verifyDecidePayload(List<String> msg, String expectedGoal, String expectedPluginVer) {
        check("decide".equals(msg.get(1)), "Expected decide verb: " + msg);
        Map<String, List<String>> kv = new LinkedHashMap<>();
        for (int i = 2; i + 1 < msg.size(); i += 2) {
            kv.computeIfAbsent(msg.get(i), k -> new ArrayList<>()).add(msg.get(i + 1));
        }
        check(Collections.singletonList(expectedGoal).equals(kv.get("goal")), "goal mismatch: " + kv.get("goal"));
        check(kv.containsKey("execution") && !kv.get("execution").get(0).isEmpty(), "missing execution");
        check(kv.containsKey("project") && !kv.get("project").get(0).isEmpty(), "missing project");
        check(Collections.singletonList(expectedPluginVer).equals(kv.get("pluginVersion")),
                "pluginVersion mismatch: " + kv.get("pluginVersion"));
        check(kv.containsKey("pluginArtifact") && !kv.get("pluginArtifact").isEmpty(), "missing pluginArtifact");
        check(kv.containsKey("output") && !kv.get("output").get(0).isEmpty(), "missing output");
        check(kv.containsKey("generated") && !kv.get("generated").get(0).isEmpty(), "missing generated");
        check(kv.containsKey("status") && kv.get("status").get(0).contains("maven-status"), "missing status");
        check(kv.containsKey("src") && !kv.get("src").isEmpty(), "missing src");
        Path genNorm = Paths.get(kv.get("generated").get(0)).toAbsolutePath().normalize();
        for (String s : kv.get("src")) {
            check(!Paths.get(s).toAbsolutePath().normalize().equals(genNorm), "src must exclude generated dir: " + s);
        }
        check(kv.containsKey("cp") && !kv.get("cp").isEmpty(), "missing cp");
        List<String> cfgs = kv.get("cfg");
        check(cfgs != null && !cfgs.isEmpty(), "missing cfg");
        check(cfgs.contains("compilerId=javac"), "missing compilerId=javac in cfg");
        check(cfgs.contains("fork=false"), "missing fork=false in cfg");
        for (String c : cfgs) {
            check(!c.contains("<opaque:"), "Unexpected <opaque:...> in " + expectedPluginVer + " " + expectedGoal + ": " + c);
        }
    }

    private Path buildProbeJar(Path buildDir, Path jarPath) throws Exception {
        Path src = buildDir.resolve("src/probe/ProbeListener.java");
        Path cls = buildDir.resolve("cls");
        Path sisu = cls.resolve("META-INF/sisu/javax.inject.Named");
        Files.createDirectories(src.getParent());
        Files.createDirectories(sisu.getParent());
        Files.writeString(src,
                "package probe;\n"
                + "import java.io.*;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.util.*;\n"
                + "import javax.inject.*;\n"
                + "import org.apache.maven.execution.*;\n"
                + "import org.apache.maven.plugin.*;\n"
                + "@Named(\"zzprobe\") @Singleton\n"
                + "public class ProbeListener implements MojoExecutionListener {\n"
                + "  private final Properties props = new Properties();\n"
                + "  private static Object getField(Object o, String n) {\n"
                + "    for (Class<?> c = o.getClass(); c != null; c = c.getSuperclass()) {\n"
                + "      try { Field f = c.getDeclaredField(n); f.setAccessible(true); return f.get(o); } catch (Exception ignored) {}\n"
                + "    }\n"
                + "    return \"MISSING\";\n"
                + "  }\n"
                + "  @Override public void beforeMojoExecution(MojoExecutionEvent e) {}\n"
                + "  @Override public void afterMojoExecutionSuccess(MojoExecutionEvent e) {\n"
                + "    String out = System.getProperty(\"mvq.probe.out\");\n"
                + "    if (out == null || out.isEmpty()) return;\n"
                + "    MojoExecution m = e.getExecution();\n"
                + "    if (!\"maven-compiler-plugin\".equals(m.getArtifactId())) return;\n"
                + "    String g = m.getGoal();\n"
                + "    Object mojo = e.getMojo();\n"
                + "    props.setProperty(g + \".fork\", String.valueOf(getField(mojo, \"fork\")));\n"
                + "    props.setProperty(g + \".executable\", String.valueOf(getField(mojo, \"executable\")));\n"
                + "    if (\"compile\".equals(g)) {\n"
                + "      props.setProperty(\"compile.skipMain\", String.valueOf(getField(mojo, \"skipMain\")));\n"
                + "      File af = e.getProject().getArtifact().getFile();\n"
                + "      props.setProperty(\"compile.artifactFile\", af == null ? \"\" : af.getAbsolutePath());\n"
                + "      props.setProperty(\"compile.roots\", String.join(\"|\", e.getProject().getCompileSourceRoots()));\n"
                + "    } else if (\"testCompile\".equals(g)) {\n"
                + "      props.setProperty(\"testCompile.skip\", String.valueOf(getField(mojo, \"skip\")));\n"
                + "      props.setProperty(\"testCompile.roots\", String.join(\"|\", e.getProject().getTestCompileSourceRoots()));\n"
                + "    }\n"
                + "    try (FileOutputStream fos = new FileOutputStream(out)) { props.store(fos, null); } catch (IOException ignored) {}\n"
                + "  }\n"
                + "  @Override public void afterExecutionFailure(MojoExecutionEvent e) {}\n"
                + "}\n",
                StandardCharsets.UTF_8);

        List<String> cp = new ArrayList<>();
        try (var s = Files.list(mvnHome.resolve("lib"))) {
            for (Path p : s.toList()) {
                if (p.toString().endsWith(".jar")) {
                    cp.add(p.toString());
                }
            }
        }
        CmdResult r = runJavac(Arrays.asList(
                "--release", "8",
                "-cp", String.join(File.pathSeparator, cp),
                "-d", cls.toString(),
                src.toString()));
        check(r.exitCode == 0, "Probe compile failed: " + r.output);
        Files.writeString(sisu, "probe.ProbeListener\n", StandardCharsets.UTF_8);
        jarDir(cls, jarPath);
        return jarPath;
    }

    private Path createFakeJavacShim(Path dir, Path logFile) throws IOException {
        Path realJavac = jdkExe("javac").toAbsolutePath();
        if (WINDOWS) {
            Path bat = dir.resolve("fake-javac.cmd");
            Files.writeString(bat,
                    "@echo off\r\n"
                    + "echo %*>> \"" + logFile.toAbsolutePath() + "\"\r\n"
                    + "\"" + realJavac + "\" %*\r\n",
                    StandardCharsets.UTF_8);
            return bat;
        } else {
            Path sh = dir.resolve("fake-javac.sh");
            Files.writeString(sh,
                    "#!/usr/bin/env sh\n"
                    + "printf '%s\\n' \"$*\" >> \"" + logFile.toAbsolutePath() + "\"\n"
                    + "exec \"" + realJavac + "\" \"$@\"\n",
                    StandardCharsets.UTF_8);
            sh.toFile().setExecutable(true);
            return sh;
        }
    }

    private CmdResult runMaven(
            Path projDir,
            String extClasspath,
            String mvqAddr,
            String mvqToken,
            Path probeOut,
            String compilerVersion,
            String... goals) throws Exception {
        List<String> cmd = new ArrayList<>();
        Path mvnExe = mvnHome.resolve("bin").resolve(WINDOWS ? "mvn.cmd" : "mvn");
        if (WINDOWS) {
            cmd.add("cmd.exe");
            cmd.add("/c");
            cmd.add(mvnExe.toAbsolutePath().toString());
        } else {
            cmd.add(mvnExe.toAbsolutePath().toString());
        }
        cmd.add("-B");
        cmd.add("-o");
        cmd.add("-Dmaven.repo.local=" + m2Repo.toAbsolutePath());
        cmd.add("-Dmaven.ext.class.path=" + extClasspath);
        cmd.add("-Dcompiler.version=" + compilerVersion);
        if (probeOut != null) {
            cmd.add("-Dmvq.probe.out=" + probeOut.toAbsolutePath());
        }
        cmd.addAll(Arrays.asList(goals));

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.directory(projDir.toFile());
        pb.environment().put("JAVA_HOME", jdkBin.getParent().toAbsolutePath().toString());
        pb.environment().put("MAVEN_OPTS", "-XX:TieredStopAtLevel=1 -Xmx256m");
        pb.environment().remove("MVQ_ADDR");
        pb.environment().remove("MVQ_TOKEN");
        if (mvqAddr != null) {
            pb.environment().put("MVQ_ADDR", mvqAddr);
        }
        if (mvqToken != null) {
            pb.environment().put("MVQ_TOKEN", mvqToken);
        }
        pb.redirectErrorStream(true);
        Process p = pb.start();
        String output;
        try (InputStream is = p.getInputStream()) {
            output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
        check(p.waitFor(60, TimeUnit.SECONDS), "Maven timed out:\n" + output);
        return new CmdResult(p.exitValue(), output);
    }

    // -------------------------------------------------------------------------
    // Fake TCP Server (implements SPEC.md extension protocol)
    // -------------------------------------------------------------------------

    static final class FakeServer implements AutoCloseable {
        private final String token;
        private final ServerSocket ss;
        private final ExecutorService exec = Executors.newCachedThreadPool();
        final List<List<String>> hellos = new CopyOnWriteArrayList<>();
        final List<List<String>> decides = new CopyOnWriteArrayList<>();
        final List<List<String>> dones = new CopyOnWriteArrayList<>();

        private volatile List<String> compileReply = Arrays.asList("pass", "default");
        private volatile List<String> testCompileReply = Arrays.asList("pass", "default");

        FakeServer(String token) throws IOException {
            this.token = token;
            this.ss = new ServerSocket(0, 32, InetAddress.getLoopbackAddress());
            exec.execute(() -> {
                while (!ss.isClosed()) {
                    try {
                        Socket c = ss.accept();
                        exec.execute(() -> serve(c));
                    } catch (IOException e) {
                        if (ss.isClosed()) break;
                    }
                }
            });
        }

        int port() {
            return ss.getLocalPort();
        }

        void resetGoals(List<String> compileReply, List<String> testCompileReply) {
            this.compileReply = compileReply;
            this.testCompileReply = testCompileReply;
            hellos.clear();
            decides.clear();
            dones.clear();
        }

        private void serve(Socket sock) {
            try (Socket s = sock) {
                s.setTcpNoDelay(true);
                BufferedInputStream in = new BufferedInputStream(s.getInputStream());
                BufferedOutputStream out = new BufferedOutputStream(s.getOutputStream());
                while (true) {
                    List<String> req = wireRecv(in);
                    if (req == null || req.size() < 2 || !token.equals(req.get(0))) {
                        return;
                    }
                    String verb = req.get(1);
                    if ("hello".equals(verb)) {
                        hellos.add(req);
                        wireSend(out, Collections.singletonList("ok"));
                    } else if ("decide".equals(verb)) {
                        decides.add(req);
                        String goal = findKv(req, "goal");
                        wireSend(out, "testCompile".equals(goal) ? testCompileReply : compileReply);
                    } else if ("done".equals(verb)) {
                        dones.add(req);
                        wireSend(out, Collections.singletonList("ok"));
                    } else {
                        return;
                    }
                }
            } catch (IOException ignored) {
                // client closed
            }
        }

        private static String findKv(List<String> req, String key) {
            for (int i = 2; i + 1 < req.size(); i += 2) {
                if (key.equals(req.get(i))) {
                    return req.get(i + 1);
                }
            }
            return "";
        }

        @Override
        public void close() throws IOException {
            ss.close();
            exec.shutdownNow();
        }
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private Path jdkExe(String name) {
        return jdkBin.resolve(WINDOWS ? name + ".exe" : name);
    }

    private CmdResult runJavac(List<String> args) throws Exception {
        List<String> cmd = new ArrayList<>();
        cmd.add(jdkExe("javac").toAbsolutePath().toString());
        cmd.add("-J-XX:TieredStopAtLevel=1");
        cmd.addAll(args);
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        Process p = pb.start();
        String output;
        try (InputStream is = p.getInputStream()) {
            output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
        check(p.waitFor(30, TimeUnit.SECONDS), "javac timed out");
        return new CmdResult(p.exitValue(), output);
    }

    private static List<String> askOnce(int port, List<String> msg) throws IOException {
        try (Socket s = new Socket("127.0.0.1", port)) {
            s.setTcpNoDelay(true);
            BufferedInputStream in = new BufferedInputStream(s.getInputStream());
            BufferedOutputStream out = new BufferedOutputStream(s.getOutputStream());
            wireSend(out, msg);
            return wireRecv(in);
        }
    }

    private static void wireSend(OutputStream out, List<String> items) throws IOException {
        ByteArrayOutputStream buf = new ByteArrayOutputStream(256);
        DataOutputStream dos = new DataOutputStream(buf);
        dos.writeInt(items.size());
        for (String item : items) {
            byte[] b = item.getBytes(StandardCharsets.UTF_8);
            dos.writeInt(b.length);
            dos.write(b);
        }
        dos.flush();
        buf.writeTo(out);
        out.flush();
    }

    private static List<String> wireRecv(InputStream in) throws IOException {
        int b0 = in.read();
        if (b0 == -1) return null;
        int b1 = in.read(), b2 = in.read(), b3 = in.read();
        if (b1 == -1 || b2 == -1 || b3 == -1) throw new EOFException();
        int count = (b0 << 24) | (b1 << 16) | (b2 << 8) | b3;
        DataInputStream dis = new DataInputStream(in);
        List<String> out = new ArrayList<>(count);
        for (int i = 0; i < count; i++) {
            int len = dis.readInt();
            byte[] b = new byte[len];
            dis.readFully(b);
            out.add(new String(b, StandardCharsets.UTF_8));
        }
        return out;
    }

    private static void jarDir(Path root, Path jarPath) throws IOException {
        Files.createDirectories(jarPath.getParent());
        List<Path> files;
        try (var s = Files.walk(root)) {
            files = s.filter(Files::isRegularFile).sorted().toList();
        }
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath))) {
            for (Path f : files) {
                String rel = root.relativize(f).toString().replace('\\', '/');
                jos.putNextEntry(new JarEntry(rel));
                jos.write(Files.readAllBytes(f));
                jos.closeEntry();
            }
        }
    }

    private static void deleteTree(Path dir) throws IOException {
        if (!Files.exists(dir)) return;
        try (var s = Files.walk(dir)) {
            for (Path p : s.sorted(Comparator.reverseOrder()).toList()) {
                Files.deleteIfExists(p);
            }
        }
    }

    private static Properties loadProps(Path p) throws IOException {
        Properties props = new Properties();
        try (InputStream is = Files.newInputStream(p)) {
            props.load(is);
        }
        return props;
    }

    private static boolean containsPath(String pipeJoined, Path target) {
        Path normTarget = target.toAbsolutePath().normalize();
        for (String part : pipeJoined.split("\\|")) {
            if (!part.isEmpty() && Paths.get(part).toAbsolutePath().normalize().equals(normTarget)) {
                return true;
            }
        }
        return false;
    }

    private static int countOccurrences(String text, String sub) {
        int count = 0;
        int idx = 0;
        while ((idx = text.indexOf(sub, idx)) != -1) {
            count++;
            idx += sub.length();
        }
        return count;
    }

    private static List<String> prepend(List<String> head, List<String> tail) {
        List<String> res = new ArrayList<>(head.size() + tail.size());
        res.addAll(head);
        res.addAll(tail);
        return res;
    }

    private static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError(msg);
        }
    }

    private static final class CmdResult {
        final int exitCode;
        final String output;

        CmdResult(int exitCode, String output) {
            this.exitCode = exitCode;
            this.output = output;
        }
    }
}
