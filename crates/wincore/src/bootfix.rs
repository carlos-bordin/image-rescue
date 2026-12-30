//! After partitions of an MBR disk moved (restore or clone with grow / shrink): Windows names
//! MBR partitions by disk signature + partition offset in its boot entries (BCD), in
//! MountedDevices (drive letters) and in ReAgent.xml (where WinRE lives). Those references are
//! rewritten from the old offsets to the new ones. GPT disks name partitions by GUID, which a
//! move keeps (verified on hardware), so nothing is done there.
//!
//! The BCD is edited as a private application hive (RegLoadAppKey), SYSTEM as a hive loaded for a
//! moment under HKLM, the binary device elements byte by byte: no bcdedit, so it is the same in WinPE and on a
//! desktop (where bcdedit would record a partition on a VHD as a VHD-relative device) and
//! does not depend on the display language.

use crate::handle::wide;
use crate::jobs::JobUi;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, STILL_ACTIVE};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegEnumKeyExW, RegEnumValueW, RegFlushKey, RegLoadAppKeyW, RegLoadKeyW, RegOpenKeyExW, RegSetValueExW, RegUnLoadKeyW, HKEY,
    HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_READ, REG_BINARY, REG_OPTION_BACKUP_RESTORE,
};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

/// In a BCD device element: every partition device on MBR disk `sig` whose offset is an old
/// offset of `moves` gets the new one. Layout of a partition device descriptor (also inside a
/// ramdisk / VHD device): u32 type (6) at +0, offset u64 at +16, partition style (1 = MBR) at
/// +36, disk signature at +40. Returns the number of offsets changed.
pub fn patch_bcd_device(blob: &mut [u8], sig: u32, moves: &[(u64, u64)]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i + 44 <= blob.len() {
        let u32_at = |o: usize| u32::from_le_bytes(blob[o..o + 4].try_into().unwrap());
        if u32_at(i) == 6 && u32_at(i + 36) == 1 && u32_at(i + 40) == sig {
            let off = u64::from_le_bytes(blob[i + 16..i + 24].try_into().unwrap());
            if let Some(&(_, new)) = moves.iter().find(|m| m.0 == off) {
                blob[i + 16..i + 24].copy_from_slice(&new.to_le_bytes());
                n += 1;
                i += 44;
                continue;
            }
        }
        i += 4;
    }
    n
}

/// A MountedDevices value of an MBR volume: signature (4) + offset (8).
pub fn patch_mounted_device(v: &mut [u8], sig: u32, moves: &[(u64, u64)]) -> bool {
    if v.len() != 12 || v[..4] != sig.to_le_bytes() {
        return false;
    }
    let off = u64::from_le_bytes(v[4..12].try_into().unwrap());
    match moves.iter().find(|m| m.0 == off) {
        Some(&(_, new)) => {
            v[4..12].copy_from_slice(&new.to_le_bytes());
            true
        }
        None => false,
    }
}

/// ReAgent.xml: `<...Location path=".." id="<signature, decimal>" offset="<old>" ..>` gets the
/// new offset. Returns the new text and how many locations changed.
pub fn patch_reagent_xml(text: &str, sig: u32, moves: &[(u64, u64)]) -> (String, usize) {
    let id = format!("id=\"{sig}\"");
    let mut out = String::with_capacity(text.len());
    let mut n = 0;
    for line in text.split_inclusive('\n') {
        let mut l = line.to_string();
        if l.contains("Location ") && l.contains(&id) {
            for &(old, new) in moves {
                let from = format!("offset=\"{old}\"");
                if l.contains(&from) {
                    l = l.replace(&from, &format!("offset=\"{new}\""));
                    n += 1;
                    break;
                }
            }
        }
        out.push_str(&l);
    }
    (out, n)
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a `Key` owns its open handle (closing a predefined key such as HKLM does nothing).
        unsafe { RegCloseKey(self.0) };
    }
}

/// The BCD store's keys only let SYSTEM write (bcdedit uses backup/restore rights): keys are
/// read normally and written through backup/restore semantics.
fn load_hive(file: &Path) -> Result<Key, String> {
    crate::ntfs::enable_privilege("SeBackupPrivilege");
    crate::ntfs::enable_privilege("SeRestorePrivilege");
    let mut h: HKEY = std::ptr::null_mut();
    let path = wide(&file.to_string_lossy());
    let mut e = unsafe { RegLoadAppKeyW(path.as_ptr(), &mut h, KEY_ALL_ACCESS, 0, 0) };
    if e == 5 {
        e = unsafe { RegLoadAppKeyW(path.as_ptr(), &mut h, KEY_READ, 0, 0) };
    }
    if e != 0 {
        return Err(format!("cannot open {} (error {e})", file.display()));
    }
    Ok(Key(h))
}

/// Key `sub`, `None` when it does not exist.
fn open(parent: &Key, sub: &str) -> Result<Option<Key>, String> {
    let mut h: HKEY = std::ptr::null_mut();
    // SAFETY: `parent` is an open key, the name is NUL-terminated and outlives the call, `h` is a valid out pointer.
    match unsafe { RegOpenKeyExW(parent.0, wide(sub).as_ptr(), 0, KEY_READ, &mut h) } {
        0 => Ok(Some(Key(h))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        e => Err(format!("cannot open the registry key {sub} (error {e})")),
    }
}

/// Existing key `sub` (as found by `open`) opened for writing with restore rights.
fn open_write(parent: &Key, sub: &str) -> Result<Key, String> {
    let mut h: HKEY = std::ptr::null_mut();
    let e = unsafe {
        RegCreateKeyExW(parent.0, wide(sub).as_ptr(), 0, std::ptr::null(), REG_OPTION_BACKUP_RESTORE, KEY_ALL_ACCESS, std::ptr::null(), &mut h, std::ptr::null_mut())
    };
    if e != 0 {
        return Err(format!("cannot open a registry key for writing (error {e})"));
    }
    Ok(Key(h))
}

/// The names of the keys below `k`.
fn subkeys(k: &Key) -> Result<Vec<String>, String> {
    let mut v = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        // SAFETY: `k` is an open key; `name` is writable for `len` units; the optional pointers are null.
        let e = unsafe { RegEnumKeyExW(k.0, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        match e {
            0 => v.push(String::from_utf16_lossy(&name[..len as usize])),
            ERROR_NO_MORE_ITEMS => break,
            e => return Err(format!("reading the list of registry keys failed (error {e})")),
        }
    }
    Ok(v)
}

/// Binary values of `k`: (name, data).
fn binary_values(k: &Key) -> Result<Vec<(Vec<u16>, Vec<u8>)>, String> {
    // The longest name Windows allows, with its NUL.
    let mut name = vec![0u16; 16384];
    let mut data = vec![0u8; 64 * 1024];
    let mut v = Vec::new();
    let mut i = 0;
    loop {
        let mut nlen = name.len() as u32;
        let mut ty = 0u32;
        let mut dlen = data.len() as u32;
        // SAFETY: `k` is an open key; `name` and `data` are writable for `nlen` units and `dlen` bytes.
        let e = unsafe { RegEnumValueW(k.0, i, name.as_mut_ptr(), &mut nlen, std::ptr::null(), &mut ty, data.as_mut_ptr(), &mut dlen) };
        match e {
            0 => {
                if ty == REG_BINARY {
                    v.push((name[..nlen as usize].to_vec(), data[..dlen as usize].to_vec()));
                }
                i += 1;
            }
            ERROR_NO_MORE_ITEMS => return Ok(v),
            // `dlen` is now the size this value needs: the same one again.
            ERROR_MORE_DATA if dlen as usize > data.len() => data.resize(dlen as usize, 0),
            e => return Err(format!("reading the registry values failed (error {e})")),
        }
    }
}

fn set_binary(k: &Key, name: &[u16], data: &[u8]) -> Result<(), String> {
    let mut z = name.to_vec();
    z.push(0);
    let e = unsafe { RegSetValueExW(k.0, z.as_ptr(), 0, REG_BINARY, data.as_ptr(), data.len() as u32) };
    if e != 0 {
        return Err(format!("writing a registry value failed (error {e})"));
    }
    Ok(())
}

/// Every device element of every object in the BCD store `file`. An entry that cannot be read does
/// not stop the others; the error then says so.
fn patch_bcd(file: &Path, sig: u32, moves: &[(u64, u64)]) -> Result<usize, String> {
    let root = load_hive(file)?;
    let objs = open(&root, "Objects")?.ok_or("not a BCD store (no Objects key)")?;
    let mut n = 0;
    let mut failed = Vec::new();
    for o in subkeys(&objs)? {
        if let Err(e) = patch_object(&objs, &o, sig, moves, &mut n) {
            failed.push(format!("{o}: {e}"));
        }
    }
    flush(&root)?;
    if failed.is_empty() { Ok(n) } else { Err(format!("{n} device reference(s) updated, not all could be checked: {}", failed.join("; "))) }
}

/// The device elements of BCD object `o`; `n` counts the changed references.
fn patch_object(objs: &Key, o: &str, sig: u32, moves: &[(u64, u64)], n: &mut usize) -> Result<(), String> {
    let Some(els) = open(objs, &format!("{o}\\Elements"))? else { return Ok(()) };
    for e in subkeys(&els)? {
        let Some(k) = open(&els, &e)? else { continue };
        for (name, mut data) in binary_values(&k)? {
            let c = patch_bcd_device(&mut data, sig, moves);
            if c > 0 {
                set_binary(&open_write(&els, &e)?, &name, &data)?;
                *n += c;
            }
        }
    }
    Ok(())
}

fn flush(k: &Key) -> Result<(), String> {
    match unsafe { RegFlushKey(k.0) } {
        0 => Ok(()),
        e => Err(format!("saving the registry changes failed (error {e})")),
    }
}

/// Names of the hives this program loads under HKLM, followed by the process id.
const HIVE_PREFIXES: [&str; 2] = ["IR_BOOTFIX_", OFFLINE_PREFIX];
pub(crate) const OFFLINE_PREFIX: &str = "IR_OFFLINE_SYSTEM_";

/// The process that loaded hive `name`, `None` for a key that is not one of ours.
fn hive_owner(name: &str) -> Option<u32> {
    HIVE_PREFIXES.iter().find_map(|p| name.strip_prefix(p)).and_then(|id| id.parse().ok())
}

/// Unloads hives that an earlier run left loaded (it crashed or was closed): they keep a disk in use.
/// Hives of a process that still runs are left alone.
pub(crate) fn unload_leftovers() {
    crate::ntfs::enable_privilege("SeBackupPrivilege");
    crate::ntfs::enable_privilege("SeRestorePrivilege");
    let names = match subkeys(&Key(HKEY_LOCAL_MACHINE)) {
        Ok(v) => v,
        Err(e) => return crate::trace::line("bootfix", &e),
    };
    for name in names.iter().filter(|n| hive_owner(n).is_some_and(|id| !is_running(id))) {
        // SAFETY: the name is NUL-terminated and outlives the call.
        let e = unsafe { RegUnLoadKeyW(HKEY_LOCAL_MACHINE, wide(name).as_ptr()) };
        crate::trace::line("bootfix", &format!("registry hive {name} of an earlier run: unload result {e}"));
    }
}

/// Whether process `id` runs; true when that cannot be told.
fn is_running(id: u32) -> bool {
    // SAFETY: `code` is a valid out pointer; a handle that is returned is closed once, here.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if h.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        // An ended process can still be opened while another program holds a handle to it.
        let mut code = 0;
        let known = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !known || code == STILL_ACTIVE as u32
    }
}

/// A Windows SYSTEM hive loaded under HKLM\<name> (RegLoadKey: an application hive load
/// refuses a real SYSTEM hive with error 1009). `unload` tells whether that worked; a drop only
/// does it on the way out of an error.
struct LoadedHive(Option<Vec<u16>>);

impl LoadedHive {
    fn load(file: &Path) -> Result<LoadedHive, String> {
        unload_leftovers();
        let name = wide(&format!("{}{}", HIVE_PREFIXES[0], std::process::id()));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let e = unsafe { RegLoadKeyW(HKEY_LOCAL_MACHINE, name.as_ptr(), wide(&file.to_string_lossy()).as_ptr()) };
        if e != 0 {
            return Err(format!("cannot load {} (error {e})", file.display()));
        }
        Ok(LoadedHive(Some(name)))
    }

    fn root(&self) -> Result<Key, String> {
        let name = self.0.as_ref().ok_or("the registry hive is not loaded")?;
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: `name` is NUL-terminated and outlives the call, `h` is a valid out pointer.
        let e = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, name.as_ptr(), 0, KEY_ALL_ACCESS, &mut h) };
        if e != 0 {
            return Err(format!("cannot open the loaded hive (error {e})"));
        }
        Ok(Key(h))
    }

    /// All keys of the hive must be closed.
    fn unload(&mut self) -> Result<(), String> {
        let Some(name) = self.0.take() else { return Ok(()) };
        let mut e = 0;
        for _ in 0..10 {
            // SAFETY: `name` is NUL-terminated and outlives the call.
            e = unsafe { RegUnLoadKeyW(HKEY_LOCAL_MACHINE, name.as_ptr()) };
            if e == 0 {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        Err(format!("the registry of that Windows could not be unloaded (error {e}): the disk stays in use until this PC restarts"))
    }
}

impl Drop for LoadedHive {
    fn drop(&mut self) {
        if let Err(e) = self.unload() {
            crate::trace::line("bootfix", &e);
        }
    }
}

fn patch_mounted_devices(file: &Path, sig: u32, moves: &[(u64, u64)]) -> Result<usize, String> {
    let mut hive = LoadedHive::load(file)?;
    let changed = patch_mounted_in(&hive, sig, moves);
    let unloaded = hive.unload();
    match (changed, unloaded) {
        (Ok(n), Ok(())) => Ok(n),
        (Ok(n), Err(e)) => Err(format!("{n} mapping(s) updated, but {e}")),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(u)) => Err(format!("{e}; {u}")),
    }
}

fn patch_mounted_in(hive: &LoadedHive, sig: u32, moves: &[(u64, u64)]) -> Result<usize, String> {
    let root = hive.root()?;
    let Some(k) = open(&root, "MountedDevices")? else { return Ok(0) };
    let mut n = 0;
    for (name, mut data) in binary_values(&k)? {
        if patch_mounted_device(&mut data, sig, moves) {
            set_binary(&open_write(&root, "MountedDevices")?, &name, &data)?;
            n += 1;
        }
    }
    flush(&root)?;
    Ok(n)
}

/// After the write onto disk `n` (MBR, signature `sig`, partitions now at `parts`): rewrites
/// the references to the partitions that moved (`moves`). Returns what was changed; `Err`
/// when nothing could be checked (then the moved partitions may not be found at boot) or a
/// step failed (the message lists what was done and what was not; the other steps still ran).
pub fn remap_mbr_refs(n: u32, sig: u32, moves: &[(u64, u64)], parts: &[(u32, u64, u64)], ui: &dyn JobUi) -> Result<Vec<String>, String> {
    // Windows gives a disk a new signature when another attached disk has the same one; then
    // every boot entry is stale, not just the moved ones.
    let mut raw = crate::disk::RawDisk::open_disk(n).map_err(|e| format!("cannot read disk {n}: {e}"))?;
    let mut mbr = vec![0u8; 512];
    use imgcore::BlockSource;
    raw.read_at(0, &mut mbr).map_err(|e| format!("cannot read disk {n}: {e}"))?;
    let now = u32::from_le_bytes(mbr[440..444].try_into().unwrap());
    if now != sig {
        return Err(format!(
            "disk {n} now has the disk signature {now:08x} instead of {sig:08x} (Windows changes it when another attached disk has the same one), so its boot entries do not match it. Detach the other disk and use \"Rebuild boot files\""
        ));
    }
    ui.message("updating the boot entries for the moved partitions (MBR disk)...");
    let mut lines = Vec::new();
    let mut failed = Vec::new();
    let mut mounted = 0;
    for &(num, off, _) in parts {
        let l = match crate::target::volume_at(n, off).map(|v| crate::wim::TempLetter::mount(&v)) {
            Some(Ok(l)) => l,
            r => {
                // Windows does not mount every partition; one with a file system it knows may hold
                // the entries.
                let mut boot = vec![0u8; 4096];
                if raw.read_at(off, &mut boot).is_ok() && matches!(crate::analyze::detect_fs(&boot), "NTFS" | "FAT32" | "FAT") {
                    failed.push(format!("partition {num} could not be opened{}", r.and_then(Result::err).map(|e| format!(": {e}")).unwrap_or_default()));
                }
                continue;
            }
        };
        mounted += 1;
        let root = std::path::PathBuf::from(l.root());
        let bcd = root.join("Boot\\BCD");
        if bcd.is_file() {
            match patch_bcd(&bcd, sig, moves) {
                Ok(c) => lines.push(format!("BCD on partition {num}: {c} device reference(s) updated")),
                Err(e) => failed.push(format!("boot entries (BCD on partition {num}): {e}")),
            }
        }
        let system = root.join("Windows\\System32\\config\\SYSTEM");
        if system.is_file() {
            match patch_mounted_devices(&system, sig, moves) {
                Ok(0) => {}
                Ok(c) => lines.push(format!("Windows on partition {num}: {c} drive letter mapping(s) updated")),
                Err(e) => failed.push(format!("drive letters of the Windows on partition {num}: {e}")),
            }
        }
        let xml = root.join("Windows\\System32\\Recovery\\ReAgent.xml");
        if let Ok(bytes) = std::fs::read(&xml) {
            let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
            let text = String::from_utf8_lossy(if bom { &bytes[3..] } else { &bytes[..] }).to_string();
            let (new, c) = patch_reagent_xml(&text, sig, moves);
            if c > 0 {
                let mut out = if bom { vec![0xEF, 0xBB, 0xBF] } else { Vec::new() };
                out.extend_from_slice(new.as_bytes());
                match std::fs::write(&xml, out) {
                    Ok(()) => lines.push(format!("Windows on partition {num}: WinRE location updated")),
                    Err(e) => failed.push(format!("WinRE location ({}): {e}", xml.display())),
                }
            }
        }
    }
    if mounted == 0 {
        return Err(format!("none of disk {n}'s partitions could be opened (is the disk offline?)"));
    }
    for l in &lines {
        ui.message(l);
    }
    if !failed.is_empty() {
        let done = if lines.is_empty() { String::new() } else { format!(" (done: {})", lines.join("; ")) };
        return Err(format!("partly: {}{done}", failed.join("; ")));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A physical MBR partition device as bcdedit writes it (88 bytes).
    fn partition_device(sig: u32, off: u64) -> Vec<u8> {
        let mut b = vec![0u8; 16];
        for v in [6u32, 0, 0x48, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&off.to_le_bytes());
        b.extend_from_slice(&[0; 8]);
        for v in [0u32, 1, sig, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[0; 16]);
        b
    }

    /// A folder of its own, removed when the test ends.
    struct TempFolder(std::path::PathBuf);

    impl Drop for TempFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A new hive file (an application hive needs no administrator rights).
    fn hive(name: &str) -> (TempFolder, Key) {
        let dir = TempFolder(std::env::temp_dir().join(format!("image-rescue-{name}-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let k = load_hive(&dir.0.join("test.hive")).unwrap();
        (dir, k)
    }

    fn create(parent: &Key, sub: &str) -> Key {
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: as in `open_write`.
        let e = unsafe { RegCreateKeyExW(parent.0, wide(sub).as_ptr(), 0, std::ptr::null(), 0, KEY_ALL_ACCESS, std::ptr::null(), &mut h, std::ptr::null_mut()) };
        assert_eq!(e, 0);
        Key(h)
    }

    #[test]
    fn a_value_larger_than_the_buffer_does_not_hide_the_ones_after_it() {
        let (_dir, root) = hive("values");
        let k = create(&root, "values");
        let name = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        for (n, len) in [("a", 12), ("b", 200_000), ("c", 12)] {
            set_binary(&k, &name(n), &vec![7; len]).unwrap();
        }
        let mut got: Vec<_> = binary_values(&k).unwrap().into_iter().map(|(n, d)| (n, d.len())).collect();
        got.sort();
        assert_eq!(got, [(name("a"), 12), (name("b"), 200_000), (name("c"), 12)]);
    }

    #[test]
    fn a_list_that_cannot_be_read_is_an_error_not_an_empty_one() {
        let (_dir, root) = hive("keys");
        create(&root, "one");
        assert_eq!(subkeys(&root).unwrap(), ["one"]);
        assert!(open(&root, "missing").unwrap().is_none());

        let gone = create(&root, "gone");
        // SAFETY: both keys are open and the name is NUL-terminated.
        assert_eq!(unsafe { windows_sys::Win32::System::Registry::RegDeleteKeyW(root.0, wide("gone").as_ptr()) }, 0);
        assert!(subkeys(&gone).is_err() && binary_values(&gone).is_err());
    }

    #[test]
    fn only_hives_of_ended_runs_are_leftovers() {
        assert_eq!(hive_owner("IR_BOOTFIX_1234"), Some(1234));
        assert_eq!(hive_owner("IR_OFFLINE_SYSTEM_7"), Some(7));
        for other in ["SYSTEM", "IR_BOOTFIX_", "IR_BOOTFIX_x", "MY_IR_BOOTFIX_1"] {
            assert_eq!(hive_owner(other), None, "{other}");
        }
        assert!(is_running(std::process::id()));
        let mut c = std::process::Command::new("cmd.exe").args(["/c", "exit"]).spawn().unwrap();
        let id = c.id();
        c.wait().unwrap();
        // `c` still holds a handle: the process can be opened, but it has ended.
        assert!(!is_running(id));
        drop(c);
    }

    #[test]
    fn bcd_partition_device_offset_is_moved() {
        let mut b = partition_device(0x7d12261f, 0x8fc10000);
        let other = partition_device(0x11111111, 0x8fc10000);
        assert_eq!(patch_bcd_device(&mut b, 0x7d12261f, &[(0x8fc10000, 0x12fc10000)]), 1);
        assert_eq!(&b[32..40], &0x12fc10000u64.to_le_bytes());
        // Another disk's partition at the same offset is left alone.
        let mut o = other.clone();
        assert_eq!(patch_bcd_device(&mut o, 0x7d12261f, &[(0x8fc10000, 0x12fc10000)]), 0);
        assert_eq!(o, other);
        // Offsets that did not move are left alone.
        let mut c = partition_device(0x7d12261f, 0x100000);
        assert_eq!(patch_bcd_device(&mut c, 0x7d12261f, &[(0x8fc10000, 0x12fc10000)]), 0);
    }

    #[test]
    fn bcd_ramdisk_on_vhd_device_offset_is_moved() {
        // Prefix of a ramdisk device bcdedit wrote for a partition on a VHD (WinRE entry).
        let hex = "c8dc1976fefad911b411000476eba25f0000000001000000fc0100000000000003000000000000000000000000000000000000000000000001000000\
                   d40100000500000006000000000000008c010000000000000000c18f00000000000000000000000006000000010000001f26127d00000000000000000000000000000000";
        let mut b: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        assert_eq!(patch_bcd_device(&mut b, 0x7d12261f, &[(0x8fc10000, 0x12fc10000)]), 1);
        assert_eq!(&b[0x54..0x5c], &0x12fc10000u64.to_le_bytes());
    }

    #[test]
    fn mounted_devices_and_reagent() {
        let mut v = [0x1f, 0x26, 0x12, 0x7d, 0, 0, 0xc1, 0x8f, 0, 0, 0, 0];
        assert!(patch_mounted_device(&mut v, 0x7d12261f, &[(0x8fc10000, 0x200000)]));
        assert_eq!(&v[4..], &0x200000u64.to_le_bytes());
        let mut g = [0u8; 24]; // GPT-style value: not touched
        assert!(!patch_mounted_device(&mut g, 0, &[(0, 1)]));

        let x = "<WindowsRE version=\"2.0\">\r\n  <WinreBCD id=\"{a}\"/>\r\n  <WinreLocation path=\"\\Recovery\\WindowsRE\" id=\"2098341407\" offset=\"2411790336\" guid=\"{0}\"/>\r\n  <ImageLocation path=\"\" id=\"0\" offset=\"0\" guid=\"{0}\"/>\r\n</WindowsRE>\r\n";
        let (y, c) = patch_reagent_xml(x, 2098341407, &[(2411790336, 4559273984), (0, 5)]);
        assert_eq!(c, 1);
        assert!(y.contains("offset=\"4559273984\""));
        assert!(y.contains("<ImageLocation path=\"\" id=\"0\" offset=\"0\""));
        assert_eq!(y.len(), x.len());
    }
}
