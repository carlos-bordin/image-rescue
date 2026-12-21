//! What each partition of a disk holds, for showing disks to the user (partition map).
//! Read-only: volume labels, used space, and the Windows found on a volume.

use crate::disk::DiskInfo;
use crate::volume::Volume;
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartKind {
    /// EFI system partition.
    System,
    /// Microsoft reserved partition.
    Reserved,
    Recovery,
    Data,
    Other,
    /// Space no partition uses.
    Free,
}

#[derive(Clone, Debug)]
pub struct PartView {
    /// 0 for free space.
    pub number: u32,
    pub offset: u64,
    pub len: u64,
    pub kind: PartKind,
    pub letter: Option<char>,
    pub label: String,
    pub fs: String,
    pub used: Option<u64>,
    /// "Windows 11 Pro 24H2 (build ...), computer PC1" or "".
    pub windows: String,
}

impl PartView {
    /// Short name: "C: Windows", "EFI", "Recovery", "Free".
    pub fn title(&self) -> String {
        let kind = match self.kind {
            PartKind::System => "EFI",
            PartKind::Reserved => "Reserved",
            PartKind::Recovery => "Recovery",
            PartKind::Free => "Free",
            PartKind::Data | PartKind::Other => "",
        };
        let name = if !self.label.is_empty() {
            self.label.as_str()
        } else if !kind.is_empty() {
            kind
        } else {
            self.fs.as_str()
        };
        match self.letter {
            Some(l) => format!("{l}: {name}").trim_end().to_string(),
            None if name.is_empty() => format!("Partition {}", self.number),
            None => name.to_string(),
        }
    }
}

/// Partition role from its GPT type GUID or MBR type byte.
pub fn kind_of(type_guid: &str, mbr_type: u8) -> PartKind {
    match type_guid.trim_matches(|c| c == '{' || c == '}').to_ascii_uppercase().as_str() {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => PartKind::System,
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => PartKind::Reserved,
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => PartKind::Recovery,
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => PartKind::Data,
        "" => match mbr_type {
            0xEF => PartKind::System,
            0x27 => PartKind::Recovery,
            0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E => PartKind::Data,
            _ => PartKind::Other,
        },
        _ => PartKind::Other,
    }
}

/// Gaps smaller than this (alignment, backup GPT) are not worth showing.
const MIN_GAP: u64 = 16 << 20;

/// The disk's partitions in disk order, with the free gaps between them.
pub fn describe(d: &DiskInfo, vols: &[Volume]) -> Vec<PartView> {
    let mut parts: Vec<PartView> = d
        .partitions
        .iter()
        .map(|p| {
            let mut v = PartView {
                number: p.number,
                offset: p.offset,
                len: p.len,
                kind: kind_of(&p.type_guid, p.mbr_type),
                letter: None,
                label: String::new(),
                fs: String::new(),
                used: None,
                windows: String::new(),
            };
            if let Some(vol) = vols.iter().find(|x| x.disk == d.number && x.offset == p.offset) {
                read_volume(&vol.guid_path, &mut v);
            }
            v
        })
        .collect();
    parts.sort_by_key(|p| p.offset);
    with_gaps(parts, d.size)
}

fn with_gaps(parts: Vec<PartView>, size: u64) -> Vec<PartView> {
    let gap = |offset: u64, len: u64| PartView {
        number: 0,
        offset,
        len,
        kind: PartKind::Free,
        letter: None,
        label: String::new(),
        fs: String::new(),
        used: None,
        windows: String::new(),
    };
    let mut out = Vec::new();
    let mut at = 0u64;
    for p in parts {
        if p.offset.saturating_sub(at) >= MIN_GAP {
            out.push(gap(at, p.offset - at));
        }
        at = at.max(p.offset + p.len);
        out.push(p);
    }
    if size.saturating_sub(at) >= MIN_GAP {
        out.push(gap(at, size - at));
    }
    out
}

fn read_volume(guid_path: &str, v: &mut PartView) {
    v.letter = crate::wim::existing_letter(guid_path);
    let w = crate::handle::wide(guid_path);
    let mut label = [0u16; 261];
    let mut fs = [0u16; 32];
    let null = std::ptr::null_mut;
    if unsafe { GetVolumeInformationW(w.as_ptr(), label.as_mut_ptr(), 261, null(), null(), null(), fs.as_mut_ptr(), 32) } == 0 {
        return;
    }
    let z = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
    v.label = z(&label);
    v.fs = z(&fs);
    let (mut total, mut free) = (0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), std::ptr::null_mut(), &mut total, &mut free) } != 0 {
        v.used = Some(total.saturating_sub(free));
    }
    if let Some(win) = crate::wininfo::read(guid_path) {
        v.windows = win.describe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(offset: u64, len: u64) -> PartView {
        PartView { number: 1, offset, len, kind: PartKind::Data, letter: None, label: String::new(), fs: String::new(), used: None, windows: String::new() }
    }

    #[test]
    fn free_space_is_shown_and_alignment_gaps_are_not() {
        const M: u64 = 1 << 20;
        let v = with_gaps(vec![part(M, 100 * M), part(200 * M, 300 * M)], 1000 * M);
        let got: Vec<(PartKind, u64, u64)> = v.iter().map(|p| (p.kind, p.offset / M, p.len / M)).collect();
        assert_eq!(
            got,
            vec![(PartKind::Data, 1, 100), (PartKind::Free, 101, 99), (PartKind::Data, 200, 300), (PartKind::Free, 500, 500)]
        );
        assert_eq!(with_gaps(vec![part(M, 998 * M)], 1000 * M).len(), 1);
        assert_eq!(with_gaps(vec![], 1000 * M).len(), 1);
    }

    #[test]
    fn titles_and_kinds() {
        let mut p = part(0, 1);
        assert_eq!(p.title(), "Partition 1");
        p.fs = "NTFS".into();
        p.letter = Some('D');
        assert_eq!(p.title(), "D: NTFS");
        p.label = "Data".into();
        assert_eq!(p.title(), "D: Data");
        assert_eq!(kind_of("c12a7328-f81f-11d2-ba4b-00a0c93ec93b", 0), PartKind::System);
        assert_eq!(kind_of("", 0x27), PartKind::Recovery);
        assert_eq!(kind_of("", 0x83), PartKind::Other);
    }
}
