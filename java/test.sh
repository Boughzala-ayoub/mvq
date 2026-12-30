#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DIST_DIR="$SCRIPT_DIR/dist"
TEST_SRC="$SCRIPT_DIR/test/MvqJavaTest.java"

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

# Locate JDK 21
if [[ -n "${JAVA_HOME:-}" && -x "$JAVA_HOME/bin/java" ]]; then
  JDK_BIN="$JAVA_HOME/bin"
elif [[ -n "${JAVA_HOME:-}" && -x "$JAVA_HOME/bin/java.exe" ]]; then
  JDK_BIN="$JAVA_HOME/bin"
elif command -v java >/dev/null 2>&1; then
  JDK_BIN="$(dirname "$(readlink -f "$(command -v java)")")"
else
  echo "error: java not found" >&2
  exit 1
fi

JAVA="$JDK_BIN/java"
JAVAC="$JDK_BIN/javac"
if is_windows_bash; then
  [[ -x "$JDK_BIN/java.exe" ]] && JAVA="$JDK_BIN/java.exe"
  [[ -x "$JDK_BIN/javac.exe" ]] && JAVAC="$JDK_BIN/javac.exe"
fi

# Locate Maven home
if [[ -n "${MAVEN_HOME:-}" && -d "$MAVEN_HOME/lib" ]]; then
  MVN_HOME="$MAVEN_HOME"
elif command -v mvn >/dev/null 2>&1; then
  MVN_BIN="$(readlink -f "$(command -v mvn)")"
  MVN_HOME="$(dirname "$(dirname "$MVN_BIN")")"
else
  echo "error: Maven home not found" >&2
  exit 1
fi

# Used offline, so the compiler and resources plugins must be in it already
DEFAULT_M2="$HOME/.m2/repository"
M2_REPO="${MVQ_M2_REPO:-$DEFAULT_M2}"
if [[ ! -d "$M2_REPO" ]]; then
  echo "error: local Maven repository not found at $M2_REPO (set MVQ_M2_REPO)" >&2
  exit 1
fi

if [[ ! -f "$DIST_DIR/mvq-ext.jar" || ! -f "$DIST_DIR/mvq-worker.jar" ]]; then
  bash "$SCRIPT_DIR/build.sh"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

TEST_CLS="$TMP_DIR/test-classes"
TEST_WORK="$TMP_DIR/work"
mkdir -p "$TEST_CLS" "$TEST_WORK"

"$JAVAC" -J-XX:TieredStopAtLevel=1 -encoding UTF-8 -d "$(to_java_path "$TEST_CLS")" "$(to_java_path "$TEST_SRC")"

"$JAVA" -XX:TieredStopAtLevel=1 -Xmx256m -cp "$(to_java_path "$TEST_CLS")" MvqJavaTest \
  "$(to_java_path "$JDK_BIN")" \
  "$(to_java_path "$MVN_HOME")" \
  "$(to_java_path "$M2_REPO")" \
  "$(to_java_path "$DIST_DIR/mvq-ext.jar")" \
  "$(to_java_path "$DIST_DIR/mvq-worker.jar")" \
  "$(to_java_path "$TEST_WORK")"
