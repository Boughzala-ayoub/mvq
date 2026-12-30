# mvq

Run `mvq` where you would run `mvn`. It starts your project's own Maven, changes nothing in the project, and skips the compile steps that would produce the same classes again.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/timings-dark.svg">
  <img alt="Seconds to compile after an edit inside one method. The numbers are in the table under How I measured." src="assets/timings-light.svg" width="760">
</picture>

Plain Maven recompiles a module when any module it depends on was rebuilt. mvq looks at the rebuilt classes first. If you only edited the inside of a method, other modules cannot see a difference, so they do not compile again.

The last line of a build says what happened. This is [Dropwizard](https://github.com/dropwizard/dropwizard) after such an edit:

```text
[mvq] 11 compile steps skipped, 1 compiled (0.3 s of javac). Total 3.9 s
```

## Install

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/Boughzala-ayoub/mvq/main/install.ps1 | iex
```

Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/Boughzala-ayoub/mvq/main/install.sh | sh
```

The script downloads one program of less than 1.5 MB and checks its SHA-256. On Windows it also adds the program to your PATH. On Linux the program goes to `~/.local/bin`, and the script tells you if your shell does not look there. It needs no administrator rights.

You need a project that already builds with Maven on JDK 11 or newer, and nothing else.

To update, run the same command again.

There is no ready program for macOS yet. Build it with [Rust](https://rustup.rs), which also works on the other systems:

```sh
cargo install --git https://github.com/Boughzala-ayoub/mvq mvq
```

## Use

Go to your project and type `mvq` instead of `mvn`:

```sh
mvq test-compile
mvq -T1C -pl web -am test
```

All Maven arguments work. mvq uses the project's `mvnw` if there is one, else the `mvn` on your PATH.

If Maven already built the project, your first edit still costs the full price, because mvq has not seen the modules compile yet. Run `mvq clean test-compile` once to avoid that. Later a `clean` is cheap, because mvq puts back the classes of every module whose inputs are the same.

### With the Maven daemon

The shortest bars in the chart are mvq driving [mvnd](https://github.com/apache/maven-mvnd), which keeps Maven itself loaded between builds. Install mvnd and tell mvq where it is:

```sh
export MVQ_MAVEN=/path/to/mvnd            # Linux and macOS
$env:MVQ_MAVEN = "C:\path\to\mvnd.exe"    # PowerShell
```

### Check it on your own project

```sh
mvq :verify
```

This builds the project with mvq, then builds a clean copy with plain Maven in your temp folder and compares every class file. It ends with a line like `identical: 58 class files`, or it lists the files that differ. If you ever see a list, please open an issue.

## Where it does not help

- mvq only skips compiling. Tests, packaging, code generators and Checkstyle take as long as before.
- If you change a public signature or a constant, the modules that can see it compile again. In the shared model module of [mall](https://github.com/macrozheng/mall) that takes 15 to 25 seconds.
- In a project with one module, an edit still compiles that module. mvq can only skip the compile of the tests.
- javac compiles a module as a whole. [HttpClient](https://github.com/apache/httpcomponents-client) gains least in the chart because the edited module has 435 source files.
- An annotation processor can read files that mvq knows nothing about, so mvq never skips a step with a processor it does not know. It knows Lombok, MapStruct, Error Prone, NullAway, Log4j and the two Spring Boot processors.
- JDK toolchains, compilers other than javac, `failOnError=false` and Java older than 11 go to Maven as if mvq were not there.
- Gradle projects. Gradle already compares classes this way.

When a step could not be skipped for one of these reasons, the last line of the build names it.

## How it works

1. mvq starts Maven with a small extension on the command line. That is why your project needs no plugin and no new file.
2. Before every `compile` and `testCompile`, the extension sends the settings of that step to mvq. mvq hashes what javac could notice: sources, compiler settings, the JDK, annotation processors and, for each dependency, the part of its classes that other code can see.
3. If an earlier build had the same hash, mvq skips the step. If the class files are gone, it puts them back from its cache.
4. If not, the step compiles in a javac that stays loaded between builds. It stops after 20 idle minutes.
5. If mvq meets something it does not understand, Maven compiles that step the way it always did.

mvq is written in Rust. The extension and the loaded javac are two small Java programs inside the same file. They talk to each other on 127.0.0.1, and mvq sends nothing to any other computer. [SPEC.md](SPEC.md) has the details, including the exact list of what counts as visible in a class.

## Can a skip be wrong?

A skipped compile that was needed is the worst thing a tool like this can do, because you would run old code without knowing. So I tested mostly for that, always against the class files of a clean build with plain Maven:

- [`e2e/diff.py`](e2e/diff.py) makes small projects and changes them in 51 ways. In 50 the classes are the same. The other one is a class file that the test damages by hand, and plain Maven does not notice that either.
- [`e2e/real.py`](e2e/real.py) makes random edits in a real project. Dropwizard, mall and HttpClient each got 40 edits with a comparison after every fifth. No file was different.
- [`e2e/regress.py`](e2e/regress.py) has 23 tests, one for each serious mistake found in review.

There are three gaps I know of, and [SPEC.md](SPEC.md) lists them. They need code that hardly anyone writes, such as naming an anonymous class of another module `Dep$1`.

I tested on Windows 11 with Maven 3.9 and JDK 21, and ran a few of the tests on JDK 17. On Ubuntu, `diff.py` and `regress.py` give the same results, and `mvq :verify` finds all 58 classes of Spring PetClinic identical. I have not tried macOS, Maven 3.6, Maven 4 or version 4 of the compiler plugin.

## Commands and settings

| | |
|---|---|
| `mvq :verify [arguments]` | Compare with a clean build by plain Maven. Without arguments it runs `test-compile`. |
| `mvq :stop` | Stop the loaded javac now. |
| `mvq :help` | Show the commands and where the cache is. |
| `MVQ=off` | Run plain Maven. |
| `MVQ_MAVEN` | Path of the Maven to start, for example `mvnd`. |
| `MVQ_HOME` | Folder for the cache. The default is `%LOCALAPPDATA%\mvq` on Windows and `~/.cache/mvq` elsewhere. |
| `MVQ_DEBUG=1` | Print the decision for each compile step. |

Once a day mvq deletes the oldest cached classes above 4 GB. To remove mvq, run `mvq :stop`, then delete the cache folder and the program (`%LOCALAPPDATA%\Programs\mvq` on Windows, `~/.local/bin/mvq` on Linux).

## How I measured

`mvn` is Maven 3.9.12 and `mvnd` is the Maven daemon 1.1.0, on a Windows 11 laptop with 16 GB and JDK 21. The goal is `test-compile`, offline. Each number is the median of three builds, in seconds. The exception is `mvn` on Dropwizard, which is one build. I repeated it three times later that day and got 36.2 and 6.5, so the table shows the numbers that are better for Maven.

| | `mvn` | `mvnd` | `mvq` | `mvq` driving `mvnd` |
|---|---:|---:|---:|---:|
| **After an edit inside one method** | | | | |
| Dropwizard, `Duration.java` | 32.9 | 21.8 | 3.9 | 2.1 |
| mall, `CommonResult.java` | 25.9 | 12.7 | 6.0 | 3.4 |
| HttpClient, `HttpRoute.java` | 25.4 | 12.7 | 10.7 | 6.6 |
| **With nothing changed** | | | | |
| Dropwizard | 5.2 | 1.7 | 3.8 | 1.4 |
| mall | 4.4 | 1.4 | 3.6 | 1.7 |
| HttpClient | 17.4 | 6.1 | 6.1 | 2.3 |

The edited files are in modules that many others depend on, which is the case mvq is made for. For Dropwizard I built `dropwizard-jersey` and the modules it needs, with `-T1C`. mall and HttpClient are complete builds.

## Build and test

```sh
cargo build --release                                      # needs only Rust
cargo test --release
bash java/build.sh                                         # after a change in java/src, needs JDK 21 and Maven
bash java/test.sh
python e2e/diff.py --tool target/release/mvq               # needs Maven and JAVA_HOME
```

`java/dist` holds the two compiled Java programs, so that `cargo install` works without a JDK. [e2e/README.md](e2e/README.md) explains the other test scripts.

## License

[MIT](LICENSE)
