//! Session log for support: one technical text file per run of the program, in
//! `ImageRescue-logs` on the rescue stick (rescue environment) or next to the program.
//!
//! Line: `MM-DD hh:mm:ss.mmm Jn tag text`; `Jn` is the job (`--` outside of one). A file without
//! an `end` line is a session that was cut off. Nothing here may stop or fail a job.
//! Recovery keys and passwords are never written (`scrub`, `args_text`).

use crate::jobs::{unix_now, Stage};
use imgcore::{DamageStatus, Phase};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

pub const DIR: &str = "ImageRescue-logs";

struct State {
    /// Everything said so far: written again as a whole when the log moves to another drive.
    lines: Vec<String>,
    name: String,
    /// Folder of a backup in use: the log goes there when there is no rescue stick to write to.
    near: Option<PathBuf>,
    /// Last messages: a job says most things twice, to the user and to the log beside the image.
    recent: VecDeque<(&'static str, String)>,
}

struct Files {
    now: Option<PathBuf>,
    looked: Option<Instant>,
    /// Lines each file has.
    has: Vec<(PathBuf, usize)>,
}

static ON: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State { lines: Vec::new(), name: String::new(), near: None, recent: VecDeque::new() });
static FILES: Mutex<Files> = Mutex::new(Files { now: None, looked: None, has: Vec::new() });
static WAKE: Condvar = Condvar::new();
/// The running job (0: none) and the last number given.
static JOB: AtomicU32 = AtomicU32::new(0);
static LAST_JOB: AtomicU32 = AtomicU32::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// For a program that is about to end: whoever holds the lock may never give it back.
fn lock_soon<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    for _ in 0..40 {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    None
}

/// Starts the log of this process. `tool`: "gui" or "cimg" (one file a day).
pub fn begin(tool: &str) {
    if ON.swap(true, Ordering::Relaxed) {
        return;
    }
    let (y, mo, d, h, mi, s, _) = local_time();
    let pe = crate::pe::is_winpe();
    // The rescue environment gives itself a random computer name: the model says more.
    let pc = if pe { crate::sysinfo::model() } else { std::env::var("COMPUTERNAME").ok() }.unwrap_or_default();
    let time = if tool == "cimg" { "cimg".into() } else { format!("{h:02}{mi:02}{s:02}") };
    let name = format!("{y:04}{mo:02}{d:02}-{time}-{}-{}.log", if pe { "pe" } else { "win" }, crate::savedrivers::safe_name(&pc));
    lock(&STATE).name = name;
    std::thread::spawn(|| loop {
        let seen = lock(&STATE).lines.len();
        write_out(lock(&FILES));
        let g = lock(&STATE);
        // Also without news now and then: the stick may be back.
        if g.lines.len() == seen {
            drop(WAKE.wait_timeout(g, Duration::from_secs(5)));
        }
    });
    let exe = std::env::current_exe().unwrap_or_default();
    let built = std::fs::metadata(&exe).ok().and_then(|m| Some((m.len(), m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())));
    let (len, at) = built.map_or((0, String::new()), |(l, t)| (l, crate::images::fmt_time(t)));
    line(
        "begin",
        &format!(
            "ImageRescue {} commit={} tool={tool} env={} pid={} admin={} utc={} uptime_s={} exe=\"{}\" exe_bytes={len} exe_time=\"{at}\"",
            env!("CARGO_PKG_VERSION"),
            env!("IR_COMMIT"),
            if pe { "winpe" } else { "windows" },
            std::process::id(),
            crate::sysinfo::is_admin() as u8,
            unix_now(),
            crate::sysinfo::uptime(),
            exe.display()
        ),
    );
    if tool == "cimg" {
        line("args", &args_text(std::env::args().skip(1)));
    }
}

/// Last line; everything is on the disk when this returns.
pub fn end(how: &str) {
    line("end", how);
    flush();
}

pub fn line(tag: &str, text: &str) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let l = made(tag, text);
    let mut s = lock(&STATE);
    if let Some(tag) = ["msg", "log"].into_iter().find(|t| *t == tag) {
        let bare = ["warning: ", "WARNING: ", "note: "].iter().fold(text.trim(), |t, p| t.strip_prefix(p).unwrap_or(t)).to_string();
        if let Some(i) = s.recent.iter().position(|(t, b)| *t != tag && *b == bare) {
            s.recent.remove(i);
            return;
        }
        s.recent.push_back((tag, bare));
        if s.recent.len() > 60 {
            s.recent.pop_front();
        }
    }
    s.lines.push(l);
    drop(s);
    WAKE.notify_all();
}

/// `line` and `flush` for a program that crashes: never waits long.
pub fn last_words(tag: &str, text: &str) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let l = made(tag, text);
    if let Some(mut s) = lock_soon(&STATE) {
        s.lines.push(l);
    }
    if let Some(f) = lock_soon(&FILES) {
        write_out(f);
    }
}

fn made(tag: &str, text: &str) -> String {
    let (_, mo, d, h, mi, s, ms) = local_time();
    let job = match JOB.load(Ordering::Relaxed) {
        0 => "--".into(),
        n => format!("J{n}"),
    };
    let text = scrub(&text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join(" | "));
    format!("{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03} {job} {tag:<6} {text}\r\n")
}

pub fn flush() {
    write_out(lock(&FILES));
}

/// The file being written, for the user.
pub fn path() -> Option<PathBuf> {
    flush();
    lock(&FILES).now.clone()
}

/// A backup in this folder is in use (its own logs go there too).
pub(crate) fn near(file: &Path) {
    // The RAM disk of the rescue environment is lost at the restart.
    if crate::pe::is_winpe() && file.to_string_lossy().to_ascii_uppercase().starts_with("X:") {
        return;
    }
    if let Some(p) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        lock(&STATE).near = Some(p.to_path_buf());
    }
}

/// Appends what is new. Opened and closed each time: an open file would keep the volume from being
/// locked, and the stick from being pulled.
fn write_out(mut f: MutexGuard<'_, Files>) {
    for _ in 0..2 {
        if f.now.is_none() {
            if f.looked.is_some_and(|t| t.elapsed() < Duration::from_secs(4)) {
                return;
            }
            f.looked = Some(Instant::now());
            f.now = home();
        }
        let Some(p) = f.now.clone() else { return };
        let i = f.has.iter().position(|(q, _)| *q == p).unwrap_or_else(|| {
            f.has.push((p.clone(), 0));
            f.has.len() - 1
        });
        let had = if p.is_file() { f.has[i].1 } else { 0 };
        let Some((text, n)) = lock_soon(&STATE).map(|s| (s.lines[had.min(s.lines.len())..].concat(), s.lines.len())) else { return };
        if text.is_empty() {
            return;
        }
        let r = std::fs::OpenOptions::new().create(true).append(true).open(&p).and_then(|mut o| {
            o.write_all(text.as_bytes())?;
            o.sync_all()
        });
        if r.is_ok() {
            f.has[i].1 = n;
            return;
        }
        f.now = None;
    }
}

/// Where the log can be written. None in the rescue environment as long as there is no place that
/// outlives it.
fn home() -> Option<PathBuf> {
    let (name, near) = {
        let s = lock_soon(&STATE)?;
        (s.name.clone(), s.near.clone())
    };
    let dirs: Vec<PathBuf> = if crate::pe::is_winpe() {
        crate::savedrivers::stick_roots().into_iter().chain(near).collect()
    } else {
        let exe = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
        exe.into_iter().chain(std::env::var_os("ProgramData").map(PathBuf::from)).chain([std::env::temp_dir()]).collect()
    };
    dirs.into_iter().map(|d| d.join(DIR)).find_map(|d| {
        std::fs::create_dir_all(&d).ok()?;
        let p = d.join(&name);
        std::fs::OpenOptions::new().create(true).append(true).open(&p).ok().map(|_| p)
    })
}

/// The logs on a stick that is about to be erased are copied to this session's log folder.
pub(crate) fn keep_logs_of(volume: &str) -> Option<String> {
    let from = PathBuf::from(format!("{}\\{DIR}", volume.trim_end_matches('\\')));
    let list = std::fs::read_dir(&from).ok()?;
    let to = path()?.parent()?.join("from-stick");
    let (mut n, mut bad) = (0, 0);
    for e in list.flatten().filter(|e| e.path().is_file()) {
        let r = std::fs::create_dir_all(&to).and_then(|_| std::fs::copy(e.path(), to.join(e.file_name())));
        if r.is_ok() { n += 1 } else { bad += 1 }
    }
    (n + bad > 0).then(|| format!("logs of the stick: {n} copied to {}{}", to.display(), if bad > 0 { format!(", {bad} could not be copied") } else { String::new() }))
}

// ---------------------------------------------------------------- jobs

struct Progress {
    stage: Option<Stage>,
    since: Instant,
    last: Instant,
    told: Instant,
    told_done: u64,
    done: u64,
    total: u64,
    gap: Duration,
    trouble: Option<(Phase, u64, Instant)>,
}

/// One job of the program, from its start to its result.
pub struct Job {
    n: u32,
    start: Instant,
    unix: u64,
    p: Mutex<Progress>,
}

/// Only these count bytes.
fn in_bytes(s: Stage) -> bool {
    matches!(s, Stage::Backup | Stage::Verify | Stage::Restore | Stage::Usb)
}

fn mib_s(bytes: u64, t: Duration) -> f64 {
    bytes as f64 / 1048576.0 / t.as_secs_f64().max(0.001)
}

impl Job {
    /// Call on the job's own thread, before it does anything: the disks are looked at first.
    pub fn start(what: &str) -> Job {
        let n = LAST_JOB.fetch_add(1, Ordering::Relaxed) + 1;
        JOB.store(n, Ordering::Relaxed);
        line("start", &format!("{what} mem_free={}M", free_mib()));
        crate::sysinfo::log_state(&format!("before-J{n}"));
        let now = Instant::now();
        let p = Progress { stage: None, since: now, last: now, told: now, told_done: 0, done: 0, total: 0, gap: Duration::ZERO, trouble: None };
        Job { n, start: now, unix: unix_now(), p: Mutex::new(p) }
    }

    pub fn progress(&self, stage: Stage, done: u64, total: u64) {
        let mut p = lock(&self.p);
        let now = Instant::now();
        if p.stage != Some(stage) {
            stage_end(&p);
            line("stage", &format!("{} begin{}", stage.label(), if in_bytes(stage) { format!(" total={total}") } else { String::new() }));
            *p = Progress { stage: Some(stage), since: now, last: now, told: now, told_done: done, done, total, gap: Duration::ZERO, trouble: p.trouble };
            return;
        }
        let gap = now - p.last;
        p.gap = p.gap.max(gap);
        (p.last, p.done, p.total) = (now, done, total);
        if !in_bytes(stage) {
            return;
        }
        let pct = done as f64 * 100.0 / total.max(1) as f64;
        if gap >= Duration::from_secs(15) {
            line("gap", &format!("{} no progress for {:.0}s at {pct:.1}%", stage.label(), gap.as_secs_f64()));
        }
        let told = now - p.told;
        if told >= Duration::from_secs(60) {
            line("prog", &format!("{} {pct:.1}% done={done} now={:.0}MiB/s avg={:.0}MiB/s mem_free={}M", stage.label(), mib_s(done.saturating_sub(p.told_done), told), mib_s(done, now - p.since), free_mib()));
            (p.told, p.told_done) = (now, done);
        }
    }

    pub fn damage(&self, st: &DamageStatus) {
        let mut p = lock(&self.p);
        let due = match p.trouble {
            None => true,
            Some((phase, errors, at)) => phase != st.phase || at.elapsed() >= Duration::from_secs(if errors != st.errors { 15 } else { 60 }),
        };
        if due {
            p.trouble = Some((st.phase, st.errors, Instant::now()));
            line("damage", &format!("phase={:?} errors={} saved={} total={} waiting_s={} left_s={}", st.phase, st.errors, st.saved, st.total, st.waiting.as_secs(), st.left.map_or("-".into(), |l| l.as_secs().to_string())));
        }
    }

    /// The result. Call before the user can start the next job.
    pub fn end(&self, r: &Result<String, String>, stopped: bool) {
        stage_end(&lock(&self.p));
        let (how, text) = match r {
            Ok(t) if t.contains("WARNING") => ("OK-WARN", t),
            Ok(t) => ("OK", t),
            Err(e) if stopped => ("STOPPED", e),
            Err(e) => ("FAILED", e),
        };
        line("result", &format!("{how} s={:.1} {text}", self.start.elapsed().as_secs_f64()));
        let _ = JOB.compare_exchange(self.n, 0, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// What Windows itself recorded meanwhile, and what the job changed on the computer. May take
    /// seconds; stops when the next job starts.
    pub fn after(&self) {
        for l in crate::sysinfo::events(unix_now().saturating_sub(self.unix) + 2) {
            line("event", &format!("J{} {l}", self.n));
        }
        if !job_runs() {
            crate::sysinfo::log_state(&format!("after-J{}", self.n));
        }
    }
}

fn stage_end(p: &Progress) {
    let Some(s) = p.stage else { return };
    let t = p.last - p.since;
    let bytes = if in_bytes(s) { format!(" done={} total={} avg={:.0}MiB/s max_gap={:.1}s", p.done, p.total, mib_s(p.done, t), p.gap.as_secs_f64()) } else { String::new() };
    line("stage", &format!("{} end s={:.1}{bytes}", s.label(), p.since.elapsed().as_secs_f64()));
}

pub fn job_runs() -> bool {
    JOB.load(Ordering::Relaxed) != 0
}

fn free_mib() -> u64 {
    imgcore::mem::available().unwrap_or(0) >> 20
}

// ---------------------------------------------------------------- helper programs

/// `Command::output`, logged: exit code, time, and what it said when it failed.
pub(crate) fn output(cmd: &mut Command) -> std::io::Result<Output> {
    let t = Instant::now();
    let r = cmd.output();
    match &r {
        Ok(o) => command(cmd, o.status.code(), t.elapsed(), if o.status.success() { "" } else { "?" }, &[&o.stdout, &o.stderr]),
        Err(e) => command(cmd, None, t.elapsed(), &e.to_string(), &[]),
    }
    r
}

pub(crate) fn command(cmd: &Command, code: Option<i32>, t: Duration, why: &str, said: &[&[u8]]) {
    let name = Path::new(cmd.get_program()).file_name().unwrap_or_default().to_string_lossy().into_owned();
    let args = args_text(cmd.get_args().map(|a| a.to_string_lossy().into_owned()));
    let mut l = format!("{name} {args} exit={} ms={}", code.map_or("-".into(), |c| c.to_string()), t.as_millis());
    if !why.is_empty() {
        let text: String = said.iter().map(|b| crate::console_text(b)).collect();
        let tail = if said.is_empty() { why.to_string() } else { crate::wim::last_lines(&text) };
        l.push_str(&format!(" out: {tail}"));
    }
    line("cmd", &l);
}

/// Arguments as text, without the value after a password option.
fn args_text(args: impl Iterator<Item = String>) -> String {
    let (mut out, mut secret) = (Vec::new(), false);
    for a in args {
        const SECRET: [&str; 3] = ["--password", "-password", "-recoverypassword"];
        let low = a.to_ascii_lowercase();
        let hide = std::mem::replace(&mut secret, SECRET.contains(&low.as_str()));
        let a = match low.split_once('=') {
            Some((k, _)) if SECRET.contains(&k) => format!("{}=***", &a[..k.len()]),
            _ => a,
        };
        out.push(if hide { "***".into() } else if a.contains(' ') || a.is_empty() { format!("\"{a}\"") } else { a });
    }
    out.join(" ")
}

/// Replaces anything that looks like a BitLocker recovery key (48 digits, dashes or blanks between
/// groups of 6).
fn scrub(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (String::with_capacity(text.len()), 0);
    while i < c.len() {
        if c[i].is_ascii_digit() && (i == 0 || !c[i - 1].is_ascii_digit()) {
            let (mut j, mut n) = (i, 0);
            while j < c.len() && n < 48 {
                if c[j].is_ascii_digit() {
                    n += 1;
                } else if !(n % 6 == 0 && matches!(c[j], '-' | ' ') && c[j - 1].is_ascii_digit()) {
                    break;
                }
                j += 1;
            }
            if n == 48 {
                out.push_str("******");
                i = j;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

fn local_time() -> (u16, u16, u16, u16, u16, u16, u16) {
    let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

// ---------------------------------------------------------------- crashes

/// Access violations and the like: code and place (offset in the program file), then the usual end.
pub fn catch_crashes() {
    #[repr(C)]
    struct Record {
        code: u32,
        flags: u32,
        next: *const Record,
        address: usize,
    }
    #[repr(C)]
    struct Pointers {
        record: *const Record,
        context: *const core::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(f: Option<unsafe extern "system" fn(*const Pointers) -> i32>) -> *const core::ffi::c_void;
        fn GetModuleHandleW(name: *const u16) -> usize;
    }
    unsafe extern "system" fn seen(p: *const Pointers) -> i32 {
        let r = &*(*p).record;
        last_words("CRASH", &format!("exception={:#010x} address={:#x} program_offset={:#x}", r.code, r.address, r.address.wrapping_sub(GetModuleHandleW(std::ptr::null()))));
        0
    }
    unsafe { SetUnhandledExceptionFilter(Some(seen)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_passwords_never_reach_the_log() {
        let k = "000011-000022-000033-000044-000055-000066-000077-000088";
        for t in [k.to_string(), k.replace('-', " "), k.replace('-', "")] {
            assert_eq!(scrub(&format!("key {t}, end")), "key ******, end");
        }
        // Sizes, offsets, serial numbers and dates stay.
        for t in ["size=512110190592 off=1048576", "sn=0000_0000_0000_0000_1234_5678", "2026-12-22 21:56:01", "é 123456-123456 x"] {
            assert_eq!(scrub(t), t);
        }
        let a = |s: &str| args_text(s.split(' ').map(String::from));
        assert_eq!(a("net-map x --user u --password --odd --letter Z"), "net-map x --user u --password *** --letter Z");
        assert_eq!(a("net-map x --Password=odd --letter Z"), "net-map x --Password=*** --letter Z");
        assert_eq!(a("-unlock E: -RecoveryPassword 1234"), "-unlock E: -RecoveryPassword ***");
    }
}
