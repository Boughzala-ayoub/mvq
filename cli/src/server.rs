//! Answers the Maven extension and the javac shim. All policy lives here.
//! Rule: when anything is unknown or fails, let stock Maven do what it would have done.
use crate::store::{self, hex, norm, Digest, Entries, Files, Hash, Memo, Out, Roots, Stat, State, STATUS};
use crate::{wire, worker};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The JVM Maven runs in. Compiles must behave as if they ran inside it.
#[derive(Clone, Debug, Default)]
pub struct Jvm {
    pub java_home: PathBuf,
    pub vm_version: String,
    pub cwd: PathBuf,
    pub args: Vec<String>,
}
impl Jvm {
    pub fn major(&self) -> u32 {
        self.vm_version.split(['.', '+', '-']).next().and_then(|s| s.parse().ok()).unwrap_or(0)
    }
    /// JVM arguments a compiler plugin could notice. Garbage collector and archive settings are left out.
    pub fn visible_args(&self) -> Vec<String> {
        let keep = ["--add-", "--patch-module", "--limit-modules", "--enable-", "-D", "-Xss", "-Xmx", "-ea", "-da", "-esa"];
        // About Maven itself, not javac. mvnd even gives every daemon its own values.
        let drop = ["-Dmvnd.", "-Dorg.slf4j.simpleLogger.", "-Dmaven.home=", "-Dmaven.conf=", "-Dclassworlds.conf=", "-Dlibrary.jansi.", "-Dmaven.multiModuleProjectDirectory="];
        self.args.iter().filter(|a| keep.iter().any(|k| a.starts_with(k)) && !drop.iter().any(|d| a.starts_with(d))).cloned().collect()
    }
    /// Everything about this JVM that may change what javac does. The plugin passes absolute paths, so the working directory
    /// matters only to relative paths in compiler arguments, which `config` resolves.
    pub fn identity(&self) -> Vec<String> {
        let mut v = vec![norm(&self.java_home), self.vm_version.clone()];
        v.extend(JVM_ENV.iter().map(|k| std::env::var(k).unwrap_or_default()));
        v.extend(self.visible_args());
        v
    }
}

/// Settings in the environment that reach javac inside Maven's JVM but do not show up in its arguments.
const JVM_ENV: [&str; 3] = ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"];

type Kv = Vec<(String, String)>;
fn one<'a>(kv: &'a Kv, k: &str) -> Option<&'a str> {
    kv.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}
fn all<'a>(kv: &'a Kv, k: &'a str) -> impl Iterator<Item = &'a str> {
    kv.iter().filter(move |(a, _)| a == k).map(|(_, v)| v.as_str())
}
fn cfg<'a>(kv: &'a Kv, field: &str) -> Option<&'a str> {
    all(kv, "cfg").find_map(|c| c.split_once('=').filter(|(k, _)| *k == field)).map(|(_, v)| v).filter(|v| *v != "null")
}

struct Step {
    kv: Kv,
    /// API of each classpath entry, or why one is unusable.
    classpath: Result<Vec<Vec<u8>>, String>,
    config: String,
    sources: Digest,
    /// See `State::spring`.
    spring: String,
    roots: Roots,
    state: PathBuf,
    before: [HashMap<String, Stat>; 2],
    /// Set once javac ran.
    record: Mutex<Option<Record>>,
    unlisted: Mutex<Option<String>>,
    /// Keeps other mvq builds of this project away from this step until Maven has finished it.
    _lock: fs::File,
}

struct Record {
    /// The listed processors' jars and their digests.
    procs: Vec<(String, Vec<u8>)>,
    /// Files javac says it wrote with a hash of what it wrote, or why this compile must not be recorded.
    wrote: Result<HashMap<String, String>, String>,
}

#[derive(Debug)]
enum Answer {
    Skip(String),
    Compile { id: String, force: bool },
    Pass(String),
}

pub struct Server {
    pub token: String,
    pub shim: PathBuf,
    pub worker_jar: PathBuf,
    home: PathBuf,
    pub memo: Memo,
    entries: Entries,
    pub jvm: Mutex<Jvm>,
    steps: Mutex<HashMap<String, Arc<Step>>>,
    /// Outputs we vouched for in this build, re-checked at the end.
    vouched: Mutex<Vec<(PathBuf, Roots)>>,
    next: AtomicUsize,
    pub skipped: AtomicUsize,
    pub compiled: AtomicUsize,
    /// Steps where Maven's own check found nothing to compile.
    pub checked: AtomicUsize,
    /// Why steps were left to Maven, one entry per step.
    pub passed: Mutex<Vec<String>>,
    /// Why compiled steps could not be recorded, so that they will compile again.
    pub unrecorded: Mutex<Vec<String>>,
    pub javac_ms: AtomicU64,
    debug: bool,
}

const OFF: &str = "compilation is switched off";
const PROCESSOR: &str = "javax.annotation.processing.Processor";
const PLUGIN: &str = "com.sun.source.util.Plugin";
const CHECKER: &str = "com.google.errorprone.bugpatterns.BugChecker";
/// Processors and plugins that see dependencies only through their API and have no hidden inputs beyond the ones `sources` hashes.
const LISTED: &[&str] = &[
    "com.google.errorprone.ErrorProneJavacPlugin",
    "com.google.errorprone.refaster.RefasterRuleCompiler",
    "lombok.launch.AnnotationProcessorHider$AnnotationProcessor",
    "lombok.launch.AnnotationProcessorHider$ClaimingProcessor",
    "org.mapstruct.ap.MappingProcessor",
    "org.springframework.boot.configurationprocessor.ConfigurationMetadataAnnotationProcessor",
    "org.springframework.boot.autoconfigureprocessor.AutoConfigureAnnotationProcessor",
    "org.apache.logging.log4j.core.config.plugins.processor.PluginProcessor",
    "org.apache.logging.log4j.core.config.plugins.processor.GraalVmProcessor",
];
const CHECKERS: &[&str] = &["com.google.errorprone.", "com.uber.nullaway.", "jp.skypencil.errorprone.slf4j."];
/// Services that extend the listed processors, and the classes known to be safe as such: the tools' own. Both are name prefixes.
const EXTENSIONS: &[&str] = &["org.mapstruct.ap.", "lombok.", "com.uber.nullaway."];
/// Services (name prefixes) that decide which code runs inside javac.
const SERVICES: &[&str] = &[PROCESSOR, PLUGIN, CHECKER, EXTENSIONS[0], EXTENSIONS[1], EXTENSIONS[2]];
/// Spring Boot's processor merges what it finds here into its own output of the same name.
const SPRING: &str = "META-INF/spring-configuration-metadata.json";

impl Server {
    pub fn new(home: PathBuf, token: String, shim: PathBuf, worker_jar: PathBuf, project: &Path) -> Self {
        let id = hex(&Hash::end({ let mut h = Hash::new("memo"); h.add(norm(project)); h }));
        Server {
            token, shim, worker_jar,
            memo: Memo::load(home.join("memo").join(&id[..32])),
            entries: Entries(home.join("entries")),
            home,
            jvm: Mutex::default(), steps: Mutex::default(), vouched: Mutex::default(),
            next: AtomicUsize::new(1), skipped: AtomicUsize::new(0), compiled: AtomicUsize::new(0), checked: AtomicUsize::new(0), passed: Mutex::default(), unrecorded: Mutex::default(), javac_ms: AtomicU64::new(0),
            debug: std::env::var_os("MVQ_DEBUG").is_some(),
        }
    }

    pub fn serve(self: Arc<Self>, l: TcpListener) {
        for c in l.incoming().flatten() {
            let s = self.clone();
            std::thread::spawn(move || drop(s.client(c)));
        }
    }

    fn client(&self, c: TcpStream) -> io::Result<()> {
        c.set_nodelay(true)?;
        let (mut r, mut w) = (BufReader::new(c.try_clone()?), BufWriter::new(c));
        while let Some(m) = wire::recv(&mut r)? {
            if m.len() < 2 || m[0] != self.token {
                return Ok(());
            }
            let a = &m[2..];
            let reply: Vec<String> = match m[1].as_str() {
                "hello" if a.len() >= 5 && a[0] == "1" => {
                    *self.jvm.lock().unwrap() = Jvm { java_home: a[2].clone().into(), vm_version: a[3].clone(), cwd: a[4].clone().into(), args: a[5..].to_vec() };
                    vec!["ok".into()]
                }
                "decide" => {
                    let kv: Kv = a.chunks_exact(2).map(|p| (p[0].clone(), p[1].clone())).collect();
                    let t = Instant::now();
                    let what = [one(&kv, "project"), one(&kv, "goal")].map(|v| v.unwrap_or("").to_string());
                    let answer = self.decide(kv);
                    if self.debug {
                        eprintln!("[mvq] {} {:?} in {} ms", what.join(" "), answer, t.elapsed().as_millis());
                    }
                    match answer {
                        Answer::Skip(msg) => {
                            self.skipped.fetch_add(1, Relaxed);
                            vec!["skip".into(), msg, "1".into()]
                        }
                        Answer::Compile { id, force } => vec!["compile".into(), id, self.shim.to_string_lossy().into(), if force { "1" } else { "0" }.into()],
                        Answer::Pass(why) => {
                            if why != "no sources" && why != OFF {
                                self.passed.lock().unwrap().push(why.clone());
                            }
                            vec!["pass".into(), why]
                        }
                    }
                }
                "done" if a.len() == 2 => {
                    self.done(&a[0], a[1] == "ok");
                    vec!["ok".into()]
                }
                "javac" if !a.is_empty() => self.javac(&a[1..]).into(),
                "real" if !a.is_empty() => worker::real_javac(&self.jvm.lock().unwrap().clone(), Path::new(&a[0]), &a[1..]).into(),
                _ => return Ok(()),
            };
            wire::send(&mut w, &reply)?;
        }
        Ok(())
    }

    /// Reasons to leave a step entirely to Maven, in-process, untouched.
    fn unsupported(&self, kv: &Kv, jvm: &Jvm) -> Option<String> {
        let test = one(kv, "goal") == Some("testCompile");
        let is = |f: &str, v: &str| cfg(kv, f) == Some(v);
        let why = if jvm.major() < 11 { "Java older than 11" }
        else if one(kv, "toolchain").is_some() { "JDK toolchain" }
        else if cfg(kv, "compilerId").is_some_and(|c| c != "javac") { "not javac" }
        else if cfg(kv, "executable").is_some_and(|e| !e.is_empty()) { "custom javac executable" }
        else if is(if test { "skip" } else { "skipMain" }, "true") { OFF }
        else if is("useIncrementalCompilation", "false") { "partial recompilation is configured" }
        else if is("failOnError", "false") { "failOnError=false" }
        else if is("forceJavacCompilerUse", "true") || is("forceLegacyJavacApi", "true") { "legacy javac API" }
        else if is("fork", "true") && std::env::var_os("JDK_JAVAC_OPTIONS").is_some() { "JDK_JAVAC_OPTIONS" }
        else if jvm.args.iter().map(|a| a.as_str()).chain(all(kv, "cfg")).any(|a| a.contains("shadow.override.lombok")) { "a replaced Lombok" }
        else if one(kv, "output").is_none() || one(kv, "project").is_none() { "incomplete facts" }
        else { "" };
        if !why.is_empty() {
            return Some(why.into());
        }
        for c in all(kv, "cfg") {
            let (k, v) = c.split_once('=').unwrap_or((c, ""));
            if v.contains("<opaque:") {
                return Some(format!("unknown setting {k}"));
            }
            // The plugin hands these to a separate javac through a file that would mangle them.
            if is_argument(k) && (v.contains('"') || cfg!(windows) && v.contains('\\')) {
                return Some(format!("special characters in {k}"));
            }
            if is_argument(k) {
                if v.starts_with('@') {
                    return Some(format!("argument file in {k}"));
                }
                // Class files javac would read without us knowing.
                let paths = ["class-path", "classpath", "module-path", "patch-module", "processorpath", "processor-path", "source-path", "sourcepath", "dirs", "--system"];
                if paths.iter().any(|p| c.to_lowercase().contains(p)) || ["-cp", "-p"].contains(&v) {
                    return Some(format!("search path in {k}"));
                }
            }
            if k.starts_with("annotationProcessorPaths[") && k.ends_with(".version") && (v == "LATEST" || v == "RELEASE" || v.ends_with("-SNAPSHOT") || v.starts_with(['[', '('])) {
                return Some("changing annotation processor version".into());
            }
        }
        None
    }

    /// Everything javac reads that belongs to this module, or None without Java sources.
    fn sources(&self, kv: &Kv) -> Result<Option<(Digest, usize)>, String> {
        let mut h = Hash::new("sources");
        let mut n = 0;
        let lombok = |p: &Path, h: &mut Hash| -> Result<(), String> {
            match fs::read(p) {
                Err(_) => Ok(()),
                Ok(b) if String::from_utf8_lossy(&b).lines().any(|l| l.trim_start().starts_with("import")) => Err("lombok.config with imports".into()),
                Ok(b) => { h.add(norm(p)); h.add(b); Ok(()) }
            }
        };
        for root in all(kv, "src") {
            let root = Path::new(root);
            h.add(norm(root));
            for (rel, _) in store::walk(root).map_err(|e| format!("{}: {e}", root.display()))? {
                if rel.ends_with(".java") {
                    h.add(&rel);
                    h.add(fs::read(root.join(&rel)).map_err(|e| format!("{rel}: {e}"))?);
                    n += 1;
                } else if rel.ends_with("lombok.config") {
                    lombok(&root.join(&rel), &mut h)?;
                }
            }
        }
        // Lombok looks in the real parents of every source, generated ones too.
        for root in all(kv, "src").chain(one(kv, "generated")) {
            for dir in fs::canonicalize(root).unwrap_or(root.into()).ancestors() {
                lombok(&dir.join("lombok.config"), &mut h)?;
            }
        }
        // Read by Spring Boot's configuration processor.
        let extra = "META-INF/additional-spring-configuration-metadata.json";
        let resources = Path::new(one(kv, "project").unwrap_or("")).join("src/main/resources");
        let per_type = resources.join("META-INF/spring/configuration-metadata");
        let per_type = store::walk(&per_type).map_err(|e| e.to_string())?.into_iter().map(|(rel, _)| per_type.join(rel));
        for p in [resources.join(extra), Path::new(one(kv, "output").unwrap_or("")).join(extra)].into_iter().chain(per_type) {
            if let Ok(b) = fs::read(&p) {
                h.add(norm(&p));
                h.add(b);
            }
        }
        Ok((n > 0).then(|| (h.end(), n)))
    }

    /// Configuration part of the key: changes only when settings, tools or the classpath's shape change.
    fn config(&self, kv: &Kv, jvm: &Jvm) -> Result<String, String> {
        let forks = cfg(kv, "fork") == Some("true");
        let base = if forks { Path::new(one(kv, "project").unwrap_or("")) } else { &jvm.cwd };
        let mut h = Hash::new("config1");
        h.add(fs::read(jvm.java_home.join("release")).unwrap_or_default());
        jvm.identity().iter().for_each(|a| h.add(a));
        for (k, v) in kv.iter().filter(|(k, _)| k != "pluginArtifact") {
            h.add(k);
            h.add(v);
            // Compiler arguments may name files, such as a list of exceptions for a checker.
            if k == "cfg" && is_argument(v.split('=').next().unwrap_or("")) {
                for name in names(v) {
                    let p = base.join(name);
                    if forks && p.exists() && Path::new(name).is_relative() {
                        return Err("relative path in compiler arguments of a forked javac".into()); // Workers run in Maven's directory.
                    } else if p.is_file() {
                        h.add(norm(&p));
                        h.add(self.memo.content(&p)?);
                    } else if p.is_dir() {
                        return Err("directory in compiler arguments".into());
                    }
                }
            }
        }
        for a in all(kv, "pluginArtifact") {
            let path = a.splitn(4, ':').nth(3).unwrap_or("");
            h.add(a);
            h.add(self.memo.content(Path::new(path)).unwrap_or_default());
        }
        Ok(hex(&h.end()))
    }

    fn decide(&self, kv: Kv) -> Answer {
        let jvm = self.jvm.lock().unwrap().clone();
        if let Some(why) = self.unsupported(&kv, &jvm) {
            return Answer::Pass(why);
        }
        let sources = match self.sources(&kv) {
            Ok(Some((d, _))) => d,
            Ok(None) => return Answer::Pass("no sources".into()),
            Err(why) => return Answer::Pass(why),
        };
        let config = match self.config(&kv, &jvm) {
            Ok(c) => c,
            Err(why) => return Answer::Pass(why),
        };
        let output = PathBuf::from(one(&kv, "output").unwrap());
        let roots = [Some(output.clone()), one(&kv, "generated").map(PathBuf::from), one(&kv, "status").map(PathBuf::from)];
        let id = { let mut h = Hash::new("step"); ["project", "goal", "execution"].iter().for_each(|k| h.add(one(&kv, k).unwrap_or(""))); hex(&h.end()) };
        let state = self.home.join("state").join(&id[..2]).join(&id);
        // Another mvq build may be at this very step. Waiting cannot deadlock: whoever holds the lock only runs javac.
        let lock = fs::create_dir_all(state.parent().unwrap()).and_then(|_| fs::File::create(state.with_extension("lock"))).and_then(|f| f.lock().map(|_| f));
        let Ok(lock) = lock else { return Answer::Pass("no access to the cache directory".into()) };
        let st = State::load(&state).unwrap_or_default();

        // Only what others put into our own output directories counts as input, not our earlier results.
        let own = own_files(&st.outs);
        let classpath = all(&kv, "cp").map(|e| self.classpath_entry(e, &output, &own[0])).collect::<Result<Vec<_>, _>>();
        let ours = st.outs.iter().any(|o| o.root == 0 && o.rel == SPRING && o.intact(&roots) == Some(true));
        let spring = if ours { st.spring.clone() } else { fs::read(output.join(SPRING)).map(|b| hex(blake3::hash(&b).as_bytes())).unwrap_or_default() };
        let key = classpath.as_ref().ok().and_then(|c| Some(step_key(&config, &sources, &foreign_sources(&roots, &own[1]).ok()?, &spring, c)));

        let mut force = false;
        if let (Some(key), false) = (&key, st.rewritten) {
            let in_place = !st.key.is_empty() && st.in_place(&roots);
            // An unlisted processor may read more than the key covers, so an equal key proves nothing. A different one does.
            let listed = st.unlisted != config;
            if listed && self.entries.valid(key, &self.memo) {
                if in_place && st.key == *key {
                    self.vouched.lock().unwrap().push((state, roots));
                    return Answer::Skip("Nothing to compile, no input changed (mvq)".into());
                }
                if let Some(files) = self.entries.load(key).filter(|f| restorable(&st, &roots, f)) {
                    match restore(&st, &roots, files) {
                        Ok(outs) => {
                            let n = outs.len();
                            let new = State { key: key.clone(), spring: spring.clone(), outs, ..Default::default() };
                            if new.save(&state).is_ok() {
                                self.vouched.lock().unwrap().push((state, roots));
                                return Answer::Skip(format!("Restored {n} files from an identical earlier compile (mvq)"));
                            }
                            force = true;
                        }
                        // Half-written output: make the real compiler rebuild all of it.
                        Err(_) => force = true,
                    }
                }
            }
            // Safe to insist only when these files are exactly what javac last wrote. On a project we have not seen
            // before, a plugin such as AspectJ may have rewritten them and would not redo that after a forced compile.
            force |= in_place && (listed || st.key != *key);
        }
        let snapshot = |r: &Option<PathBuf>| r.as_ref().and_then(|r| store::walk(r).ok()).unwrap_or_default().into_iter().collect();
        let id = self.next.fetch_add(1, Relaxed).to_string();
        let step = Step { before: [snapshot(&roots[0]), snapshot(&roots[1])], classpath, config, sources, spring, roots, state, kv, record: Mutex::new(None), unlisted: Mutex::new(None), _lock: lock };
        self.steps.lock().unwrap().insert(id.clone(), Arc::new(step));
        Answer::Compile { id, force }
    }

    fn classpath_entry(&self, entry: &str, output: &Path, own: &HashSet<&str>) -> Result<Vec<u8>, String> {
        let mine = norm(entry) == norm(output);
        self.memo.abi(Path::new(entry), mine.then_some(&|r: &str| own.contains(r)), SERVICES)
    }

    /// The key later builds will compute, now that our output directories hold the new files.
    /// Err if any input changed while javac ran: nobody knows which version it saw.
    fn final_key(&self, s: &Step, r: &Record, outs: &[Out]) -> Result<String, String> {
        let own = own_files(outs);
        let output = s.roots[0].as_ref().ok_or("no output directory")?;
        let mut cp = Vec::new();
        for (e, before) in all(&s.kv, "cp").zip(s.classpath.as_ref()?) {
            let now = self.classpath_entry(e, output, &own[0])?;
            if now != *before && norm(e) != norm(output) {
                return Err(format!("{e} changed during the build"));
            }
            cp.push(now);
        }
        if self.sources(&s.kv)?.is_none_or(|(d, _)| d != s.sources) {
            return Err("sources changed during the build".into());
        }
        for (p, d) in &r.procs {
            if self.memo.processor(Path::new(p))? != *d {
                return Err(format!("{p} changed during the build"));
            }
        }
        let foreign = foreign_sources(&s.roots, &own[1]).map_err(|e| e.to_string())?;
        Ok(step_key(&s.config, &s.sources, &foreign, &s.spring, &cp))
    }

    /// Save what the compile produced and return its key, or why that is not possible.
    fn record(&self, s: &Step, r: &Record, listed: bool) -> Result<(String, Vec<Out>), String> {
        let mut wrote = r.wrote.clone()?;
        // Someone else, such as an IDE, may have written or deleted here meanwhile. Only the plugin's own package-info classes are expected.
        let (outs, bytes): (Vec<Out>, Vec<Vec<u8>>) = written(s)?.into_iter().unzip();
        for (o, b) in outs.iter().zip(&bytes) {
            let path = s.roots[o.root as usize].as_ref().map(|d| norm(d.join(&o.rel))).unwrap_or_default();
            if !wrote.remove(&path).map_or(o.rel.ends_with("package-info.class"), |hash| hash == store::fnv(b)) {
                return Err(format!("something other than javac wrote {}", o.rel));
            }
        }
        if let Some(gone) = wrote.keys().next() {
            return Err(format!("something other than javac deleted {gone}"));
        }
        let key = self.final_key(s, r, &outs)?;
        if listed {
            self.entries.save(&key, &r.procs, &outs, &bytes, &s.roots).map_err(|e| e.to_string())?;
        }
        Ok((key, outs))
    }

    fn javac(&self, args: &[String]) -> [String; 4] {
        let mut jvm = self.jvm.lock().unwrap().clone();
        if args == ["-version"] {
            let v = self.memo.version(&jvm);
            return ["exit".into(), "0".into(), v, String::new()];
        }
        let t = Instant::now();
        let dest = args.iter().position(|a| a == "-d").and_then(|i| args.get(i + 1)).map(norm);
        let step = self.steps.lock().unwrap().values().find(|s| s.roots[0].as_ref().map(norm) == dest).cloned();
        let found = self.processors(args);
        let cache = matches!(&found, Ok(p) if p.cache);
        // -J settings are for the JVM of a separate javac. A project that forks gets a worker with those, and without Maven's own.
        // Without fork they have no effect in stock Maven: we are only here because the extension turned fork on.
        let (own, args): (Vec<String>, Vec<String>) = args.iter().cloned().partition(|a| a.starts_with("-J"));
        if step.as_ref().is_some_and(|s| cfg(&s.kv, "fork") == Some("true")) {
            jvm.args = own.iter().map(|a| a[2..].to_string()).collect();
        }
        let (r, wrote) = match worker::compile(&self.home, &self.worker_jar, &jvm, cache, &args) {
            Ok((r, wrote)) => (r, Ok(wrote.chunks_exact(2).map(|w| (norm(&w[0]), w[1].clone())).collect())),
            Err(_) => (worker::real_javac(&jvm, &jvm.cwd, &args), Err("the compile worker was not available".into())),
        };
        if let Some(s) = &step {
            *s.unlisted.lock().unwrap() = found.as_ref().err().cloned();
            let wrote = if self.complete(s, &args) { wrote } else { Err("javac did not get all sources, or writes where we do not look".into()) };
            *s.record.lock().unwrap() = Some(Record { procs: found.map(|p| p.jars).unwrap_or_default(), wrote });
        }
        self.compiled.fetch_add(1, Relaxed);
        self.javac_ms.fetch_add(t.elapsed().as_millis() as u64, Relaxed);
        r
    }

    /// Did javac get every source of the module, and does it write only where we look?
    fn complete(&self, s: &Step, args: &[String]) -> bool {
        let filtered = ["includes", "excludes", "testIncludes", "testExcludes"].iter().any(|f| cfg(&s.kv, f).is_some_and(|v| !v.is_empty() && v != "[]"));
        let given = args.iter().filter(|a| a.ends_with(".java") && !a.starts_with('-')).count();
        let have = self.sources(&s.kv).ok().flatten().map_or(0, |(_, n)| n);
        let gen = args.iter().position(|a| a == "-s").and_then(|i| args.get(i + 1)).map(norm);
        // Without a source path, javac also takes sources from the class path, where we ignore them.
        (filtered || given >= have) && args.iter().any(|a| a == "-sourcepath") && !args.iter().any(|a| a == "-h") && (gen.is_none() || gen == s.roots[1].as_ref().map(norm))
    }

    /// Which processors and compiler plugins will run. Err: one we cannot vouch for.
    fn processors(&self, args: &[String]) -> Result<Processors, String> {
        let val = |names: &[&str]| {
            let i = args.iter().rposition(|a| names.iter().any(|n| a == n || a.starts_with(&format!("{n}="))))?;
            args[i].split_once('=').map(|(_, v)| v.to_string()).or_else(|| args.get(i + 1).cloned())
        };
        if args.iter().any(|a| a.starts_with("--processor-module-path")) {
            return Err("processor module path".into());
        }
        // These read or write files we do not know about.
        let files = ["-XepPatch", "JarInfer", "SerializeFixMetadata", "FixSerializationConfigPath", "additionalMetadataLocations", "descriptionCacheLocation"];
        for a in args {
            if a.starts_with("-Xplugin:") && !a.starts_with("-Xplugin:ErrorProne") || files.iter().any(|f| a.contains(f)) {
                return Err(a.clone());
            }
        }
        let explicit = val(&["-processorpath", "--processor-path"]);
        let path = explicit.clone().or_else(|| val(&["-classpath", "-cp", "--class-path"])).unwrap_or_default();
        let jars: Vec<PathBuf> = std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty()).collect();
        let find = |service: &str| -> Result<Vec<String>, String> {
            Ok(jars.iter().map(|j| self.memo.services(j, service)).collect::<Result<Vec<_>, _>>()?.concat())
        };
        let mut used = find(PLUGIN)?;
        used.extend(match val(&["-processor"]) {
            _ if args.iter().rfind(|a| a.starts_with("-proc:")).is_some_and(|a| a == "-proc:none") => vec![],
            Some(names) => names.split(',').map(|s| s.trim().to_string()).collect(),
            None => find(PROCESSOR)?,
        });
        if let Some(x) = used.iter().find(|u| !LISTED.contains(&u.as_str())) {
            return Err(x.clone());
        }
        if let Some(x) = find(CHECKER)?.into_iter().find(|c| !CHECKERS.iter().any(|p| c.starts_with(p))) {
            return Err(x);
        }
        // Code that runs inside javac counts with its full content. On the plain classpath that is only what provides or extends a processor:
        // the rest, including our own output directory, is ordinary input and in the key by its API.
        let mut code = Vec::new();
        for j in jars.iter().filter(|_| explicit.is_some() || !used.is_empty()) {
            for service in self.memo.configures(j, EXTENSIONS)? {
                if let Some(x) = self.memo.services(j, &service)?.into_iter().find(|c| !EXTENSIONS.iter().any(|p| c.starts_with(p))) {
                    return Err(x);
                }
            }
            if explicit.is_some() || !self.memo.configures(j, SERVICES)?.is_empty() {
                code.push((j.to_string_lossy().into_owned(), self.memo.processor(j)?));
            }
        }
        let cache = explicit.is_some() && used.iter().all(|u| u.starts_with("com.google.errorprone.")) && jars.iter().all(|j| released(j));
        Ok(Processors { cache, jars: code })
    }

    fn done(&self, id: &str, ok: bool) {
        let Some(s) = self.steps.lock().unwrap().remove(id) else { return };
        let record = s.record.lock().unwrap().take();
        let unlisted = s.unlisted.lock().unwrap().take();
        let old = State::load(&s.state).unwrap_or_default();
        if ok && record.is_none() {
            self.checked.fetch_add(1, Relaxed);
            return; // The plugin found nothing to compile. What we knew still holds.
        }
        // Keep the old file list: a later restore must know which files are ours to replace.
        let mut st = State { rewritten: old.rewritten, spring: old.spring, outs: old.outs, ..Default::default() };
        if let Some(p) = &unlisted {
            st.unlisted = s.config.clone();
            self.unrecorded.lock().unwrap().push(format!("not known to be safe: {p}"));
        }
        if let (true, false, Some(r)) = (ok, st.rewritten, record) {
            match self.record(&s, &r, unlisted.is_none()) {
                Ok((key, outs)) => {
                    st.key = key;
                    st.spring = s.spring.clone();
                    st.outs = outs;
                }
                Err(why) => self.unrecorded.lock().unwrap().push(why),
            }
        }
        if st.save(&s.state).is_err() {
            let _ = fs::remove_file(&s.state);
        } else if !st.key.is_empty() {
            self.vouched.lock().unwrap().push((s.state.clone(), s.roots.clone()));
        }
    }

    /// After Maven ends: if another plugin rewrote classes after we vouched for them, stop handling that step.
    pub fn finish(&self) {
        for (path, roots) in self.vouched.lock().unwrap().drain(..) {
            let Some(mut st) = State::load(&path) else { continue };
            if st.outs.iter().any(|o| o.intact(&roots) == Some(false)) {
                st.rewritten = true;
                let _ = st.save(&path);
            }
        }
        self.memo.save();
        self.entries.prune();
    }
}

/// Names of the files we wrote, per output directory.
fn own_files(outs: &[Out]) -> [HashSet<&str>; 2] {
    [0, 1].map(|root| outs.iter().filter(|o| o.root == root).map(|o| o.rel.as_str()).collect())
}

/// Sources in the generated sources directory that javac did not write. It would still find and compile them.
fn foreign_sources(roots: &Roots, own: &HashSet<&str>) -> io::Result<Digest> {
    let mut h = Hash::new("foreign");
    if let Some(dir) = &roots[1] {
        for (rel, _) in store::walk(dir)?.iter().filter(|(r, _)| r.ends_with(".java") && !own.contains(r.as_str())) {
            h.add(rel);
            h.add(fs::read(dir.join(rel))?);
        }
    }
    Ok(h.end())
}

/// Restoring must not delete, or leave next to ours, a class or source of unknown origin.
fn restorable(st: &State, roots: &Roots, files: &Files) -> bool {
    let coming: HashSet<(u8, &str)> = files.iter().map(|(r, rel, _)| (*r, rel.as_str())).collect();
    let known: HashMap<(u8, &str), &Out> = st.outs.iter().map(|o| ((o.root, o.rel.as_str()), o)).collect();
    [0u8, 1].iter().all(|&i| {
        let Some(dir) = &roots[i as usize] else { return true };
        store::walk(dir).is_ok_and(|v| v.iter().all(|(rel, _)| match known.get(&(i, rel.as_str())) {
            // Changed since we wrote it: harmless only if a compile would replace it anyway.
            Some(o) => coming.contains(&(i, rel.as_str())) || o.intact(roots) == Some(true),
            None => i == 0 && !rel.ends_with(".class"),
        }))
    })
}

fn step_key(config: &str, sources: &Digest, foreign: &Digest, spring: &str, classpath: &[Vec<u8>]) -> String {
    let mut h = Hash::new("key3");
    h.add(config);
    h.add(sources);
    h.add(foreign);
    h.add(spring);
    classpath.iter().for_each(|d| h.add(d));
    hex(&h.end())
}

/// A released jar in a Maven repository, which nobody replaces. The worker may keep it open, and Windows would then refuse to replace it.
fn released(jar: &Path) -> bool {
    let up = |n: usize| jar.ancestors().nth(n).and_then(|d| d.file_name()).unwrap_or_default().to_string_lossy();
    let (name, version, artifact) = (up(0), up(1), up(2));
    jar.is_file() && !version.ends_with("-SNAPSHOT") && name.starts_with(&format!("{artifact}-{version}"))
}

/// compilerArgs, compilerArgument, compilerArguments, testCompilerArgument, testCompilerArguments
fn is_argument(field: &str) -> bool {
    field.to_lowercase().contains("compilerarg")
}

/// Every text in a compiler argument that could be a file name: from any separator to the end, or to where the next part begins.
fn names(arg: &str) -> impl Iterator<Item = &str> {
    let from = arg.match_indices(['=', ':', ',', ';', ' ', '\t', '\n']).map(|(i, _)| &arg[i + 1..]);
    from.flat_map(|n| [n, n.split([',', ';', ' ', '\t', '\n']).next().unwrap_or(n)]).map(str::trim).filter(|n| !n.is_empty())
}

struct Processors {
    /// May the worker keep the processors loaded?
    cache: bool,
    jars: Vec<(String, Vec<u8>)>,
}

/// Files the compile created or rewrote, with their content.
fn written(s: &Step) -> Result<Vec<(Out, Vec<u8>)>, String> {
    let mut new = Vec::new();
    for (i, root) in s.roots[..2].iter().enumerate() {
        let Some(root) = root else { continue };
        let files = store::walk(root).map_err(|e| e.to_string())?;
        new.extend(files.into_iter().filter(|(rel, stat)| s.before[i].get(rel) != Some(stat)).map(|(rel, stat)| (i, root.join(&rel), rel, stat)));
    }
    let read = |(i, path, rel, stat): &(usize, PathBuf, String, Stat)| {
        let bytes = fs::read(path).map_err(|e| format!("{rel}: {e}"))?;
        Ok((Out { root: *i as u8, rel: rel.clone(), stat: stat.clone(), hash: *blake3::hash(&bytes).as_bytes() }, bytes))
    };
    // Virus scanners look at every new file when it is first read, which adds up if read one by one.
    std::thread::scope(|scope| {
        let jobs: Vec<_> = new.chunks(new.len().div_ceil(8).max(1)).map(|part| scope.spawn(move || part.iter().map(read).collect::<Result<Vec<_>, String>>())).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("reading the output failed".into()))).collect::<Result<Vec<_>, _>>().map(|v| v.into_iter().flatten().collect())
    })
}

fn restore(old: &State, roots: &Roots, mut files: Files) -> io::Result<Vec<Out>> {
    let remove = |p: PathBuf| match fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    // Without its list of inputs the compiler plugin always recompiles. So it goes first and comes back last, in case we are stopped halfway.
    const INPUTS: &str = "inputFiles.lst";
    if let Some(d) = &roots[STATUS as usize] {
        remove(d.join(INPUTS))?;
    }
    for o in &old.outs {
        if let Some(r) = &roots[o.root as usize] {
            remove(r.join(&o.rel))?;
        }
    }
    files.sort_by_key(|(root, rel, _)| (*root, rel == INPUTS));
    let mut outs = Vec::new();
    for (root, rel, bytes) in files {
        let p = roots[root as usize].as_ref().ok_or_else(|| io::Error::other("no such root"))?.join(&rel);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, &bytes)?;
        if root == STATUS {
            continue;
        }
        outs.push(Out { root, rel, stat: store::stat(&p)?, hash: *blake3::hash(&bytes).as_bytes() });
    }
    Ok(outs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_in_arguments() {
        let has = |arg: &str, name: &str| names(arg).any(|n| n == name);
        let arg = "compilerArgs[0]=-Xplugin:ErrorProne -XepOpt:A:List=a b.txt,c.txt -Xep:X:ERROR";
        assert!(has(arg, "c.txt") && has(arg, "a") && has("compilerArgs[0]=-Af=C:/x y/z.txt", "C:/x y/z.txt"));
        assert!(has("compilerArgs[0]=-Af=C:/x/z.txt -Ag=1", "C:/x/z.txt") && has("compilerArgs[0]=z.txt", "z.txt"));
    }

    #[test]
    fn only_released_jars_stay_open() {
        let d = std::env::temp_dir().join(format!("mvq-jars-{}", std::process::id()));
        for (jar, yes) in [("core/2.1/core-2.1.jar", true), ("core/2.1/core-2.1-all.jar", true), ("core/2-SNAPSHOT/core-2-SNAPSHOT.jar", false), ("core/target/core-2.1.jar", false)] {
            let jar = d.join(jar);
            fs::create_dir_all(jar.parent().unwrap()).unwrap();
            fs::write(&jar, "").unwrap();
            assert_eq!(released(&jar), yes, "{}", jar.display());
        }
        assert!(!released(&d.join("core/2.1")), "a directory can change without its own timestamp moving");
        fs::remove_dir_all(d).unwrap();
    }
}
