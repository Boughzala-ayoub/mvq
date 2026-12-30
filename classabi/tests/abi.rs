use classabi::{class_abi, dir_abi, jar_abi, services, Digest};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use zip::write::SimpleFileOptions;

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("classabi-{}-{name}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const EMPTY: &str = "public class Api {}";
const BASE: &str = "public class Api { public int f(int x) { return x; } }";
const COMPLEX: &str = r#"
    @Retention(RetentionPolicy.RUNTIME)
    @interface A {
        boolean z(); byte b(); short s(); char c(); int i(); long j();
        float f(); double d(); String str(); Class<?> type(); RetentionPolicy e();
        Nested n(); int[] a();
    }
    @interface Nested { String value(); }
    @A(z=true,b=1,s=2,c='3',i=4,j=5L,f=6.0f,d=7.5,str="a\0😀",type=String.class,
       e=RetentionPolicy.CLASS,n=@Nested("one"),a={1,2,3})
    public class Api {
        public static final long BIG = -987654321012L;
        public static final double REAL = 1.2345;
        public <T extends Number> List<T> f(long a, double b, T c) { return null; }
    }
"#;

// Each pair lives in its own package, so javac compiles a whole column at once.
const SAME: &[(&str, &str, &str)] = &[
    ("body", BASE, "public class Api { public int f(int x) { return x * 2; } }"),
    ("literal", BASE, r#"public class Api { public int f(int x) { System.out.println("hi"); return x; } }"#),
    ("lambda", BASE, "public class Api { public int f(int x) { Runnable r = () -> f(x); r.run(); return x; } }"),
    ("anonymous", BASE, "public class Api { public int f(int x) { Object o = new Object() {}; return x; } }"),
    ("local", BASE, "public class Api { public int f(int x) { class Local {} return x; } }"),
    ("assertion", BASE, "public class Api { public int f(int x) { assert x > 1; return x; } }"),
    ("helper", BASE, "public class Api { private static void extra() {} public int f(int x) { return x; } }"),
    ("comments", BASE, "/* header */\n\npublic class Api {\n public int f(int x) {\n return x; } }"),
    ("variable", "public class Api { int f() { int x=2; return x; } }",
                 "public class Api { int f() { int y=2; return y; } }"),
    ("switching", "public class Api { enum E { A,B } int f(E e) { return 1; } }",
                  "public class Api { enum E { A,B } int f(E e) { return switch(e) { case A -> 1; case B -> 2; }; } }"),
    ("pool", COMPLEX, COMPLEX),
];

const DIFFERENT: &[(&str, &str, &str)] = &[
    ("constant", "public class Api { public static final int V=1; }", "public class Api { public static final int V=2; }"),
    ("stringvalue", r#"public class Api { public static final String V="a\0😀"; }"#,
                    r#"public class Api { public static final String V="a\0😁"; }"#),
    ("param", BASE, "public class Api { public int f(int y) { return y; } }"),
    ("wide", "public class Api { static void f(double a, long[] b, long c, int last) {} }",
             "public class Api { static void f(double a, long[] b, long c, int renamed) {} }"),
    ("add", EMPTY, "public class Api { public void added() {} }"),
    ("removed", "public class Api { int gone; }", EMPTY),
    ("order", "public class Api { public int a,b; }", "public class Api { public int b,a; }"),
    ("methodorder", "public class Api { void a() {} void b() {} }", "public class Api { void b() {} void a() {} }"),
    ("result", BASE, "public class Api { public long f(int x) { return x; } }"),
    ("generic", "public class Api { List<String> items; }", "public class Api { List<Integer> items; }"),
    ("throwscase", BASE, "public class Api { public int f(int x) throws java.io.IOException { return x; } }"),
    ("deprecated", EMPTY, "@Deprecated public class Api {}"),
    ("runtime", "@Retention(RetentionPolicy.RUNTIME) @interface A {} public class Api {}",
                "@Retention(RetentionPolicy.RUNTIME) @interface A {} @A public class Api {}"),
    ("retention", "@interface A {} public class Api {}", "@interface A {} @A public class Api {}"),
    ("method", "@interface A { int value(); } public class Api { @A(1) void f() {} }",
               "@interface A { int value(); } public class Api { @A(2) void f() {} }"),
    ("field", "@interface A {} public class Api { int i; }", "@interface A {} public class Api { @A int i; }"),
    ("paramanno", "@interface A {} public class Api { void f(int x) {} }",
                  "@interface A {} public class Api { void f(@A int x) {} }"),
    ("typeuse", "@Target(ElementType.TYPE_USE) @interface A {} public class Api { List<String> v; }",
                "@Target(ElementType.TYPE_USE) @interface A {} public class Api { List<@A String> v; }"),
    ("typecode", "@Target(ElementType.TYPE_USE) @interface A {} public class Api { Object f(Object x) { return (String)x; } }",
                 "@Target(ElementType.TYPE_USE) @interface A {} public class Api { Object f(Object x) { return (@A String)x; } }"),
    ("component", "@Target(ElementType.RECORD_COMPONENT) @interface A {} public record Api(int i) {}",
                  "@Target(ElementType.RECORD_COMPONENT) @interface A {} public record Api(@A int i) {}"),
    ("defaults", "public @interface Api { int[] value() default {1,2}; }", "public @interface Api { int[] value() default {1,3}; }"),
    ("hiding", "class Super { public int v; } public class Api extends Super {}",
               "class Super { public int v; } public class Api extends Super { private int v; }"),
    ("permits", "public sealed class Api permits A {} final class A extends Api {}",
                "public sealed class Api permits A,B {} final class A extends Api {} final class B extends Api {}"),
    ("recordcase", "public record Api(int x) {}", "public record Api(int y) {}"),
    ("parent", EMPTY, "public class Api extends ArrayList<String> {}"),
    ("implemented", EMPTY, "public class Api implements java.io.Serializable {}"),
    ("inner", "public class Api { public class N {} }", "public class Api { private class N {} }"),
    ("foreigninner", "public class Api { Object f() { return null; } } class O { class I {} }",
                     "public class Api { Object f() { return O.I.class; } } class O { class I {} }"),
];

fn javac(dir: &Path, files: &[String], flags: &[&str]) -> PathBuf {
    let out = dir.join("classes");
    let output = Command::new("javac")
        .current_dir(dir)
        .args([
            "-J-Xmx192m",
            "-proc:none",
            "-encoding",
            "UTF-8",
            "-d",
            "classes",
        ])
        .args(flags)
        .args(files)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    out
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[derive(Default)]
struct Fixture {
    classes: BTreeMap<String, Vec<u8>>,
    packages: BTreeMap<String, Digest>,
}

fn build(after: bool) -> Fixture {
    let dir = Temp::new(if after { "after" } else { "before" });
    let mut files = Vec::new();
    for &(pkg, a, b) in SAME.iter().chain(DIFFERENT) {
        let mut src = if after { b.to_owned() } else { a.to_owned() };
        if after && pkg == "pool" {
            src = src.replace(
                "return null;",
                r#"System.out.println("other literal"); return null;"#,
            );
        }
        let file = format!("{pkg}/Api.java");
        write(
            &dir.0.join(&file),
            format!("package {pkg}; import java.util.*; import java.lang.annotation.*;\n{src}"),
        );
        files.push(file);
    }
    for (file, a, b) in [
        (
            "module-info.java",
            "module m { exports body; }",
            "module m { exports body; requires java.sql; }",
        ),
        (
            "pkg/package-info.java",
            "@pkg.Mark(1) package pkg;",
            "@pkg.Mark(2) package pkg;",
        ),
        (
            "pkg/Mark.java",
            "package pkg; public @interface Mark { int value(); }",
            "package pkg; public @interface Mark { int value(); }",
        ),
    ] {
        write(&dir.0.join(file), if after { b } else { a });
        files.push(file.into());
    }
    let out = javac(&dir.0, &files, &["-g"]);
    let mut result = Fixture::default();
    for &(pkg, _, _) in SAME.iter().chain(DIFFERENT) {
        let path = out.join(pkg);
        result
            .packages
            .insert(pkg.into(), dir_abi(&path, &|_| false).unwrap());
        result
            .classes
            .insert(pkg.into(), fs::read(path.join("Api.class")).unwrap());
    }
    for name in [
        "module-info",
        "pkg/package-info",
        "anonymous/Api$1",
        "local/Api$1Local",
    ] {
        let path = out.join(format!("{name}.class"));
        if path.exists() {
            result.classes.insert(name.into(), fs::read(path).unwrap());
        }
    }
    result
}

fn fixtures() -> &'static (Fixture, Fixture) {
    static FIXTURES: OnceLock<(Fixture, Fixture)> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let mut pair = (build(false), build(true));
        for (fixture, lines, parameter) in [
            (&mut pair.0, "-g:none", "x"),
            (&mut pair.1, "-g:lines", "y"),
        ] {
            let dir = Temp::new("param");
            write(
                &dir.0.join("Lines.java"),
                "public class Lines { int f() { return 3; } }",
            );
            write(
                &dir.0.join("Named.java"),
                format!("public class Named {{ void f(int {parameter}) {{}} }}"),
            );
            let out = javac(
                &dir.0,
                &["Lines.java".into(), "Named.java".into()],
                &["-parameters", lines],
            );
            for name in ["Lines", "Named"] {
                fixture.classes.insert(
                    name.into(),
                    fs::read(out.join(format!("{name}.class"))).unwrap(),
                );
            }
        }
        pair
    })
}

fn digest(f: &Fixture, name: &str) -> Digest {
    class_abi(&f.classes[name]).unwrap().unwrap()
}

#[test]
fn implementation_edits() {
    let (a, b) = fixtures();
    for &(name, _, _) in SAME {
        assert_eq!(digest(a, name), digest(b, name), "{name}");
        assert_eq!(a.packages[name], b.packages[name], "{name} package");
    }
    assert_eq!(digest(a, "Lines"), digest(b, "Lines"));
    for name in ["anonymous/Api$1", "local/Api$1Local"] {
        assert_eq!(class_abi(&b.classes[name]), Ok(None));
    }
}

#[test]
fn declarations_and_metadata() {
    let (a, b) = fixtures();
    for &(name, _, _) in DIFFERENT {
        assert_ne!(digest(a, name), digest(b, name), "{name}");
        assert_ne!(a.packages[name], b.packages[name], "{name} package");
    }
    for name in ["module-info", "pkg/package-info", "Named"] {
        assert_ne!(digest(a, name), digest(b, name), "{name}");
    }
}

#[test]
fn malformed_input() {
    let (a, _) = fixtures();
    for name in ["pool", "component", "module-info", "typeuse"] {
        let mut bytes = a.classes[name].clone();
        for end in 0..bytes.len() {
            assert!(
                class_abi(&bytes[..end]).is_err(),
                "{name} truncated at {end}"
            );
        }
        let mut seed = 12345u32;
        for _ in 0..1500 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = seed as usize % bytes.len();
            let mask = 1 << (seed >> 29);
            bytes[n] ^= mask;
            let _ = class_abi(&bytes);
            bytes[n] ^= mask;
        }
    }
    let mut bytes = a.classes["body"].clone();
    let i = bytes.windows(10).position(|w| w == b"SourceFile").unwrap();
    bytes[i] = b'X';
    assert!(class_abi(&bytes).is_err());
}

fn zip_data(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, contents) in files {
        z.start_file(name, SimpleFileOptions::default()).unwrap();
        z.write_all(contents).unwrap();
    }
    z.finish().unwrap().into_inner()
}

#[test]
fn jar_and_directory() {
    let (a, b) = fixtures();
    let temp = Temp::new("archive");
    let root = temp.0.join("dir");
    let jar = temp.0.join("dep.jar");
    let files: &[(&str, &[u8])] = &[
        ("pool/Api.class", &a.classes["pool"]),
        ("pkg/package-info.class", &a.classes["pkg/package-info"]),
        ("module-info.class", &a.classes["module-info"]),
        ("META-INF/versions/17/pool/Api.class", &b.classes["pool"]),
        (
            "META-INF/services/ex.Service",
            b"# providers\r\n ex.A  # x\nex.A\nex.B\n",
        ),
        ("README", b"unrelated"),
    ];
    fs::create_dir_all(root.join("empty")).unwrap();
    for &(name, data) in files.iter().rev() {
        write(&root.join(name), data);
    }
    write(&jar, zip_data(files));
    let original = jar_abi(&jar).unwrap();
    assert_eq!(dir_abi(&root, &|_| false).unwrap(), original);
    for path in [&jar, &root] {
        assert_eq!(services(path, "ex.Service").unwrap(), ["ex.A", "ex.B"]);
        assert!(services(path, "ex.Missing").unwrap().is_empty());
        assert!(services(path, "../bad").is_err());
    }
    write(&root.join("README"), b"changed");
    write(&root.join("body/Api.class"), &a.classes["body"]);
    assert_ne!(dir_abi(&root, &|_| false).unwrap(), original);
    assert_eq!(
        dir_abi(&root, &|s| s == "body/Api.class").unwrap(),
        original
    );
    write(&root.join("body/Api.class"), b"bad");
    assert!(dir_abi(&root, &|_| false).is_err());
    assert!(dir_abi(&root.join("missing"), &|_| false).is_err());
    let mut changed = files.to_vec();
    changed[3].1 = &b.classes["result"];
    write(&jar, zip_data(&changed));
    assert_ne!(jar_abi(&jar).unwrap(), original);
    let mut changed = files.to_vec();
    changed.push((
        "META-INF/MANIFEST.MF",
        b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n\r\n",
    ));
    write(&jar, zip_data(&changed));
    assert_ne!(jar_abi(&jar).unwrap(), original);
    let mut changed = files.to_vec();
    changed[0].0 = "Pool/Api.class";
    write(&jar, zip_data(&changed));
    assert_ne!(jar_abi(&jar).unwrap(), original);
}

#[test]
fn duplicate_jar_entries() {
    let (a, _) = fixtures();
    let temp = Temp::new("duplicate");
    let jar = temp.0.join("dupe.jar");
    let mut bytes = zip_data(&[
        ("A.class", &a.classes["body"]),
        ("B.class", &a.classes["pool"]),
    ]);
    while let Some(i) = bytes.windows(7).position(|s| s == b"B.class") {
        bytes[i] = b'A';
    }
    write(&jar, bytes);
    assert!(jar_abi(&jar).unwrap_err().contains("duplicate"));
}

#[test]
fn class_versions_and_annotation_constants() {
    let (a, _) = fixtures();
    let mut bytes = a.classes["body"].clone();
    let normal = digest(a, "body");
    for version in [[0, 3, 0, 45], [0xff, 0xff, 0, 65], [0, 0, 0, 71]] {
        bytes[4..8].copy_from_slice(&version);
        assert_ne!(class_abi(&bytes).unwrap().unwrap(), normal);
    }
    // A constant can change in place, leaving every index in the file intact.
    for data in [
        b"one".as_slice(),
        &(-987654321012i64).to_be_bytes(),
        &1.2345_f64.to_be_bytes(),
        &6.0_f32.to_be_bytes(),
        &7.5_f64.to_be_bytes(),
    ] {
        let mut bytes = a.classes["pool"].clone();
        let i = bytes.windows(data.len()).position(|s| s == data).unwrap();
        bytes[i + data.len() - 1] ^= 1;
        assert_ne!(class_abi(&bytes).unwrap().unwrap(), digest(a, "pool"));
    }
}

#[test]
fn manifest_headers() {
    let temp = Temp::new("manifest");
    let jar = temp.0.join("headers.jar");
    let digest = |manifest: &[u8]| {
        write(&jar, zip_data(&[("META-INF/MANIFEST.MF", manifest)]));
        jar_abi(&jar)
    };
    let plain = digest(b"Manifest-Version: 1.0\r\n\r\n").unwrap();
    assert_eq!(
        plain,
        digest(b"Created-By: dev\n\nName: x\nMulti-Release: true\n").unwrap()
    );
    assert_ne!(plain, digest(b"Multi-Release: true\r\n\r\n").unwrap());
    assert_ne!(
        digest(b"Automatic-Module-Name: foo.\n a\n").unwrap(),
        digest(b"Automatic-Module-Name: foo.\n b\n").unwrap()
    );
    digest(b"Class-Path: a.jar lib\r\n /b.jar\r\nCreated-By: x\r\n\r\nClass-Path: no.jar\r\n").unwrap();
    assert_eq!(classabi::class_path(&jar).unwrap(), ["a.jar", "lib/b.jar"]);
    assert_ne!(digest(b"Class-Path: a.jar\n").unwrap(), digest(b"Class-Path: b.jar\n").unwrap());
}

#[test]
fn parallel_archive_order() {
    let (a, _) = fixtures();
    let temp = Temp::new("ordered");
    let jar = temp.0.join("many.jar");
    let names: Vec<_> = (0..520).map(|i| format!("p{i}/Api.class")).collect();
    let mut files: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), a.classes["body"].as_slice()))
        .collect();
    write(&jar, zip_data(&files));
    let ordered = jar_abi(&jar).unwrap();
    files.reverse();
    write(&jar, zip_data(&files));
    assert_eq!(ordered, jar_abi(&jar).unwrap());
    files[500].1 = &a.classes["constant"];
    write(&jar, zip_data(&files));
    assert_ne!(ordered, jar_abi(&jar).unwrap());
}
