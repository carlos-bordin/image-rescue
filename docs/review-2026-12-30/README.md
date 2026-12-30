# Work order: apply the review of 2026-12-30

A review of the whole project at commit `b582d45` found the problems listed in [FINDINGS.md](FINDINGS.md).
74 fixes and 4 patches without a fault behind them (tests, unused fields, documentation) are ready in
`patches/`, one commit each. Every step of the series compiles, and all tests that need no administrator
rights pass at its end. The review session had no administrator rights, so **nothing here has touched a virtual disk,
a snapshot, WinPE or real hardware yet**. Your job: apply the patches, prove them on virtual disks, do the
open work, and hand the owner a kit.

| File | Read it |
|---|---|
| [FINDINGS.md](FINDINGS.md) | in step 2 when a patch conflicts, in step 4 when a test fails, and for the report |
| [VHD-TESTS.md](VHD-TESTS.md) | in step 4, all of it before the first test |
| [OPEN-WORK.md](OPEN-WORK.md) | in steps 5 and 6 |

## Rules

`CLAUDE.md` (disk safety) and `HANDOVER.md` section 6 apply. Added for this work:

- Write targets are VHDX files you created. Get the number with `(Get-VHD <path>).DiskNumber` in the same
  command that writes, or use `tools\vdisk.ps1`, which checks more. `--allow-physical` stays unused.
- Run everything that writes from an elevated session. Without one, do steps 1 to 3 and stop there with a report.
- Before the first test, run `vssadmin list shadowstorage` and add up what the tests will write to C:.
  At about 1 GB for the whole session (build files in `target\` count), ask the owner first: Windows
  drops their restore points when that storage is full. Another drive for the VHDX files avoids it.
- Results are reported as seen. A test you could not run is "not run", with the reason.

## Steps

### 1. Start state

```
git status --short
git log --oneline -1
```

`docs/future-improvements/`, `.agents/`, `.claude/`, `skills-lock.json` are untracked and
belong to the owner; leave them out of your commits unless the owner says otherwise. Create the branch
`review-fixes` from the head of `review-and-session-logs`: `b582d45` plus the commit with this folder.

**Done when** the branch exists, no tracked file is modified, and `cargo test --workspace` in the elevated
session passes before any patch.

### 2. Apply

```
git am (Get-ChildItem docs\review-2026-12-30\patches\*.patch | ForEach-Object FullName)
```

The order matters: later patches build on earlier ones. On `b582d45` all 78 apply without conflicts. On a
newer base, solve a conflict by reading the finding in FINDINGS.md: the described behaviour is the goal, the
patch text is one way there. When newer code already solves it, `git am --skip` and note it.

The patches carry the project's author, `carlos-bordin`. Git on this PC may be set to another name, which would
become the committer here and the author of your own commits. Put these
lines in front of every `git am` and `git commit`, in the same command (the variables end with the shell):

```
$env:GIT_AUTHOR_NAME = $env:GIT_COMMITTER_NAME = git log -1 --format=%an b582d45
$env:GIT_AUTHOR_EMAIL = $env:GIT_COMMITTER_EMAIL = git log -1 --format=%ae b582d45
```

**Done when** `git log --oneline b582d45..` shows every ID of FINDINGS.md's patch tables, or your notes say why one is missing.

### 3. Build and test without disks

```
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release
```

Expected test programs and counts, all passing: cimg 3, gui 2, wincore 53, imgcore unit 27, container 18,
damaged 26, layout 18, mrimg_write 5, recover 9, sector 18, spare 5. Clippy: style warnings only, listed in OPEN-WORK.md.
The first test run rebuilds the dependencies once, because patch X2 changes the test profile.

**Done when** the counts match (or are higher), and both release programs carry the current commit:
`tools\make-kit.ps1` refuses them otherwise (patch B8).

### 4. Test on virtual disks

Run VHD-TESTS.md, V1 first: it is the regression test, and the other results mean little until it passes.
When a test fails, find the cause before changing code. Fix it in a commit of its own that names the finding,
then repeat that test and V1. When a finding turns out to be wrong, revert its patch and say so in FINDINGS.md.

**Done when** every row of VHD-TESTS.md has a result: passed, failed and fixed (commit), or not run (reason).

### 5. Open work

Do part A of OPEN-WORK.md in its order, one commit each, with `cargo test --workspace` after each.

**Done when** every item of part A is committed or has a written reason why not.

### 6. Hand over

1. Ask the owner the questions Q1 to Q6 in part B of OPEN-WORK.md, in one message. Carry out what they decide.
2. Update `HANDOVER.md`: this review, the new kit, what the owner has to test. Correct the "Newest kit" line.
3. Commit, build `--release` once more, run `tools\make-kit.ps1`.
4. Give the owner the kit's full path and the steps of part C of OPEN-WORK.md. They run them on their other machine; wait for the results.

**Done when** the kit's `VERSION.txt` names the last commit, `git status --short` shows no tracked file, and
your final message lists: patches applied, tests failed or not run, the owner's decisions, and what they still have to test.
