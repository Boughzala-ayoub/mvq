package mvq.worker;

import java.util.ArrayList;
import java.util.concurrent.ConcurrentHashMap;
import com.sun.tools.javac.main.Main;
import com.sun.tools.javac.util.Context;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.IOException;
import java.io.PrintWriter;
import java.io.StringWriter;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import javax.tools.JavaFileManager;

/**
 * Long-lived javac compile worker for mvq.
 *
 * Startup configuration:
 * - Env {@code MVQ_WORKER_TOKEN}: required shared secret checked on every message.
 * - System property {@code mvq.addrfile}: required path where {@code <port>\n} is written atomically.
 * - System property {@code mvq.idleMinutes}: optional idle timeout in minutes (default 20).
 */
public final class MvqWorker {

    private static final String VERB_COMPILE = "compile";
    private static final String VERB_PING = "ping";
    private static final String VERB_STOP = "stop";
    private static final String RESP_EXIT = "exit";
    private static final String RESP_OK = "ok";
    private static final int WORKER_FAILED_EXIT_CODE = 99;
    private static final String WORKER_FAILED_CODE_STR = Integer.toString(WORKER_FAILED_EXIT_CODE);
    private static final String FALLBACK_CRASH_MSG = "mvq worker failed: internal error\n";
    private static final double DEFAULT_IDLE_MINUTES = 20.0;
    private static final int LISTEN_BACKLOG = 128;

    private final byte[] expectedTokenBytes;
    private final Path addrFile;
    private final long idleNanos;
    private final ServerSocket serverSocket;
    private final String portContent;
    private final ExecutorService pool;

    private final Object stateLock = new Object();
    private int activeCompiles;
    private long lastActivityNanos;
    private boolean stopping;

    private MvqWorker(byte[] expectedTokenBytes, Path addrFile, long idleNanos, ServerSocket serverSocket) {
        this.expectedTokenBytes = expectedTokenBytes;
        this.addrFile = addrFile;
        this.idleNanos = idleNanos;
        this.serverSocket = serverSocket;
        this.portContent = serverSocket.getLocalPort() + "\n";
        this.lastActivityNanos = System.nanoTime();
        this.pool = Executors.newCachedThreadPool(r -> {
            Thread t = new Thread(r, "mvq-worker-conn");
            t.setDaemon(true);
            return t;
        });
    }

    public static void main(String[] args) {
        String token = System.getenv("MVQ_WORKER_TOKEN");
        String addrFileProp = System.getProperty("mvq.addrfile");
        if (token == null || token.isEmpty() || addrFileProp == null || addrFileProp.isEmpty()) {
            System.err.println("mvq-worker: MVQ_WORKER_TOKEN and -Dmvq.addrfile are required");
            System.exit(2);
            return;
        }

        double idleMinutes = DEFAULT_IDLE_MINUTES;
        String idleProp = System.getProperty("mvq.idleMinutes");
        if (idleProp != null && !idleProp.isEmpty()) {
            try {
                double parsed = Double.parseDouble(idleProp.trim());
                if (parsed > 0.0 && Double.isFinite(parsed)) {
                    idleMinutes = parsed;
                }
            } catch (NumberFormatException ignored) {
                // Keep default
            }
        }
        long idleNanos = Math.max(TimeUnit.MILLISECONDS.toNanos(100), (long) (idleMinutes * 60_000_000_000.0));

        try {
            ServerSocket server = new ServerSocket(0, LISTEN_BACKLOG, InetAddress.getLoopbackAddress());
            Path addrPath = Paths.get(addrFileProp).toAbsolutePath();
            MvqWorker worker = new MvqWorker(
                    token.getBytes(StandardCharsets.UTF_8),
                    addrPath,
                    idleNanos,
                    server);
            worker.writeAddrFileAtomically();
            worker.run();
        } catch (Throwable t) {
            System.err.println("mvq-worker: startup failed: " + t);
            t.printStackTrace(System.err);
            System.exit(1);
        }
    }

    private void writeAddrFileAtomically() throws IOException {
        Path parent = addrFile.getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        Path tmp = Files.createTempFile(parent != null ? parent : Paths.get("."), ".mvq-addr-", ".tmp");
        try {
            Files.write(tmp, portContent.getBytes(StandardCharsets.UTF_8));
            try {
                Files.move(tmp, addrFile, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException e) {
                Files.move(tmp, addrFile, StandardCopyOption.REPLACE_EXISTING);
            }
        } catch (IOException e) {
            try {
                Files.deleteIfExists(tmp);
            } catch (IOException ignored) {
                // ignore
            }
            throw e;
        }
    }

    private void run() {
        Thread idleWatcher = new Thread(this::watchIdle, "mvq-worker-idle");
        idleWatcher.setDaemon(true);
        idleWatcher.start();

        while (true) {
            try {
                Socket client = serverSocket.accept();
                touchActivity();
                pool.execute(() -> handleClient(client));
            } catch (IOException e) {
                synchronized (stateLock) {
                    if (stopping) {
                        break;
                    }
                }
                if (serverSocket.isClosed()) {
                    break;
                }
            }
        }
    }

    private void watchIdle() {
        long idleMillis = TimeUnit.NANOSECONDS.toMillis(idleNanos);
        long sleepMs = Math.max(50L, Math.min(5000L, idleMillis / 4));
        while (true) {
            try {
                Thread.sleep(sleepMs);
            } catch (InterruptedException e) {
                return;
            }
            boolean shouldExit = false;
            synchronized (stateLock) {
                if (stopping) {
                    return;
                }
                if (activeCompiles == 0 && (System.nanoTime() - lastActivityNanos) >= idleNanos) {
                    stopping = true;
                    shouldExit = true;
                }
            }
            if (shouldExit) {
                shutdownAndExit(false);
                return;
            }
        }
    }

    private void handleClient(Socket socket) {
        try (Socket s = socket) {
            s.setTcpNoDelay(true);
            BufferedInputStream in = new BufferedInputStream(s.getInputStream());
            BufferedOutputStream out = new BufferedOutputStream(s.getOutputStream());

            while (true) {
                List<String> req = Wire.recv(in);
                if (req == null) {
                    return;
                }
                if (req.size() < 2) {
                    return;
                }
                byte[] providedToken = req.get(0).getBytes(StandardCharsets.UTF_8);
                if (!MessageDigest.isEqual(expectedTokenBytes, providedToken)) {
                    return;
                }

                String verb = req.get(1);
                if (VERB_PING.equals(verb)) {
                    if (req.size() != 2) {
                        return;
                    }
                    touchActivity();
                    Wire.send(out, Arrays.asList(RESP_OK, Long.toString(ProcessHandle.current().pid())));
                } else if (VERB_STOP.equals(verb)) {
                    if (req.size() != 2) {
                        return;
                    }
                    synchronized (stateLock) {
                        stopping = true;
                    }
                    Wire.send(out, Collections.singletonList(RESP_OK));
                    Thread stopper = new Thread(() -> shutdownAndExit(true), "mvq-worker-stop");
                    stopper.setDaemon(false);
                    stopper.start();
                    return;
                } else if (VERB_COMPILE.equals(verb)) {
                    if (req.size() < 3) {
                        return;
                    }
                    String cacheFlag = req.get(2);
                    if (!"0".equals(cacheFlag) && !"1".equals(cacheFlag)) {
                        return;
                    }
                    boolean cacheProc = "1".equals(cacheFlag);
                    String[] javacArgs = req.subList(3, req.size()).toArray(new String[0]);

                    synchronized (stateLock) {
                        if (stopping) {
                            return;
                        }
                        activeCompiles++;
                        lastActivityNanos = System.nanoTime();
                    }

                    CompileResult result;
                    try {
                        result = runCompile(cacheProc, javacArgs);
                    } finally {
                        synchronized (stateLock) {
                            activeCompiles--;
                            lastActivityNanos = System.nanoTime();
                            stateLock.notifyAll();
                        }
                    }

                    List<String> answer = new ArrayList<>(Arrays.asList(RESP_EXIT, result.exitCode, result.output));
                    result.wrote.forEach((file, hash) -> answer.addAll(Arrays.asList(file, hash)));
                    Wire.send(out, answer);
                } else {
                    return;
                }
            }
        } catch (IOException ignored) {
            // Client disconnected or network error
        } catch (Throwable t) {
            // Guard against unexpected Error/OOM escaping wire handling
            System.err.println("mvq-worker: client handler error: " + t);
        }
    }

    private void touchActivity() {
        synchronized (stateLock) {
            lastActivityNanos = System.nanoTime();
        }
    }

    private CompileResult runCompile(boolean cacheProcessorClassLoader, String[] javacArgs) {
        StringWriter sw = new StringWriter();
        Map<String, String> wrote = new ConcurrentHashMap<>();
        PrintWriter pw = new PrintWriter(sw);
        Context context = new Context();
        AtomicReference<WorkerFileManager> fmRef = new AtomicReference<>();
        // Register lazily (like JavacFileManager.preRegister) so Main.compile installs our
        // PrintWriter into Log before WorkerFileManager binds to Log.instance(context).
        context.put(JavaFileManager.class, (Context.Factory<JavaFileManager>) c -> {
            WorkerFileManager fm = new WorkerFileManager(c, true, null, cacheProcessorClassLoader, wrote);
            fmRef.set(fm);
            return fm;
        });

        try {
            Main main = new Main("javac", pw, pw);
            Main.Result result = main.compile(javacArgs, context);
            WorkerFileManager fm = fmRef.getAndSet(null);
            if (fm != null) {
                fm.flush();
                fm.close();
                fm.noteSources();
            }
            pw.flush();
            String output = sw.toString();
            if (result == null || result == Main.Result.ABNORMAL) {
                return new CompileResult(WORKER_FAILED_CODE_STR, output);
            }
            if (result == Main.Result.SYSERR && isWorkerResourceError(output)) {
                return new CompileResult(WORKER_FAILED_CODE_STR, output);
            }
            return new CompileResult(Integer.toString(result.exitCode), output, wrote);
        } catch (Throwable t) {
            WorkerFileManager fm = fmRef.getAndSet(null);
            if (fm != null) {
                try {
                    fm.close();
                } catch (Throwable ignored) {
                    // Best effort cleanup
                }
            }
            String msg = FALLBACK_CRASH_MSG;
            try {
                pw.println("mvq worker failed: " + t);
                t.printStackTrace(pw);
                pw.flush();
                msg = sw.toString();
            } catch (Throwable ignored) {
                // Keep pre-allocated fallback message under severe OOM
            }
            return new CompileResult(WORKER_FAILED_CODE_STR, msg);
        }
    }

    private static boolean isWorkerResourceError(String output) {
        return output.contains("java.lang.OutOfMemoryError")
                || output.contains("java.lang.StackOverflowError");
    }

    private void shutdownAndExit(boolean waitForActiveCompiles) {
        try {
            serverSocket.close();
        } catch (IOException ignored) {
            // ignore
        }

        if (waitForActiveCompiles) {
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30);
            synchronized (stateLock) {
                while (activeCompiles > 0) {
                    long remainingMs = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime());
                    if (remainingMs <= 0) {
                        break;
                    }
                    try {
                        stateLock.wait(remainingMs);
                    } catch (InterruptedException e) {
                        break;
                    }
                }
            }
        }

        // Only remove addrFile if it still points to this worker's port.
        try {
            if (Files.isRegularFile(addrFile)) {
                String current = Files.readString(addrFile, StandardCharsets.UTF_8);
                if (portContent.equals(current)) {
                    Files.deleteIfExists(addrFile);
                }
            }
        } catch (IOException ignored) {
            // Best effort
        }

        WorkerFileManager.closeCachedLoaders();
        pool.shutdownNow();
        System.exit(0);
    }

    private static final class CompileResult {
        final String exitCode;
        final String output;
        /** Every file javac or a processor wrote, with a hash of what it wrote. */
        final Map<String, String> wrote;

        CompileResult(String exitCode, String output) {
            this(exitCode, output, Collections.emptyMap());
        }

        CompileResult(String exitCode, String output, Map<String, String> wrote) {
            this.exitCode = exitCode;
            this.output = output;
            this.wrote = wrote;
        }
    }
}
