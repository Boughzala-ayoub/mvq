"""Random edits on a real project: mvq builds after every edit, plain Maven rebuilds a clean copy now and then, classes must match.

python real.py --mvq mvq.exe --project DIR --oracle EMPTY_OR_OLD_COPY [--edits 20] [--every 5] [--seed 1] -- <maven arguments>
PROJECT is edited; use a throwaway clone.
"""
import argparse, hashlib, os, random, re, shutil, subprocess, sys, time
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("--mvq", required=True); p.add_argument("--project", required=True); p.add_argument("--oracle", required=True)
p.add_argument("--edits", type=int, default=20); p.add_argument("--every", type=int, default=5); p.add_argument("--seed", type=int, default=1)
p.add_argument("--modules", default="", help="comma separated directories to edit in, default all")
p.add_argument("maven", nargs="+")
a = p.parse_args()
def full(d):
    """Windows opens paths over 260 characters only with this prefix."""
    d = os.path.abspath(d)
    return Path("\\\\?\\" + d if os.name == "nt" else d)


A, B, rnd = Path(a.project), Path(a.oracle), random.Random(a.seed)
SKIP = {"target", ".git", "node_modules"}
METHOD = re.compile(r"^([ \t]+)(?:(?:public|protected|private|static|final) )*(?!(?:class|interface|enum|record|abstract|else|return|new|throw|case|default|synchronized)\b)[\w<>\[\], .?]+ (?!if|for|while|switch|catch|synchronized)(\w+)\([^(){};]*\)\s*(?:throws [\w, .]+)?\{[ \t]*$", re.M)
CONST = re.compile(r'(static final String \w+ = ")([^"\\]*)(";)')
TYPE = re.compile(r"^public (?:final |abstract )*class (\w+)", re.M)


def sources(kind):
    roots = [A / m for m in a.modules.split(",")] if a.modules else [A]
    return sorted(f for r in roots for f in r.rglob(f"src/{kind}/java/**/*.java") if not SKIP & set(f.relative_to(A).parts) and f.stem not in ("module-info", "package-info"))


def get(f):
    return f.read_bytes().decode("utf-8", "surrogateescape").replace("\r\n", "\n")


def put(f, s, like=None):
    """Keep the line ends of the file, or of the file it is modelled on: some builds check them."""
    if b"\r\n" in (like or f).read_bytes():
        s = s.replace("\n", "\r\n")
    f.write_bytes(s.encode("utf-8", "surrogateescape"))


def pick(kind, rx):
    fs = sources(kind)
    for _ in range(500):
        f = rnd.choice(fs)
        s = get(f)
        if rx.search(s):
            return f, s
    raise SystemExit(f"nothing matches {rx.pattern}")


def body(n, kind="main"):
    try:
        f, s = pick(kind, METHOD)
    except (SystemExit, IndexError):  # no such tests in these modules
        f, s = pick("main", METHOD)
    m = rnd.choice(list(METHOD.finditer(s)))
    put(f, s[: m.end()] + f"\n        if (System.nanoTime() == {n}L) {{ throw new IllegalStateException(); }}" + s[m.end():])
    return f


def member(n, text):
    f, s = pick("main", TYPE)
    i = s.rindex("}")
    put(f, s[:i] + f"    {text}\n" + s[i:])
    return f


def constant(n):
    try:
        f, s = pick("main", CONST)
    except SystemExit:
        return member(n, f"public static final int MVQ_{n} = {n};")
    m = rnd.choice(list(CONST.finditer(s)))
    put(f, s[: m.end(2)] + "x" + s[m.end(2):])
    return f


added = []
def new_class(n):
    f, s = pick("main", TYPE)
    head = re.match(r"(?s)(.*?^package [^;]+;)?", s, re.M).group(0)  # with the license, which some builds check
    g = f.with_name(f"MvqNew{n}.java")
    put(g, f"{head}\n\n/** Test. */\npublic class MvqNew{n} {{\n    public static final int V = {n};\n    static class In {{ }}\n    Runnable r = () -> {{ }};\n}}\n", f)
    added.append(g)
    return g


def delete_class(n):
    if not added:
        return new_class(n)
    g = added.pop()
    g.unlink()
    return g


def rename_param(n):
    for f in sources("main"):
        s = get(f)
        if "mvqArg" in s:
            put(f, re.sub(r"mvqArg\w*", f"mvqArg{n}", s))
            return f
    return member(n, f"public static int mvqMethod{n}(final int mvqArg) {{ return mvqArg; }}")


def rename_file(n):
    if not added:
        return new_class(n)
    g = added.pop()
    h = g.with_name(f"MvqNew{n}.java")
    put(h, get(g).replace(g.stem, h.stem), g)
    g.unlink()
    added.append(h)
    return h


EDITS = {
    "body": body, "test body": lambda n: body(n, "test"), "constant": constant, "new class": new_class, "delete class": delete_class,
    "rename class": rename_file, "rename parameter": rename_param,
    "public method": lambda n: member(n, f"public static int mvqMethod{n}(final int mvqArg) {{ return mvqArg; }}"),
    "private field": lambda n: member(n, f"private int mvqField{n};"),
    "private method": lambda n: member(n, f"private static void mvqPrivate{n}() {{ }}"),
    "deprecate": lambda n: member(n, f"@Deprecated public static long mvqOld{n}() {{ return 1; }}"),
}


def tree():
    out = {}
    for d, dirs, files in os.walk(A):
        dirs[:] = [x for x in dirs if x not in SKIP]
        for f in files:
            q = Path(d, f)
            out[q.relative_to(A)] = q
    return out


def sync():
    """Copy the edited sources to the oracle. Unchanged files keep their place."""
    mine = tree()
    if B.exists():
        for d, dirs, files in os.walk(B):
            dirs[:] = [x for x in dirs if x not in SKIP]
            for f in files:
                if Path(d, f).relative_to(B) not in mine:
                    Path(d, f).unlink()
    for r, q in mine.items():
        t = B / r
        if not t.exists() or t.read_bytes() != q.read_bytes():
            t.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(q, t)


def outputs(root):
    out = {}
    for d, dirs, files in (x for m in a.modules.split(",") for x in os.walk(root / m)):
        dirs[:] = [x for x in dirs if x not in (".git", "node_modules")]
        rel = Path(d).relative_to(root).as_posix()
        if re.search(r"(^|/)target/(classes|test-classes|generated-sources|generated-test-sources)(/|$)", rel):
            for f in files:
                out[f"{rel}/{f}"] = hashlib.sha256(full(Path(d, f)).read_bytes()).hexdigest()
    return out


def maven(exe, cwd, *more):
    t = time.time()
    r = subprocess.run([exe, *a.maven[:-1], *more, a.maven[-1]], cwd=cwd, capture_output=True, text=True, encoding="utf-8", errors="replace")
    return r.returncode == 0, time.time() - t, r.stdout + r.stderr


def check(label):
    sync()
    ok, t, log = maven(shutil.which("mvn"), B, "clean")
    if not ok:
        raise SystemExit("plain Maven failed on sources mvq accepted:\n" + log[-3000:])
    x, y = outputs(A), outputs(B)
    diff = sorted(k for k in x.keys() | y.keys() if x.get(k) != y.get(k))
    print(f"   check {label}: {len(y)} files, {len(diff)} differ (plain clean build {t:.0f} s)", flush=True)
    for k in diff[:25]:
        print("     ", "missing" if k not in x else "extra" if k not in y else "differs", k)
    return len(diff)


ok, t, log = maven(a.mvq, A)
if not ok:
    raise SystemExit("first build failed:\n" + log[-3000:])
print(f"first build {t:.1f} s", flush=True)
bad = failed = 0
names = list(EDITS)
for n in range(1, a.edits + 1):
    if not names:
        names = list(EDITS)
    name = names.pop(rnd.randrange(len(names)))
    before = {q: q.read_bytes() for q in added if q.exists()}
    snap = {f: f.read_bytes() for k in ("main", "test") for f in sources(k)}
    f = EDITS[name](n * 1000 + a.seed)
    ok, t, log = maven(a.mvq, A)
    line = next((l for l in log.splitlines() if l.startswith("[mvq]") and "Total" in l), "[mvq] ?")
    print(f"{n:3} {name:17} {t:6.1f} s  {'ok    ' if ok else 'FAILED'} {line[6:]}  {f.relative_to(A).as_posix()}", flush=True)
    if not ok:  # the edit does not compile: a broken build, then its fix
        failed += 1
        print("\n".join("      " + l[:200] for l in log.splitlines() if "ERROR" in l or "WARN" in l and "MvqNew" in l)[:600])
        now = {f for k in ("main", "test") for f in sources(k)}
        for g in now - snap.keys():
            g.unlink()
        for g, b in snap.items():
            if not g.exists() or g.read_bytes() != b:
                g.write_bytes(b)
        added[:] = [g for g in before]
        ok, t, log = maven(a.mvq, A)
        print(f"    undone            {t:6.1f} s  {'ok' if ok else 'FAILED'}", flush=True)
        if not ok:
            raise SystemExit(log[-3000:])
    if n % a.every == 0 or n == a.edits:
        bad += check(f"after edit {n}")
print(f"{a.edits} edits, {failed} did not compile and were undone, {bad} differing files")
sys.exit(bad > 0)
