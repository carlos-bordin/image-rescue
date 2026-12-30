//! Unlocking BitLocker volumes with the 48-digit recovery key (rescue environment: no TPM
//! unlock there), so a BitLocker disk can be backed up from the rescue stick. The unlocked
//! volume device shows the decrypted NTFS, which the backup planner reads instead of the
//! ciphertext on the disk.
//!
//! The recovery key is never written to a log, a message, the image or an error text: errors
//! from manage-bde are passed on with the key masked.

use crate::disk::{query_disk, RawDisk};
use imgcore::BlockSource;

/// The recovery key in manage-bde's form (8 groups of 6 digits, dashes), if `s` is one:
/// 48 digits, each group a multiple of 11 below 720896. Spaces and dashes are ignored.
pub fn normalize_key(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if digits.len() != 48 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let groups: Vec<&str> = (0..8).map(|i| &digits[i * 6..i * 6 + 6]).collect();
    if groups.iter().any(|g| {
        let v: u32 = g.parse().unwrap();
        !v.is_multiple_of(11) || v >= 720_896
    }) {
        return None;
    }
    Some(groups.join("-"))
}

/// A BitLocker partition of a disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitLockerPart {
    pub number: u32,
    pub len: u64,
    /// Volume GUID path (`\\?\Volume{...}`, no trailing backslash), if Windows mounted one.
    pub volume: Option<String>,
    pub unlocked: bool,
}

/// Whether the first sector of an (unlocked) volume shows a file system.
fn has_fs(boot: &[u8]) -> bool {
    matches!(crate::analyze::detect_fs(boot), "NTFS" | "ReFS" | "exFAT" | "FAT32" | "FAT")
}

/// BitLocker partitions of disk `n` and whether each is unlocked (its volume device shows
/// a file system). Read-only.
pub fn partitions(n: u32) -> Vec<BitLockerPart> {
    let Ok(d) = query_disk(n) else { return Vec::new() };
    let Ok(mut raw) = RawDisk::open_disk(n) else { return Vec::new() };
    let sector = d.sector_size;
    let vols: Vec<_> = crate::volume::list_volumes().into_iter().filter(|v| v.disk == n).collect();
    let mut out = Vec::new();
    for p in &d.partitions {
        let mut b = vec![0u8; 512.max(sector as usize)];
        if p.len < b.len() as u64 || raw.read_at(p.offset, &mut b).is_err() || crate::analyze::detect_fs(&b) != "BitLocker" {
            continue;
        }
        let volume = vols.iter().find(|v| v.offset == p.offset && v.len == p.len).map(|v| v.guid_path.trim_end_matches('\\').to_string());
        let unlocked = volume.as_deref().is_some_and(|path| {
            let mut s = vec![0u8; sector as usize];
            RawDisk::open_path(path, sector as u64, sector).and_then(|mut v| v.read_at(0, &mut s)).is_ok_and(|_| has_fs(&s))
        });
        out.push(BitLockerPart { number: p.number, len: p.len, volume, unlocked });
    }
    out
}

/// `text` with every form of `key` (with and without dashes) replaced by asterisks.
pub fn mask(text: &str, key: &str) -> String {
    let plain: String = key.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut t = text.replace(key, "******");
    if !plain.is_empty() {
        t = t.replace(&plain, "******");
    }
    for g in key.split('-').filter(|g| g.len() == 6) {
        t = t.replace(g, "******");
    }
    t
}

/// Unlocks the BitLocker volume `volume` (GUID path) with recovery key `key` (any form
/// `normalize_key` accepts). Checks afterwards that the volume shows NTFS.
pub fn unlock(volume: &str, key: &str) -> Result<(), String> {
    let key = normalize_key(key).ok_or("that is not a BitLocker recovery key (48 digits in 8 groups of 6)")?;
    let target = format!("{}\\", volume.trim_end_matches('\\'));
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let exe = std::path::Path::new(&sys).join("System32\\manage-bde.exe");
    if !exe.is_file() {
        return Err("manage-bde.exe is not in this Windows: this rescue media has no BitLocker support (rebuild it with this version of Image Rescue)".into());
    }
    let out = crate::trace::output(crate::quiet(&mut std::process::Command::new(&exe)).args(["-unlock", &target, "-RecoveryPassword", &key]))
        .map_err(|e| format!("cannot run manage-bde: {e}"))?;
    if !out.status.success() {
        let text = crate::console_text(&out.stdout) + &crate::console_text(&out.stderr);
        // Its last line is the reason (the banner lines before it are left out).
        let last = text.lines().map(str::trim).rfind(|l| !l.is_empty() && !l.contains("Copyright") && !l.contains("BitLocker Drive Encryption:")).map(|l| mask(l, &key));
        return Err(format!(
            "The drive was not unlocked: wrong recovery key, or not the key of this drive.{}",
            last.map(|l| format!("\r\n(manage-bde: {l})")).unwrap_or_default()
        ));
    }
    // The decrypted view appears right away; give Windows a moment.
    for _ in 0..10 {
        // 4096 bytes: a whole sector on 4Kn disks too.
        let mut s = vec![0u8; 4096];
        if RawDisk::open_path(&target[..target.len() - 1], 4096, 4096).and_then(|mut v| v.read_at(0, &mut s)).is_ok_and(|_| has_fs(&s)) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    Err("manage-bde reported success, but the drive still shows no file system".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_keys() {
        let k = "000011-000022-000033-000044-000055-000066-000077-000088";
        assert_eq!(normalize_key(k).as_deref(), Some(k));
        assert_eq!(normalize_key(&k.replace('-', " ")).as_deref(), Some(k));
        assert_eq!(normalize_key(&k.replace('-', "")).as_deref(), Some(k));
        assert!(normalize_key(&k.replace("000011", "000012")).is_none()); // not a multiple of 11
        assert!(normalize_key(&k.replace("000011", "720896")).is_none()); // too large
        assert!(normalize_key("1234").is_none());
        assert!(normalize_key(&k.replace('1', "a")).is_none());
    }

    #[test]
    fn key_is_masked() {
        let k = "000011-000022-000033-000044-000055-000066-000077-000088";
        let t = format!("bad key {k} / {} / group 000044", k.replace('-', ""));
        let m = mask(&t, k);
        assert!(!m.contains("000044") && !m.contains("000011"), "{m}");
    }
}
