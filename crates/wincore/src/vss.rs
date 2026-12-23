//! Volume Shadow Copy requestor, hand-bound (the `windows` crate does not expose
//! IVssBackupComponents). Vtable order was read from the SDK header vsbackup.h
//! (IVssBackupComponents: IUnknown + 48 methods).

use crate::handle::wide;
use crate::jobs::{fmt_bytes, JobUi, Stage, CANCELLED};
use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::{Interface, GUID};
use windows::Win32::Storage::Vss::{
    IVssDifferentialSoftwareSnapshotMgmt, IVssEnumMgmtObject, IVssSnapshotMgmt, VssSnapshotMgmt, VSS_MGMT_OBJECT_PROP, VSS_SNAPSHOT_PROP,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, EOAC_NONE,
    RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

type Hr = i32;

#[link(name = "oleaut32")]
extern "system" {
    fn SysFreeString(s: *mut u16);
}

// Method indices after the 3 IUnknown slots.
const M_INITIALIZE_FOR_BACKUP: usize = 2;
const M_SET_BACKUP_STATE: usize = 3;
const M_GATHER_WRITER_METADATA: usize = 6;
const M_PREPARE_FOR_BACKUP: usize = 11;
const M_ABORT_BACKUP: usize = 12;
const M_GATHER_WRITER_STATUS: usize = 13;
const M_GET_WRITER_STATUS_COUNT: usize = 14;
const M_FREE_WRITER_STATUS: usize = 15;
const M_GET_WRITER_STATUS: usize = 16;
const M_BACKUP_COMPLETE: usize = 24;
const M_SET_CONTEXT: usize = 32;
const M_START_SNAPSHOT_SET: usize = 33;
const M_ADD_TO_SNAPSHOT_SET: usize = 34;
const M_DO_SNAPSHOT_SET: usize = 35;
const M_DELETE_SNAPSHOTS: usize = 36;
const M_GET_SNAPSHOT_PROPERTIES: usize = 39;
const M_IS_VOLUME_SUPPORTED: usize = 41;

// IVssAsync (IUnknown + Cancel, Wait, QueryStatus)
const A_CANCEL: usize = 0;
const A_WAIT: usize = 1;
const A_QUERY_STATUS: usize = 2;

const S_ASYNC_PENDING: Hr = 0x0004_2309;
const S_ASYNC_FINISHED: Hr = 0x0004_230A;

const VSS_CTX_BACKUP: i32 = 0;
/// Not persistent, no writers.
const VSS_CTX_FILE_SHARE_BACKUP: i32 = 0x10;
const VSS_BT_COPY: i32 = 5;
const VSS_OBJECT_SNAPSHOT: i32 = 3;

/// Tests only: when not 0, every snapshot with writers fails with this code just before it is taken.
#[doc(hidden)]
pub static TEST_FAIL: AtomicU32 = AtomicU32::new(0);

fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // May fail with RPC_E_TOO_LATE when already set; harmless.
        let _ = CoInitializeSecurity(None, -1, None, None, RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE, None);
    }
}

unsafe fn vcall<T: Copy>(obj: *mut c_void, idx: usize) -> T {
    let vtbl = *(obj as *const *const *const c_void);
    std::mem::transmute_copy::<*const c_void, T>(&*vtbl.add(3 + idx))
}

unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = *(obj as *const *const *const c_void);
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute_copy(&*vtbl.add(2));
        f(obj);
    }
}

/// Why a snapshot could not be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fail {
    step: &'static str,
    hr: u32,
}

const E_PROVIDER_VETO: u32 = 0x8004_2306;
const E_UNEXPECTED: u32 = 0x8004_2302;
const E_UNEXPECTED_PROVIDER: u32 = 0x8004_230F;
const E_FLUSH_TIMEOUT: u32 = 0x8004_2313;
const E_HOLD_TIMEOUT: u32 = 0x8004_2314;
const E_UNEXPECTED_WRITER: u32 = 0x8004_2315;
const E_IN_PROGRESS: u32 = 0x8004_2316;
const E_WRITER_INFRASTRUCTURE: u32 = 0x8004_2318;
const E_WRITER_NOT_RESPONDING: u32 = 0x8004_2319;
const E_TXF_FREEZE_TIMEOUT: u32 = 0x8004_2328;
const E_TXF_THAW_TIMEOUT: u32 = 0x8004_2329;

/// The user cancelled (E_ABORT).
const E_ABORTED: u32 = 0x8000_4004;

const GATHER_METADATA: &str = "gather writer metadata";
const PREPARE_BACKUP: &str = "prepare for backup";

impl Fail {
    /// A second try may work.
    fn passing(&self) -> bool {
        matches!(
            self.hr,
            E_PROVIDER_VETO | E_UNEXPECTED_PROVIDER | E_FLUSH_TIMEOUT | E_HOLD_TIMEOUT | E_IN_PROGRESS | E_WRITER_NOT_RESPONDING | E_TXF_FREEZE_TIMEOUT | E_TXF_THAW_TIMEOUT
        )
    }

    /// It may work when the running programs (writers) are left out.
    fn writers_may_be_why(&self) -> bool {
        match self.hr {
            E_PROVIDER_VETO | E_UNEXPECTED_PROVIDER | E_FLUSH_TIMEOUT | E_HOLD_TIMEOUT | E_UNEXPECTED | E_UNEXPECTED_WRITER
            | E_WRITER_INFRASTRUCTURE | E_WRITER_NOT_RESPONDING | E_TXF_FREEZE_TIMEOUT | E_TXF_THAW_TIMEOUT => true,
            0x8004_2304 | 0x8004_230C | 0x8004_230E | 0x8004_2312 | E_IN_PROGRESS | 0x8004_2317 | 0x8004_231F | 0x8004_2327 => false,
            // These steps only talk to the writers; access denied or a service that is off is not theirs.
            _ => [GATHER_METADATA, PREPARE_BACKUP].contains(&self.step) && self.hr >> 16 == 0x8004,
        }
    }

    /// Cause, and what to do about it.
    fn explain(&self) -> &'static str {
        match self.hr {
            0x8007_0422 => "the Volume Shadow Copy service is turned off. Open Services in Windows, set \"Volume Shadow Copy\" to Manual, and try again",
            0x8007_0005 => "access was denied. Run this program as administrator",
            0x8004_231F => "there is not enough room for it. Free some space on this disk's drives (at least 320 MB on each), and try again",
            E_IN_PROGRESS => "another program is making a snapshot. Wait until it has finished, and try again",
            0x8004_2317 | 0x8004_2312 => "Windows already keeps as many snapshots as it can. Delete old restore points, and try again",
            0x8004_2327 => "Windows must be restarted first",
            0x8004_230C | 0x8004_230E => "a volume of this disk does not support snapshots",
            0x8004_2304 => "the snapshot component of Windows is not registered (Windows may be damaged)",
            E_FLUSH_TIMEOUT | E_HOLD_TIMEOUT | E_TXF_FREEZE_TIMEOUT | E_TXF_THAW_TIMEOUT => "the disk was too busy. Close programs that write a lot, and try again",
            E_WRITER_NOT_RESPONDING | E_WRITER_INFRASTRUCTURE | E_UNEXPECTED_WRITER => "a running program did not answer. Restart Windows, and try again",
            _ => "Windows gives no clear reason. Restart Windows and try again; the Application log in Event Viewer (source VSS) may say more",
        }
    }
}

impl Fail {
    /// The cause alone, without the advice.
    fn cause(&self) -> String {
        format!("{} (VSS {}, {:#010x})", self.explain().split(". ").next().unwrap_or(""), self.step, self.hr)
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Windows could not take a snapshot: {} (VSS {}, {:#010x})", self.explain(), self.step, self.hr)
    }
}

impl From<Fail> for io::Error {
    fn from(f: Fail) -> io::Error {
        io::Error::other(f.to_string())
    }
}

fn hr_err(step: &'static str, hr: Hr) -> Fail {
    Fail { step, hr: hr as u32 }
}

/// Longest time the running programs get for one step.
const WRITER_WAIT: u32 = 300_000;
/// Longest time for taking the snapshot itself (VSS has its own, shorter limits inside).
const SNAPSHOT_WAIT: u32 = 900_000;

/// Waits at most `ms`; an operation still running then is cancelled and counts as "not responding".
fn wait_async(pasync: *mut c_void, what: &'static str, ms: u32, cancelled: &dyn Fn() -> bool) -> Result<(), Fail> {
    if pasync.is_null() {
        return Err(hr_err(what, 0x8000_4003u32 as i32));
    }
    unsafe {
        let wait: unsafe extern "system" fn(*mut c_void, u32) -> Hr = vcall(pasync, A_WAIT);
        let qs: unsafe extern "system" fn(*mut c_void, *mut Hr, *mut i32) -> Hr = vcall(pasync, A_QUERY_STATUS);
        let start = std::time::Instant::now();
        let mut st: Hr = 0;
        let mut rsv = 0i32;
        let hr = loop {
            let hr = wait(pasync, 500);
            if hr < 0 {
                break hr;
            }
            let hr = qs(pasync, &mut st, &mut rsv);
            if hr < 0 || st != S_ASYNC_PENDING {
                break hr;
            }
            let stop = cancelled();
            if stop || start.elapsed().as_millis() > ms as u128 {
                let cancel: unsafe extern "system" fn(*mut c_void) -> Hr = vcall(pasync, A_CANCEL);
                cancel(pasync);
                st = if stop { E_ABORTED } else { E_WRITER_NOT_RESPONDING } as i32;
                break 0;
            }
        };
        release(pasync);
        if hr < 0 {
            return Err(hr_err(what, hr));
        }
        if st < 0 || (st != S_ASYNC_FINISHED && st != 0) {
            return Err(hr_err(what, st));
        }
        Ok(())
    }
}

/// One VSS snapshot set holding a consistent point-in-time view of some volumes.
/// Snapshots are deleted when this is dropped.
pub struct SnapshotSet {
    comp: *mut c_void,
    snaps: Vec<(String, GUID, String)>, // (volume path, snapshot id, device path)
    /// Programs (VSS writers) that did not get their files into a consistent state.
    pub failed_writers: Vec<String>,
    /// One of them failed for a reason that may be gone at a second try.
    retry_may_help: bool,
    /// The running programs took part. If not, the files are as after a power cut.
    writers: bool,
    /// Set once everything was read: only then are the writers told that the backup is complete.
    pub succeeded: bool,
}

/// A writer state that means "failed" (VSS_WS_FAILED_AT_*, vss.h), in words. 5, waiting for
/// backup complete, is the normal state after a snapshot.
fn writer_failed_at(state: i32) -> Option<&'static str> {
    Some(match state {
        6 => "identify",
        7 => "prepare backup",
        8 => "prepare snapshot",
        9 => "freeze",
        10 => "thaw",
        11 => "post snapshot",
        12 => "backup complete",
        13 => "pre-restore",
        14 => "post-restore",
        15 => "shutdown",
        _ => return None,
    })
}

/// Why a writer failed (VSS_E_WRITERERROR_*).
fn writer_reason(hr: Hr) -> String {
    match hr as u32 {
        0x800423F0 => "the snapshot does not hold all its volumes".into(),
        0x800423F1 => "it ran out of resources".into(),
        0x800423F2 => "it timed out between freeze and thaw".into(),
        0x800423F3 => "a temporary error; trying again may work".into(),
        0x800423F4 => "an error that will happen again until it is fixed".into(),
        0x80042319 => "it did not respond".into(),
        0x80042409 => "its state is not available".into(),
        x => format!("error {x:#010x}"),
    }
}

/// The writer's error may be gone at a second try.
fn writer_retryable(why: Hr) -> bool {
    matches!(why as u32, 0x800423F1..=0x800423F3 | E_WRITER_NOT_RESPONDING | 0x80042409)
}

/// What to report about a writer, None when it did its part. A writer that does not respond
/// can have a normal state and only an error code.
fn writer_failure(state: i32, why: Hr) -> Option<String> {
    match writer_failed_at(state) {
        Some(at) => Some(format!("failed at {at}: {}", writer_reason(why))),
        None if why < 0 => Some(writer_reason(why)),
        None => None,
    }
}

unsafe impl Send for SnapshotSet {}

impl SnapshotSet {
    /// Creates a snapshot of each volume (given as `\\?\Volume{GUID}\`), with the running programs'
    /// help (`writers`) or without. Volumes VSS cannot snapshot are returned in the second element;
    /// an error on a volume in `must` is an error.
    pub fn create(volumes: &[String], must: &[String], writers: bool, cancelled: &dyn Fn() -> bool) -> Result<(SnapshotSet, Vec<String>), Fail> {
        com_init();
        unsafe {
            let dll = LoadLibraryExW(wide("vssapi.dll").as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if dll.is_null() {
                return Err(hr_err("load vssapi.dll", 0x8007_007Eu32 as i32));
            }
            let name = b"CreateVssBackupComponentsInternal\0";
            let proc = GetProcAddress(dll as HANDLE, name.as_ptr());
            let proc = proc.ok_or_else(|| hr_err("load vssapi.dll", 0x8007_007Fu32 as i32))?;
            let create: unsafe extern "system" fn(*mut *mut c_void) -> Hr = std::mem::transmute(proc);
            let mut comp: *mut c_void = std::ptr::null_mut();
            let hr = create(&mut comp);
            if hr < 0 || comp.is_null() {
                return Err(hr_err("create components", hr));
            }
            let mut set = SnapshotSet { comp, snaps: Vec::new(), failed_writers: Vec::new(), retry_may_help: false, writers, succeeded: false };

            let init: unsafe extern "system" fn(*mut c_void, *const u16) -> Hr = vcall(comp, M_INITIALIZE_FOR_BACKUP);
            let hr = init(comp, std::ptr::null());
            if hr < 0 {
                return Err(hr_err("initialize", hr));
            }
            let set_ctx: unsafe extern "system" fn(*mut c_void, i32) -> Hr = vcall(comp, M_SET_CONTEXT);
            let hr = set_ctx(comp, if writers { VSS_CTX_BACKUP } else { VSS_CTX_FILE_SHARE_BACKUP });
            if hr < 0 {
                return Err(hr_err("set context", hr));
            }
            let set_state: unsafe extern "system" fn(*mut c_void, u8, u8, i32, u8) -> Hr =
                vcall(comp, M_SET_BACKUP_STATE);
            let hr = set_state(comp, 0, 0, VSS_BT_COPY, 0);
            if hr < 0 {
                return Err(hr_err("set backup state", hr));
            }
            if writers {
                let gather: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr =
                    vcall(comp, M_GATHER_WRITER_METADATA);
                let mut pa: *mut c_void = std::ptr::null_mut();
                let hr = gather(comp, &mut pa);
                if hr < 0 {
                    return Err(hr_err(GATHER_METADATA, hr));
                }
                wait_async(pa, GATHER_METADATA, WRITER_WAIT, cancelled)?;
            }

            let start: unsafe extern "system" fn(*mut c_void, *mut GUID) -> Hr = vcall(comp, M_START_SNAPSHOT_SET);
            let mut set_id = GUID::zeroed();
            let hr = start(comp, &mut set_id);
            if hr < 0 {
                return Err(hr_err("start snapshot set", hr));
            }
            let supported: unsafe extern "system" fn(*mut c_void, GUID, *const u16, *mut i32) -> Hr =
                vcall(comp, M_IS_VOLUME_SUPPORTED);
            let add: unsafe extern "system" fn(*mut c_void, *const u16, GUID, *mut GUID) -> Hr =
                vcall(comp, M_ADD_TO_SNAPSHOT_SET);
            let mut added: Vec<(String, GUID)> = Vec::new();
            let mut skipped = Vec::new();
            for v in volumes {
                let w = wide(v);
                let mut ok = 0i32;
                let hr = supported(comp, GUID::zeroed(), w.as_ptr(), &mut ok);
                if hr < 0 && must.contains(v) {
                    return Err(hr_err("check a volume", hr));
                }
                if hr < 0 || ok == 0 {
                    skipped.push(v.clone());
                    continue;
                }
                let mut sid = GUID::zeroed();
                let hr = add(comp, w.as_ptr(), GUID::zeroed(), &mut sid);
                if hr < 0 && must.contains(v) {
                    return Err(hr_err("add a volume", hr));
                }
                if hr < 0 {
                    skipped.push(v.clone());
                    continue;
                }
                added.push((v.clone(), sid));
            }
            if added.is_empty() {
                return Ok((set, skipped));
            }
            if writers {
                let prep: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(comp, M_PREPARE_FOR_BACKUP);
                let mut pa: *mut c_void = std::ptr::null_mut();
                let hr = prep(comp, &mut pa);
                if hr < 0 {
                    return Err(hr_err(PREPARE_BACKUP, hr));
                }
                wait_async(pa, PREPARE_BACKUP, WRITER_WAIT, cancelled)?;
                let forced = TEST_FAIL.load(Ordering::Relaxed);
                if forced != 0 {
                    return Err(Fail { step: "forced by a test", hr: forced });
                }
            }
            let doit: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(comp, M_DO_SNAPSHOT_SET);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = doit(comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("create snapshot set", hr));
            }
            wait_async(pa, "create snapshot set", SNAPSHOT_WAIT, cancelled)?;

            let getp: unsafe extern "system" fn(*mut c_void, GUID, *mut VSS_SNAPSHOT_PROP) -> Hr =
                vcall(comp, M_GET_SNAPSHOT_PROPERTIES);
            for (vol, sid) in added {
                let mut prop: VSS_SNAPSHOT_PROP = std::mem::zeroed();
                let hr = getp(comp, sid, &mut prop);
                if hr < 0 {
                    return Err(hr_err("get snapshot properties", hr));
                }
                let dev = prop.m_pwszSnapshotDeviceObject;
                let path = if dev.is_null() {
                    String::new()
                } else {
                    let mut n = 0usize;
                    while *dev.add(n) != 0 {
                        n += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(dev, n))
                };
                for p in [
                    prop.m_pwszSnapshotDeviceObject,
                    prop.m_pwszOriginalVolumeName,
                    prop.m_pwszOriginatingMachine,
                    prop.m_pwszServiceMachine,
                    prop.m_pwszExposedName,
                    prop.m_pwszExposedPath,
                ] {
                    if !p.is_null() {
                        CoTaskMemFree(Some(p as *const c_void));
                    }
                }
                set.snaps.push((vol, sid, path));
            }
            if writers {
                if let Err(e) = set.read_writer_status() {
                    set.failed_writers.push(format!("unknown: the writers' state could not be read ({}, {:#010x})", e.step, e.hr));
                }
            }
            Ok((set, skipped))
        }
    }

    /// Asks every writer how it did. A failed writer's files are in the snapshot, but only as
    /// they would be after a power cut.
    fn read_writer_status(&mut self) -> Result<(), Fail> {
        unsafe {
            let gather: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(self.comp, M_GATHER_WRITER_STATUS);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = gather(self.comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("gather writer status", hr));
            }
            wait_async(pa, "gather writer status", 120_000, &|| false)?;
            let count: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr = vcall(self.comp, M_GET_WRITER_STATUS_COUNT);
            let mut n = 0u32;
            let hr = count(self.comp, &mut n);
            if hr < 0 {
                return Err(hr_err("count writers", hr));
            }
            let get: unsafe extern "system" fn(*mut c_void, u32, *mut GUID, *mut GUID, *mut *mut u16, *mut i32, *mut Hr) -> Hr =
                vcall(self.comp, M_GET_WRITER_STATUS);
            for i in 0..n {
                let (mut inst, mut id) = (GUID::zeroed(), GUID::zeroed());
                let mut name: *mut u16 = std::ptr::null_mut();
                let (mut state, mut why) = (0i32, 0i32);
                let hr = get(self.comp, i, &mut inst, &mut id, &mut name, &mut state, &mut why);
                if hr < 0 {
                    self.failed_writers.push(format!("writer {} of {n} (its state could not be read: {:#010x})", i + 1, hr as u32));
                    continue;
                }
                let text = if name.is_null() {
                    "unnamed writer".to_string()
                } else {
                    let len = (0..).take_while(|&k| *name.add(k) != 0).count();
                    let t = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                    SysFreeString(name);
                    t
                };
                if let Some(f) = writer_failure(state, why) {
                    self.failed_writers.push(format!("{text} ({f})"));
                    self.retry_may_help |= writer_retryable(why);
                }
            }
            let free: unsafe extern "system" fn(*mut c_void) -> Hr = vcall(self.comp, M_FREE_WRITER_STATUS);
            free(self.comp);
        }
        Ok(())
    }

    /// `(volume path, snapshot device path)` for every snapshot taken, e.g.
    /// `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy7`.
    pub fn devices(&self) -> Vec<(String, String)> {
        self.snaps.iter().map(|(v, _, d)| (v.clone(), d.clone())).collect()
    }
}

impl Drop for SnapshotSet {
    fn drop(&mut self) {
        unsafe {
            if self.writers && self.succeeded && !self.snaps.is_empty() {
                // Tells the writers the backup is over (they otherwise wait for a timeout).
                let done: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(self.comp, M_BACKUP_COMPLETE);
                let mut pa: *mut c_void = std::ptr::null_mut();
                if done(self.comp, &mut pa) >= 0 && !pa.is_null() {
                    let _ = wait_async(pa, "backup complete", 60_000, &|| false);
                }
            }
            let del: unsafe extern "system" fn(*mut c_void, GUID, i32, i32, *mut i32, *mut GUID) -> Hr =
                vcall(self.comp, M_DELETE_SNAPSHOTS);
            for (_, sid, _) in &self.snaps {
                let mut n = 0i32;
                let mut bad = GUID::zeroed();
                let _ = del(self.comp, *sid, VSS_OBJECT_SNAPSHOT, 1, &mut n, &mut bad);
            }
            if self.writers && !self.succeeded {
                // Tells the writers not to wait for the end of this backup.
                let abort: unsafe extern "system" fn(*mut c_void) -> Hr = vcall(self.comp, M_ABORT_BACKUP);
                abort(self.comp);
            }
            release(self.comp);
        }
    }
}

// ---------------------------------------------------------------- retries

/// What `take_snapshots` got.
pub struct Snapshots {
    /// None: no volume could be snapshotted (only volumes that may be read live were asked for).
    pub set: Option<SnapshotSet>,
    /// Volumes without a snapshot.
    pub skipped: Vec<String>,
    /// Why the running programs were left out; None = they took part.
    pub crash: Option<String>,
    /// What did not work at first (for the log).
    pub steps: Vec<String>,
}

/// Snapshots the volumes `must` and, where Windows can, `may`. Failures that may pass are tried
/// again once after a pause; then the running programs (writers) are left out if they may be the cause.
pub fn take_snapshots(must: &[String], may: &[String], ui: &dyn JobUi) -> io::Result<Snapshots> {
    // Asking costs little; a refused set costs seconds and can take the others down with it.
    let (may, never): (Vec<String>, Vec<String>) = match SnapshotSpace::open() {
        Some(s) => may.iter().cloned().partition(|v| s.places(v).is_none_or(|p| !p.is_empty())),
        None => (may.to_vec(), Vec::new()),
    };
    let mut steps = Vec::new();
    let cancelled = || ui.cancelled();
    let mut say = |text: String, wait: bool| -> io::Result<()> {
        ui.message(&text);
        steps.push(text);
        for s in 0..if wait { RETRY_SECONDS * 10 } else { 0 } {
            if ui.cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
            }
            if s % 10 == 0 {
                ui.progress(Stage::Plan, s / 10, RETRY_SECONDS);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        ui.progress(Stage::Plan, 0, 1);
        Ok(())
    };
    let mut take = |v: &[String], w: bool| if ui.cancelled() { Err(Fail { step: "start", hr: E_ABORTED }) } else { traced(v, w, || SnapshotSet::create(v, must, w, &cancelled)) };
    let mut r = ladder(must, &may, &mut take, &|s| (s.failed_writers.len(), s.retry_may_help), &mut say)?;
    r.skipped.extend(never);
    // Volumes VSS refused one by one can leave an empty set.
    let set = r.set.filter(|s| !s.snaps.is_empty());
    Ok(Snapshots { crash: r.crash.filter(|_| set.is_some()), set, skipped: r.skipped, steps })
}

/// One try at a snapshot, for the session log.
fn traced(volumes: &[String], writers: bool, take: impl FnOnce() -> Result<(SnapshotSet, Vec<String>), Fail>) -> Result<(SnapshotSet, Vec<String>), Fail> {
    let t = std::time::Instant::now();
    let r = take();
    let what = match &r {
        Ok((s, skipped)) => format!("ok snapshots={} skipped={} writers_failed=[{}] retry_may_help={}", s.snaps.len(), skipped.len(), s.failed_writers.join("; "), s.retry_may_help as u8),
        Err(e) => format!("FAILED step=\"{}\" hr={:#010x}", e.step, e.hr),
    };
    crate::trace::line("vss", &format!("volumes={} writers={} ms={} {what}", volumes.len(), writers as u8, t.elapsed().as_millis()));
    r
}

const RETRY_SECONDS: u64 = 30;

struct Ladder<T> {
    set: Option<T>,
    skipped: Vec<String>,
    crash: Option<String>,
}

/// The order of tries. `state` says how many writers failed in a set, and whether that may pass;
/// `say` tells what happens, and waits if its second argument is set.
fn ladder<T>(
    must: &[String],
    may: &[String],
    take: &mut dyn FnMut(&[String], bool) -> Result<(T, Vec<String>), Fail>,
    state: &dyn Fn(&T) -> (usize, bool),
    say: &mut dyn FnMut(String, bool) -> io::Result<()>,
) -> io::Result<Ladder<T>> {
    if must.is_empty() && may.is_empty() {
        return Ok(Ladder { set: None, skipped: Vec::new(), crash: None });
    }
    let (mut all, mut paused) = (!may.is_empty(), false);
    let mut crash: Option<String> = None;
    let mut first: Option<(T, Vec<String>)> = None;
    loop {
        let volumes: Vec<String> = must.iter().chain(may.iter().filter(|_| all)).cloned().collect();
        match take(&volumes, crash.is_none()) {
            Ok(got) => {
                let (failed, passing) = state(&got.0);
                if failed > 0 && passing && !paused {
                    paused = true;
                    say(format!("Some programs were not ready for the snapshot. Trying again in {RETRY_SECONDS} seconds..."), true)?;
                    first = Some(got);
                    continue;
                }
                // The first one is still good if the second is no better.
                let (set, mut skipped) = match first {
                    Some(f) if state(&f.0).0 < failed => f,
                    _ => got,
                };
                if !all {
                    skipped.extend(may.iter().cloned());
                }
                return Ok(Ladder { set: Some(set), skipped, crash });
            }
            Err(e) => {
                if e.hr == E_ABORTED {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
                }
                if let Some((set, mut skipped)) = first {
                    if !all {
                        skipped.extend(may.iter().cloned());
                    }
                    return Ok(Ladder { set: Some(set), skipped, crash: None });
                }
                if e.passing() && !paused {
                    paused = true;
                    say(format!("Windows could not take a snapshot: {}. Trying again in {RETRY_SECONDS} seconds...", e.cause()), true)?;
                } else if all && !must.is_empty() {
                    // One volume can make the whole set fail: go on with those that need a snapshot.
                    all = false;
                    say(format!("Windows could not take a snapshot: {}. Trying without the FAT, exFAT and ReFS volumes...", e.cause()), false)?;
                } else if crash.is_none() && e.writers_may_be_why() {
                    say(format!("Windows could not take a snapshot: {}. Trying without the help of the running programs...", e.cause()), false)?;
                    crash = Some(e.cause());
                    all = !may.is_empty();
                } else if must.is_empty() {
                    return Ok(Ladder { set: None, skipped: may.to_vec(), crash: None });
                } else {
                    return Err(e.into());
                }
            }
        }
    }
}

// ---------------------------------------------------------------- room for snapshots

/// The part of VSS that knows where a volume's snapshot data goes.
struct SnapshotSpace(IVssDifferentialSoftwareSnapshotMgmt);

/// The snapshot provider that is part of Windows.
const SYSTEM_PROVIDER: GUID = GUID::from_u128(0xb5946137_7b9f_4925_af80_51abd60b20d5);

impl SnapshotSpace {
    fn open() -> Option<SnapshotSpace> {
        com_init();
        unsafe {
            let m: IVssSnapshotMgmt = CoCreateInstance(&VssSnapshotMgmt, None, CLSCTX_ALL).ok()?;
            m.GetProviderMgmtInterface(SYSTEM_PROVIDER, &IVssDifferentialSoftwareSnapshotMgmt::IID).ok()?.cast().ok().map(SnapshotSpace)
        }
    }

    /// Free bytes of every volume that can hold the snapshot data of `volume`; empty: it cannot be
    /// snapshotted (FAT on virtual disks, for one). None: Windows did not say.
    fn places(&self, volume: &str) -> Option<Vec<u64>> {
        let e = unsafe { self.0.QueryVolumesSupportedForDiffAreas(wide(volume).as_ptr()) }.ok()?;
        Some(each(&e, |p| unsafe {
            let d = p.Obj.DiffVol;
            CoTaskMemFree(Some(d.m_pwszVolumeName as *const c_void));
            CoTaskMemFree(Some(d.m_pwszVolumeDisplayName as *const c_void));
            d.m_llVolumeFreeSpace.max(0) as u64
        }))
    }

    /// The most space snapshots of `volume` may take, if a limit is set.
    fn limit(&self, volume: &str) -> Option<u64> {
        let e = unsafe { self.0.QueryDiffAreasForVolume(wide(volume).as_ptr()) }.ok()?;
        each(&e, |p| unsafe {
            let d = p.Obj.DiffArea;
            CoTaskMemFree(Some(d.m_pwszVolumeName as *const c_void));
            CoTaskMemFree(Some(d.m_pwszDiffAreaVolumeName as *const c_void));
            d.m_llMaximumDiffSpace
        })
        .into_iter()
        .filter(|&m| m >= 0)
        .map(|m| m as u64)
        .max()
    }
}

fn each<R>(e: &IVssEnumMgmtObject, mut f: impl FnMut(&VSS_MGMT_OBJECT_PROP) -> R) -> Vec<R> {
    let mut out = Vec::new();
    loop {
        let mut o = [VSS_MGMT_OBJECT_PROP::default()];
        let mut n = 0u32;
        if unsafe { e.Next(&mut o, &mut n) }.is_err() || n == 0 {
            return out;
        }
        out.push(f(&o[0]));
    }
}

/// Least room Windows needs for the snapshot data of a volume of `len` bytes.
fn least_room(len: u64) -> u64 {
    if len > 500 << 20 { 320 << 20 } else { 32 << 20 }
}

/// Reasons a snapshot of these volumes (path, name to show, length) will probably fail. Quick, read-only.
/// Works on its own thread: the caller can be a window, whose dialogs need another kind of COM thread.
pub fn preflight(volumes: Vec<(String, String, u64)>) -> Vec<String> {
    std::thread::spawn(move || preflight_here(&volumes)).join().unwrap_or_default()
}

fn preflight_here(volumes: &[(String, String, u64)]) -> Vec<String> {
    for (service, name) in [("VSS", "Volume Shadow Copy"), ("swprv", "Microsoft Software Shadow Copy Provider")] {
        if crate::target::reg_dword(&format!("SYSTEM\\CurrentControlSet\\Services\\{service}"), "Start") == Some(4) {
            return vec![format!("the Windows service \"{name}\" is turned off, so no snapshot can be taken. Open Services in Windows and set it to Manual")];
        }
    }
    let Some(space) = SnapshotSpace::open() else { return Vec::new() };
    let mut out = Vec::new();
    for (path, name, len) in volumes {
        let need = least_room(*len);
        if let Some(free) = space.places(path).and_then(|p| p.into_iter().max()).filter(|&f| f < need) {
            out.push(format!("no drive has more than {} free for the snapshot of {name}, and Windows needs about {}; the backup may stop. Free some space on this disk first", fmt_bytes(free), fmt_bytes(need)));
        } else if let Some(max) = space.limit(path).filter(|&m| m < need) {
            out.push(format!("Windows may use only {} for snapshots of {name}; if programs write a lot during the backup, it may stop", fmt_bytes(max)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: [&str; 2] = ["ntfs", "fat"];

    /// Runs the ladder with scripted results (Ok = failed writers, may pass); returns
    /// (what was tried, pauses, result).
    fn run(must: bool, may: bool, script: &[Result<(usize, bool), u32>]) -> (Vec<String>, usize, Result<(Option<usize>, Vec<String>, bool), String>) {
        let (mut tried, mut pauses, mut i) = (Vec::new(), 0, 0);
        let list = |on: bool, n: usize| if on { vec![V[n].to_string()] } else { Vec::new() };
        let r = ladder(
            &list(must, 0),
            &list(may, 1),
            &mut |v, w| {
                tried.push(format!("{}{}", v.join("+"), if w { "" } else { " alone" }));
                i += 1;
                script[i - 1].map(|s| (s, Vec::new())).map_err(|hr| Fail { step: "create snapshot set", hr })
            },
            &|s: &(usize, bool)| *s,
            &mut |_, wait| {
                pauses += wait as usize;
                Ok(())
            },
        );
        assert_eq!(i, script.len(), "every scripted result is used");
        (tried, pauses, r.map(|l| (l.set.map(|s| s.0), l.skipped, l.crash.is_some())).map_err(|e| e.to_string()))
    }

    #[test]
    fn a_good_snapshot_is_taken_at_once() {
        assert_eq!(run(true, true, &[Ok((0, false))]), (vec!["ntfs+fat".into()], 0, Ok((Some(0), vec![], false))));
    }

    #[test]
    fn timeouts_are_retried_then_writers_are_left_out() {
        let t = Err(E_HOLD_TIMEOUT);
        assert_eq!(run(true, false, &[t, Ok((0, false))]), (vec!["ntfs".into(), "ntfs".into()], 1, Ok((Some(0), vec![], false))));
        let (tried, pauses, r) = run(true, false, &[t, t, Ok((0, false))]);
        assert_eq!((tried[2].as_str(), pauses, r), ("ntfs alone", 1, Ok((Some(0), vec![], true))));
        let (tried, _, r) = run(true, false, &[t, t, t]);
        assert_eq!(tried.len(), 3);
        assert!(r.unwrap_err().contains("too busy"));
    }

    #[test]
    fn no_room_is_not_blamed_on_the_writers() {
        let (tried, pauses, r) = run(true, false, &[Err(0x8004231F)]);
        assert_eq!((tried.len(), pauses), (1, 0));
        assert!(r.unwrap_err().contains("not enough room"));
        for hr in [0x80070005, 0x80070422, 0x80042327, 0x8004230C] {
            assert!(!Fail { step: GATHER_METADATA, hr }.writers_may_be_why(), "{hr:#x}");
        }
    }

    #[test]
    fn fat_volumes_never_cost_the_ntfs_snapshot() {
        let no = Err(0x8004231F);
        assert_eq!(run(true, true, &[no, Ok((0, false))]), (vec!["ntfs+fat".into(), "ntfs".into()], 0, Ok((Some(0), vec!["fat".into()], false))));
        // Alone on their disk: read live, as before.
        assert_eq!(run(false, true, &[no]).2, Ok((None, vec!["fat".into()], false)));
        let t = Err(E_FLUSH_TIMEOUT);
        let (tried, _, r) = run(true, true, &[t, t, t, t, Ok((0, false))]);
        assert_eq!(tried, ["ntfs+fat", "ntfs+fat", "ntfs", "ntfs+fat alone", "ntfs alone"]);
        assert_eq!(r, Ok((Some(0), vec!["fat".into()], true)));
    }

    #[test]
    fn a_failed_writer_gets_one_more_chance() {
        assert_eq!(run(true, false, &[Ok((2, true)), Ok((0, false))]).2, Ok((Some(0), vec![], false)));
        assert_eq!(run(true, false, &[Ok((1, true)), Ok((3, true))]).2, Ok((Some(1), vec![], false)));
        // The first snapshot is kept when the second cannot be taken.
        assert_eq!(run(true, false, &[Ok((1, true)), Err(E_HOLD_TIMEOUT)]).2, Ok((Some(1), vec![], false)));
        assert_eq!(run(true, false, &[Ok((1, false))]).1, 0);
        // Volumes dropped on the way are named, whichever snapshot is kept.
        assert_eq!(run(true, true, &[Err(0x8004231F), Ok((1, true)), Err(E_HOLD_TIMEOUT)]).2, Ok((Some(1), vec!["fat".into()], false)));
    }

    #[test]
    fn cancel_ends_the_tries() {
        let (tried, _, r) = run(true, true, &[Err(E_HOLD_TIMEOUT), Err(E_ABORTED)]);
        assert_eq!((tried.len(), r), (2, Err(CANCELLED.to_string())));
        assert_eq!(run(true, true, &[Ok((1, true)), Err(E_ABORTED)]).2, Err(CANCELLED.to_string()));
    }

    #[test]
    fn writer_states_match_vss_h() {
        for ok in 0..=5 {
            assert_eq!(writer_failure(ok, 0), None, "state {ok}");
        }
        assert!(writer_failure(6, 0).unwrap().contains("identify"));
        assert!(writer_failure(9, 0x800423F2u32 as i32).unwrap().starts_with("failed at freeze: it timed out"));
        assert!(writer_failure(12, 0).unwrap().contains("backup complete"));
        assert!(writer_failure(15, 0).unwrap().contains("shutdown"));
        assert!(writer_failure(1, 0x80042319u32 as i32).unwrap().contains("did not respond"));
    }
}
