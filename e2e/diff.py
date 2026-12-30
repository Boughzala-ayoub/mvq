#!/usr/bin/env python3
"""Adversarial differential e2e for mvq.

Copy A is built with the tool under test. Copy B is stock Maven
`clean <goal>` from scratch. Success/failure, SHA-256 of every file
under target/classes, target/test-classes, and generated sources must
match. Nothing is normalised.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import random
import shutil
import subprocess
import sys
import tempfile
import time
import traceback
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

# --- machine / SPEC paths ---------------------------------------------------

STOCK_MVN = Path(shutil.which("mvn") or "mvn")
SHARED_REPO = Path(os.environ.get("MVQ_M2_REPO") or Path.home() / ".m2/repository")
JAVAC = Path(shutil.which("javac", path=str(Path(os.environ.get("JAVA_HOME", ""), "bin"))) or "javac")
MODULES = ("core", "api", "util", "service", "app")
COMPARE_ROOTS = (
    "target/classes",
    "target/test-classes",
    "target/generated-sources",
    "target/generated-test-sources",
)
LOMBOK_VERSION = "1.18.38"
PROC_GID = "e2e.mvq"
PROC_AID = "mirror-proc"
PROC_VER = "1.0.0"
MAVEN_TIMEOUT = 180

# Failed compiles leave incomplete trees. Compare files only when both succeed.
# Stated here so the skip is not silent normalisation of outputs.


def log(msg: str) -> None:
    sys.stdout.write(msg + "\n")
    sys.stdout.flush()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8", newline="\n")


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def is_stock_tool(tool: Path) -> bool:
    try:
        resolved = tool.resolve()
    except OSError:
        resolved = tool
    stock = STOCK_MVN.resolve()
    if resolved == stock:
        return True
    name = tool.name.lower()
    return name in ("mvn", "mvn.cmd", "mvn.bat")


def tool_argv(tool: Path) -> list[str]:
    if tool.suffix.lower() == ".py":
        return [sys.executable, str(tool)]
    return [str(tool)]


def run_cmd(
    argv: list[str],
    cwd: Path,
    timeout: int = MAVEN_TIMEOUT,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["MAVEN_OPTS"] = "-Xmx256m -XX:+UseSerialGC -Dfile.encoding=UTF-8"
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )


# --- private local repo (junction farm; install must not pollute shared) ---

def _junction(dst: Path, src: Path) -> None:
    if dst.exists() or dst.is_symlink():
        return
    if os.name == "nt":
        r = subprocess.run(
            ["cmd", "/c", "mklink", "/J", str(dst), str(src)],
            capture_output=True,
            text=True,
        )
        if r.returncode != 0:
            shutil.copytree(src, dst)
    else:
        os.symlink(src, dst, target_is_directory=True)


def prepare_repo(shared: Path, private: Path) -> None:
    private.mkdir(parents=True, exist_ok=True)
    for child in shared.iterdir():
        dest = private / child.name
        if child.name == "e2e":
            if child.is_dir() and not dest.exists():
                shutil.copytree(child, dest)
            continue
        if child.is_dir():
            _junction(dest, child)
        elif not dest.exists():
            shutil.copy2(child, dest)


def install_processor(repo: Path, jar_path: Path) -> None:
    dest = repo / "e2e" / "mvq" / PROC_AID / PROC_VER
    dest.mkdir(parents=True, exist_ok=True)
    shutil.copy2(jar_path, dest / f"{PROC_AID}-{PROC_VER}.jar")
    write_text(
        dest / f"{PROC_AID}-{PROC_VER}.pom",
        f"""<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>{PROC_GID}</groupId>
  <artifactId>{PROC_AID}</artifactId>
  <version>{PROC_VER}</version>
</project>
""",
    )


# --- custom annotation processor (reads Seed.class bytes through Filer) -----

PROCESSOR_SRC = r"""
package e2e.proc;

import java.io.InputStream;
import java.io.Writer;
import java.security.MessageDigest;
import java.util.Set;
import javax.annotation.processing.AbstractProcessor;
import javax.annotation.processing.RoundEnvironment;
import javax.annotation.processing.SupportedAnnotationTypes;
import javax.annotation.processing.SupportedSourceVersion;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import javax.tools.Diagnostic;
import javax.tools.FileObject;
import javax.tools.StandardLocation;

@SupportedAnnotationTypes("e2e.core.Mirror")
@SupportedSourceVersion(SourceVersion.RELEASE_21)
public final class MirrorProcessor extends AbstractProcessor {
    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
        if (roundEnv.processingOver() || annotations.isEmpty()) {
            return false;
        }
        try {
            FileObject fo = processingEnv.getFiler().getResource(
                    StandardLocation.CLASS_PATH, "", "e2e/core/Seed.class");
            byte[] data;
            try (InputStream in = fo.openInputStream()) {
                data = in.readAllBytes();
            }
            String hex = toHex(MessageDigest.getInstance("SHA-256").digest(data));
            try (Writer w = processingEnv.getFiler()
                    .createSourceFile("e2e.service.SeedDigest").openWriter()) {
                w.write("package e2e.service;\n");
                w.write("public final class SeedDigest {\n");
                w.write("  private SeedDigest() {}\n");
                w.write("  public static String hex() { return \"" + hex + "\"; }\n");
                w.write("}\n");
            }
        } catch (Exception e) {
            processingEnv.getMessager().printMessage(
                    Diagnostic.Kind.ERROR, "mirror processor: " + e);
        }
        return true;
    }

    private static String toHex(byte[] d) {
        StringBuilder sb = new StringBuilder(d.length * 2);
        for (byte b : d) {
            sb.append(String.format("%02x", b));
        }
        return sb.toString();
    }
}
"""

PROCESSOR_SERVICE = "e2e.proc.MirrorProcessor\n"


def build_processor(work: Path) -> Path:
    src_dir = work / "proc-src"
    cls_dir = work / "proc-cls"
    src = src_dir / "e2e" / "proc" / "MirrorProcessor.java"
    write_text(src, PROCESSOR_SRC)
    cls_dir.mkdir(parents=True, exist_ok=True)
    javac = str(JAVAC if JAVAC.exists() else "javac")
    r = subprocess.run(
        [javac, "--release", "21", "-d", str(cls_dir), str(src)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if r.returncode != 0:
        raise RuntimeError("processor javac failed:\n" + r.stdout + r.stderr)
    svc = cls_dir / "META-INF" / "services" / "javax.annotation.processing.Processor"
    write_text(svc, PROCESSOR_SERVICE)
    jar_path = work / "mirror-proc.jar"
    with zipfile.ZipFile(jar_path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        for dirpath, _, files in os.walk(cls_dir):
            for fn in files:
                p = Path(dirpath) / fn
                z.write(p, p.relative_to(cls_dir).as_posix())
    return jar_path


# --- sample project ---------------------------------------------------------

def parent_pom(
    modules: tuple[str, ...] = MODULES,
    release: str = "21",
    slf4j: str = "1.7.36",
    extra_compiler: str = "",
) -> str:
    mods = "\n".join(f"    <module>{m}</module>" for m in modules)
    return f"""<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>e2e.mvq</groupId>
  <artifactId>sample-parent</artifactId>
  <version>1.0.0</version>
  <packaging>pom</packaging>
  <modules>
{mods}
  </modules>
  <properties>
    <maven.compiler.release>{release}</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
    <slf4j.version>{slf4j}</slf4j.version>
    <lombok.version>{LOMBOK_VERSION}</lombok.version>
  </properties>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>e2e.mvq</groupId>
        <artifactId>core</artifactId>
        <version>1.0.0</version>
      </dependency>
      <dependency>
        <groupId>e2e.mvq</groupId>
        <artifactId>api</artifactId>
        <version>1.0.0</version>
      </dependency>
      <dependency>
        <groupId>e2e.mvq</groupId>
        <artifactId>util</artifactId>
        <version>1.0.0</version>
      </dependency>
      <dependency>
        <groupId>e2e.mvq</groupId>
        <artifactId>service</artifactId>
        <version>1.0.0</version>
      </dependency>
      <dependency>
        <groupId>org.slf4j</groupId>
        <artifactId>slf4j-api</artifactId>
        <version>${{slf4j.version}}</version>
      </dependency>
      <dependency>
        <groupId>org.projectlombok</groupId>
        <artifactId>lombok</artifactId>
        <version>${{lombok.version}}</version>
      </dependency>
      <dependency>
        <groupId>org.junit.jupiter</groupId>
        <artifactId>junit-jupiter-api</artifactId>
        <version>5.14.5</version>
      </dependency>
      <dependency>
        <groupId>org.ow2.asm</groupId>
        <artifactId>asm</artifactId>
        <version>9.7</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <build>
    <pluginManagement>
      <plugins>
        <plugin>
          <artifactId>maven-clean-plugin</artifactId>
          <version>3.5.0</version>
        </plugin>
        <plugin>
          <artifactId>maven-resources-plugin</artifactId>
          <version>3.3.1</version>
        </plugin>
        <plugin>
          <artifactId>maven-compiler-plugin</artifactId>
          <version>3.13.0</version>
          <configuration>
            <release>${{maven.compiler.release}}</release>
            {extra_compiler}
          </configuration>
        </plugin>
        <plugin>
          <artifactId>maven-jar-plugin</artifactId>
          <version>3.4.1</version>
        </plugin>
        <plugin>
          <artifactId>maven-install-plugin</artifactId>
          <version>3.1.2</version>
        </plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"""


CORE_POM = """<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>e2e.mvq</groupId>
    <artifactId>sample-parent</artifactId>
    <version>1.0.0</version>
  </parent>
  <artifactId>core</artifactId>
  <dependencies>
    <dependency>
      <groupId>org.slf4j</groupId>
      <artifactId>slf4j-api</artifactId>
    </dependency>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter-api</artifactId>
      <scope>test</scope>
    </dependency>
  </dependencies>
</project>
"""

API_POM = """<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>e2e.mvq</groupId>
    <artifactId>sample-parent</artifactId>
    <version>1.0.0</version>
  </parent>
  <artifactId>api</artifactId>
  <dependencies>
    <dependency>
      <groupId>e2e.mvq</groupId>
      <artifactId>core</artifactId>
    </dependency>
  </dependencies>
</project>
"""

UTIL_POM = f"""<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>e2e.mvq</groupId>
    <artifactId>sample-parent</artifactId>
    <version>1.0.0</version>
  </parent>
  <artifactId>util</artifactId>
  <dependencies>
    <dependency>
      <groupId>e2e.mvq</groupId>
      <artifactId>core</artifactId>
    </dependency>
    <dependency>
      <groupId>org.projectlombok</groupId>
      <artifactId>lombok</artifactId>
      <scope>provided</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-compiler-plugin</artifactId>
        <configuration>
          <annotationProcessorPaths>
            <path>
              <groupId>org.projectlombok</groupId>
              <artifactId>lombok</artifactId>
              <version>{LOMBOK_VERSION}</version>
            </path>
          </annotationProcessorPaths>
        </configuration>
      </plugin>
    </plugins>
  </build>
</project>
"""

SERVICE_POM = f"""<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>e2e.mvq</groupId>
    <artifactId>sample-parent</artifactId>
    <version>1.0.0</version>
  </parent>
  <artifactId>service</artifactId>
  <dependencies>
    <dependency>
      <groupId>e2e.mvq</groupId>
      <artifactId>api</artifactId>
    </dependency>
    <dependency>
      <groupId>e2e.mvq</groupId>
      <artifactId>util</artifactId>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-compiler-plugin</artifactId>
        <configuration>
          <annotationProcessorPaths>
            <path>
              <groupId>{PROC_GID}</groupId>
              <artifactId>{PROC_AID}</artifactId>
              <version>{PROC_VER}</version>
            </path>
          </annotationProcessorPaths>
        </configuration>
      </plugin>
    </plugins>
  </build>
</project>
"""

APP_POM = """<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>e2e.mvq</groupId>
    <artifactId>sample-parent</artifactId>
    <version>1.0.0</version>
  </parent>
  <artifactId>app</artifactId>
  <dependencies>
    <dependency>
      <groupId>e2e.mvq</groupId>
      <artifactId>service</artifactId>
    </dependency>
    <dependency>
      <groupId>org.ow2.asm</groupId>
      <artifactId>asm</artifactId>
    </dependency>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter-api</artifactId>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-compiler-plugin</artifactId>
        <configuration>
          <parameters>true</parameters>
        </configuration>
      </plugin>
      <plugin>
        <groupId>org.codehaus.mojo</groupId>
        <artifactId>exec-maven-plugin</artifactId>
        <version>3.8.0</version>
        <executions>
          <execution>
            <id>weave-app</id>
            <phase>process-classes</phase>
            <goals>
              <goal>java</goal>
            </goals>
            <configuration>
              <mainClass>e2e.app.Weave</mainClass>
            </configuration>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
</project>
"""

JAVA_FILES = {
    "core/src/main/java/e2e/core/Const.java": """\
package e2e.core;
public final class Const {
  public static final int N = 7;
  public static final String TAG = "core";
  private Const() {}
}
""",
    "core/src/main/java/e2e/core/Seed.java": """\
package e2e.core;
public final class Seed {
  public int value() { return 1; }
}
""",
    "core/src/main/java/e2e/core/Mark.java": """\
package e2e.core;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.TYPE)
public @interface Mark { String value(); }
""",
    "core/src/main/java/e2e/core/Mirror.java": """\
package e2e.core;
import java.lang.annotation.*;
@Retention(RetentionPolicy.CLASS)
@Target(ElementType.TYPE)
public @interface Mirror {}
""",
    "core/src/main/java/e2e/core/Mode.java": """\
package e2e.core;
public enum Mode { FAST, SAFE }
""",
    "core/src/main/java/e2e/core/Shape.java": """\
package e2e.core;
public sealed interface Shape permits Circle, Rect {}
""",
    "core/src/main/java/e2e/core/Circle.java": """\
package e2e.core;
public record Circle(double r) implements Shape {}
""",
    "core/src/main/java/e2e/core/Rect.java": """\
package e2e.core;
public record Rect(double w, double h) implements Shape {}
""",
    "core/src/main/java/e2e/core/Base.java": """\
package e2e.core;
public class Base {
  protected int value = 1;
  public int read() { return value; }
}
""",
    "core/src/main/java/e2e/core/Hidden.java": """\
package e2e.core;
class Hidden {
  static int secret() { return 42; }
}
""",
    "core/src/main/java/e2e/core/Flag.java": """\
package e2e.core;
@Mark("v1")
public final class Flag {
  public static String id() { return "flag"; }
}
""",
    "core/src/main/java/e2e/core/Nested.java": """\
package e2e.core;
public final class Nested {
  public static final class Inner {
    public int id() { return 3; }
  }
  public Inner inner() { return new Inner(); }
}
""",
    "core/src/main/java/e2e/core/Areas.java": """\
package e2e.core;
public final class Areas {
  private Areas() {}
  public static double of(Shape s) {
    if (s instanceof Circle c) return Math.PI * c.r() * c.r();
    if (s instanceof Rect r) return r.w() * r.h();
    throw new IllegalArgumentException();
  }
}
""",
    "core/src/main/java/e2e/core/Logs.java": """\
package e2e.core;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
public final class Logs {
  private static final Logger LOG = LoggerFactory.getLogger(Logs.class);
  private Logs() {}
  public static String name() { return LOG.getName(); }
}
""",
    "core/src/main/java/e2e/core/alpha/AlphaThing.java": """\
package e2e.core.alpha;
public final class AlphaThing {
  public int id() { return 1; }
}
""",
    "core/src/main/java/e2e/core/alpha/Token.java": """\
package e2e.core.alpha;
public final class Token {
  public String text() { return "alpha"; }
}
""",
    "core/src/main/java/e2e/core/beta/BetaThing.java": """\
package e2e.core.beta;
public final class BetaThing {
  public int id() { return 2; }
}
""",
    "core/src/test/java/e2e/core/HiddenTest.java": """\
package e2e.core;
import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.assertEquals;
public class HiddenTest {
  @Test
  public void secretIsVisibleInsidePackage() {
    assertEquals(42, Hidden.secret());
  }
}
""",
    "core/src/main/resources/core.txt": "core-resource-v1\n",
    "api/src/main/java/e2e/api/Child.java": """\
package e2e.api;
import e2e.core.Base;
public class Child extends Base {
  public int childRead() { return value; }
}
""",
    "api/src/main/java/e2e/api/Box.java": """\
package e2e.api;
public interface Box<T> {
  T get();
  default String label() { return "box:" + get(); }
}
""",
    "api/src/main/java/e2e/api/Show.java": """\
package e2e.api;
public final class Show {
  private Show() {}
  public static String show(long x) { return "long:" + x; }
}
""",
    "api/src/main/java/e2e/api/Names.java": """\
package e2e.api;
public final class Names {
  private Names() {}
  public static int add(int left, int right) { return left + right; }
}
""",
    "api/src/main/java/e2e/api/ApiFactory.java": """\
package e2e.api;
public final class ApiFactory {
  private ApiFactory() {}
  public static Box<String> named(String s) {
    return new Box<String>() {
      public String get() { return s; }
    };
  }
  public static final class Inner {
    public int id() { return 1; }
  }
}
""",
    "api/src/main/java/e2e/api/Greeter.java": """\
package e2e.api;
public final class Greeter {
  private Greeter() {}
  public static String hi() { return "hi"; }
}
""",
    "util/src/main/java/e2e/util/Util.java": """\
package e2e.util;
import e2e.core.alpha.*;
import e2e.core.beta.*;
import static e2e.core.Const.N;
import static e2e.core.Const.TAG;
public final class Util {
  private Util() {}
  public static String describe() {
    AlphaThing a = new AlphaThing();
    BetaThing b = new BetaThing();
    return TAG + ":" + N + ":" + a.id() + ":" + b.id();
  }
}
""",
    "util/src/main/java/e2e/util/Sugar.java": """\
package e2e.util;
import lombok.Getter;
@Getter
public class Sugar {
  private final String name;
  public Sugar(String name) { this.name = name; }
}
""",
    "service/src/main/java/e2e/service/Mirrored.java": """\
package e2e.service;
import e2e.core.Mirror;
@Mirror
public final class Mirrored {}
""",
    "service/src/main/java/e2e/service/Service.java": """\
package e2e.service;
import e2e.api.Child;
import e2e.api.Greeter;
import e2e.api.Show;
import e2e.core.Const;
import e2e.core.Mode;
import e2e.core.Seed;
import e2e.util.Sugar;
import e2e.util.Util;
public final class Service {
  private Service() {}
  public static int inlined() { return Const.N; }
  public static String showOne() { return Show.show(1); }
  public static int modeCost(Mode m) {
    return switch (m) {
      case FAST -> 1;
      case SAFE -> Const.N;
    };
  }
  public static int childValue() { return new Child().childRead(); }
  public static String greet() { return Greeter.hi(); }
  public static String all() {
    Sugar s = new Sugar("x");
    return Util.describe() + ":" + s.getName() + ":" + new Seed().value()
        + ":" + SeedDigest.hex();
  }
}
""",
    "app/src/main/java/e2e/app/App.java": """\
package e2e.app;
import e2e.service.Service;
public final class App {
  private App() {}
  public static String run(String input) {
    return Service.all() + ":" + Service.inlined() + ":" + input;
  }
}
""",
    "app/src/main/java/e2e/app/Weave.java": """\
package e2e.app;
import java.nio.file.Files;
import java.nio.file.Path;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.Opcodes;
public final class Weave {
  private Weave() {}
  public static void main(String[] args) throws Exception {
    Path cls = Path.of("target/classes/e2e/app/App.class");
    byte[] bytes = Files.readAllBytes(cls);
    ClassReader cr = new ClassReader(bytes);
    ClassWriter cw = new ClassWriter(0);
    final boolean[] found = {false};
    cr.accept(new ClassVisitor(Opcodes.ASM9, cw) {
      @Override
      public FieldVisitor visitField(int acc, String name, String desc,
          String sig, Object val) {
        if ("MVQ_WEAVE".equals(name)) found[0] = true;
        return super.visitField(acc, name, desc, sig, val);
      }
      @Override
      public void visitEnd() {
        if (!found[0]) {
          super.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC
              | Opcodes.ACC_FINAL, "MVQ_WEAVE", "I", null, 1);
        }
        super.visitEnd();
      }
    }, 0);
    if (!found[0]) {
      Files.write(cls, cw.toByteArray());
    }
  }
}
""",
    "app/src/test/java/e2e/app/AppTest.java": """\
package e2e.app;
import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.assertTrue;
public class AppTest {
  @Test
  public void runMentionsInput() {
    assertTrue(App.run("z").contains("z"));
  }
}
""",
    "app/src/main/resources/app.properties": "app=v1\n",
}


def generate_project(root: Path) -> None:
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    write_text(root / "pom.xml", parent_pom())
    write_text(root / "core" / "pom.xml", CORE_POM)
    write_text(root / "api" / "pom.xml", API_POM)
    write_text(root / "util" / "pom.xml", UTIL_POM)
    write_text(root / "service" / "pom.xml", SERVICE_POM)
    write_text(root / "app" / "pom.xml", APP_POM)
    for rel, text in JAVA_FILES.items():
        write_text(root / rel, text)


def copy_project(src: Path, dst: Path) -> None:
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(src, dst)


# --- hashing / snapshots ----------------------------------------------------

def iter_source_files(root: Path):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d != "target"]
        for fn in filenames:
            yield Path(dirpath) / fn


def hash_sources(root: Path) -> str:
    h = hashlib.sha256()
    files = sorted(iter_source_files(root), key=lambda p: p.relative_to(root).as_posix())
    for p in files:
        rel = p.relative_to(root).as_posix()
        h.update(rel.encode("utf-8"))
        h.update(b"\0")
        h.update(p.read_bytes())
        h.update(b"\0")
    return h.hexdigest()


def snapshot_outputs(root: Path, modules: tuple[str, ...] | None = None) -> dict[str, str]:
    files: dict[str, str] = {}
    use = modules if modules is not None else MODULES
    for mod in use:
        for relroot in COMPARE_ROOTS:
            base = root / mod / relroot
            if not base.exists():
                continue
            for dirpath, _, filenames in os.walk(base):
                for fn in filenames:
                    p = Path(dirpath) / fn
                    rel = p.relative_to(root).as_posix()
                    files[rel] = sha256_file(p)
    return files


def diff_maps(a: dict[str, str], b: dict[str, str]) -> list[str]:
    lines = []
    keys = sorted(set(a) | set(b))
    for k in keys:
        if k not in a:
            lines.append(f"only-oracle {k} {b[k]}")
        elif k not in b:
            lines.append(f"only-tool   {k} {a[k]}")
        elif a[k] != b[k]:
            lines.append(f"hash-diff   {k} tool={a[k]} oracle={b[k]}")
    return lines


def also_make_modules(project: Path, selected: str) -> tuple[str, ...]:
    # Small fixed graph: core <- api, core <- util, api+util <- service, service <- app
    deps = {
        "core": (),
        "api": ("core",),
        "util": ("core",),
        "service": ("api", "util", "core"),
        "app": ("service", "api", "util", "core"),
    }
    need = {selected}
    stack = [selected]
    while stack:
        m = stack.pop()
        for d in deps.get(m, ()):
            if d not in need:
                need.add(d)
                stack.append(d)
    return tuple(m for m in MODULES if m in need)


# --- maven / tool runner ----------------------------------------------------

class OracleCache:
    def __init__(self) -> None:
        self._ok: dict[str, tuple[bool, dict[str, str], str]] = {}

    def get(self, key: str):
        return self._ok.get(key)

    def put(self, key: str, value: tuple[bool, dict[str, str], str]) -> None:
        self._ok[key] = value


def maven_base(repo: Path) -> list[str]:
    return [
        *([] if os.environ.get("MVQ_ONLINE") else ["-o"]),
        "-B",
        f"-Dmaven.repo.local={repo}",
        "-DskipTests",
    ]


def invoke_build(
    tool: Path,
    project: Path,
    repo: Path,
    goal_args: list[str],
) -> tuple[bool, str]:
    argv = tool_argv(tool) + maven_base(repo) + goal_args
    try:
        r = run_cmd(argv, project)
    except subprocess.TimeoutExpired as e:
        return False, f"timeout: {e}"
    out = (r.stdout or "") + (r.stderr or "")
    return r.returncode == 0, out


def oracle_build(
    project_src: Path,
    work: Path,
    repo: Path,
    goal_args: list[str],
    cache: OracleCache,
    compare_modules: tuple[str, ...] | None,
) -> tuple[bool, dict[str, str], str]:
    key = hash_sources(project_src) + "|" + " ".join(goal_args)
    hit = cache.get(key)
    if hit is not None:
        return hit
    oracle_dir = work / "oracle-scratch"
    copy_project(project_src, oracle_dir)
    if goal_args == ["clean"] or (len(goal_args) == 1 and goal_args[0] == "clean"):
        clean_args = ["clean"]
    elif "clean" in goal_args:
        clean_args = list(goal_args)
    else:
        clean_args = ["clean"] + list(goal_args)
    ok, out = invoke_build(STOCK_MVN, oracle_dir, repo, clean_args)
    snap = snapshot_outputs(oracle_dir, compare_modules) if ok else {}
    result = (ok, snap, out)
    cache.put(key, result)
    return result


# --- edits ------------------------------------------------------------------

def edit_body(root: Path) -> None:
    p = root / "core/src/main/java/e2e/core/Seed.java"
    write_text(p, read_text(p).replace("return 1;", "return 11;"))


def edit_constant(root: Path) -> None:
    p = root / "core/src/main/java/e2e/core/Const.java"
    write_text(p, read_text(p).replace("N = 7;", "N = 8;"))


def edit_param_rename(root: Path) -> None:
    p = root / "api/src/main/java/e2e/api/Names.java"
    write_text(p, read_text(p).replace("int left", "int lhs").replace("left +", "lhs +"))


def edit_annotation(root: Path) -> None:
    p = root / "core/src/main/java/e2e/core/Flag.java"
    write_text(p, read_text(p).replace('@Mark("v1")', '@Mark("v2")'))


def edit_hide_field(root: Path) -> None:
    p = root / "api/src/main/java/e2e/api/Child.java"
    write_text(
        p,
        """\
package e2e.api;
import e2e.core.Base;
public class Child extends Base {
  private int value = 9;
  public int childRead() { return value; }
}
""",
    )


def edit_overload(root: Path) -> None:
    p = root / "api/src/main/java/e2e/api/Show.java"
    write_text(
        p,
        """\
package e2e.api;
public final class Show {
  private Show() {}
  public static String show(long x) { return "long:" + x; }
  public static String show(int x) { return "int:" + x; }
}
""",
    )


def edit_wildcard_ambiguous(root: Path) -> None:
    write_text(
        root / "core/src/main/java/e2e/core/beta/Token.java",
        """\
package e2e.core.beta;
public final class Token {
  public String text() { return "beta"; }
}
""",
    )
    p = root / "util/src/main/java/e2e/util/Util.java"
    text = read_text(p)
    if "Token t" not in text:
        text = text.replace(
            "    BetaThing b = new BetaThing();\n",
            "    BetaThing b = new BetaThing();\n    Token t = new Token();\n",
        )
        write_text(p, text)


def edit_wildcard_fix(root: Path) -> None:
    tok = root / "core/src/main/java/e2e/core/beta/Token.java"
    if tok.exists():
        tok.unlink()
    p = root / "util/src/main/java/e2e/util/Util.java"
    text = read_text(p).replace("    Token t = new Token();\n", "")
    write_text(p, text)


def edit_delete_used(root: Path) -> None:
    p = root / "api/src/main/java/e2e/api/Greeter.java"
    if p.exists():
        p.unlink()


def edit_restore_used(root: Path) -> None:
    write_text(root / "api/src/main/java/e2e/api/Greeter.java", JAVA_FILES[
        "api/src/main/java/e2e/api/Greeter.java"
    ])


def edit_mid_error(root: Path) -> None:
    p = root / "api/src/main/java/e2e/api/Greeter.java"
    write_text(p, "package e2e.api;\npublic final class Greeter { this is not java }\n")


def edit_mid_fix(root: Path) -> None:
    edit_restore_used(root)


def edit_same_size_mtime(root: Path) -> None:
    p = root / "core/src/main/java/e2e/core/Seed.java"
    st = p.stat()
    data = p.read_bytes()
    new = data.replace(b"return 1;", b"return 2;")
    if new == data:
        new = data.replace(b"return 11;", b"return 12;")
    if len(new) != len(data):
        raise RuntimeError("same-size edit failed to keep length")
    p.write_bytes(new)
    os.utime(p, ns=(st.st_atime_ns, st.st_mtime_ns))


def edit_touch(root: Path) -> None:
    p = root / "core/src/main/java/e2e/core/Const.java"
    os.utime(p, None)


def edit_delete_one_target(root: Path) -> None:
    t = root / "core" / "target"
    if t.exists():
        shutil.rmtree(t)


def edit_delete_class(root: Path) -> None:
    p = root / "core/target/classes/e2e/core/Seed.class"
    if p.exists():
        p.unlink()


def edit_corrupt_class(root: Path) -> None:
    p = root / "service/target/classes/e2e/service/Service.class"
    if p.exists():
        p.write_bytes(b"\x00\x01not-a-class-file")


def edit_ide_overwrite(root: Path) -> None:
    # Plant a stale Seed.class compiled from a different body.
    stale_dir = root / ".ide-stale"
    if stale_dir.exists():
        shutil.rmtree(stale_dir)
    src = stale_dir / "Seed.java"
    write_text(
        src,
        "package e2e.core;\npublic final class Seed { public int value() { return 99; } }\n",
    )
    cls_dir = stale_dir / "cls"
    cls_dir.mkdir()
    javac = str(JAVAC if JAVAC.exists() else "javac")
    r = subprocess.run(
        [javac, "--release", "21", "-d", str(cls_dir), str(src)],
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        raise RuntimeError("ide stale javac failed: " + r.stderr)
    dest = root / "core/target/classes/e2e/core/Seed.class"
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(cls_dir / "e2e/core/Seed.class", dest)
    shutil.rmtree(stale_dir)


def edit_compiler_release(root: Path) -> None:
    p = root / "pom.xml"
    write_text(p, read_text(p).replace(
        "<maven.compiler.release>21</maven.compiler.release>",
        "<maven.compiler.release>17</maven.compiler.release>",
    ))


def edit_parameters_off(root: Path) -> None:
    p = root / "app/pom.xml"
    write_text(p, read_text(p).replace(
        "<parameters>true</parameters>",
        "<parameters>false</parameters>",
    ))


def edit_dep_version(root: Path) -> None:
    p = root / "pom.xml"
    write_text(p, read_text(p).replace(
        "<slf4j.version>1.7.36</slf4j.version>",
        "<slf4j.version>2.0.20</slf4j.version>",
    ))


def edit_module_order(root: Path) -> None:
    write_text(root / "pom.xml", parent_pom(modules=("core", "util", "api", "service", "app")))


def snapshot_sources(root: Path) -> dict[str, bytes]:
    out = {}
    for p in iter_source_files(root):
        out[p.relative_to(root).as_posix()] = p.read_bytes()
    return out


def restore_sources(root: Path, snap: dict[str, bytes]) -> None:
    current = {p.relative_to(root).as_posix() for p in iter_source_files(root)}
    for rel in current - set(snap):
        (root / rel).unlink()
    for rel, data in snap.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


# --- scenario runner --------------------------------------------------------

class StepFail(Exception):
    def __init__(self, message: str, keep: Path | None = None):
        super().__init__(message)
        self.keep = keep


class GroupCtx:
    def __init__(
        self,
        name: str,
        tool: Path,
        work: Path,
        repo: Path,
        cache: OracleCache,
        stock_mode: bool,
    ):
        self.name = name
        self.tool = tool
        self.work = work
        self.repo = repo
        self.cache = cache
        self.stock_mode = stock_mode
        self.a = work / "A"
        self.b_src = work / "Bsrc"
        self.failures: list[str] = []
        self.stock_diffs: list[str] = []
        self.steps_run = 0

    def setup_pair(self) -> None:
        template = self.work / "template"
        generate_project(template)
        copy_project(template, self.a)
        copy_project(template, self.b_src)

    def apply_both(self, fn) -> None:
        fn(self.a)
        fn(self.b_src)

    def apply_tool_tree(self, fn) -> None:
        fn(self.a)

    def run_step(
        self,
        step_name: str,
        goal_args: list[str],
        compare_modules: tuple[str, ...] | None = None,
        extra_tool_first: list[str] | None = None,
    ) -> None:
        self.steps_run += 1
        t0 = time.perf_counter()
        if extra_tool_first:
            invoke_build(STOCK_MVN, self.a, self.repo, extra_tool_first)
        tool_ok, tool_out = invoke_build(self.tool, self.a, self.repo, goal_args)
        ora_ok, ora_snap, ora_out = oracle_build(
            self.b_src, self.work, self.repo, goal_args, self.cache, compare_modules
        )
        elapsed = time.perf_counter() - t0
        status = "OK"
        detail = ""
        mismatch = False
        if tool_ok != ora_ok:
            mismatch = True
            detail = (
                f"success mismatch tool={tool_ok} oracle={ora_ok}\n"
                f"--- tool ---\n{tool_out[-2500:]}\n--- oracle ---\n{ora_out[-2500:]}"
            )
        elif tool_ok and ora_ok:
            tool_snap = snapshot_outputs(self.a, compare_modules)
            diffs = diff_maps(tool_snap, ora_snap)
            if diffs:
                mismatch = True
                detail = "differing files:\n" + "\n".join(diffs)
        if mismatch:
            label = "stock differs from clean" if self.stock_mode else "FAIL"
            status = label
            msg = (
                f"{label}: group={self.name} step={step_name}\n{detail}\n"
                f"kept: {self.work}"
            )
            if self.stock_mode:
                self.stock_diffs.append(msg)
                # Resync A so later stock steps are not polluted by this miss.
                # mvq runs never take this path: a real miss must keep failing.
                if goal_args == ["clean"]:
                    invoke_build(STOCK_MVN, self.a, self.repo, ["clean"])
                else:
                    invoke_build(STOCK_MVN, self.a, self.repo, ["clean"] + list(goal_args))
            else:
                self.failures.append(msg)
        log(f"{self.name:12} {self.steps_run:02d} {step_name:42} {elapsed:6.2f}s  {status}")
        if mismatch:
            log(detail)


def group_sources(ctx: GroupCtx) -> None:
    ctx.setup_pair()
    ctx.run_step("baseline compile", ["compile"])
    ctx.apply_both(edit_body)
    ctx.run_step("body edit Seed.value", ["compile"])
    ctx.apply_both(edit_constant)
    ctx.run_step("constant change Const.N", ["compile"])
    ctx.apply_both(edit_param_rename)
    ctx.run_step("parameter rename Names.add", ["compile"])
    ctx.apply_both(edit_annotation)
    ctx.run_step("annotation value Mark v1 to v2", ["compile"])
    ctx.apply_both(edit_hide_field)
    ctx.run_step("private field hides inherited", ["compile"])
    ctx.apply_both(edit_overload)
    ctx.run_step("overload changes resolution", ["compile"])
    state_a = snapshot_sources(ctx.a)
    ctx.run_step("state A after overload", ["compile"])
    ctx.apply_both(edit_constant)
    ctx.run_step("state B constant again", ["compile"])
    def restore(root: Path) -> None:
        restore_sources(root, state_a)
    ctx.apply_both(restore)
    ctx.run_step("revert to state A", ["compile"])


def group_breakfix(ctx: GroupCtx) -> None:
    ctx.setup_pair()
    ctx.run_step("baseline compile", ["compile"])
    ctx.apply_both(edit_wildcard_ambiguous)
    ctx.run_step("wildcard import ambiguous", ["compile"])
    ctx.apply_both(edit_wildcard_fix)
    ctx.run_step("fix wildcard ambiguity", ["compile"])
    ctx.apply_both(edit_delete_used)
    ctx.run_step("delete class still used", ["compile"])
    ctx.apply_both(edit_restore_used)
    ctx.run_step("restore deleted class", ["compile"])
    ctx.apply_both(edit_mid_error)
    ctx.run_step("compile error in api", ["compile"])
    ctx.apply_both(edit_mid_fix)
    ctx.run_step("fix api compile error", ["compile"])


def group_stale(ctx: GroupCtx) -> None:
    ctx.setup_pair()
    ctx.run_step("baseline compile", ["compile"])
    ctx.apply_both(edit_same_size_mtime)
    ctx.run_step("edit same size and mtime", ["compile"])
    ctx.apply_both(edit_touch)
    ctx.run_step("touch without change", ["compile"])
    ctx.apply_tool_tree(edit_delete_one_target)
    ctx.run_step("delete core/target only", ["compile"])
    ctx.apply_tool_tree(edit_delete_class)
    ctx.run_step("delete single Seed.class", ["compile"])
    ctx.apply_tool_tree(edit_corrupt_class)
    ctx.run_step("hand-corrupt Service.class", ["compile"])
    ctx.apply_tool_tree(edit_ide_overwrite)
    ctx.run_step("IDE overwrite Seed.class", ["compile"])


def group_goals(ctx: GroupCtx) -> None:
    ctx.setup_pair()
    ctx.run_step("goal compile", ["compile"])
    ctx.run_step("goal test-compile", ["test-compile"])
    ctx.run_step("goal package", ["package"])
    ctx.run_step("goal install", ["install"])
    ctx.run_step("goal clean", ["clean"])
    ctx.run_step("compile after clean", ["compile"])
    ctx.run_step("package after compile", ["package"])


def group_reactor(ctx: GroupCtx) -> None:
    ctx.setup_pair()
    ctx.run_step("baseline compile", ["compile"])
    mods = also_make_modules(ctx.a, "app")
    ctx.run_step("pl app -am", ["-pl", "app", "-am", "compile"], compare_modules=mods)
    ctx.run_step("parallel -T4 compile", ["-T4", "compile"])
    ctx.apply_both(edit_module_order)
    ctx.run_step("change module order", ["compile"])
    ctx.apply_both(edit_dep_version)
    ctx.run_step("change slf4j dependency version", ["compile"])
    ctx.apply_both(edit_compiler_release)
    ctx.run_step("change compiler release 21 to 17", ["compile"])
    ctx.apply_both(edit_parameters_off)
    ctx.run_step("turn off -parameters on app", ["compile"])
    ctx.run_step(
        "stock Maven between tool runs",
        ["compile"],
        extra_tool_first=["compile"],
    )


def group_conc(ctx: GroupCtx) -> None:
    # Two independent projects, two tool processes at once.
    t0 = time.perf_counter()
    p1 = ctx.work / "P1"
    p2 = ctx.work / "P2"
    generate_project(p1)
    generate_project(p2)
    edit_constant(p2)

    def run_one(project: Path):
        return invoke_build(ctx.tool, project, ctx.repo, ["compile"])

    with ThreadPoolExecutor(max_workers=2) as pool:
        f1 = pool.submit(run_one, p1)
        f2 = pool.submit(run_one, p2)
        ok1, out1 = f1.result()
        ok2, out2 = f2.result()

    ora1 = oracle_build(p1, ctx.work / "o1", ctx.repo, ["compile"], ctx.cache, None)
    # oracle_build copies project_src; p1 was built in place so sources match.
    # Use a fresh source copy for oracle of p2 as well.
    ora2 = oracle_build(p2, ctx.work / "o2", ctx.repo, ["compile"], ctx.cache, None)
    elapsed = time.perf_counter() - t0
    problems = []
    if ok1 != ora1[0]:
        problems.append(f"P1 success tool={ok1} oracle={ora1[0]}\n{out1[-1500:]}")
    elif ok1:
        d = diff_maps(snapshot_outputs(p1), ora1[1])
        if d:
            problems.append("P1 files:\n" + "\n".join(d))
    if ok2 != ora2[0]:
        problems.append(f"P2 success tool={ok2} oracle={ora2[0]}\n{out2[-1500:]}")
    elif ok2:
        d = diff_maps(snapshot_outputs(p2), ora2[1])
        if d:
            problems.append("P2 files:\n" + "\n".join(d))
    status = "OK"
    if problems:
        label = "stock differs from clean" if ctx.stock_mode else "FAIL"
        status = label
        msg = f"{label}: group=conc step=two-at-once\n" + "\n".join(problems)
        if ctx.stock_mode:
            ctx.stock_diffs.append(msg)
        else:
            ctx.failures.append(msg)
        log("\n".join(problems))
    ctx.steps_run += 1
    log(f"{'conc':12} {1:02d} {'two tool runs at once':42} {elapsed:6.2f}s  {status}")


GROUPS = {
    "sources": group_sources,
    "breakfix": group_breakfix,
    "stale": group_stale,
    "goals": group_goals,
    "reactor": group_reactor,
    "conc": group_conc,
}

GROUP_HELP = {
    "sources": "body, constant, rename, annotation, hide field, overload, revert A/B/A",
    "breakfix": "wildcard ambiguity, delete used class, mid-module compile error",
    "stale": "same mtime/size, touch, delete target/class, corrupt, IDE overwrite",
    "goals": "compile, test-compile, package, install, clean",
    "reactor": "-pl -am, -T4, module order, dep version, compiler args, stock between",
    "conc": "two tool runs started together on different projects",
    "random": "random edits from the catalogue; needs --seed and --steps",
}


# --- random mode ------------------------------------------------------------

def random_catalogue():
    return [
        ("body", edit_body, "source"),
        ("constant", edit_constant, "source"),
        ("param_rename", edit_param_rename, "source"),
        ("annotation", edit_annotation, "source"),
        ("hide_field", edit_hide_field, "source"),
        ("overload", edit_overload, "source"),
        ("wildcard_ambig", edit_wildcard_ambiguous, "source"),
        ("wildcard_fix", edit_wildcard_fix, "source"),
        ("delete_used", edit_delete_used, "source"),
        ("restore_used", edit_restore_used, "source"),
        ("mid_error", edit_mid_error, "source"),
        ("mid_fix", edit_mid_fix, "source"),
        ("same_size_mtime", edit_same_size_mtime, "source"),
        ("touch", edit_touch, "source"),
        ("delete_target", edit_delete_one_target, "tool"),
        ("delete_class", edit_delete_class, "tool"),
        ("corrupt_class", edit_corrupt_class, "tool"),
        ("ide_overwrite", edit_ide_overwrite, "tool"),
        ("compiler_release", edit_compiler_release, "source"),
        ("parameters_off", edit_parameters_off, "source"),
        ("dep_version", edit_dep_version, "source"),
        ("module_order", edit_module_order, "source"),
    ]


def run_random(ctx: GroupCtx, seed: int, steps: int) -> None:
    rng = random.Random(seed)
    ctx.setup_pair()
    ctx.run_step("baseline compile", ["compile"])
    cat = random_catalogue()
    applied = set()
    for i in range(steps):
        name, fn, kind = rng.choice(cat)
        # Keep same-size edit honest: it looks for return 1 or 11.
        try:
            if kind == "source":
                ctx.apply_both(fn)
            else:
                ctx.apply_tool_tree(fn)
        except Exception as e:
            log(f"random skip {name}: {e}")
            continue
        applied.add(name)
        ctx.run_step(f"random {i+1} {name}", ["compile"])
        if ctx.failures or ctx.stock_diffs:
            log(f"FAILURE seed={seed} step={i+1} edit={name}")
            log(f"kept: {ctx.work}")
            if ctx.failures:
                return
    log(f"random seed={seed} steps={steps} edits={sorted(applied)}")


# --- main -------------------------------------------------------------------

def run_group(
    name: str,
    tool: Path,
    base: Path,
    shared_repo: Path,
    stock_mode: bool,
    seed: int | None,
    steps: int | None,
) -> tuple[list[str], list[str], Path]:
    work = base / name
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)
    repo = work / "m2"
    prepare_repo(shared_repo, repo)
    jar = build_processor(work)
    install_processor(repo, jar)
    cache = OracleCache()
    ctx = GroupCtx(name, tool, work, repo, cache, stock_mode)
    if name == "random":
        if seed is None or steps is None:
            raise SystemExit("random mode needs --seed and --steps")
        run_random(ctx, seed, steps)
    else:
        GROUPS[name](ctx)
    keep = bool(ctx.failures or ctx.stock_diffs)
    return ctx.failures, ctx.stock_diffs, work if keep else work


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Differential e2e oracle for mvq")
    p.add_argument("--tool", default=str(STOCK_MVN), help="tool under test (default: stock mvn)")
    p.add_argument("--only", help="run one group")
    p.add_argument("--list", action="store_true")
    p.add_argument("--jobs", type=int, default=1)
    p.add_argument("--seed", type=int)
    p.add_argument("--steps", type=int)
    p.add_argument("--repo", default=str(SHARED_REPO))
    p.add_argument("--workdir", help="keep work under this directory")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    if args.list:
        for name, help_ in GROUP_HELP.items():
            log(f"{name:12} {help_}")
        return 0
    tool = Path(args.tool)
    if not tool.exists() and tool.name.lower() not in ("mvn", "mvn.cmd"):
        # allow bare mvn on PATH
        if shutil.which(str(tool)) is None:
            log(f"tool not found: {tool}")
            return 2
    stock_mode = is_stock_tool(tool if tool.exists() else STOCK_MVN)
    shared = Path(args.repo)
    if not shared.is_dir():
        log(f"offline repo missing: {shared}")
        return 2
    if args.seed is not None:
        names = ["random"]
    elif args.only:
        if args.only not in GROUPS and args.only != "random":
            log(f"unknown group {args.only}")
            return 2
        names = [args.only]
    else:
        names = list(GROUPS)

    base = Path(args.workdir) if args.workdir else Path(tempfile.mkdtemp(prefix="mvq-e2e-"))
    base.mkdir(parents=True, exist_ok=True)
    log(f"workdir {base}")
    log(f"tool {tool}")
    log(f"stock_mode {stock_mode}")

    all_fail: list[str] = []
    all_stock: list[str] = []
    keeps: list[Path] = []

    def _one(name: str):
        return run_group(name, tool, base, shared, stock_mode, args.seed, args.steps)

    if args.jobs <= 1 or len(names) == 1:
        results = [_one(n) for n in names]
    else:
        # Groups are independent processes in spirit; threads still share one
        # machine. Default jobs=1 keeps a single Maven JVM.
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            results = list(pool.map(_one, names))

    for fails, stocks, work in results:
        all_fail.extend(fails)
        all_stock.extend(stocks)
        if fails or stocks:
            keeps.append(work)

    log("")
    log(f"groups {len(names)}  failures {len(all_fail)}  stock_diffs {len(all_stock)}")
    if all_stock:
        log("stock differs from clean:")
        for s in all_stock:
            log(s.split("\n", 1)[0])
    if all_fail:
        log("tool differs from clean:")
        for s in all_fail:
            log(s.split("\n", 1)[0])
    if keeps:
        log("kept directories:")
        for k in keeps:
            log(f"  {k}")
    elif not args.workdir:
        shutil.rmtree(base, ignore_errors=True)

    if all_fail:
        return 1
    if all_stock:
        return 3
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        traceback.print_exc()
        sys.exit(2)
