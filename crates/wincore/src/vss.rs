//! Volume Shadow Copy requestor, hand-bound (the `windows` crate does not expose
//! IVssBackupComponents). Vtable order was read from the SDK header vsbackup.h
//! (IVssBackupComponents: IUnknown + 48 methods).

use crate::handle::wide;
use std::ffi::c_void;
use std::io;
use windows::core::GUID;
use windows::Win32::Storage::Vss::VSS_SNAPSHOT_PROP;
use windows::Win32::System::Com::{
    CoInitializeEx, CoInitializeSecurity, CoTaskMemFree, COINIT_MULTITHREADED, EOAC_NONE,
    RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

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
const A_WAIT: usize = 1;
const A_QUERY_STATUS: usize = 2;

const VSS_CTX_BACKUP: i32 = 0;
const VSS_BT_COPY: i32 = 5;
const VSS_OBJECT_SNAPSHOT: i32 = 3;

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

fn hr_err(what: &str, hr: Hr) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("VSS {what} failed: HRESULT {:#010x}{}", hr as u32, hr_hint(hr)))
}

fn hr_hint(hr: Hr) -> &'static str {
    match hr as u32 {
        0x8004230C => " (volume not supported by VSS)",
        0x8004230F => " (unexpected provider error)",
        0x80042308 => " (object not found)",
        0x80042316 => " (another snapshot operation is in progress)",
        0x80042317 => " (maximum number of snapshots reached)",
        0x80042302 => " (unexpected error)",
        0x80070005 => " (access denied: run elevated)",
        _ => "",
    }
}

fn wait_async(pasync: *mut c_void, what: &str) -> io::Result<()> {
    wait_async_for(pasync, what, u32::MAX)
}

/// Waits at most `ms`; an operation still running then is an error.
fn wait_async_for(pasync: *mut c_void, what: &str, ms: u32) -> io::Result<()> {
    if pasync.is_null() {
        return Err(hr_err(what, 0x8000_4003u32 as i32));
    }
    unsafe {
        let wait: unsafe extern "system" fn(*mut c_void, u32) -> Hr = vcall(pasync, A_WAIT);
        let hr = wait(pasync, ms);
        if hr < 0 {
            release(pasync);
            return Err(hr_err(what, hr));
        }
        let qs: unsafe extern "system" fn(*mut c_void, *mut Hr, *mut i32) -> Hr = vcall(pasync, A_QUERY_STATUS);
        let mut st: Hr = 0;
        let mut rsv = 0i32;
        let hr = qs(pasync, &mut st, &mut rsv);
        release(pasync);
        if hr < 0 {
            return Err(hr_err(what, hr));
        }
        // VSS_S_ASYNC_FINISHED = 0x0004230A, other S_* codes are in-progress states.
        if st < 0 {
            return Err(hr_err(what, st));
        }
        if st as u32 != 0x0004_230A && st != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("VSS {what} ended with status {:#010x}", st as u32),
            ));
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
    /// Creates a snapshot of each volume (given as `\\?\Volume{GUID}\`).
    /// Volumes VSS cannot snapshot are returned in the second element.
    pub fn create(volumes: &[String]) -> io::Result<(SnapshotSet, Vec<String>)> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // May fail with RPC_E_TOO_LATE when already set; harmless.
            let _ = CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            );
            let dll = LoadLibraryW(wide("vssapi.dll").as_ptr());
            if dll.is_null() {
                return Err(io::Error::new(io::ErrorKind::NotFound, "vssapi.dll not available"));
            }
            let name = b"CreateVssBackupComponentsInternal\0";
            let proc = GetProcAddress(dll as HANDLE, name.as_ptr());
            let proc = proc.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VSS entry point missing"))?;
            let create: unsafe extern "system" fn(*mut *mut c_void) -> Hr = std::mem::transmute(proc);
            let mut comp: *mut c_void = std::ptr::null_mut();
            let hr = create(&mut comp);
            if hr < 0 || comp.is_null() {
                return Err(hr_err("create components", hr));
            }
            let mut set = SnapshotSet { comp, snaps: Vec::new(), failed_writers: Vec::new(), succeeded: false };

            let init: unsafe extern "system" fn(*mut c_void, *const u16) -> Hr = vcall(comp, M_INITIALIZE_FOR_BACKUP);
            let hr = init(comp, std::ptr::null());
            if hr < 0 {
                return Err(hr_err("initialize", hr));
            }
            let set_ctx: unsafe extern "system" fn(*mut c_void, i32) -> Hr = vcall(comp, M_SET_CONTEXT);
            let hr = set_ctx(comp, VSS_CTX_BACKUP);
            if hr < 0 {
                return Err(hr_err("set context", hr));
            }
            let set_state: unsafe extern "system" fn(*mut c_void, u8, u8, i32, u8) -> Hr =
                vcall(comp, M_SET_BACKUP_STATE);
            let hr = set_state(comp, 0, 0, VSS_BT_COPY, 0);
            if hr < 0 {
                return Err(hr_err("set backup state", hr));
            }
            let gather: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr =
                vcall(comp, M_GATHER_WRITER_METADATA);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = gather(comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("gather writer metadata", hr));
            }
            wait_async(pa, "gather writer metadata")?;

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
                if hr < 0 || ok == 0 {
                    skipped.push(v.clone());
                    continue;
                }
                let mut sid = GUID::zeroed();
                let hr = add(comp, w.as_ptr(), GUID::zeroed(), &mut sid);
                if hr < 0 {
                    skipped.push(v.clone());
                    continue;
                }
                added.push((v.clone(), sid));
            }
            if added.is_empty() {
                return Ok((set, skipped));
            }
            let prep: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(comp, M_PREPARE_FOR_BACKUP);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = prep(comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("prepare for backup", hr));
            }
            wait_async(pa, "prepare for backup")?;
            let doit: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(comp, M_DO_SNAPSHOT_SET);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = doit(comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("create snapshot set", hr));
            }
            wait_async(pa, "create snapshot set")?;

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
            if let Err(e) = set.read_writer_status() {
                set.failed_writers.push(format!("unknown: the writers' state could not be read ({e})"));
            }
            Ok((set, skipped))
        }
    }

    /// Asks every writer how it did. A failed writer's files are in the snapshot, but only as
    /// they would be after a power cut.
    fn read_writer_status(&mut self) -> io::Result<()> {
        unsafe {
            let gather: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(self.comp, M_GATHER_WRITER_STATUS);
            let mut pa: *mut c_void = std::ptr::null_mut();
            let hr = gather(self.comp, &mut pa);
            if hr < 0 {
                return Err(hr_err("gather writer status", hr));
            }
            wait_async_for(pa, "gather writer status", 120_000)?;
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
            if self.succeeded && !self.snaps.is_empty() {
                // Tells the writers the backup is over (they otherwise wait for a timeout).
                let done: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr = vcall(self.comp, M_BACKUP_COMPLETE);
                let mut pa: *mut c_void = std::ptr::null_mut();
                if done(self.comp, &mut pa) >= 0 && !pa.is_null() {
                    let _ = wait_async_for(pa, "backup complete", 60_000);
                }
            }
            let del: unsafe extern "system" fn(*mut c_void, GUID, i32, i32, *mut i32, *mut GUID) -> Hr =
                vcall(self.comp, M_DELETE_SNAPSHOTS);
            for (_, sid, _) in &self.snaps {
                let mut n = 0i32;
                let mut bad = GUID::zeroed();
                let _ = del(self.comp, *sid, VSS_OBJECT_SNAPSHOT, 1, &mut n, &mut bad);
            }
            release(self.comp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
