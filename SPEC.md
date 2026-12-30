# mvq: run any existing Maven build, skip the compiles that cannot change anything

`mvq <any mvn arguments>` runs the project's own Maven (`MVQ_MAVEN` if set, else mvnw, else mvn) with zero project edits. An injected extension
asks a Rust server before every `maven-compiler-plugin` compile/testCompile. Rule above all others: **never silently
wrong**. Anything not understood runs exactly as stock Maven would run it.

## Verified facts (tested on Maven 3.9.12, compiler plugin 3.16.0, JDK 21, Windows 11)
- `-Dmaven.ext.class.path=ext.jar` + a JSR-330 `MojoExecutionListener` (listed in `META-INF/sisu/javax.inject.Named`) receives the
  fully configured mojo instance in `beforeMojoExecution`, before `execute()`.
- Setting field `skipMain` (compile) or `skip` (testCompile) to true skips the mojo.
- Setting `fork=true` and `executable=<path>` makes the plugin run that binary as javac with `[-J...] @argfile`, or `-version`.
- javac's own file manager closes the processor classloader after each compile. Caching it (with `close()` a no-op) for ErrorProne
  made compiles 2-3x faster with byte-identical classes.

## Processes
1. `mvq` (Rust): listens on 127.0.0.1:<random>, spawns Maven with env `MVQ_ADDR=host:port`, `MVQ_TOKEN=<hex>`; serves until Maven exits.
2. Extension (Java 8 bytecode) inside Maven: reports facts, applies the answer. No policy in Java. It reads `MVQ_ADDR` and `MVQ_TOKEN` again on
   every call, because the Maven daemon (`MVQ_MAVEN=.../mvnd`) outlives a build and swaps its environment for the next one.
3. `javac`/`javac.exe` shim: a copy of the mvq binary; detects its own file name; forwards args to the server.
4. Worker (Java 11 bytecode, long-lived JVM): compiles on request. Survives between builds, exits when idle.

## Wire format (all connections, loopback TCP)
Message = `u32 BE count`, then count x (`u32 BE byte length`, UTF-8 bytes). Strictly request, response, repeat until EOF.
Element 0 of every request is the token; element 1 the verb. A wrong token closes the connection.

### Extension -> server
- `hello, <protocol "1">, <maven version>, <java.home>, <java.vm.version>, <user.dir>, <each JVM input argument...>` -> `ok`
- `decide, k1, v1, k2, v2, ...` (keys repeat for lists, order kept) -> one of
  - `skip, <message to log at INFO>, <"1" if the generated sources directory must be registered>`
  - `compile, <id>, <shim path>, <"1" force | "0" natural>`
  - `pass, <reason>`
- `done, <id>, <"ok"|"fail">` -> `ok`. Sent after every step answered with `compile`.

`decide` keys: `goal` (compile|testCompile), `execution` (execution id), `project` (basedir), `pluginVersion`,
`pluginArtifact` (repeated, `g:a:v:path` for each plugin dependency artifact), `output` (outputDirectory), `generated` (generated sources dir, may be absent),
`status` (`<build dir>/maven-status/maven-compiler-plugin/<goal>/<execution>`), `src` (repeated source roots, WITHOUT this mojo's `generated` dir),
`cp` (repeated; project compile or test classpath elements, in order), `depmgmt` (repeated `g:a:v[:classifier]`, only when annotationProcessorPaths is set),
`toolchain` (toString, only if a jdk toolchain is active), and `cfg` (repeated `field=value`, every other configured field of the mojo class
hierarchy, original values before we change anything; nested model objects flattened deterministically; opaque services omitted).

### Shim -> server
- `javac, <cwd>, <args with @argfile already expanded...>` -> `exit, <code>, <stdout>, <stderr>`
- `real, <cwd>, <original args...>` -> same answer, from the JDK's own javac

### Server -> worker
- `compile, <"1" cache processor classloader | "0">, <javac args...>` -> `exit, <code>, <output text as the javac command would print it>, <each file javac wrote, length:FNV-1a 64 of what it wrote...>`
- `ping` -> `ok, <pid>`;  `stop` -> `ok` then exit
The worker is started by the server with env `MVQ_WORKER_TOKEN`, system property `mvq.addrfile=<file>`; it writes `<port>\n` to that file
atomically (temp + rename) once listening on 127.0.0.1. System property `mvq.idleMinutes` (default 20).

## Policy (cli/src/server.rs)
**Key** = JDK identity (home, `release` file, every JVM argument and JVM environment variable javac could notice)
+ plugin and its artifacts + all cfg + files named in compiler arguments + own source contents (and `lombok.config`, Spring's additional
metadata) + sources others put into the generated sources directory + Spring metadata others put into the output directory
+ for each classpath entry in order, its ABI digest and its service files that choose or extend processors. Our own output directory counts as an input only for the files javac did not write.
The key is computed again after a compile, because that is what the next build will see.

| Situation | Answer |
|---|---|
| Unsupported setting, Java < 11, toolchain, no sources | `pass`: Maven compiles in its own JVM, untouched |
| Key known, recorded files on disk unchanged, processor jars unchanged | `skip` |
| Key known, no class of unknown origin in the output directories | restore the recorded files, then `skip` |
| Files on disk are exactly what javac last wrote for us, key differs | `compile`, force |
| Anything else, including every project we have not seen before | `compile`, natural |

- **natural**: stock Maven's own up-to-date check decides, and only the javac call comes to us. **force**: the plugin must recompile.
  Never force on files we did not record: another plugin (AspectJ, Hibernate enhance) may have rewritten them and would not do so again.
- **Recording** needs: Maven reported success; javac got every source of the module and a source path; sources, classpath and processor jars
  did not change meanwhile; the new files in the output directories are exactly what javac wrote, no more and no less; every annotation processor, javac plugin,
  Error Prone checker and processor extension that could run is on the known-safe list; no `-h` directory.
- An entry also holds the plugin's status directory. A restore brings it back, or the plugin would no longer know which classes to delete.
- **Lock**: one file per step, held from `decide` to `done`, keeps two mvq builds of one project apart.
- A file counts as unchanged if size, modification time and change time (NTFS ChangeTime, ctime) are the same. Digests of files changed in
  the last two seconds are not remembered.
- **rewritten**: after Maven exits, outputs we vouched for are checked again. If another plugin changed them, that step is natural for good.
- **unlisted**: a processor we do not know ran. Such a step is never skipped or restored: it is forced when its key differs, else natural.
- Compiler arguments that hold search paths, directories or `@file` are left to Maven. So are jars whose manifest names other existing jars.
- `-J` arguments select the worker's JVM if the project itself sets `fork=true`, and that worker then gets no other JVM arguments. Without
  fork they have no effect in stock Maven, so they are dropped. An argument file the shim cannot parse exactly goes to the JDK's own javac with the original
  arguments (`real`). A worker that fails (exit 99, no answer, does not start) is replaced by the JDK's own javac for that call.
- The worker keeps processors loaded only for Error Prone, and only from released jars in a Maven repository: Windows locks open jars.
- A first build after stock Maven already compiled everything records nothing, so the first edit after it costs the full price once.

**Faster Maven start** (main.rs `Boost`): C1 + serial collector only when the previous identical build took 20 s or less and compiled
nothing inside Maven's JVM; a class data archive on JDK 13+. Neither is used if the project configures its own, nor with the daemon.

**Known gaps**, all reproduced by a reviewer and judged unrealistic. A skip can be wrong if
- source code names an anonymous or local class of another module by its binary name (`Dep$1 x;`);
- NullAway looks at a Thrift class of another module in which a *private* method called `getX` appears or disappears;
- sources use Lombok's debugging annotation `@PrintAST(outfile = ...)`: the file is not written again.

**Output that differs from stock Maven** (classes do not): on Windows, compile errors show `C:\...\App.java` instead of `/C:/.../App.java`; lines from
`maven.compiler.verbose` get an `[INFO]` prefix; what a processor prints directly to `System.out` is not shown.

## classabi crate
```rust
pub type Digest = [u8; 32];
/// Digest of everything in one class file that a downstream compile can observe. Ok(None): invisible (anonymous/local class).
pub fn class_abi(bytes: &[u8]) -> Result<Option<Digest>, String>;
/// Order-independent digest over (entry name, class_abi) for every class in a jar or directory. Same classes => same digest for jar and dir.
pub fn jar_abi(path: &Path) -> Result<Digest, String>;
/// `skip(relative path with '/')` true => ignore that file.
pub fn dir_abi(path: &Path, skip: &dyn Fn(&str) -> bool) -> Result<Digest, String>;
/// Provider class names in META-INF/services/<service> of a jar or directory.
pub fn services(path: &Path, service: &str) -> Result<Vec<String>, String>;
/// Names of the services a jar or directory configures.
pub fn service_names(path: &Path) -> Result<Vec<String>, String>;
/// Entries of the manifest's Class-Path header, which javac also searches. jar_abi covers the header, not the files it names.
pub fn class_path(path: &Path) -> Result<Vec<String>, String>;
```
ABI contents: class file version and preview marker; access flags, name, super, interfaces, Signature, Deprecated, all annotations and type
annotations (also those inside `Code`), Record, PermittedSubclasses, InnerClasses entries about the class itself, its members or any non-static nested class, enclosing info,
source file name of auxiliary classes; every field, constructor and non-private method that is not purely synthetic, with flags, name,
descriptor, Signature, Exceptions, ConstantValue, AnnotationDefault, annotations, MethodParameters or else parameter names from the
LocalVariableTable (or a marker that they are missing). Private fields count because they can hide inherited ones. Private methods, static
initialisers, bytecode and anonymous or local classes do not. Declaration order is kept. `module-info` and `package-info` count in full, as do
the manifest's Multi-Release, Automatic-Module-Name and Class-Path headers and `META-INF/spring/configuration-metadata/`.
Errors, never guesses: anything unparsable, unknown attributes, duplicate zip entries.
