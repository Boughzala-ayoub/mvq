"""Regression tests from code review: each builds a tiny project with mvq in a way that once left wrong files.

python regress.py --mvq mvq.exe --repo MAVEN_REPO [--only name,name]      (needs mvn on PATH, JAVA_HOME, and the plugins in REPO)
"""
import argparse, concurrent.futures, hashlib, os, re, shutil, subprocess, sys, tempfile, threading, time, zipfile
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("--mvq", required=True); p.add_argument("--repo", required=True); p.add_argument("--only", default="")
p.add_argument("--jobs", type=int, default=3)
a = p.parse_args()
WORK = Path(tempfile.mkdtemp(prefix="mvq-regress-"))
JAVAC = Path(os.environ["JAVA_HOME"], "bin", "javac")
ENV = dict(os.environ, MVQ_HOME=str(WORK / "home"), MAVEN_OPTS="-Xmx256m")
LOMBOK = next(Path(a.repo, "org/projectlombok/lombok").glob("*/lombok-*[0-9].jar"), None)


def write(f, text):
    f.parent.mkdir(parents=True, exist_ok=True)
    f.write_text(text, encoding="utf-8", newline="\n")


class Project:
    def __init__(self, name, plugin="3.13.0", config="", deps=""):
        self.dir = WORK / name
        write(self.dir / "pom.xml", f"""<project xmlns="http://maven.apache.org/POM/4.0.0"><modelVersion>4.0.0</modelVersion>
<groupId>t</groupId><artifactId>{name}</artifactId><version>1</version>
<properties><maven.compiler.release>17</maven.compiler.release><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>
<dependencies>{deps}</dependencies>
<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>{plugin}</version><configuration>{config}</configuration></plugin></plugins></build>
</project>""")
        self.file("src/main/resources/x.txt", "x")

    def file(self, rel, text):
        write(self.dir / rel, text)

    def java(self, name, body):
        self.file(f"src/main/java/{name}.java", f"public class {name} {{ {body} }}\n")

    def rm(self, rel):
        (self.dir / rel).unlink()

    def build(self, *goals, exe=None, ok=True, cwd=None, env=ENV, **popen):
        cmd = [exe or a.mvq, *([] if os.environ.get("MVQ_ONLINE") else ["-o"]), "-B", f"-Dmaven.repo.local={a.repo}", *(goals or ["compile"])]
        r = subprocess.run(cmd, cwd=cwd or self.dir, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", **popen)
        if (r.returncode == 0) != ok:
            log = "\n".join(l for l in (r.stdout + r.stderr).splitlines() if "[ERROR]" in l or "[mvq]" in l)
            raise AssertionError(f"expected {'success' if ok else 'failure'} of {goals}\n{log[:1200] or (r.stdout + r.stderr)[-1200:]}")
        return r.stdout + r.stderr

    def clean_build(self):
        shutil.rmtree(self.dir / "target", ignore_errors=True)
        return self.build()

    def outputs(self, root=None):
        t = (root or self.dir) / "target"
        return {f.relative_to(t).as_posix(): hashlib.sha256(f.read_bytes()).hexdigest()[:12] for d in ("classes", "generated-sources") for f in sorted((t / d).rglob("*")) if f.is_file()}

    def same_as_clean(self):
        """What plain Maven makes of the same sources, from nothing."""
        copy = self.dir.with_name(self.dir.name + "-clean")
        shutil.rmtree(copy, ignore_errors=True)
        shutil.copytree(self.dir, copy, ignore=shutil.ignore_patterns("target"))
        self.build(exe=shutil.which("mvn"), cwd=copy)
        # Absolute paths in the pom point at the original's lib folder on purpose.
        assert self.outputs() == self.outputs(copy), f"mvq {self.outputs()}\nclean {self.outputs(copy)}"


def jar(path, sources, extra=(), stamp=None, base=None):
    """Compile {class: body} into a jar."""
    with tempfile.TemporaryDirectory(dir=WORK) as d:
        for n, b in sources.items():
            write(Path(d, "s", *n.split(".")).with_suffix(".java"), (f"package {n.rsplit('.', 1)[0]};" if "." in n else "") + f"public class {n.rsplit('.', 1)[-1]} {f'extends {base} ' if base else ''}{{ {b} }}")
        Path(d, "c").mkdir()
        if sources:
            subprocess.run([JAVAC, "--release", "17", "-d", Path(d, "c"), *Path(d, "s").rglob("*.java")], check=True, capture_output=True)
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = Path(d, "x.jar")
        with zipfile.ZipFile(tmp, "w", zipfile.ZIP_STORED) as z:
            for n, t in extra:
                z.writestr(zipfile.ZipInfo(n), t)
            for f in sorted(Path(d, "c").rglob("*.class")):
                z.writestr(zipfile.ZipInfo(f.relative_to(Path(d, "c")).as_posix()), f.read_bytes())
        shutil.copyfile(tmp, path)
    if stamp:
        os.utime(path, (stamp, stamp))


def system_dep(path, name="dep"):
    return f"<dependency><groupId>t</groupId><artifactId>{name}</artifactId><version>1</version><scope>system</scope><systemPath>{Path(path).as_posix()}</systemPath></dependency>"


def when_compiling(project, action):
    """Run `action` once Maven has decided to compile, before javac reads its inputs."""
    lst = project.dir / "target/maven-status/maven-compiler-plugin/compile/default-compile/inputFiles.lst"
    done = threading.Event()

    def watch():
        while not done.is_set():
            if lst.exists():
                return action()
            time.sleep(0.0005)
    t = threading.Thread(target=watch)
    t.start()
    return lambda: (done.set(), t.join())


def restored_status_files(plugin):
    q = Project("status-" + plugin.replace(".", "-"), plugin)
    q.java("A", ""); q.java("B", "static int val() { return 1; } static class Inner {}")
    q.build(); time.sleep(1)
    b = (q.dir / "src/main/java/B.java").read_text()
    q.rm("src/main/java/B.java"); q.build()
    q.file("src/main/java/B.java", b); assert "Restored" in q.build(), "expected a restore"
    q.rm("src/main/java/B.java"); q.java("A", "int x = B.val();")
    q.build(ok=False)
    q.java("A", ""); q.build(); q.same_as_clean()


def class_from_elsewhere():
    q = Project("elsewhere")
    q.java("A", ""); q.build()
    q.java("B", "int mine;"); q.build()
    q.rm("src/main/java/B.java")
    jar(WORK / "b.jar", {"B": "int theirs;"})
    with zipfile.ZipFile(WORK / "b.jar") as z:
        (q.dir / "src/main/resources/B.class").write_bytes(z.read("B.class"))
    q.clean_build(); q.same_as_clean()


def dependency_changes_meanwhile():
    lib = WORK / "lib-race/dep.jar"
    jar(lib, {"dep.C": 'public static final String V = "first";'}); jar(WORK / "other.jar", {"dep.C": 'public static final String V = "other";'})
    q = Project("race", deps=system_dep(lib))
    q.java("A", "String s = dep.C.V;")
    first = lib.read_bytes()
    stop = when_compiling(q, lambda: shutil.copyfile(WORK / "other.jar", lib))
    q.build(); stop()
    lib.write_bytes(first)
    q.clean_build(); q.same_as_clean()


def foreign_write_meanwhile():
    q = Project("ide")
    q.java("A", "")
    stop = when_compiling(q, lambda: write(q.dir / "target/classes/dep/Const.class", "not ours"))
    q.build(); stop()
    q.clean_build(); q.same_as_clean()


def same_size_and_time():
    lib = WORK / "lib-stamp/dep.jar"
    jar(lib, {"dep.C": 'public static final String V = "first";'}, stamp=1_700_000_000)
    size = lib.stat().st_size
    q = Project("stamp", deps=system_dep(lib))
    q.java("A", "String s = dep.C.V;")
    time.sleep(2.5); q.build(); q.build()
    jar(lib, {"dep.C": 'public static final String V = "other";'}, stamp=1_700_000_000)
    assert lib.stat().st_size == size
    time.sleep(2.5); q.clean_build(); q.same_as_clean()


def processor_service_appears():
    lib = WORK / "lib-service/lombok.jar"
    lib.parent.mkdir()
    with zipfile.ZipFile(LOMBOK) as z, zipfile.ZipFile(lib, "w") as out:
        for i in z.infolist():
            if not i.filename.startswith("META-INF/services/javax.annotation"):
                out.writestr(i, z.read(i))
    q = Project("service", deps=system_dep(lib, "lombok"))
    q.java("A", "@lombok.Getter int value;")
    q.build(); shutil.copyfile(LOMBOK, lib)
    q.clean_build(); q.same_as_clean()


def class_path_argument():
    lib = WORK / "lib-arg"
    q = Project("argument", config=f"<compilerArgs><arg>--class-path</arg><arg>{lib.as_posix()}</arg></compilerArgs>")
    q.java("A", "String s = C.V;")
    for v in ("first", "other"):
        jar(WORK / "arg.jar", {"C": f'public static final String V = "{v}";'})
        with zipfile.ZipFile(WORK / "arg.jar") as z:
            z.extractall(lib)
        q.clean_build()
    q.same_as_clean()


def generated_directory_as_source():
    q = Project("generated", "3.8.1", "<generatedSourcesDirectory>${basedir}/extra</generatedSourcesDirectory><compileSourceRoots><root>${basedir}/src/main/java</root><root>${basedir}/extra</root></compileSourceRoots>")
    q.java("A", "String s = Gen.V;")
    q.file("extra/Gen.java", 'public class Gen { public static final String V = "BEFORE"; }')
    q.build()
    q.file("extra/Gen.java", 'public class Gen { public static final String V = "AFTER"; }')
    q.java("A", "String s = Gen.V;"); q.build(); q.same_as_clean()


def processor_path_manifest():
    lib = WORK / "lib-manifest"
    jar(lib / "deps.jar", {}, [("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\r\nClass-Path: lombok.jar\r\n\r\n")])
    with zipfile.ZipFile(LOMBOK) as z, zipfile.ZipFile(lib / "annotations.jar", "w") as out:
        for i in z.infolist():
            if re.match(r"lombok/[\w$]+\.class$", i.filename):
                out.writestr(i, z.read(i))
    q = Project("manifest", config=f"<compilerArgs><arg>-processorpath</arg><arg>{(lib / 'deps.jar').as_posix()}</arg></compilerArgs>", deps=system_dep(lib / "annotations.jar", "lombok"))
    q.java("A", "@lombok.Getter int value;")
    q.build(); shutil.copyfile(LOMBOK, lib / "lombok.jar")
    q.clean_build(); q.same_as_clean()


def fork_only_settings_without_fork():
    q = Project("nofork", config="<maxmem>8</maxmem><compilerArgs><arg>-J-Xmx8m</arg><arg>-J-Dfile.encoding=ISO-8859-1</arg></compilerArgs>")
    q.file("pom.xml", (q.dir / "pom.xml").read_text().replace("<project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>", ""))
    q.java("A", 'String s = "\u00e9";'); q.build(); q.same_as_clean()


def forked_javac_reads_its_own_directory():
    config = "<fork>true</fork><compilerArgs><arg>-sourcepath</arg><arg>extra-src</arg></compilerArgs>"
    q = Project("forked", config=config)
    outer = WORK / "outer"
    for d, v in ((q.dir, 9), (outer, 1)):
        write(d / "extra-src/Hidden.java", f"public class Hidden {{ public static final int N = {v}; }}")
    q.java("A", "int n = Hidden.N;")
    q.build("-f", str(q.dir / "pom.xml"), "compile", cwd=outer); q.same_as_clean()


def forked_javac_settings():
    q = Project("jargs", config="<fork>true</fork><compilerArgs><arg>-J-Dfile.encoding=ISO-8859-1</arg></compilerArgs>")
    q.file("pom.xml", (q.dir / "pom.xml").read_text().replace("<project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>", ""))
    q.java("A", 'String s = "\u00e9";'); q.build(); q.same_as_clean()


def lombok_on_the_class_path():
    q = Project("getters", deps=system_dep(LOMBOK, "lombok"))
    q.java("A", "@lombok.Getter int value;")
    q.build(); out = q.build()
    assert "1 compile steps skipped" in out, out[-400:]
    q.java("A", "@lombok.Getter int value; @lombok.Setter int other;"); q.build()
    assert "1 compile steps skipped" in q.build(); q.same_as_clean()


def checker_reads_a_file():
    path = "<path><groupId>com.google.errorprone</groupId><artifactId>error_prone_core</artifactId><version>2.42.0</version></path>"
    flags = "-Xplugin:ErrorProne -XepOpt:CheckReturnValue:CheckAllMethods=true -XepOpt:CheckReturnValue:ApiExclusionList=excludes.txt -Xep:CheckReturnValue:ERROR"
    q = Project("checker", config=f"<annotationProcessorPaths>{path}</annotationProcessorPaths><compilerArgs><arg>-XDcompilePolicy=simple</arg><arg>--should-stop=ifError=FLOW</arg><arg>{flags}</arg></compilerArgs>")
    q.file(".mvn/jvm.config", "".join(f"--add-exports jdk.compiler/com.sun.tools.javac.{x}=ALL-UNNAMED\n" for x in ("api", "file", "main", "model", "parser", "processing", "tree", "util"))
           + "".join(f"--add-opens jdk.compiler/com.sun.tools.javac.{x}=ALL-UNNAMED\n" for x in ("code", "comp")))
    q.file("src/main/java/p/A.java", "package p; class A { int compute() { return 1; } void x() { compute(); } }")
    q.file("excludes.txt", "p.A#compute()\n")
    q.build(); assert "1 compile steps skipped" in q.build(), "expected caching with a listed checker"
    q.file("excludes.txt", "")
    shutil.rmtree(q.dir / "target"); q.build(ok=False)


def unknown_processor(name, service, config=""):
    """The build must say why it will not vouch for this step."""
    lib = WORK / f"lib-{name}/x.jar"
    code = "" if "lombok" in service else "public java.util.Set<String> getSupportedAnnotationTypes() { return java.util.Set.of(\"*\"); } public boolean process(java.util.Set<? extends javax.lang.model.element.TypeElement> a, javax.annotation.processing.RoundEnvironment r) { return false; }"
    jar(lib, {"custom.P": code}, [(f"META-INF/services/{service}", "custom.P\n")], base=None if "lombok" in service else "javax.annotation.processing.AbstractProcessor")
    q = Project(name, config=config, deps=system_dep(lib) + system_dep(LOMBOK, "lombok"))
    q.java("A", "")
    out = q.build()
    assert "not known to be safe: custom.P" in out, out[-500:]
    assert "0 compile steps skipped" in q.clean_build(); q.same_as_clean()


def spring_metadata_from_elsewhere():
    jar(WORK / "ext.jar", {"dep.Ext": ""})
    q = Project("spring-merge", deps=system_dep(WORK / "ext.jar") + system_dep(next(Path(a.repo, "org/springframework/boot/spring-boot-configuration-processor").glob("*/*[0-9].jar")), "spring"))
    q.file("src/main/java/org/springframework/boot/context/properties/ConfigurationProperties.java",
           'package org.springframework.boot.context.properties; public @interface ConfigurationProperties { String prefix() default ""; String value() default ""; }')
    q.file("src/main/java/A.java", '@org.springframework.boot.context.properties.ConfigurationProperties(prefix = "a") public class A { private int x; public int getX() { return x; } public void setX(int v) { x = v; } }')
    for name in ("external.flag", "external.other"):
        q.file("src/main/resources/META-INF/spring-configuration-metadata.json", f'{{"groups":[],"hints":[],"properties":[{{"name":"{name}","type":"java.lang.String","sourceType":"dep.Ext"}}]}}')
        q.clean_build()
        assert name in (q.dir / "target/classes/META-INF/spring-configuration-metadata.json").read_text(), "test setup: nothing was merged"
    q.same_as_clean(); assert "1 compile steps skipped" in q.build()
    q.rm("src/main/resources/META-INF/spring-configuration-metadata.json"); q.clean_build(); q.same_as_clean()


def ide_replaces_what_javac_wrote(action, name):
    q = Project(name)
    q.java("A", "int mine;"); q.java("Zz", " ".join(f"int f{i}() {{ return {i}; }}" for i in range(4000)))
    jar(WORK / f"{name}.jar", {"A": "int theirs;"})
    with zipfile.ZipFile(WORK / f"{name}.jar") as z:
        theirs = z.read("A.class")
    target, status = q.dir / "target/classes/A.class", q.dir / "target/classes/Zz.class"
    done = threading.Event()

    def watch():
        while not done.is_set():
            try:
                if status.exists() and target.stat().st_size:
                    return target.write_bytes(theirs) if action == "replace" else target.unlink()
            except OSError:
                pass
            time.sleep(0.0002)
    t = threading.Thread(target=watch); t.start()
    out = q.build(); done.set(); t.join()
    assert "something other than javac" in out, "not noticed, or the test was too slow: " + out[-300:]
    q.clean_build(); q.same_as_clean()


def test_compiler_argument_names_a_file():
    q = Project("testargs", config="<testCompilerArgument>-Aopt=listed.txt</testCompilerArgument>")
    q.java("A", ""); q.file("src/test/java/T.java", "class T {}"); q.file("listed.txt", "1")
    q.build("test-compile"); assert "2 compile steps skipped" in q.build("test-compile")
    q.file("listed.txt", "2")
    assert "1 compile steps skipped, 1 compiled" in q.build("test-compile")


def restore_without_resources():
    q = Project("noresources"); shutil.rmtree(q.dir / "src/main/resources"); q.java("A", "")
    q.build(); assert "1 compile steps skipped" in q.clean_build(); q.same_as_clean()


def worker_holds_no_foreign_pipe():
    if os.name != "nt":
        return
    q = Project("handles"); q.java("A", "")
    env = dict(ENV, MVQ_HOME=str(WORK / "home-handles"))  # so that this build starts the worker
    r, w = os.pipe(); os.set_inheritable(w, True)
    q.build(env=env, close_fds=False); os.close(w)
    closed = threading.Event(); threading.Thread(target=lambda: (os.read(r, 1), closed.set()), daemon=True).start()
    ok = closed.wait(10)
    subprocess.run([a.mvq, ":stop"], env=env, capture_output=True)
    assert ok, "the worker keeps a pipe open that it inherited"


TESTS = {
    "worker holds no foreign pipe": worker_holds_no_foreign_pipe,
    "restore without resources": restore_without_resources,
    "IDE replaces a class": lambda: ide_replaces_what_javac_wrote("replace", "ide-replace"),
    "IDE deletes a class": lambda: ide_replaces_what_javac_wrote("delete", "ide-delete"),
    "test compiler argument names a file": test_compiler_argument_names_a_file,
    "checker reads a file": checker_reads_a_file, "spring metadata from elsewhere": spring_metadata_from_elsewhere,
    "unknown processor, last flag counts": lambda: unknown_processor("lastflag", "javax.annotation.processing.Processor", "<proc>none</proc><compilerArgs><arg>-proc:full</arg></compilerArgs>"),
    "unknown processor extension": lambda: unknown_processor("extension", "lombok.javac.JavacASTVisitor"),
    "lombok on the class path": lombok_on_the_class_path,
    "fork: ignored settings": fork_only_settings_without_fork, "fork: directory": forked_javac_reads_its_own_directory, "fork: settings": forked_javac_settings,
    **{f"status files {v}": (lambda v=v: restored_status_files(v)) for v in ("3.8.1", "3.13.0", "3.16.0")},
    "class from elsewhere": class_from_elsewhere, "dependency changes meanwhile": dependency_changes_meanwhile,
    "foreign write meanwhile": foreign_write_meanwhile, "same size and time": same_size_and_time,
    "processor service appears": processor_service_appears, "class path argument": class_path_argument,
    "generated directory as source": generated_directory_as_source, "processor path manifest": processor_path_manifest,
}


def run(name):
    t = time.time()
    try:
        TESTS[name]()
        print(f"ok     {name} ({time.time() - t:.0f} s)", flush=True)
        return True
    except Exception as e:
        print(f"FAILED {name}: {type(e).__name__} {e}", flush=True)
        return False


with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
    bad = list(pool.map(run, [n for n in TESTS if not a.only or any(o in n for o in a.only.split(","))])).count(False)
subprocess.run([a.mvq, ":stop"], env=ENV, capture_output=True)
if bad:
    print("kept", WORK)
else:
    shutil.rmtree(WORK, ignore_errors=True)
sys.exit(bad > 0)
