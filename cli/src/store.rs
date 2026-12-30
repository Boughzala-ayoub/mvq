//! On-disk cache: digests of jars and directories, per-step state, and recorded compile outputs.
use crate::wire;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type Digest = [u8; 32];

pub fn home() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    env("MVQ_HOME")
        .or_else(|| env("LOCALAPPDATA").map(|p| p.join("mvq")))
        .or_else(|| env("XDG_CACHE_HOME").map(|p| p.join("mvq")))
        .or_else(|| env("HOME").map(|p| p.join(".cache/mvq")))
        .unwrap_or_else(|| std::env::temp_dir().join("mvq"))
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Length-prefixed hashing, so ("ab","c") and ("a","bc") differ.
pub struct Hash(blake3::Hasher);
impl Hash {
    pub fn new(domain: &str) -> Self {
        let mut h = Hash(blake3::Hasher::new());
        h.add(domain);
        h
    }
    pub fn add(&mut self, v: impl AsRef<[u8]>) {
        self.0.update(&(v.as_ref().len() as u64).to_le_bytes());
        self.0.update(v.as_ref());
    }
    pub fn end(self) -> Digest {
        *self.0.finalize().as_bytes()
    }
}

/// Same spelling for the same path. Windows paths compare without case.
pub fn norm(p: impl AsRef<Path>) -> String {
    let s = p.as_ref().to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).map_err(|e| io::Error::other(e.to_string()))?;
    let tmp = dir.join(format!(".tmp-{}", hex(&r)));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| drop(fs::remove_file(&tmp)))
}

/// `changed` is the file system's own record of the last change. Unlike `mtime`, copying tools do not preserve it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    pub size: u64,
    pub mtime: u128,
    pub changed: u128,
}
#[cfg(unix)]
pub fn stat(p: &Path) -> io::Result<Stat> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p)?;
    let t = |s: i64, n: i64| s.max(0) as u128 * 1_000_000_000 + n as u128;
    Ok(Stat { size: m.len(), mtime: t(m.mtime(), m.mtime_nsec()), changed: t(m.ctime(), m.ctime_nsec()) })
}
#[cfg(windows)]
pub fn stat(p: &Path) -> io::Result<Stat> {
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    /// FILE_BASIC_INFO: 100 ns ticks since 1601.
    #[repr(C)]
    #[derive(Default)]
    struct Basic {
        created: i64,
        accessed: i64,
        written: i64,
        changed: i64,
        attributes: u32,
    }
    extern "system" {
        fn GetFileInformationByHandleEx(file: *mut c_void, class: i32, info: *mut Basic, size: u32) -> i32;
    }
    // FILE_READ_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS so directories open too.
    let f = fs::OpenOptions::new().access_mode(0x80).custom_flags(0x0200_0000).open(p)?;
    let mut b = Basic::default();
    // SAFETY: the handle is open, and class 0 fills exactly this struct.
    if unsafe { GetFileInformationByHandleEx(f.as_raw_handle(), 0, &mut b, size_of::<Basic>() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let t = |ticks: i64| (ticks - 116_444_736_000_000_000).max(0) as u128 * 100;
    Ok(Stat { size: f.metadata()?.len(), mtime: t(b.written), changed: t(b.changed) })
}
/// A file this fresh could change again without its timestamp moving, so its digest must not be remembered.
fn fresh(s: &Stat) -> bool {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_nanos();
    s.mtime.max(s.changed) + 2_000_000_000 > now
}

/// Length and FNV-1a hash, as the worker computes them. Only tells two programs' outputs apart, so it need not be stronger.
pub fn fnv(b: &[u8]) -> String {
    format!("{}:{:x}", b.len(), b.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3)))
}

/// Every file below `dir` as (relative path with '/', stat), sorted. A missing directory is empty.
pub fn walk(dir: &Path) -> io::Result<Vec<(String, Stat)>> {
    fn go(d: &Path, rel: &str, out: &mut Vec<(String, Stat)>) -> io::Result<()> {
        for e in fs::read_dir(d)? {
            let e = e?;
            let name = e.file_name().into_string().map_err(|_| io::Error::other("file name is not Unicode"))?;
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if fs::metadata(e.path())?.is_dir() {
                go(&e.path(), &r, out)?
            } else {
                out.push((r, stat(&e.path())?))
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    match fs::metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
        Ok(_) => go(dir, "", &mut out)?,
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Digests of jars and directories, remembered by size and timestamp between builds.
pub struct Memo {
    file: PathBuf,
    map: Mutex<HashMap<String, (String, Vec<u8>)>>,
}
impl Memo {
    pub fn load(file: PathBuf) -> Self {
        let mut map = HashMap::new();
        for c in wire::decode_file(&file).unwrap_or_default().chunks_exact(3) {
            let s = |i: usize| String::from_utf8_lossy(&c[i]).into_owned();
            map.insert(s(0), (s(1), c[2].clone()));
        }
        Memo { file, map: Mutex::new(map) }
    }
    pub fn save(&self) {
        let m = self.map.lock().unwrap();
        let items: Vec<&[u8]> = m.iter().flat_map(|(k, (f, v))| [k.as_bytes(), f.as_bytes(), v]).collect();
        let _ = write_atomic(&self.file, &wire::encode(&items));
    }
    fn get(&self, key: String, seen: &[(String, Stat)], f: impl FnOnce() -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
        let mut h = Hash::new("seen");
        for (n, s) in seen {
            h.add(n);
            h.add(s.size.to_le_bytes());
            h.add(s.mtime.to_le_bytes());
            h.add(s.changed.to_le_bytes());
        }
        let print = hex(&h.end());
        if let Some((p, v)) = self.map.lock().unwrap().get(&key) {
            if *p == print {
                return Ok(v.clone());
            }
        }
        let v = f()?;
        if !seen.iter().any(|(_, s)| fresh(s)) {
            self.map.lock().unwrap().insert(key, (print, v.clone()));
        }
        Ok(v)
    }
    pub fn file_digest(&self, kind: &str, p: &Path, f: impl FnOnce() -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
        let s = stat(p).map_err(|e| format!("{}: {e}", p.display()))?;
        self.get(format!("{kind} {}", norm(p)), &[(String::new(), s)], f)
    }
    /// What a downstream compile can see of this classpath entry, including its configuration of `services` (name prefixes).
    pub fn abi(&self, p: &Path, skip: Option<&dyn Fn(&str) -> bool>, services: &[&str]) -> Result<Vec<u8>, String> {
        let err = |e: io::Error| format!("{}: {e}", p.display());
        // The plugin creates its output directory before it compiles, so ours (`skip`) counts as empty until then.
        if skip.is_some() && !p.exists() {
            let mut h = Hash::new("abi1");
            h.add(blake3::hash(b"").as_bytes());
            return Ok(h.end().to_vec());
        }
        let digest = |abi: Result<classabi::Digest, String>| -> Result<Vec<u8>, String> {
            let mut h = Hash::new("abi1");
            h.add(abi?);
            for s in classabi::service_names(p)?.iter().filter(|n| services.iter().any(|s| n.starts_with(s))) {
                h.add(s);
                h.add(classabi::services(p, s)?.join("\n"));
            }
            Ok(h.end().to_vec())
        };
        match fs::metadata(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(b"absent".to_vec()),
            Err(e) => Err(err(e)),
            Ok(m) if m.is_dir() => match skip {
                Some(s) => digest(classabi::dir_abi(p, s)),
                None => {
                    let seen = walk(p).map_err(err)?;
                    self.get(format!("abi {}", norm(p)), &seen, || digest(classabi::dir_abi(p, &|_| false)))
                }
            },
            Ok(_) => {
                self.no_references(p)?;
                self.file_digest("abi", p, || digest(classabi::jar_abi(p)))
            }
        }
    }
    /// javac also searches the jars a manifest names. In a Maven repository they are nearly always absent. Err if one is not.
    fn no_references(&self, p: &Path) -> Result<(), String> {
        let refs = self.file_digest("refs", p, || classabi::class_path(p).map(|r| r.join("\n").into_bytes()))?;
        match String::from_utf8_lossy(&refs).lines().find(|r| r.contains([':', '%']) || p.parent().unwrap_or(Path::new("")).join(r).exists()) {
            Some(r) => Err(format!("{}: manifest refers to {r}", p.display())),
            None => Ok(()),
        }
    }
    /// Names of the services this entry configures that start with one of `prefixes`.
    pub fn configures(&self, p: &Path, prefixes: &[&str]) -> Result<Vec<String>, String> {
        if !p.exists() {
            return Ok(vec![]);
        }
        let find = || classabi::service_names(p).map(|n| n.join("\n").into_bytes());
        let names = if p.is_dir() { find()? } else { self.file_digest("services", p, find)? };
        Ok(String::from_utf8_lossy(&names).lines().filter(|n| prefixes.iter().any(|s| n.starts_with(s))).map(String::from).collect())
    }
    /// Digest of everything a processor path entry can contribute to a compile.
    pub fn processor(&self, p: &Path) -> Result<Vec<u8>, String> {
        if p.is_file() {
            self.no_references(p)?;
        }
        self.content(p)
    }
    /// Full content digest of a file, or of everything in a directory.
    pub fn content(&self, p: &Path) -> Result<Vec<u8>, String> {
        let read = |p: &Path| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
        if p.is_dir() {
            let mut h = Hash::new("dir");
            for (rel, _) in walk(p).map_err(|e| format!("{}: {e}", p.display()))? {
                h.add(&rel);
                h.add(read(&p.join(&rel))?);
            }
            return Ok(h.end().to_vec());
        }
        self.file_digest("content", p, || Ok(blake3::hash(&read(p)?).as_bytes().to_vec()))
    }
    /// Provider class names for a service in a jar or directory. A missing entry has none.
    pub fn services(&self, p: &Path, service: &str) -> Result<Vec<String>, String> {
        if !p.exists() {
            return Ok(vec![]);
        }
        let find = || classabi::services(p, service).map(|v| v.join("\n").into_bytes());
        let v = if p.is_dir() { find()? } else { self.file_digest(&format!("services:{service}"), p, find)? };
        Ok(String::from_utf8_lossy(&v).lines().filter(|l| !l.is_empty()).map(String::from).collect())
    }
}

/// A file a compile produced. `root` 0 is the output directory, 1 the generated sources directory.
#[derive(Clone, Debug)]
pub struct Out {
    pub root: u8,
    pub rel: String,
    pub stat: Stat,
    pub hash: Digest,
}
impl Out {
    /// Still on disk with the recorded content? None: no longer there.
    pub fn intact(&self, roots: &Roots) -> Option<bool> {
        let p = roots[self.root as usize].as_ref()?.join(&self.rel);
        let s = stat(&p).ok()?;
        Some(s == self.stat || s.size == self.stat.size && fs::read(&p).is_ok_and(|b| *blake3::hash(&b).as_bytes() == self.hash))
    }
}
/// Output directory, generated sources directory, and the compiler plugin's status directory.
pub type Roots = [Option<PathBuf>; 3];
pub const STATUS: u8 = 2;

/// What we know about one compile step of one project from earlier builds.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// Key the files on disk belong to. Empty: unknown.
    pub key: String,
    /// Some other plugin rewrites these classes after compilation. Never touch them.
    pub rewritten: bool,
    /// Configuration under which an unlisted annotation processor ran. Empty: none.
    pub unlisted: String,
    /// Digest of the Spring metadata others had put into the output directory, which is now merged into ours. Empty: none.
    pub spring: String,
    pub outs: Vec<Out>,
}
impl State {
    pub fn load(p: &Path) -> Option<State> {
        let m = wire::decode_file(p)?;
        let s = |i: usize| m.get(i).map(|v| String::from_utf8_lossy(v).into_owned());
        if s(0)? != "state3" || m.len() < 5 || (m.len() - 5) % 6 != 0 {
            return None;
        }
        let outs = m[5..].chunks_exact(6).map(|c| {
            let t = |i: usize| String::from_utf8_lossy(&c[i]).into_owned();
            let stat = Stat { size: t(2).parse().ok()?, mtime: t(3).parse().ok()?, changed: t(4).parse().ok()? };
            Some(Out { root: t(0).parse().ok()?, rel: t(1), stat, hash: c[5].clone().try_into().ok()? })
        });
        Some(State { key: s(1)?, rewritten: s(2)? == "1", unlisted: s(3)?, spring: s(4)?, outs: outs.collect::<Option<_>>()? })
    }
    pub fn save(&self, p: &Path) -> io::Result<()> {
        let mut v: Vec<Vec<u8>> = vec![b"state3".into(), self.key.clone().into(), if self.rewritten { b"1".into() } else { b"0".into() }, self.unlisted.clone().into(), self.spring.clone().into()];
        for o in &self.outs {
            v.extend([o.root.to_string().into(), o.rel.clone().into(), o.stat.size.to_string().into(), o.stat.mtime.to_string().into(), o.stat.changed.to_string().into(), o.hash.to_vec()]);
        }
        write_atomic(p, &wire::encode(&v))
    }
    /// Are all recorded outputs still on disk with the recorded content?
    pub fn in_place(&self, roots: &Roots) -> bool {
        self.outs.iter().all(|o| o.intact(roots) == Some(true))
    }
}

/// Recorded compiles, one file each: the processor jars it depended on, then the files it produced, each part with a checksum.
pub struct Entries(pub PathBuf);
/// Root, relative path, content.
pub type Files = Vec<(u8, String, Vec<u8>)>;
impl Entries {
    fn path(&self, key: &str) -> PathBuf {
        self.0.join(&key[..2]).join(key)
    }
    fn part(r: &mut impl io::Read) -> Option<Vec<Vec<u8>>> {
        let m = wire::recv_bytes(r).ok()??;
        let mut sum = [0; 32];
        r.read_exact(&mut sum).ok()?;
        (*blake3::hash(&wire::encode(&m)).as_bytes() == sum).then_some(m)
    }
    /// The entry exists and every processor jar it used is unchanged.
    pub fn valid(&self, key: &str, memo: &Memo) -> bool {
        let Ok(f) = fs::File::open(self.path(key)) else { return false };
        let Some(m) = Self::part(&mut io::BufReader::new(f)) else { return false };
        m.len() % 2 == 0 && m.chunks_exact(2).all(|c| memo.processor(Path::new(&*String::from_utf8_lossy(&c[0]))).is_ok_and(|d| d == c[1]))
    }
    /// `bytes`: the content of each of `outs`.
    pub fn save(&self, key: &str, procs: &[(String, Vec<u8>)], outs: &[Out], bytes: &[Vec<u8>], roots: &Roots) -> io::Result<()> {
        let mut v: Vec<Vec<u8>> = outs.iter().zip(bytes).flat_map(|(o, b)| [vec![o.root], o.rel.clone().into(), b.clone()]).collect();
        // Maven's own notes about this compile. A restore must bring them back too, or Maven would no longer know which classes to clean up.
        if let Some(dir) = &roots[STATUS as usize] {
            for (rel, _) in walk(dir)? {
                v.extend([vec![STATUS], rel.clone().into(), fs::read(dir.join(&rel))?]);
            }
        }
        let p: Vec<Vec<u8>> = procs.iter().flat_map(|(p, d)| [p.clone().into_bytes(), d.clone()]).collect();
        let mut all = Vec::new();
        for part in [wire::encode(&p), wire::encode(&v)] {
            all.extend_from_slice(&part);
            all.extend_from_slice(blake3::hash(&part).as_bytes());
        }
        write_atomic(&self.path(key), &all)
    }
    /// Read and verify a recorded compile. Nothing is written yet.
    pub fn load(&self, key: &str) -> Option<Files> {
        let mut r = io::BufReader::new(fs::File::open(self.path(key)).ok()?);
        Self::part(&mut r)?;
        let m = Self::part(&mut r)?;
        let files = m.chunks_exact(3).map(|c| Some((*c[0].first()?, String::from_utf8(c[1].clone()).ok()?, c[2].clone())));
        let files: Vec<_> = files.collect::<Option<_>>()?;
        // Entries are our own files, but never let one write outside its root.
        files.iter().all(|(r, rel, _)| *r <= STATUS && !rel.split('/').any(|s| s.is_empty() || s == ".." || s.contains([':', '\\']))).then_some(files)
    }
    /// Once a day, drop the oldest entries above 4 GB.
    pub fn prune(&self) {
        let mark = self.0.join("pruned");
        let day = Duration::from_secs(86_400);
        if fs::metadata(&mark).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() < day) {
            return;
        }
        let _ = write_atomic(&mark, b"");
        let mut all = walk(&self.0).unwrap_or_default();
        all.sort_by_key(|(_, s)| std::cmp::Reverse(s.mtime));
        let mut sum = 0;
        for (rel, s) in all {
            sum += s.size;
            if sum > 4 << 30 {
                let _ = fs::remove_file(self.0.join(rel));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let d = std::env::temp_dir().join(format!("mvq-store-{}", std::process::id()));
        let (out, e) = (d.join("out"), Entries(d.join("cache")));
        fs::create_dir_all(out.join("a")).unwrap();
        fs::write(out.join("a/B.class"), b"hello").unwrap();
        let roots = [Some(out.clone()), None, None];
        let o = Out { root: 0, rel: "a/B.class".into(), stat: stat(&out.join("a/B.class")).unwrap(), hash: *blake3::hash(b"hello").as_bytes() };
        let key = hex(&Hash::new("t").end());
        e.save(&key, &[], std::slice::from_ref(&o), &[b"hello".to_vec()], &roots).unwrap();
        assert_eq!(e.load(&key).unwrap(), vec![(0, "a/B.class".to_string(), b"hello".to_vec())]);
        let p = e.path(&key);
        let mut b = fs::read(&p).unwrap();
        let last = b.len() - 40;
        b[last] ^= 1;
        fs::write(&p, b).unwrap();
        assert!(e.load(&key).is_none(), "a damaged entry must not be used");

        let s = State { key, outs: vec![o], ..Default::default() };
        s.save(&d.join("s")).unwrap();
        let l = State::load(&d.join("s")).unwrap();
        assert!(l.in_place(&roots));
        fs::write(out.join("a/B.class"), b"hellO").unwrap();
        assert!(!l.in_place(&roots), "same size, other content");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn missing_output_directory_counts_as_empty() {
        let d = std::env::temp_dir().join(format!("mvq-empty-{}", std::process::id()));
        let memo = Memo::load(d.join("memo"));
        let abi = || memo.abi(&d, Some(&|r: &str| r == "Ours.class"), &[]).unwrap();
        let missing = abi();
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("Ours.class"), "").unwrap();
        assert_eq!(missing, abi());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn fnv_matches_the_reference() {
        assert_eq!((fnv(b"").as_str(), fnv(b"foobar").as_str()), ("0:cbf29ce484222325", "6:85944171f73967e8"));
    }

    #[test]
    fn hash_is_length_prefixed() {
        let h = |v: &[&str]| { let mut h = Hash::new("x"); v.iter().for_each(|s| h.add(s)); h.end() };
        assert_ne!(h(&["ab", "c"]), h(&["a", "bc"]));
    }
}
