//! mvq: run any existing Maven build, skip the compiles that cannot change anything. See ../SPEC.md.
mod server;
mod store;
mod verify;
mod wire;
mod worker;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Instant;
use store::{hex, norm, write_atomic, Hash};

const EXT: &[u8] = include_bytes!("../../java/dist/mvq-ext.jar");
const WORKER: &[u8] = include_bytes!("../../java/dist/mvq-worker.jar");

fn main() -> ExitCode {
    let me = env::current_exe().unwrap_or_default();
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if me.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("javac")) {
        return shim(args);
    }
    keep_handles_private();
    let r = match args.first().and_then(|a| a.to_str()) {
        Some(":stop") => {
            println!("[mvq] stopped {} worker(s)", worker::stop_all(&store::home()));
            Ok(0)
        }
        Some(":verify") => verify::run(&args[1..]),
        Some(":help") | None => {
            println!("mvq {}\n\nmvq <maven arguments>          run this project's own Maven, skipping needless compiles\nmvq :verify [maven arguments]  compare all class files with a clean stock Maven build of a copy\nmvq :stop                      stop background compile workers\n\nCache: {}\nMVQ=off runs stock Maven.", env!("CARGO_PKG_VERSION"), store::home().display());
            Ok(0)
        }
        _ => run(&me, &args),
    };
    match r {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("[mvq] {e}");
            ExitCode::from(1)
        }
    }
}

/// We are running as `javac`, started by Maven's compiler plugin.
fn shim(args: Vec<OsString>) -> ExitCode {
    let go = || -> io::Result<u8> {
        let var = |k: &str| env::var(k).map_err(|_| io::Error::other("this javac only works inside mvq"));
        let raw: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        // If the argument file cannot be understood exactly, the JDK's javac gets the original arguments.
        let (verb, args) = match expand(&raw) {
            Some(v) => ("javac", v),
            None => ("real", raw),
        };
        let mut m = vec![var("MVQ_TOKEN")?, verb.into(), env::current_dir()?.to_string_lossy().into_owned()];
        m.extend(args);
        let c = TcpStream::connect(var("MVQ_ADDR")?)?;
        wire::send(&mut BufWriter::new(&c), &m)?;
        let r = wire::recv(&mut BufReader::new(&c))?.filter(|r| r.len() == 4).ok_or_else(|| io::Error::other("lost connection to mvq"))?;
        print!("{}", r[2]);
        eprint!("{}", r[3]);
        Ok(r[1].parse::<i32>().map_or(1, |c| if c == 0 { 0 } else { c.clamp(1, 255) as u8 }))
    };
    match go() {
        Ok(c) => ExitCode::from(c),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
    }
}

fn expand(args: &[String]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for a in args {
        match a.strip_prefix('@') {
            Some(f) => out.extend(argfile(&fs::read_to_string(f).ok()?)?),
            None => out.push(a.clone()),
        }
    }
    Some(out)
}

/// The JDK's argument file syntax: blanks separate, quotes group, backslash escapes inside quotes, # starts a comment.
fn argfile(text: &str) -> Option<Vec<String>> {
    let (mut out, mut cur, mut quote) = (Vec::new(), None::<String>, None::<char>);
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), '\\') => {
                let e = it.next()?;
                match e {
                    '\r' | '\n' => while it.next_if(|c| c.is_whitespace()).is_some() {},
                    _ => cur.get_or_insert_default().push(match e { 'n' => '\n', 't' => '\t', 'r' => '\r', 'f' => '\u{c}', e => e }),
                }
            }
            (Some(_), '\r' | '\n') => return None,
            (Some(_), _) => cur.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                cur.get_or_insert_default();
            }
            (None, '#') if cur.is_none() => while it.next_if(|c| *c != '\n' && *c != '\r').is_some() {},
            (None, c) if c.is_whitespace() => out.extend(cur.take()),
            (None, c) => cur.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    out.extend(cur);
    Some(out)
}

/// `MVQ_MAVEN` if set, else the project's Maven wrapper if there is one, else `mvn` from PATH.
pub fn find_maven(cwd: &Path) -> io::Result<PathBuf> {
    if let Some(m) = env::var_os("MVQ_MAVEN").filter(|m| !m.is_empty()) {
        return Ok(m.into());
    }
    let (wrapper, names): (&str, &[&str]) = if cfg!(windows) { ("mvnw.cmd", &["mvn.cmd", "mvn.bat", "mvn.exe"]) } else { ("mvnw", &["mvn"]) };
    for d in cwd.ancestors().take_while(|d| d.join("pom.xml").exists() || d.join(".mvn").exists()) {
        if d.join(wrapper).is_file() {
            return Ok(d.join(wrapper));
        }
    }
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path).flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file()).ok_or_else(|| io::Error::other("no mvnw in this project and no mvn on PATH"))
}

/// A file in the project's `.mvn` directory, which Maven looks for in the parents too.
fn mvn_file(cwd: &Path, name: &str) -> String {
    cwd.ancestors().map(|d| d.join(".mvn")).find(|d| d.is_dir()).and_then(|d| fs::read_to_string(d.join(name)).ok()).unwrap_or_default()
}

/// Files Maven and the workers load, unpacked once per mvq version.
fn install(home: &Path, me: &Path) -> io::Result<PathBuf> {
    let exe = fs::read(me)?;
    let dir = home.join("bin").join(&blake3::hash(&exe).to_hex()[..16]);
    let shim = dir.join(if cfg!(windows) { "javac.exe" } else { "javac" });
    if !shim.exists() {
        write_atomic(&dir.join("mvq-ext.jar"), EXT)?;
        write_atomic(&dir.join("mvq-worker.jar"), WORKER)?;
        // Written last: its presence means the directory is complete.
        let tmp = dir.join(format!("new-{}", std::process::id()));
        fs::copy(me, &tmp)?;
        fs::rename(&tmp, &shim).or_else(|e| if shim.exists() { fs::remove_file(&tmp) } else { Err(e) })?;
    }
    Ok(dir)
}

fn run(me: &Path, args: &[OsString]) -> io::Result<i32> {
    let cwd = env::current_dir()?;
    let mvn = find_maven(&cwd)?;
    let mut cmd = Command::new(&mvn);
    if env::var("MVQ").is_ok_and(|v| v == "off") {
        return Ok(cmd.args(args).status()?.code().unwrap_or(1));
    }
    let start = Instant::now();
    let home = store::home();
    fs::create_dir_all(&home)?;
    #[cfg(unix)]
    fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let bin = install(&home, me)?;
    let shim = bin.join(if cfg!(windows) { "javac.exe" } else { "javac" });

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let token = worker::random_hex()?;
    cmd.env("MVQ_ADDR", listener.local_addr()?.to_string()).env("MVQ_TOKEN", &token);
    let server = Arc::new(server::Server::new(home.clone(), token, shim, bin.join("mvq-worker.jar"), &cwd));
    std::thread::spawn({ let s = server.clone(); move || s.serve(listener) });

    // Our extension joins any the user already loads this way.
    let key = "-Dmaven.ext.class.path=";
    let mut ext = OsString::from(key);
    ext.push(bin.join("mvq-ext.jar"));
    let configured = mvn_file(&cwd, "maven.config");
    let theirs = args.iter().filter_map(|a| a.to_str()).chain(configured.split_whitespace()).find_map(|a| a.strip_prefix(key));
    if let Some(t) = theirs {
        ext.push(if cfg!(windows) { ";" } else { ":" });
        ext.push(t);
    }
    cmd.args(args.iter().filter(|a| !a.to_str().is_some_and(|a| a.starts_with(key)))).arg(ext);

    // The Maven daemon is a JVM that is already running.
    let daemon = mvn.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("mvnd"));
    let mut boost = Boost::plan(&home, &cwd, &mvn, args);
    if daemon {
        boost.flags.clear();
        boost.archive = None;
    }
    if !boost.flags.is_empty() {
        let mine = env::var("MAVEN_OPTS").unwrap_or_default();
        cmd.env("MAVEN_OPTS", format!("{mine} {}", boost.flags.join(" ")).trim());
    }
    let status = cmd.status()?;
    server.finish();
    boost.finish(status.success(), start.elapsed().as_secs(), server.passed.lock().unwrap().len(), &server.jvm.lock().unwrap().java_home);
    let (s, c) = (server.skipped.load(Relaxed), server.compiled.load(Relaxed));
    let because = |list: &std::sync::Mutex<Vec<String>>, what: &str| {
        let mut why = std::mem::take(&mut *list.lock().unwrap());
        let n = why.len();
        why.sort();
        why.dedup();
        if n > 0 { format!(", {n} {what} ({})", why.join("; ")) } else { String::new() }
    };
    let k = server.checked.load(Relaxed);
    let checked = if k > 0 { format!(", {k} found up to date by Maven") } else { String::new() };
    let left = checked + &because(&server.passed, "left to Maven") + &because(&server.unrecorded, "will compile again next time");
    if s + c > 0 || !left.is_empty() {
        eprintln!("[mvq] {s} compile steps skipped, {c} compiled ({:.1} s of javac){left}. Total {:.1} s", server.javac_ms.load(Relaxed) as f64 / 1000.0, start.elapsed().as_secs_f64());
    }
    Ok(status.code().unwrap_or(1))
}

/// JVM settings that make Maven itself start faster. They never change what Maven does.
struct Boost {
    flags: Vec<String>,
    seconds: PathBuf,
    java: PathBuf,
    archive: Option<(PathBuf, PathBuf)>,
}
impl Boost {
    fn plan(home: &Path, cwd: &Path, mvn: &Path, args: &[OsString]) -> Boost {
        let id = |parts: &[String]| { let mut h = Hash::new("boost1"); parts.iter().for_each(|p| h.add(p)); hex(&h.end()) };
        let var = |k: &str| env::var(k).unwrap_or_default();
        let joined: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let seconds = home.join("boost").join(id(&[norm(cwd), joined.join("\n")]));
        let java = home.join("boost").join(id(&[var("JAVA_HOME"), var("PATH")]));
        let mut b = Boost { flags: vec![], seconds, java, archive: None };
        let theirs = format!("{} {}", var("MAVEN_OPTS"), mvn_file(cwd, "jvm.config"));
        // Short builds never earn back the optimizing compiler and a parallel collector. Long ones do.
        let short = fs::read_to_string(&b.seconds).ok().and_then(|s| s.parse::<u64>().ok()).is_some_and(|s| s <= 20);
        if short && !theirs.contains("TieredStopAtLevel") && !(theirs.contains("-XX:+Use") && theirs.contains("GC")) {
            b.flags.extend(["-XX:TieredStopAtLevel=1".into(), "-XX:+UseSerialGC".into()]);
        }
        let Ok(java_home) = fs::read_to_string(&b.java) else { return b };
        let Ok(release) = fs::read_to_string(Path::new(&java_home).join("release")) else { return b };
        let major = release.lines().find_map(|l| l.strip_prefix("JAVA_VERSION=\"")).and_then(|v| v.split(['.', '"', '-', '+']).next()?.parse::<u32>().ok()).unwrap_or(0);
        let file = home.join("cds").join(format!("{}.jsa", &id(&[java_home, release, norm(mvn)])[..32]));
        let blank = file.to_string_lossy().contains(char::is_whitespace);
        if major < 13 || blank || theirs.contains("-Xshare") || theirs.contains("SharedArchive") || theirs.contains("ArchiveClasses") {
            return b;
        }
        if file.exists() {
            b.flags.push(format!("-XX:SharedArchiveFile={}", file.display()));
        } else {
            let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
            let _ = fs::create_dir_all(home.join("cds"));
            b.flags.push(format!("-XX:ArchiveClassesAtExit={}", tmp.display()));
            b.archive = Some((tmp, file));
        }
        b.flags.extend(["-Xlog:cds=off".into(), "-Xlog:cds+dynamic=off".into()]);
        b
    }
    fn finish(&self, ok: bool, seconds: u64, passed: usize, java_home: &Path) {
        if let Some((tmp, file)) = &self.archive {
            if !ok || fs::rename(tmp, file).is_err() {
                let _ = fs::remove_file(tmp);
            }
        }
        if ok {
            // Compiles inside Maven's own JVM need the optimizing compiler.
            let s = if passed > 0 { u64::MAX } else { seconds };
            let _ = write_atomic(&self.seconds, s.to_string().as_bytes());
        }
        if !java_home.as_os_str().is_empty() {
            let _ = write_atomic(&self.java, java_home.to_string_lossy().as_bytes());
        }
    }
}

/// The worker outlives us. If it inherited a pipe, ours or one that leaked into us, whoever reads that pipe would wait for it.
fn keep_handles_private() {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        extern "system" {
            fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        }
        // ponytail: tries the first 16384 possible handles (1 ms). `CommandExt::inherit_handles(false)` once Rust has it in stable.
        for handle in (4..=0x10000usize).step_by(4) {
            // SAFETY: a plain Win32 call that only stops this process's own handles from being inherited; it fails on numbers that are no handle.
            unsafe { SetHandleInformation(handle as *mut c_void, 1, 0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::argfile;

    #[test]
    fn argument_files_parse_like_the_jdk() {
        let v = argfile("\"-d\"\r\n\"C:/a b/c\"\n# note\n-g 'x y' \"q\\\"\\\\n\" \"\"").unwrap();
        assert_eq!(v, ["-d", "C:/a b/c", "-g", "x y", "q\"\\n", ""]);
        assert!(argfile("\"open").is_none());
    }
}
