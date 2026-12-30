#!/usr/bin/env python3
"""Deliberately broken stand-in for mvq.

Runs stock Maven, then if Const.N changed since the previous successful
run in this project, restores downstream target/classes (and generated
sources) from the snapshot taken before the build. That is the classic
"constant changed, skip dependents" bug.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

STOCK_MVN = Path(shutil.which("mvn") or "mvn")
DOWNSTREAM = ("api", "util", "service", "app")
STAMP = ".fake-const-stamp"


def const_text(project: Path) -> str:
    p = project / "core" / "src" / "main" / "java" / "e2e" / "core" / "Const.java"
    if not p.exists():
        return ""
    return p.read_text(encoding="utf-8")


def snapshot_downstream(project: Path, dest: Path) -> None:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    for mod in DOWNSTREAM:
        src = project / mod / "target"
        if src.exists():
            shutil.copytree(src, dest / mod)


def restore_downstream(project: Path, src_root: Path) -> None:
    for mod in DOWNSTREAM:
        saved = src_root / mod
        live = project / mod / "target"
        if not saved.exists():
            continue
        if live.exists():
            shutil.rmtree(live)
        shutil.copytree(saved, live)


def main() -> int:
    project = Path.cwd()
    stamp_path = project / STAMP
    before = const_text(project)
    prev = stamp_path.read_text(encoding="utf-8") if stamp_path.exists() else None
    backup = project / ".fake-downstream-backup"
    had_build = (project / "service" / "target" / "classes").exists()
    if had_build:
        snapshot_downstream(project, backup)

    env = os.environ.copy()
    env.setdefault("MAVEN_OPTS", "-Xmx256m -XX:+UseSerialGC")
    r = subprocess.run([str(STOCK_MVN), *sys.argv[1:]], env=env)
    if r.returncode != 0:
        return r.returncode

    constant_changed = prev is not None and prev != before and "N =" in before
    if constant_changed and had_build and backup.exists():
        restore_downstream(project, backup)
        sys.stderr.write("fake_broken_mvq: restored downstream classes after constant change\n")

    stamp_path.write_text(before, encoding="utf-8")
    if backup.exists():
        shutil.rmtree(backup, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
