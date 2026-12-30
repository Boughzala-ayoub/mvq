//! Structural class-file fingerprints for javac. Never hash a constant-pool index.
#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::thread;
use zip::ZipArchive;

pub type Digest = [u8; 32];
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy)]
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let (item, rest) = self
            .0
            .split_at_checked(size)
            .ok_or("truncated class file")?;
        self.0 = rest;
        Ok(item)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn word(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn sized(&mut self) -> Result<Input<'a>> {
        let b = self.take(4)?;
        let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        Ok(Input(self.take(size as usize)?))
    }

    fn finish(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("unexpected trailing data".into())
        }
    }
}

const UTF: u8 = 1;
const CLASS: u8 = 7;
const STRING: u8 = 8;
const MODULE: u8 = 19;
const PACKAGE: u8 = 20;

struct Pool<'a>(Vec<(u8, &'a [u8])>);

impl<'a> Pool<'a> {
    fn read(r: &mut Input<'a>) -> Result<Self> {
        let count = r.word()? as usize;
        let mut entries = Vec::with_capacity(count.min(r.0.len()));
        entries.push((0, &[][..]));
        while entries.len() < count {
            let tag = r.byte()?;
            let size = match tag {
                UTF => r.word()? as usize, // Keep modified UTF-8 verbatim, including surrogate pairs.
                3 | 4 | 9..=12 | 17 | 18 => 4,
                5 | 6 => 8,
                CLASS | STRING | 16 | MODULE | PACKAGE => 2,
                15 => 3,
                _ => return Err(format!("unknown constant tag {tag}")),
            };
            entries.push((tag, r.take(size)?));
            if matches!(tag, 5 | 6) {
                entries.push((0, &[]));
            }
        }
        if entries.len() != count {
            return Err("bad constant pool size".into());
        }
        let pool = Pool(entries);
        for &(tag, data) in &pool.0 {
            let mut v = Input(data);
            match tag {
                CLASS | STRING | 16 | MODULE | PACKAGE => {
                    pool.get(v.word()?, UTF)?;
                }
                9..=11 => {
                    pool.get(v.word()?, CLASS)?;
                    pool.get(v.word()?, 12)?;
                }
                12 => {
                    pool.get(v.word()?, UTF)?;
                    pool.get(v.word()?, UTF)?;
                }
                15 => {
                    let kind = v.byte()?;
                    let target = pool.entry(v.word()?)?.0;
                    if !matches!(
                        (kind, target),
                        (1..=4, 9) | (5 | 8, 10) | (6 | 7, 10 | 11) | (9, 11)
                    ) {
                        return Err("bad method handle".into());
                    }
                }
                17 | 18 => {
                    v.word()?; // bootstrap method table index
                    pool.get(v.word()?, 12)?;
                }
                _ => {}
            }
        }
        Ok(pool)
    }

    fn entry(&self, i: u16) -> Result<(u8, &'a [u8])> {
        self.0
            .get(i as usize)
            .copied()
            .filter(|e| e.0 != 0)
            .ok_or_else(|| format!("invalid constant pool index {i}"))
    }

    fn get(&self, i: u16, tag: u8) -> Result<&'a [u8]> {
        let (kind, data) = self.entry(i)?;
        if kind != tag {
            return Err(format!(
                "expected tag {tag} at constant pool index {i}, found {kind}"
            ));
        }
        Ok(data)
    }

    fn name(&self, i: u16, tag: u8) -> Result<&'a [u8]> {
        let data = self.get(i, tag)?;
        if tag == UTF {
            Ok(data)
        } else {
            self.get(Input(data).word()?, UTF)
        }
    }

    fn attribute(&self, r: &mut Input<'a>) -> Result<(&'a [u8], Input<'a>)> {
        Ok((self.get(r.word()?, UTF)?, r.sized()?))
    }
}

// The descriptor includes any hidden constructor arguments. One local slot for
// arrays (including long[] and double[]), two for scalar long and double.
fn field_type(r: &mut Input<'_>) -> Result<u16> {
    let mut dimensions = 0;
    let mut tag = r.byte()?;
    while tag == b'[' {
        dimensions += 1;
        if dimensions > 255 {
            return Err("too many array dimensions".into());
        }
        tag = r.byte()?;
    }
    match tag {
        b'L' => {
            let n =
                r.0.iter()
                    .position(|&b| b == b';')
                    .ok_or("unclosed object descriptor")?;
            if n == 0 {
                return Err("empty class name".into());
            }
            r.take(n + 1)?;
        }
        b'J' | b'D' if dimensions == 0 => return Ok(2),
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' => {}
        _ => return Err("bad field descriptor".into()),
    }
    Ok(1)
}

#[derive(Default)]
struct Parameters {
    slots: std::ops::Range<u16>,
    count: u16,
}

fn parameters(desc: &[u8], start: u16) -> Result<Parameters> {
    let mut r = Input(desc);
    if r.byte()? != b'(' {
        return Err("bad method descriptor".into());
    }
    let mut end = start;
    let mut count = 0;
    while r.0.first() != Some(&b')') {
        end += field_type(&mut r)?;
        count += 1;
        if end > 255 {
            return Err("too many argument slots".into());
        }
    }
    r.byte()?;
    if r.0 != b"V" {
        field_type(&mut r)?;
        r.finish()?;
    }
    Ok(Parameters {
        slots: start..end,
        count,
    })
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Site {
    Class,
    Field,
    Method,
    Component,
}

struct Class<'a> {
    pool: Pool<'a>,
    this: &'a [u8],
    hash: blake3::Hasher,
    local: bool,
    nested: bool,
}

// Fixed-width scalars, length-prefixed strings, counts for fixed lists, and
// 1=item / 0=end for lists where we omit entries. Attribute names tag payloads.
impl<'a> Class<'a> {
    fn byte(&mut self, value: u8) {
        self.hash.update(&[value]);
    }

    fn word(&mut self, value: u16) {
        self.hash.update(&value.to_be_bytes());
    }

    fn count(&mut self, r: &mut Input<'_>) -> Result<u16> {
        let n = r.word()?;
        self.word(n);
        Ok(n)
    }

    fn text(&mut self, bytes: &[u8]) {
        self.hash.update(&(bytes.len() as u64).to_be_bytes());
        self.hash.update(bytes);
    }

    fn name(&mut self, r: &mut Input<'_>, tag: u8) -> Result<()> {
        self.text(self.pool.name(r.word()?, tag)?);
        Ok(())
    }

    fn optional(&mut self, i: u16, tag: u8) -> Result<()> {
        self.byte(u8::from(i != 0));
        if i != 0 {
            self.text(self.pool.name(i, tag)?);
        }
        Ok(())
    }

    fn names(&mut self, r: &mut Input<'_>, tag: u8) -> Result<()> {
        for _ in 0..self.count(r)? {
            self.name(r, tag)?;
        }
        Ok(())
    }

    fn annotation(&mut self, r: &mut Input<'_>, depth: u8) -> Result<()> {
        self.name(r, UTF)?;
        for _ in 0..self.count(r)? {
            self.name(r, UTF)?;
            self.element(r, depth)?;
        }
        Ok(())
    }

    fn element(&mut self, r: &mut Input<'_>, depth: u8) -> Result<()> {
        if depth >= 64 {
            return Err("excessive annotation nesting".into());
        }
        let tag = r.byte()?;
        self.byte(tag);
        match tag {
            b'B' | b'C' | b'I' | b'S' | b'Z' | b'F' | b'J' | b'D' => {
                let kind = match tag {
                    b'F' => 4,
                    b'J' => 5,
                    b'D' => 6,
                    _ => 3,
                };
                self.text(self.pool.get(r.word()?, kind)?);
            }
            b's' | b'c' => self.name(r, UTF)?,
            b'e' => {
                self.name(r, UTF)?;
                self.name(r, UTF)?;
            }
            b'@' => self.annotation(r, depth + 1)?,
            b'[' => {
                for _ in 0..self.count(r)? {
                    self.element(r, depth + 1)?;
                }
            }
            _ => return Err(format!("unknown annotation element {tag}")),
        }
        Ok(())
    }

    fn annotations(&mut self, r: &mut Input<'_>, typed: bool) -> Result<()> {
        for _ in 0..self.count(r)? {
            if typed {
                // target_info and type_path contain offsets and ordinals only.
                let start = r.0;
                let size = match r.byte()? {
                    0x00 | 0x01 | 0x16 => 1,
                    0x10..=0x12 | 0x17 | 0x42..=0x46 => 2,
                    0x13..=0x15 => 0,
                    0x40 | 0x41 => r.word()? as usize * 6,
                    0x47..=0x4b => 3,
                    t => return Err(format!("unknown type annotation target {t}")),
                };
                r.take(size)?;
                for _ in 0..r.byte()? {
                    match (r.byte()?, r.byte()?) {
                        (0..=2, 0) | (3, _) => {}
                        _ => return Err("invalid type annotation path".into()),
                    }
                }
                self.text(&start[..start.len() - r.0.len()]);
            }
            self.annotation(r, 0)?;
        }
        Ok(())
    }

    fn module(&mut self, r: &mut Input<'_>) -> Result<()> {
        self.name(r, MODULE)?;
        self.word(r.word()?);
        self.optional(r.word()?, UTF)?;
        for _ in 0..self.count(r)? {
            // requires
            self.name(r, MODULE)?;
            self.word(r.word()?);
            self.optional(r.word()?, UTF)?;
        }
        for _ in 0..2 {
            // exports and opens
            for _ in 0..self.count(r)? {
                self.name(r, PACKAGE)?;
                self.word(r.word()?);
                self.names(r, MODULE)?;
            }
        }
        self.names(r, CLASS)?; // uses
        for _ in 0..self.count(r)? {
            // provides
            self.name(r, CLASS)?;
            self.names(r, CLASS)?;
        }
        Ok(())
    }

    fn attribute_tag(&mut self, name: &[u8]) {
        self.byte(1);
        self.text(name);
    }

    fn inner_classes(&mut self, r: &mut Input<'_>) -> Result<()> {
        for _ in 0..r.word()? {
            let inner = self.pool.name(r.word()?, CLASS)?;
            let outer = r.word()?;
            let simple = r.word()?;
            let flags = r.word()?;
            if outer == 0 || simple == 0 {
                // Old compilers predate EnclosingMethod.
                self.local |= inner == self.this;
                if outer != 0 {
                    self.pool.name(outer, CLASS)?;
                }
                if simple != 0 {
                    self.pool.name(simple, UTF)?;
                }
                continue;
            }
            let outer = self.pool.name(outer, CLASS)?;
            let simple = self.pool.name(simple, UTF)?;
            self.nested |= inner == self.this;
            // Ignore incidental references, e.g. MethodHandles.Lookup for a lambda. But javac remembers from any
            // class that a nested class is not static, even if that class itself now says otherwise.
            if outer == self.this || inner == self.this || flags & 8 == 0 {
                self.attribute_tag(b"InnerClasses");
                self.text(inner);
                self.text(outer);
                self.text(simple);
                self.word(flags);
            }
        }
        Ok(())
    }

    fn code(
        &mut self,
        r: &mut Input<'a>,
        slots: &std::ops::Range<u16>,
        locals: &mut Vec<(u16, &'a [u8])>,
    ) -> Result<()> {
        r.take(4)?; // max_stack, max_locals
        let code = r.sized()?;
        if !(1..=65535).contains(&code.0.len()) {
            return Err("bad Code length".into());
        }
        for _ in 0..r.word()? {
            r.take(6)?;
            let catch = r.word()?;
            if catch != 0 {
                self.pool.get(catch, CLASS)?;
            }
        }
        for _ in 0..r.word()? {
            let (name, mut data) = self.pool.attribute(r)?;
            match name {
                b"LocalVariableTable" | b"LocalVariableTypeTable" => {
                    for _ in 0..data.word()? {
                        let start = data.word()?;
                        data.word()?;
                        let var = self.pool.get(data.word()?, UTF)?;
                        self.pool.get(data.word()?, UTF)?;
                        let slot = data.word()?;
                        if name == b"LocalVariableTable" && start == 0 && slots.contains(&slot) {
                            locals.push((slot, var));
                        }
                    }
                }
                b"RuntimeVisibleTypeAnnotations" | b"RuntimeInvisibleTypeAnnotations" => {
                    // With -parameters ClassReader attaches these to the owning method.
                    self.attribute_tag(name);
                    self.annotations(&mut data, true)?;
                }
                b"LineNumberTable" | b"StackMapTable" | b"StackMap" | b"CharacterRangeTable" => {
                    continue
                }
                _ => {
                    return Err(format!(
                        "unsupported Code attribute {}",
                        String::from_utf8_lossy(name)
                    ))
                }
            }
            data.finish()?;
        }
        self.byte(0);
        Ok(())
    }

    fn attributes(&mut self, r: &mut Input<'a>, site: Site, params: Parameters) -> Result<u16> {
        let mut extra_flags = 0;
        let mut locals = Vec::new();
        let mut named = false;
        let mut source = None;
        for _ in 0..r.word()? {
            let (name, mut data) = self.pool.attribute(r)?;
            match (site, name) {
                (Site::Class, b"InnerClasses") => {
                    self.inner_classes(&mut data)?;
                    data.finish()?;
                    continue;
                }
                (Site::Class, b"SourceFile") => {
                    source = Some(self.pool.get(data.word()?, UTF)?);
                    data.finish()?;
                    continue;
                }
                // AspectJ's weaving instructions are consumed by ajc, not by
                // javac. List only known weaver attributes. A weaving build
                // cannot use this javac-only fingerprint.
                (
                    _,
                    b"org.aspectj.weaver.AjSynthetic"
                    | b"org.aspectj.weaver.EffectiveSignature"
                    | b"org.aspectj.weaver.MethodDeclarationLineNumber"
                    | b"org.aspectj.weaver.Advice"
                    | b"org.aspectj.weaver.Aspect"
                    | b"org.aspectj.weaver.Declare"
                    | b"org.aspectj.weaver.PointcutDeclaration"
                    | b"org.aspectj.weaver.SourceContext"
                    | b"org.aspectj.weaver.TypeMunger"
                    | b"org.aspectj.weaver.WeaverState"
                    | b"org.aspectj.weaver.WeaverVersion",
                ) => continue,
                (
                    Site::Class,
                    b"SourceDebugExtension" | b"BootstrapMethods" | b"NestHost" | b"NestMembers",
                ) => continue,
                _ => {}
            }
            self.attribute_tag(name);
            match (site, name) {
                (_, b"Signature") => self.name(&mut data, UTF)?,
                (_, b"Deprecated" | b"Annotation" | b"Enum" | b"Varargs") => {}
                (_, b"Synthetic") => extra_flags |= 0x1000,
                (Site::Method, b"Bridge") => extra_flags |= 0x40,
                (_, b"RuntimeVisibleAnnotations" | b"RuntimeInvisibleAnnotations") => {
                    self.annotations(&mut data, false)?
                }
                (_, b"RuntimeVisibleTypeAnnotations" | b"RuntimeInvisibleTypeAnnotations") => {
                    self.annotations(&mut data, true)?
                }
                (
                    Site::Method,
                    b"RuntimeVisibleParameterAnnotations" | b"RuntimeInvisibleParameterAnnotations",
                ) => {
                    let n = data.byte()?;
                    self.byte(n);
                    for _ in 0..n {
                        self.annotations(&mut data, false)?;
                    }
                }
                (Site::Method, b"AnnotationDefault") => self.element(&mut data, 0)?,
                (Site::Method, b"Exceptions") | (Site::Class, b"PermittedSubclasses") => {
                    self.names(&mut data, CLASS)?
                }
                (Site::Field, b"ConstantValue") => {
                    let index = data.word()?;
                    let (tag, raw) = self.pool.entry(index)?;
                    self.byte(tag);
                    match tag {
                        3..=6 => self.text(raw),
                        STRING => self.text(self.pool.name(index, STRING)?),
                        _ => return Err("invalid ConstantValue".into()),
                    }
                }
                (Site::Method, b"MethodParameters") => {
                    let n = data.byte()?;
                    self.byte(n);
                    named = u16::from(n) == params.count;
                    for _ in 0..n {
                        let i = data.word()?;
                        let flags = data.word()?;
                        self.optional(i, UTF)?;
                        self.word(flags);
                        // A zero name or a skipped synthetic/mandated entry may
                        // make javac fall back to the LVT for this parameter.
                        named &= i != 0 && flags & 0x9000 == 0;
                    }
                }
                (Site::Method, b"Code") => self.code(&mut data, &params.slots, &mut locals)?,
                (Site::Class, b"EnclosingMethod") => {
                    self.local = true;
                    self.name(&mut data, CLASS)?;
                    let i = data.word()?;
                    self.byte(u8::from(i != 0));
                    if i != 0 {
                        let mut pair = Input(self.pool.get(i, 12)?);
                        self.name(&mut pair, UTF)?;
                        self.name(&mut pair, UTF)?;
                    }
                }
                (Site::Class, b"Record") => {
                    for _ in 0..self.count(&mut data)? {
                        self.name(&mut data, UTF)?;
                        self.name(&mut data, UTF)?;
                        self.attributes(&mut data, Site::Component, Parameters::default())?;
                    }
                }
                (Site::Class, b"Module") => self.module(&mut data)?,
                (Site::Class, b"ModuleMainClass") => self.name(&mut data, CLASS)?,
                (Site::Class, b"ModulePackages") => self.names(&mut data, PACKAGE)?,
                (Site::Class, b"ModuleResolution") => self.word(data.word()?),
                (Site::Class, b"ModuleTarget") => self.optional(data.word()?, UTF)?,
                (Site::Class, b"ModuleHashes") => {
                    self.name(&mut data, UTF)?;
                    for _ in 0..self.count(&mut data)? {
                        self.name(&mut data, MODULE)?;
                        let n = data.word()?;
                        self.text(data.take(n as usize)?);
                    }
                }
                // An unknown format could hold indices whose values change at
                // fixed positions. Hashing its raw bytes would miss that change.
                _ => {
                    return Err(format!(
                        "unsupported attribute {}",
                        String::from_utf8_lossy(name)
                    ))
                }
            }
            data.finish()?;
        }
        // ClassReader sets AUXILIARY for a mismatched top-level .java file.
        if let Some(stem) = source.and_then(|s| s.strip_suffix(b".java")) {
            if !self.nested && self.this.rsplit(|&b| b == b'/').next() != Some(stem) {
                self.attribute_tag(b"SourceFile");
                self.text(stem);
            }
        }
        if !named {
            for (slot, var) in locals {
                self.attribute_tag(b"LocalVariableTable");
                self.word(slot);
                self.text(var);
            }
        }
        self.byte(0);
        Ok(extra_flags)
    }

    fn members(&mut self, r: &mut Input<'a>, site: Site) -> Result<()> {
        for _ in 0..r.word()? {
            let flags = r.word()?;
            let name = self.pool.get(r.word()?, UTF)?;
            let desc = self.pool.get(r.word()?, UTF)?;
            let method = site == Site::Method;
            let params = if method {
                parameters(desc, u16::from(flags & 8 == 0))?
            } else {
                let mut ty = Input(desc);
                field_type(&mut ty)?;
                ty.finish()?;
                Parameters::default()
            };
            // Parse even discarded members. Pre-1.5 files can mark them
            // synthetic with an attribute instead of an access flag.
            let saved = self.hash.clone();
            self.byte(1);
            self.word(flags);
            self.text(name);
            self.text(desc);
            let flags = flags | self.attributes(r, site, params)?;
            let bridge = method && flags & 0x40 != 0;
            let synthetic = flags & 0x1000 != 0 && !bridge;
            // assert can add a <clinit>. Private constructors still control
            // instantiability and private fields can hide inherited fields.
            if synthetic
                || (method && (name == b"<clinit>" || (flags & 2 != 0 && name != b"<init>")))
            {
                self.hash = saved;
            }
        }
        self.byte(0);
        Ok(())
    }
}

/// Returns None for anonymous and local classes, including old-style InnerClasses entries.
pub fn class_abi(bytes: &[u8]) -> Result<Option<Digest>> {
    let mut r = Input(bytes);
    if r.take(4)? != b"\xca\xfe\xba\xbe" {
        return Err("bad class file magic".into());
    }
    let minor = r.word()?;
    let major = r.word()?;
    if major < 45 || (major >= 56 && minor != 0 && minor != u16::MAX) {
        return Err("invalid class file version".into());
    }
    let pool = Pool::read(&mut r)?;
    let flags = r.word()?;
    let this = pool.name(r.word()?, CLASS)?;
    let mut c = Class {
        pool,
        this,
        hash: blake3::Hasher::new(),
        local: false,
        nested: false,
    };
    // Version and preview checks can turn a successful compile into an error.
    c.word(minor);
    c.word(major);
    c.word(flags);
    c.text(this);
    c.optional(r.word()?, CLASS)?;
    c.names(&mut r, CLASS)?;
    c.members(&mut r, Site::Field)?;
    c.members(&mut r, Site::Method)?;
    c.attributes(&mut r, Site::Class, Parameters::default())?;
    r.finish()?;
    Ok((!c.local).then(|| c.hash.finalize().into()))
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn archive(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>> {
    let jar = ZipArchive::new(Cursor::new(bytes)).map_err(error)?;
    // zip 2 stores the central directory in a map and silently merges duplicates.
    // Count the actual records so we never depend on which duplicate a reader picks.
    let mut cd = Input(
        bytes
            .get(jar.central_directory_start() as usize..)
            .ok_or("bad ZIP offset")?,
    );
    for name in jar.file_names() {
        let header = cd.take(46)?;
        if !header.starts_with(b"PK\x01\x02") {
            return Err("bad ZIP central directory".into());
        }
        let len = |i| u16::from_le_bytes([header[i], header[i + 1]]) as usize;
        if cd.take(len(28))? != name.as_bytes() {
            return Err("duplicate or ambiguously encoded ZIP entry".into());
        }
        cd.take(len(30) + len(32))?;
    }
    if cd.0.starts_with(b"PK\x01\x02") {
        return Err("duplicate ZIP entries".into());
    }
    Ok(jar)
}

fn read_entry(jar: &mut ZipArchive<Cursor<&[u8]>>, index: usize, buf: &mut Vec<u8>) -> Result<()> {
    let mut file = jar.by_index(index).map_err(error)?;
    let size = file.size();
    if size > 64 * 1024 * 1024 || !file.is_file() {
        return Err("unsupported jar entry".into());
    }
    buf.clear();
    Read::by_ref(&mut file)
        .take(size + 1)
        .read_to_end(buf)
        .map_err(error)?;
    if buf.len() as u64 != size {
        return Err("invalid jar entry size".into());
    }
    Ok(())
}

#[derive(Default)]
struct Entries(Vec<(String, Digest)>);

impl Entries {
    fn class(&mut self, name: String, bytes: &[u8]) -> Result<()> {
        if let Some(hash) = class_abi(bytes).map_err(|e| format!("{name}: {e}"))? {
            self.0.push((name, hash));
        }
        Ok(())
    }

    fn finish(mut self) -> Digest {
        self.0.sort_unstable();
        let mut hash = blake3::Hasher::new();
        for (name, digest) in self.0 {
            hash.update(&(name.len() as u64).to_be_bytes());
            hash.update(name.as_bytes());
            hash.update(&digest);
        }
        hash.finalize().into()
    }
}

fn is_class(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, e)| e.eq_ignore_ascii_case("class"))
}

const MANIFEST: &str = "META-INF/MANIFEST.MF";

/// Spring Boot 4's configuration processor reads these from dependencies.
fn is_read_by_processors(name: &str) -> bool {
    name.starts_with("META-INF/spring/configuration-metadata/")
}

// Only the main section controls class lookup. Its headers can wrap across lines.
// Returns the digest of those headers and the unfolded Class-Path value.
fn manifest(mut data: &[u8]) -> (Option<Digest>, Vec<u8>) {
    let mut headers = blake3::Hasher::new();
    let mut relevant = false;
    let mut class_path = Vec::new();
    let mut in_class_path = false;
    let mut keep = false;
    while !data.is_empty() {
        let end = data
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .unwrap_or(data.len());
        let (line, tail) = data.split_at(end);
        if line.is_empty() {
            break;
        }
        data = tail
            .strip_prefix(b"\r\n")
            .unwrap_or_else(|| tail.get(1..).unwrap_or_default());
        if !line.starts_with(b" ") {
            let key = line.split(|&b| b == b':').next().unwrap_or_default();
            in_class_path = key.eq_ignore_ascii_case(b"Class-Path");
            if in_class_path {
                class_path.extend_from_slice(line.get(key.len() + 1..).unwrap_or_default());
            }
            keep = in_class_path
                || key.eq_ignore_ascii_case(b"Multi-Release")
                || key.eq_ignore_ascii_case(b"Automatic-Module-Name");
        } else if in_class_path {
            class_path.extend_from_slice(&line[1..]);
        }
        if keep {
            headers.update(&(line.len() as u64).to_be_bytes());
            headers.update(line);
            relevant = true;
        }
    }
    (relevant.then(|| headers.finalize().into()), class_path)
}

/// Entries of the jar manifest's Class-Path header. javac also searches those files,
/// so the caller must track them: `jar_abi` covers the header itself, not what it names.
pub fn class_path(path: &Path) -> Result<Vec<String>> {
    let bytes = fs::read(path).map_err(error)?;
    let mut jar = archive(&bytes)?;
    let name = jar
        .file_names()
        .find(|n| n.eq_ignore_ascii_case(MANIFEST))
        .map(str::to_owned);
    let Some(i) = name.and_then(|n| jar.index_for_name(&n)) else {
        return Ok(Vec::new());
    };
    let mut buf = Vec::new();
    read_entry(&mut jar, i, &mut buf)?;
    let value = String::from_utf8(manifest(&buf).1).map_err(error)?;
    Ok(value.split_ascii_whitespace().map(str::to_owned).collect())
}

/// Hash all release variants, even ones not selected by the running JDK.
pub fn jar_abi(path: &Path) -> Result<Digest> {
    let bytes = fs::read(path).map_err(error)?;
    let jar = archive(&bytes)?;
    let files: Vec<_> = jar
        .file_names()
        .enumerate()
        .filter(|(_, name)| {
            is_class(name) || name.eq_ignore_ascii_case(MANIFEST) || is_read_by_processors(name)
        })
        .filter(|(_, name)| !name.ends_with('/'))
        .collect();
    // Each clone shares the ZIP directory and bytes but has an independent cursor.
    let workers = if files.len() < 512 {
        1
    } else {
        thread::available_parallelism().map_or(1, |n| n.get().min(4))
    };
    if workers == 1 {
        return Ok(jar_entries(jar.clone(), &files)?.finish());
    }
    thread::scope(|scope| {
        let mut jobs = Vec::new();
        for part in files.chunks(files.len().div_ceil(workers)) {
            let reader = jar.clone();
            jobs.push(
                thread::Builder::new()
                    .spawn_scoped(scope, move || jar_entries(reader, part))
                    .map_err(error)?,
            );
        }
        let mut entries = Entries::default();
        for job in jobs {
            entries
                .0
                .extend(job.join().map_err(|_| "jar reader failed")??.0);
        }
        Ok(entries.finish())
    })
}

fn jar_entries(mut jar: ZipArchive<Cursor<&[u8]>>, files: &[(usize, &str)]) -> Result<Entries> {
    let mut entries = Entries::default();
    let mut buf = Vec::new();
    for &(i, name) in files {
        read_entry(&mut jar, i, &mut buf)?;
        if name.eq_ignore_ascii_case(MANIFEST) {
            if let Some(digest) = manifest(&buf).0 {
                entries.0.push((name.to_owned(), digest));
            }
        } else if is_read_by_processors(name) {
            entries.0.push((name.to_owned(), *blake3::hash(&buf).as_bytes()));
        } else {
            if name.contains('\\') || name.split('/').any(|s| matches!(s, "" | "." | "..")) {
                return Err(format!("ambiguous jar path {name}"));
            }
            entries.class(name.to_owned(), &buf)?;
        }
    }
    Ok(entries)
}

/// Traverse without following links. The skip callback receives slash-separated paths.
pub fn dir_abi(path: &Path, skip: &dyn Fn(&str) -> bool) -> Result<Digest> {
    let mut entries = Entries::default();
    let mut stack = vec![(path.to_owned(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for file in fs::read_dir(&dir).map_err(error)? {
            let file = file.map_err(error)?;
            let part = file
                .file_name()
                .into_string()
                .map_err(|_| "non-Unicode path")?;
            let name = format!("{prefix}{part}");
            let ty = file.file_type().map_err(error)?;
            if ty.is_dir() {
                stack.push((file.path(), format!("{name}/")));
            } else if !skip(&name) {
                if !ty.is_file() || part.contains('\\') {
                    return Err(format!("unsupported path {name}"));
                }
                if is_class(&name) || is_read_by_processors(&name) {
                    let bytes = fs::read(file.path()).map_err(|e| format!("{name}: {e}"))?;
                    if is_class(&name) {
                        entries.class(name, &bytes)?;
                    } else {
                        entries.0.push((name, *blake3::hash(&bytes).as_bytes()));
                    }
                }
            }
        }
    }
    Ok(entries.finish())
}

const SERVICES: &str = "META-INF/services/";

/// Sorted names of the services a jar or directory configures.
pub fn service_names(path: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    if path.metadata().map_err(error)?.is_dir() {
        match fs::read_dir(path.join(SERVICES)) {
            Ok(files) => {
                for f in files {
                    let name = f.map_err(error)?.file_name();
                    names.push(name.into_string().map_err(|_| "non-Unicode path")?);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(error(e)),
        }
    } else {
        let bytes = fs::read(path).map_err(error)?;
        let jar = archive(&bytes)?;
        let found = jar.file_names().filter_map(|n| n.strip_prefix(SERVICES));
        names.extend(found.filter(|n| !n.is_empty() && !n.contains('/')).map(str::to_owned));
    }
    names.sort_unstable();
    Ok(names)
}

/// Read ServiceLoader configuration in declaration order, omitting comments and duplicates.
pub fn services(path: &Path, service: &str) -> Result<Vec<String>> {
    if service.is_empty() || service.contains(['/', '\\', ':']) || matches!(service, "." | "..") {
        return Err("invalid service name".into());
    }
    let name = format!("{SERVICES}{service}");
    let contents = if path.metadata().map_err(error)?.is_dir() {
        match fs::read(path.join(&name)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(error(e)),
        }
    } else {
        let bytes = fs::read(path).map_err(error)?;
        let mut jar = archive(&bytes)?;
        let Some(i) = jar.index_for_name(&name) else {
            return Ok(Vec::new());
        };
        let mut buf = Vec::new();
        read_entry(&mut jar, i, &mut buf)?;
        buf
    };
    let mut seen = std::collections::HashSet::new();
    let mut providers = Vec::new();
    for line in std::str::from_utf8(&contents)
        .map_err(error)?
        .split(['\n', '\r'])
    {
        let provider = line
            .split('#')
            .next()
            .unwrap_or_default()
            .trim_matches(|ch| ch <= ' ');
        if !provider.is_empty() && seen.insert(provider) {
            providers.push(provider.to_owned());
        }
    }
    Ok(providers)
}
