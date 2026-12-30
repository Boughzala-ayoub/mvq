#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DIST_DIR="$SCRIPT_DIR/dist"
SRC_EXT="$SCRIPT_DIR/src/ext"
SRC_WORKER="$SCRIPT_DIR/src/worker"
FIXED_DATE="2026-01-01T00:00:00Z"

is_windows_bash() {
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) return 0 ;;
    *) return 1 ;;
  esac
}

to_java_path() {
  if is_windows_bash; then
    cygpath -m "$1"
  else
    printf '%s' "$1"
  fi
}

# Locate JDK 21 (prefer JAVA_HOME, then PATH).
if [[ -n "${JAVA_HOME:-}" && -x "$JAVA_HOME/bin/javac" ]]; then
  JDK_BIN="$JAVA_HOME/bin"
elif [[ -n "${JAVA_HOME:-}" && -x "$JAVA_HOME/bin/javac.exe" ]]; then
  JDK_BIN="$JAVA_HOME/bin"
elif command -v javac >/dev/null 2>&1; then
  JDK_BIN="$(dirname "$(readlink -f "$(command -v javac)")")"
else
  echo "error: javac not found (set JAVA_HOME or add JDK 21 to PATH)" >&2
  exit 1
fi

JAVAC="$JDK_BIN/javac"
JAR="$JDK_BIN/jar"
if is_windows_bash; then
  [[ -x "$JDK_BIN/javac.exe" ]] && JAVAC="$JDK_BIN/javac.exe"
  [[ -x "$JDK_BIN/jar.exe" ]] && JAR="$JDK_BIN/jar.exe"
fi

# Locate Maven home (MAVEN_HOME, else resolved from mvn on PATH).
if [[ -n "${MAVEN_HOME:-}" && -d "$MAVEN_HOME/lib" ]]; then
  MVN_HOME="$MAVEN_HOME"
elif command -v mvn >/dev/null 2>&1; then
  MVN_BIN="$(readlink -f "$(command -v mvn)")"
  MVN_HOME="$(dirname "$(dirname "$MVN_BIN")")"
else
  echo "error: Maven home not found (set MAVEN_HOME or put mvn on PATH)" >&2
  exit 1
fi

if [[ ! -d "$MVN_HOME/lib" ]]; then
  echo "error: Maven lib directory not found at $MVN_HOME/lib" >&2
  exit 1
fi

# Build classpath from Maven home's lib directory (only maven-core/plugin-api/model/artifact/javax.inject/sisu-plexus).
CP_SEP=":"
is_windows_bash && CP_SEP=";"

EXT_CP=""
shopt -s nullglob
for pattern in \
  "$MVN_HOME/lib/javax.inject-"*.jar \
  "$MVN_HOME/lib/maven-core-"*.jar \
  "$MVN_HOME/lib/maven-plugin-api-"*.jar \
  "$MVN_HOME/lib/maven-model-"*.jar \
  "$MVN_HOME/lib/maven-artifact-"*.jar \
  "$MVN_HOME/lib/org.eclipse.sisu.plexus-"*.jar; do
  jpath="$(to_java_path "$pattern")"
  if [[ -z "$EXT_CP" ]]; then
    EXT_CP="$jpath"
  else
    EXT_CP="${EXT_CP}${CP_SEP}${jpath}"
  fi
done
shopt -u nullglob

if [[ -z "$EXT_CP" ]]; then
  echo "error: required Maven API jars not found in $MVN_HOME/lib" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

EXT_OUT="$TMP_DIR/ext-classes"
WORKER_OUT="$TMP_DIR/worker-classes"
mkdir -p "$EXT_OUT/META-INF/sisu" "$WORKER_OUT" "$DIST_DIR"

# 1. Compile and package mvq-ext.jar (Java 8 bytecode).
mapfile -t EXT_SRCS < <(find "$SRC_EXT" -type f -name '*.java' | LC_ALL=C sort)
EXT_JAVA_SRCS=()
for f in "${EXT_SRCS[@]}"; do
  EXT_JAVA_SRCS+=("$(to_java_path "$f")")
done

"$JAVAC" \
  --release 8 \
  -encoding UTF-8 \
  -Xlint:all,-options \
  -cp "$EXT_CP" \
  -d "$(to_java_path "$EXT_OUT")" \
  "${EXT_JAVA_SRCS[@]}"

printf 'mvq.ext.MvqMojoListener\n' > "$EXT_OUT/META-INF/sisu/javax.inject.Named"

mapfile -t EXT_ENTRIES < <(cd "$EXT_OUT" && find . -type f | sed 's|^\./||' | LC_ALL=C sort)
(
  cd "$EXT_OUT"
  "$JAR" --create \
    --file "$(to_java_path "$TMP_DIR/mvq-ext.jar")" \
    --date="$FIXED_DATE" \
    "${EXT_ENTRIES[@]}"
)

# 2. Compile and package mvq-worker.jar (Java 11 bytecode + javac exports).
mapfile -t WORKER_SRCS < <(find "$SRC_WORKER" -type f -name '*.java' | LC_ALL=C sort)
WORKER_JAVA_SRCS=()
for f in "${WORKER_SRCS[@]}"; do
  WORKER_JAVA_SRCS+=("$(to_java_path "$f")")
done

"$JAVAC" \
  -source 11 \
  -target 11 \
  -encoding UTF-8 \
  -Xlint:all,-options \
  --add-exports=jdk.compiler/com.sun.tools.javac.file=ALL-UNNAMED \
  --add-exports=jdk.compiler/com.sun.tools.javac.main=ALL-UNNAMED \
  --add-exports=jdk.compiler/com.sun.tools.javac.util=ALL-UNNAMED \
  -d "$(to_java_path "$WORKER_OUT")" \
  "${WORKER_JAVA_SRCS[@]}"

mapfile -t WORKER_ENTRIES < <(cd "$WORKER_OUT" && find . -type f | sed 's|^\./||' | LC_ALL=C sort)
(
  cd "$WORKER_OUT"
  "$JAR" --create \
    --file "$(to_java_path "$TMP_DIR/mvq-worker.jar")" \
    --main-class=mvq.worker.MvqWorker \
    --date="$FIXED_DATE" \
    "${WORKER_ENTRIES[@]}"
)

mv -f "$TMP_DIR/mvq-ext.jar" "$DIST_DIR/mvq-ext.jar"
mv -f "$TMP_DIR/mvq-worker.jar" "$DIST_DIR/mvq-worker.jar"

echo "Built:"
echo "  $DIST_DIR/mvq-ext.jar"
echo "  $DIST_DIR/mvq-worker.jar"
