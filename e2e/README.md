# Tests against plain Maven

`diff.py` builds project A with `--tool` and a copy B with stock `mvn clean <goal>`.
It fails if one build succeeds and the other does not, or if any file under classes, test-classes or generated sources differs.
`python e2e/diff.py --list` shows groups. `python e2e/diff.py` runs them against stock Maven.
`python e2e/diff.py --tool path/to/mvq --only sources` tests one group against mvq.
`python e2e/diff.py --seed 1 --steps 12` is random mode; a failure prints seed, step, files, and keeps the dir.
`python e2e/diff.py --tool e2e/fake_broken_mvq.py --only sources` checks that a tool that wrongly skips after a constant changed is caught.
The step `hand-corrupt Service.class` in the group `stale` fails with stock Maven too. Exit 3 means stock incremental Maven differed from a clean build.
Groups are independent, so you can start them as separate processes.

All scripts need `mvn` on PATH and `JAVA_HOME`. They run offline, with the repository in `MVQ_M2_REPO` or else `~/.m2/repository`.
With `MVQ_ONLINE=1` set, Maven downloads what is missing.
`regress.py --mvq path/to/mvq --repo REPO` has one test for each mistake found in review. It also needs Lombok, Error Prone 2.42.0 and
`spring-boot-configuration-processor` in REPO.
`real.py --mvq path/to/mvq --project CLONE --oracle OTHER_DIR -- <maven arguments>` edits CLONE at random and compares it with a clean build in OTHER_DIR.
