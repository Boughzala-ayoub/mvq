//! The long-lived JVM that runs javac, and the plain javac used when it is unavailable.
use crate::server::Jvm;
use crate::store::{hex, norm, write_atomic, Hash, Memo};
use crate::wire;
use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FAILED: &str = "99";
static START: Mutex<()> = Mutex::new(());

fn exe(home: &Path, name: &str) -> PathBuf {
    home.join("bin").join(if cfg!(windows) { format!("{name}.exe") } else { name.into() })
}

pub fn random_hex() -> io::Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(hex(&b))
}

fn ask(port: &Path, msg: &[String]) -> io::Result<Vec<String>> {
    let port: u16 = fs::read_to_string(port)?.trim().parse().map_err(io::Error::other)?;
    let c = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2))?;
    c.set_nodelay(true)?;
    wire::send(&mut BufWriter::new(&c), msg)?;
    wire::recv(&mut BufReader::new(&c))?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

/// Address file and token of a worker that answers, starting one if needed.
fn ready(home: &Path, jar: &Path, jvm: &Jvm) -> io::Result<(PathBuf, String)> {
    // One worker per project and JVM setup: compiler plugins may look at the working directory and system properties.
    let mut h = Hash::new("worker1");
    h.add(norm(jar));
    h.add(norm(&jvm.cwd));
    jvm.identity().iter().for_each(|a| h.add(a));
    let id = &hex(&h.end())[..32];
    let (addr, secret) = (home.join("workers").join(format!("{id}.addr")), home.join("workers").join(format!("{id}.token")));
    let _one = START.lock().unwrap_or_else(|e| e.into_inner());
    // The same for other mvq processes. Released when the file closes.
    fs::create_dir_all(home.join("workers"))?;
    let lock = fs::File::create(home.join("workers").join(format!("{id}.lock")))?;
    lock.lock()?;
    let alive = |t: &str| ask(&addr, &[t.into(), "ping".into()]).is_ok_and(|r| r.first().is_some_and(|x| x == "ok"));
    if let Ok(t) = fs::read_to_string(&secret) {
        if alive(&t) {
            return Ok((addr, t));
        }
    }
    let token = random_hex()?;
    let _ = fs::remove_file(&addr);
    write_atomic(&secret, token.as_bytes())?;
    let mut c = Command::new(exe(&jvm.java_home, "java"));
    c.args(jvm.visible_args());
    for p in ["api", "file", "main", "util"] {
        c.arg(format!("--add-exports=jdk.compiler/com.sun.tools.javac.{p}=ALL-UNNAMED"));
    }
    // Give memory back while idle: this process outlives the build.
    c.args(["-XX:+UseG1GC", "-XX:G1PeriodicGCInterval=15000", "-XX:MinHeapFreeRatio=10", "-XX:MaxHeapFreeRatio=30"]);
    c.arg(format!("-Dmvq.addrfile={}", addr.display())).arg("-jar").arg(jar);
    // javac inside Maven's JVM never sees JDK_JAVAC_OPTIONS.
    c.env("MVQ_WORKER_TOKEN", &token).env_remove("JDK_JAVAC_OPTIONS").current_dir(&jvm.cwd);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0000_0008 | 0x0000_0200); // detached, own group
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    let mut child = c.spawn()?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if addr.exists() && alive(&token) {
            return Ok((addr, token));
        }
        if child.try_wait()?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    Err(io::Error::other("worker did not start"))
}

/// javac's answer, and the files it wrote, each followed by its `store::fnv`.
pub fn compile(home: &Path, jar: &Path, jvm: &Jvm, cache: bool, args: &[String]) -> io::Result<([String; 4], Vec<String>)> {
    let (addr, token) = ready(home, jar, jvm)?;
    let mut m = vec![token, "compile".into(), if cache { "1" } else { "0" }.to_string()];
    m.extend(args.iter().cloned());
    let mut r = ask(&addr, &m)?;
    if r.len() < 3 || r[0] != "exit" || r[1] == FAILED || r[1].parse::<i32>().is_err() {
        return Err(io::Error::other("worker failed"));
    }
    let wrote = r.split_off(3);
    Ok((["exit".into(), r[1].clone(), String::new(), r[2].clone()], wrote))
}

/// The JDK's own javac, with the module access Maven's JVM had.
pub fn real_javac(jvm: &Jvm, cwd: &Path, args: &[String]) -> [String; 4] {
    let run = || -> io::Result<[String; 4]> {
        let file = std::env::temp_dir().join(format!("mvq-{}.args", random_hex()?));
        let quoted: Vec<String> = args.iter().map(|a| format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))).collect();
        let direct = args.iter().any(|a| a.starts_with('@'));
        let mut c = Command::new(exe(&jvm.java_home, "javac"));
        c.env_remove("JDK_JAVAC_OPTIONS").current_dir(cwd).args(jvm.visible_args().iter().filter(|a| !a.starts_with("-ea") && !a.starts_with("-da")).map(|a| format!("-J{a}")));
        if direct {
            c.args(args);
        } else {
            fs::write(&file, quoted.join("\n"))?;
            c.arg(format!("@{}", file.display()));
        }
        let o = c.stdin(Stdio::null()).output();
        let _ = fs::remove_file(&file);
        let o = o?;
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        Ok(["exit".into(), o.status.code().unwrap_or(1).to_string(), text(&o.stdout), text(&o.stderr)])
    };
    run().unwrap_or_else(|e| ["exit".into(), "1".into(), String::new(), format!("error: mvq could not run javac: {e}\n")])
}

impl Memo {
    /// Output of `javac -version`, which the compiler plugin asks for in every build.
    pub fn version(&self, jvm: &Jvm) -> String {
        let release = jvm.java_home.join("release");
        let ask = || Ok(real_javac(jvm, &jvm.cwd, &["-version".into()])).map(|r| format!("{}{}", r[2], r[3]).into_bytes());
        let v = self.file_digest("javac-version", &release, ask).unwrap_or_default();
        String::from_utf8_lossy(&v).into_owned()
    }
}

/// Stop every worker this user has running.
pub fn stop_all(home: &Path) -> usize {
    let mut n = 0;
    for e in fs::read_dir(home.join("workers")).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "addr") {
            if let Ok(t) = fs::read_to_string(p.with_extension("token")) {
                n += ask(&p, &[t, "stop".into()]).is_ok() as usize;
            }
            let _ = fs::remove_file(&p);
        }
    }
    n
}
