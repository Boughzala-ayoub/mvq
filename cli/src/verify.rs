//! `mvq :verify`: build with mvq here, with stock Maven in a clean copy, and compare every class file.
use crate::store::{hex, walk};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, io};

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if e.file_type()?.is_dir() {
            if name != "target" && name != "node_modules" {
                copy(&e.path(), &to.join(name))?;
            }
        } else {
            fs::copy(e.path(), to.join(name))?;
        }
    }
    Ok(())
}

fn classes(root: &Path) -> io::Result<BTreeMap<String, String>> {
    let files = walk(root)?.into_iter().filter(|(r, _)| r.ends_with(".class") && (r.contains("target/classes/") || r.contains("target/test-classes/")));
    files.map(|(r, _)| Ok((r.clone(), hex(blake3::hash(&fs::read(root.join(&r))?).as_bytes())))).collect()
}

pub fn run(args: &[OsString]) -> io::Result<i32> {
    let args: Vec<OsString> = if args.is_empty() { vec!["test-compile".into()] } else { args.to_vec() };
    let here = env::current_dir()?;
    let there: PathBuf = env::temp_dir().join(format!("mvq-verify-{}", std::process::id()));
    println!("[mvq] building here with mvq");
    let mine = Command::new(env::current_exe()?).args(&args).status()?;
    copy(&here, &there)?;
    println!("[mvq] building a clean copy with stock Maven in {}", there.display());
    let stock = Command::new(crate::find_maven(&there)?).current_dir(&there).args(&args).status()?;
    if !mine.success() && !stock.success() {
        fs::remove_dir_all(&there)?;
        println!("[mvq] both builds failed, so there is nothing to compare");
        return Ok(1);
    }
    let (a, b) = (classes(&here)?, classes(&there)?);
    let mut diff: Vec<&String> = a.iter().filter(|(k, v)| b.get(*k) != Some(v)).map(|(k, _)| k).collect();
    diff.extend(b.keys().filter(|k| !a.contains_key(*k)));
    if mine.success() == stock.success() && diff.is_empty() {
        fs::remove_dir_all(&there)?;
        println!("[mvq] identical: {} class files", a.len());
        return Ok(0);
    }
    diff.iter().take(20).for_each(|f| println!("[mvq] DIFFERENT {f}"));
    println!("[mvq] {} of {} class files differ. The stock build is kept in {}", diff.len(), a.len().max(b.len()), there.display());
    Ok(1)
}
