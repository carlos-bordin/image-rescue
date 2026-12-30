//! Restore layout engine: maps the imaged disk onto a target of a different size.
//!
//! Same size: identity, nothing rewritten. Different size: the bytes up to the end of the
//! last partition keep their offsets, everything after (old backup GPT, slack) is dropped,
//! and the partition-table sectors that depend on the disk size are rebuilt:
//! GPT: protective MBR 0xEE size, primary header (AlternateLBA, LastUsableLBA, CRC) and a new
//! backup entry array + header at the target's last LBA. MBR: nothing depends on the size.
//! All GPT geometry (entry count/size, entry LBA, header size) is taken from the source header.

use crate::error::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scheme {
    Gpt,
    Mbr,
}

#[derive(Clone, Debug)]
pub struct Part {
    /// 1-based slot in the table (GPT entry index + 1, MBR primary slot + 1).
    pub number: u32,
    pub offset: u64,
    pub len: u64,
    /// GPT type GUID as on-disk bytes, or MBR type byte in `[0]`.
    pub type_raw: [u8; 16],
}

#[derive(Clone, Debug)]
pub struct SourceLayout {
    pub scheme: Scheme,
    pub sector: u64,
    pub disk_size: u64,
    pub parts: Vec<Part>,
    /// MBR: end of the last area that an entry of type 0 names outside every partition (0 = none).
    /// Linux live sticks have one: it holds their files.
    untyped_end: u64,
    mbr: Vec<u8>,
    /// GPT: primary header sector and entry array (whole sectors).
    gpt_header: Vec<u8>,
    gpt_entries: Vec<u8>,
}

impl SourceLayout {
    /// How the disk's Windows boots: "UEFI" (an EFI system partition), "BIOS" (MBR without
    /// one), None (GPT without an EFI partition: a data disk).
    pub fn boot_mode(&self) -> Option<&'static str> {
        let esp = guid_bytes("C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
        match self.scheme {
            Scheme::Gpt => self.parts.iter().any(|p| p.type_raw == esp).then_some("UEFI"),
            Scheme::Mbr if self.parts.iter().any(|p| p.type_raw[0] == 0xEF) => Some("UEFI"),
            Scheme::Mbr if !self.parts.is_empty() => Some("BIOS"),
            Scheme::Mbr => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub src: u64,
    pub len: u64,
    pub dst: u64,
}

#[derive(Clone, Debug)]
pub struct LayoutPlan {
    pub target_size: u64,
    /// Source ranges that are written, and where. Anything not covered is dropped.
    pub regions: Vec<Region>,
    /// Sectors written after the restore, over whatever the regions wrote.
    pub overrides: Vec<(u64, Vec<u8>)>,
    /// Partitions on the target (number, offset, len).
    pub target_parts: Vec<(u32, u64, u64)>,
    pub notes: Vec<String>,
    /// MBR source with partitions that move: (disk signature, [(old offset, new offset)]).
    /// Windows' boot entries (BCD), MountedDevices and ReAgent.xml name MBR partitions by
    /// signature + offset, so these need updating after the write.
    pub mbr_moves: Option<(u32, Vec<(u64, u64)>)>,
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// GUID text -> on-disk (mixed-endian) bytes.
pub fn guid_bytes(s: &str) -> [u8; 16] {
    let h: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let x = |i: usize| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap();
    let mut b = [0u8; 16];
    for (dst, src) in [(0, 3), (1, 2), (2, 1), (3, 0), (4, 5), (5, 4), (6, 7), (7, 6)] {
        b[dst] = x(src);
    }
    for (i, v) in b.iter_mut().enumerate().skip(8) {
        *v = x(i);
    }
    b
}

const LDM_METADATA: &str = "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3";
const LDM_DATA: &str = "AF9B60A0-1431-4F62-BC68-3311714A69AD";
const GPT_SIG: &[u8; 8] = b"EFI PART";

fn header_crc(h: &[u8], size: usize) -> u32 {
    let mut c = h[..size].to_vec();
    put32(&mut c, 16, 0);
    crc32fast::hash(&c)
}

fn bad(msg: impl Into<String>) -> Error {
    Error::Format(msg.into())
}

fn signed(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| bad("disk too large"))
}

impl SourceLayout {
    /// Parses the partition table. `read(offset, len)` returns source-disk bytes.
    pub fn parse(
        sector: u64,
        disk_size: u64,
        read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
    ) -> Result<SourceLayout> {
        if !(512..=4096).contains(&sector) || !sector.is_power_of_two() || !disk_size.is_multiple_of(sector) {
            return Err(bad("unsupported sector size / disk size"));
        }
        let mbr = read(0, sector as usize)?;
        if mbr[510] != 0x55 || mbr[511] != 0xAA {
            if disk_size > sector && &read(sector, sector as usize)?[0..8] == GPT_SIG {
                return Err(bad("the partition table is damaged (GPT without its protective MBR)"));
            }
            // No table at all (LUKS, LVM, ext4 on the whole disk, a wiped table): no partitions are known.
            return Ok(SourceLayout {
                scheme: Scheme::Mbr,
                sector,
                disk_size,
                parts: Vec::new(),
                untyped_end: 0,
                mbr,
                gpt_header: Vec::new(),
                gpt_entries: Vec::new(),
            });
        }
        let has_ee = (0..4).any(|i| mbr[446 + 16 * i + 4] == 0xEE);
        if !has_ee {
            let mut parts: Vec<Part> = Vec::new();
            let mut untyped = Vec::new();
            for i in 0..4 {
                let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
                let (ty, start, count) = (e[4], le32(e, 8) as u64, le32(e, 12) as u64);
                if count == 0 {
                    continue;
                }
                if ty == 0 {
                    untyped.push((start * sector, ((start + count) * sector).min(disk_size)));
                    continue;
                }
                let mut t = [0u8; 16];
                t[0] = ty;
                parts.push(Part { number: i as u32 + 1, offset: start * sector, len: count * sector, type_raw: t });
            }
            untyped.retain(|&(a, b)| a < b && !parts.iter().any(|p| p.offset <= a && b <= p.offset + p.len));
            return Ok(SourceLayout {
                scheme: Scheme::Mbr,
                sector,
                disk_size,
                parts,
                untyped_end: untyped.iter().map(|u| u.1).max().unwrap_or(0),
                mbr,
                gpt_header: Vec::new(),
                gpt_entries: Vec::new(),
            });
        }
        let h = read(sector, sector as usize)?;
        if &h[0..8] != GPT_SIG {
            return Err(bad("protective MBR but no GPT header at LBA 1"));
        }
        let hsize = le32(&h, 12) as usize;
        if !(92..=sector as usize).contains(&hsize) || le32(&h, 16) != header_crc(&h, hsize) {
            return Err(bad("primary GPT header is invalid (size or CRC)"));
        }
        if le64(&h, 24) != 1 {
            return Err(bad("primary GPT header MyLBA is not 1"));
        }
        let entry_lba = le64(&h, 72);
        let n = le32(&h, 80) as u64;
        let esz = le32(&h, 84) as u64;
        if !(128..=4096).contains(&esz) || !esz.is_multiple_of(8) || n == 0 || n > 4096 {
            return Err(bad("unsupported GPT entry geometry"));
        }
        let es = (n * esz).div_ceil(sector);
        let entries_at = entry_lba.checked_mul(sector).ok_or_else(|| bad("the GPT entries have an impossible place"))?;
        let entries = read(entries_at, (es * sector) as usize)?;
        if crc32fast::hash(&entries[..(n * esz) as usize]) != le32(&h, 88) {
            return Err(bad("GPT partition entry array CRC mismatch"));
        }
        let mut parts = Vec::new();
        for i in 0..n {
            let e = &entries[(i * esz) as usize..((i + 1) * esz) as usize];
            if e[0..16].iter().all(|&b| b == 0) {
                continue;
            }
            let (first, last) = (le64(e, 32), le64(e, 40));
            if last < first {
                return Err(bad(format!("GPT entry {} has last < first", i + 1)));
            }
            // The end fits in a u64 for every partition from here on.
            let end = last.checked_add(1).and_then(|e| e.checked_mul(sector)).ok_or_else(|| bad(format!("GPT entry {} has an impossible place", i + 1)))?;
            let offset = first * sector;
            parts.push(Part {
                number: i as u32 + 1,
                offset,
                len: end - offset,
                type_raw: e[0..16].try_into().unwrap(),
            });
        }
        Ok(SourceLayout { scheme: Scheme::Gpt, sector, disk_size, parts, untyped_end: 0, mbr, gpt_header: h, gpt_entries: entries })
    }

    fn parts_end(&self) -> u64 {
        self.parts.iter().map(|p| p.offset + p.len).max().unwrap_or(0).max(self.untyped_end)
    }

    /// Refuses partitions that end after the disk: how much must be kept is then not known.
    fn check_inside(&self) -> Result<()> {
        match self.parts.iter().find(|p| p.offset + p.len > self.disk_size) {
            Some(p) => Err(bad(format!("partition {} ends after the end of the source disk: use a target of the same size", p.number))),
            None => Ok(()),
        }
    }

    /// Refuses partitions that overlap `gp`: what lies after `gp` moves, what lies before it stays.
    fn check_apart(&self, gp: &Part) -> Result<()> {
        if self.untyped_end > 0 {
            return Err(bad("the partition table has an entry without a type: its partitions cannot be moved or resized"));
        }
        let end = gp.offset + gp.len;
        match self.parts.iter().any(|p| p.number != gp.number && p.offset < end && p.offset + p.len > gp.offset) {
            true => Err(bad("partitions overlap")),
            false => Ok(()),
        }
    }

    /// End of the usable area on a target of `target_size` bytes (before the backup GPT), and
    /// for GPT the target's last LBA and backup entry array LBA.
    fn usable_end(&self, target_size: u64) -> Result<(u64, Option<(u64, u64)>)> {
        let s = self.sector;
        Ok(match self.scheme {
            Scheme::Mbr => (target_size.min((u32::MAX as u64 + 1) * s), None),
            Scheme::Gpt => {
                let h = &self.gpt_header;
                let es = (le32(h, 80) as u64 * le32(h, 84) as u64).div_ceil(s);
                let small = || bad("target too small for a GPT");
                let last_lba = (target_size / s).checked_sub(1).ok_or_else(small)?;
                let backup_entries = last_lba.checked_sub(es + 1).ok_or_else(small)? + 1;
                ((backup_entries) * s, Some((last_lba, backup_entries)))
            }
        })
    }

    /// Shrink on restore: the largest length (whole MiB) partition `part` may have so that
    /// `plan_with(target_size, Some(part))` fits, the partitions after it moved left.
    pub fn shrink_room(&self, target_size: u64, part: u32) -> Result<u64> {
        const ALIGN: i64 = 1 << 20;
        let gp = self.parts.iter().find(|p| p.number == part).ok_or_else(|| bad(format!("no partition {part}")))?;
        self.check_inside()?;
        let grow_end = gp.offset + gp.len;
        let (area_end, _) = self.usable_end(target_size)?;
        let later: Vec<&Part> = self.parts.iter().filter(|p| p.offset >= grow_end).collect();
        self.check_apart(gp)?;
        let limit = match later.iter().map(|p| p.offset).min() {
            None => signed(area_end)?,
            Some(next) => {
                let end = signed(self.parts_end())?;
                let delta = (signed(area_end)? - end).div_euclid(ALIGN) * ALIGN;
                signed(next)? + delta
            }
        };
        let room = (limit - signed(gp.offset)?).div_euclid(ALIGN) * ALIGN;
        if room <= 0 {
            return Err(bad(format!("the partitions after partition {part} alone do not fit on the target")));
        }
        Ok(room as u64)
    }

    /// Plans the restore onto a target of `target_size` bytes (partitions keep their offsets).
    pub fn plan(&self, target_size: u64) -> Result<LayoutPlan> {
        self.plan_with(target_size, None)
    }

    /// Like `plan`; with `grow = Some(n)` every partition after partition `n` is moved to the
    /// end of the target (1 MiB aligned), leaving free space right after `n` so it can be
    /// extended once restored. The partition table entry of `n` itself is not changed. On a
    /// smaller target those partitions move towards the start instead (into the free space
    /// behind a shrunk `n`), as long as they still lie after `n`.
    pub fn plan_with(&self, target_size: u64, grow: Option<u32>) -> Result<LayoutPlan> {
        const ALIGN: u64 = 1 << 20;
        let s = self.sector;
        if !target_size.is_multiple_of(s) {
            return Err(bad("target size is not a whole number of sectors"));
        }
        if target_size == self.disk_size && grow.is_none() {
            return Ok(LayoutPlan {
                target_size,
                regions: vec![Region { src: 0, len: self.disk_size, dst: 0 }],
                overrides: Vec::new(),
                target_parts: self.parts.iter().map(|p| (p.number, p.offset, p.len)).collect(),
                notes: vec!["same size as the source disk: exact copy".into()],
                mbr_moves: None,
            });
        }
        if self.parts.is_empty() {
            // Nothing says where the data ends (a file system without a partition table, a wiped table).
            if self.scheme == Scheme::Mbr && target_size > self.disk_size && grow.is_none() {
                return Ok(LayoutPlan {
                    target_size,
                    regions: vec![Region { src: 0, len: self.disk_size, dst: 0 }],
                    overrides: Vec::new(),
                    target_parts: Vec::new(),
                    notes: vec!["the source has no partitions in its table: everything is copied as it is".into()],
                    mbr_moves: None,
                });
            }
            return Err(bad("the source has no partitions in its table, so it is not known what must be kept: use a target of the same size"));
        }
        let (ldm_m, ldm_d) = (guid_bytes(LDM_METADATA), guid_bytes(LDM_DATA));
        let dynamic = self.parts.iter().any(|p| match self.scheme {
            Scheme::Mbr => p.type_raw[0] == 0x42,
            Scheme::Gpt => p.type_raw == ldm_m || p.type_raw == ldm_d,
        });
        if dynamic {
            return Err(bad("dynamic disk (LDM): only a same-size target is supported"));
        }
        if self.scheme == Scheme::Gpt {
            // Hybrid MBR (other slots in use next to 0xEE) is not rewritten safely.
            for i in 0..4 {
                let ty = self.mbr[446 + 16 * i + 4];
                if ty != 0 && ty != 0xEE {
                    return Err(bad("hybrid MBR next to the GPT: only a same-size target is supported"));
                }
            }
        }
        self.check_inside()?;
        let end = self.parts_end();
        // End of the usable area on the target.
        let (area_end, gpt_geo) = self.usable_end(target_size)?;
        if end > area_end && grow.is_none() {
            return Err(bad(format!(
                "the partitions need {end} bytes{}, the target has {target_size}",
                if gpt_geo.is_some() { " plus the backup GPT" } else { "" }
            )));
        }

        // Moves for Grow (signed: towards the start on a smaller target).
        let mut delta = 0i64;
        let mut grow_end = end;
        let mut notes = Vec::new();
        if let Some(g) = grow {
            let gp = self
                .parts
                .iter()
                .find(|p| p.number == g)
                .ok_or_else(|| bad(format!("no partition {g} to grow")))?;
            grow_end = gp.offset + gp.len;
            self.check_apart(gp)?;
            if self.scheme == Scheme::Mbr
                && self.parts.iter().any(|p| matches!(p.type_raw[0], 0x05 | 0x0F | 0x85))
            {
                return Err(bad("grow is not supported on MBR disks with an extended partition"));
            }
            let room = signed(area_end)? - signed(end)?;
            let moved: Vec<&Part> = self.parts.iter().filter(|p| p.offset >= grow_end).collect();
            let free_after = if moved.is_empty() {
                room
            } else {
                // Whole MiB steps (floor, also when negative) keep the moved partitions aligned.
                delta = room.div_euclid(ALIGN as i64) * ALIGN as i64;
                let next = moved.iter().map(|p| p.offset).min().unwrap();
                signed(next)? + delta - signed(grow_end)?
            };
            if free_after < 0 {
                return Err(bad(format!(
                    "the partitions need {} more bytes than the target has (partition {g} would have to be {} bytes smaller)",
                    -free_after,
                    -free_after
                )));
            }
            if free_after == 0 && delta >= 0 {
                return Err(bad(format!("no room to grow partition {g}: the target is not larger")));
            }
            let nums: Vec<u32> = moved.iter().map(|p| p.number).collect();
            notes.push(format!(
                "grow partition {g}: {free_after} bytes free right after it{}",
                if nums.is_empty() { String::new() } else { format!("; partitions {nums:?} move to the end of the disk") }
            ));
        }
        let moves = |p: &Part| if grow.is_some() && p.offset >= grow_end { delta } else { 0 };
        let shift = |v: u64, d: i64| (v as i64 + d) as u64;
        let target_parts: Vec<_> = self.parts.iter().map(|p| (p.number, shift(p.offset, moves(p)), p.len)).collect();
        let mut regions = vec![Region { src: 0, len: grow_end.min(end), dst: 0 }];
        if end > grow_end {
            // Moving left, the gap behind `grow` is not copied (it would land on `grow` itself).
            let from = if delta < 0 { self.parts.iter().filter(|p| p.offset >= grow_end).map(|p| p.offset).min().unwrap_or(grow_end) } else { grow_end };
            regions.push(Region { src: from, len: end - from, dst: shift(from, delta) });
        }
        let new_end = shift(end, delta);
        let kind = if target_size > self.disk_size { "larger" } else if target_size < self.disk_size { "smaller" } else { "same-size" };

        match self.scheme {
            Scheme::Mbr => {
                if target_size / s > u32::MAX as u64 + 1 {
                    notes.push("MBR cannot address space beyond 2 TiB; it stays unused".into());
                }
                let mut overrides = Vec::new();
                if delta != 0 {
                    let mut mbr = self.mbr.clone();
                    for p in self.parts.iter().filter(|p| moves(p) != 0) {
                        let o = 446 + 16 * (p.number as usize - 1);
                        put32(&mut mbr, o + 8, (shift(p.offset, delta) / s) as u32);
                    }
                    overrides.push((0, mbr));
                }
                notes.push(format!("{kind} target; {} left unallocated at the end", target_size - new_end));
                let moved: Vec<(u64, u64)> = self.parts.iter().filter(|p| moves(p) != 0).map(|p| (p.offset, shift(p.offset, delta))).collect();
                let mbr_moves = (!moved.is_empty()).then(|| (le32(&self.mbr, 440), moved));
                Ok(LayoutPlan { target_size, regions, overrides, target_parts, notes, mbr_moves })
            }
            Scheme::Gpt => {
                let (last_lba, backup_entries) = gpt_geo.unwrap();
                let h = &self.gpt_header;
                let hsize = le32(h, 12) as usize;
                let entry_lba = le64(h, 72);
                let n = le32(h, 80) as usize;
                let esz = le32(h, 84) as usize;
                let last_usable = backup_entries - 1;
                if le64(h, 40) > last_usable {
                    return Err(bad("target too small for the GPT"));
                }
                let mut entries = self.gpt_entries.clone();
                for p in self.parts.iter().filter(|p| moves(p) != 0) {
                    let o = (p.number as usize - 1) * esz;
                    let d = delta / s as i64;
                    let (f, l) = ((le64(&entries, o + 32) as i64 + d) as u64, (le64(&entries, o + 40) as i64 + d) as u64);
                    put64(&mut entries, o + 32, f);
                    put64(&mut entries, o + 40, l);
                }
                let ecrc = crc32fast::hash(&entries[..n * esz]);

                let mut mbr = self.mbr.clone();
                for i in 0..4 {
                    let o = 446 + 16 * i;
                    if mbr[o + 4] == 0xEE {
                        put32(&mut mbr, o + 12, last_lba.min(u32::MAX as u64) as u32);
                    }
                }
                let mut prim = h.clone();
                put64(&mut prim, 32, last_lba); // AlternateLBA
                put64(&mut prim, 48, last_usable); // LastUsableLBA
                put32(&mut prim, 88, ecrc);
                let c = header_crc(&prim, hsize);
                put32(&mut prim, 16, c);

                let mut back = prim.clone();
                put64(&mut back, 24, last_lba); // MyLBA
                put64(&mut back, 32, 1); // AlternateLBA
                put64(&mut back, 72, backup_entries); // PartitionEntryLBA
                let c = header_crc(&back, hsize);
                put32(&mut back, 16, c);

                let overrides = vec![
                    (0, mbr),
                    (s, prim),
                    (entry_lba * s, entries.clone()),
                    (backup_entries * s, entries),
                    (last_lba * s, back),
                ];
                notes.push(format!(
                    "{kind} target, backup GPT at LBA {last_lba}; {} left unallocated at the end",
                    (last_usable + 1) * s - new_end
                ));
                Ok(LayoutPlan { target_size, regions, overrides, target_parts, notes, mbr_moves: None })
            }
        }
    }
}

/// First sector of a BitLocker To Go partition: it looks like FAT32 to old systems.
pub fn is_to_go(boot: &[u8]) -> bool {
    const TO_GO: [u8; 16] = [0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0, 0x01];
    boot.get(424..440) == Some(&TO_GO[..])
}

impl LayoutPlan {
    /// MBR: NTFS and FAT boot sectors hold their partition's start, which the BIOS startup code
    /// uses. Those of moved partitions get the new one. `read` returns source-disk bytes, as they
    /// are copied; called again with a better `read`, what that returns counts.
    pub fn move_boot_sectors(&mut self, sector: u64, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>) {
        let Some((_, moves)) = &self.mbr_moves else { return };
        for &(old, new) in moves {
            let Ok(mut b) = read(old, sector as usize) else { continue };
            self.overrides.retain(|o| o.0 != new);
            // Encrypted: it only looks like FAT32, and its own sector must stay as it is.
            if is_to_go(&b) {
                continue;
            }
            let fs = &b[3..11] == b"NTFS    " || &b[54..57] == b"FAT" || &b[82..87] == b"FAT32";
            if fs && b[510..512] == [0x55, 0xAA] && le32(&b, 0x1C) as u64 == old / sector {
                put32(&mut b, 0x1C, (new / sector) as u32);
                self.overrides.push((new, b));
            }
        }
    }
}

/// Independent-of-the-planner sanity check of a GPT disk image in memory (used by tests): both headers valid, consistent, entries identical.
pub fn check_gpt(disk: &[u8], sector: usize) -> std::result::Result<(), String> {
    let last = disk.len() / sector - 1;
    let ph = &disk[sector..2 * sector];
    let bh = &disk[last * sector..(last + 1) * sector];
    for (name, h, my, alt) in [("primary", ph, 1u64, last as u64), ("backup", bh, last as u64, 1)] {
        if &h[0..8] != GPT_SIG {
            return Err(format!("{name} header signature missing"));
        }
        let hs = le32(h, 12) as usize;
        if le32(h, 16) != header_crc(h, hs) {
            return Err(format!("{name} header CRC wrong"));
        }
        if le64(h, 24) != my || le64(h, 32) != alt {
            return Err(format!("{name} header MyLBA/AlternateLBA wrong"));
        }
        let (el, n, esz) = (le64(h, 72) as usize, le32(h, 80) as usize, le32(h, 84) as usize);
        let ent = &disk[el * sector..el * sector + n * esz];
        if crc32fast::hash(ent) != le32(h, 88) {
            return Err(format!("{name} entry array CRC wrong"));
        }
        if name == "backup" && le64(h, 48) as usize >= el {
            return Err("LastUsableLBA overlaps the backup entries".into());
        }
    }
    if ph[40..56] != bh[40..56] || ph[56..72] != bh[56..72] || ph[80..92] != bh[80..92] {
        return Err("primary and backup headers disagree".into());
    }
    Ok(())
}

/// Applies a `LayoutPlan` in front of another sink: translates offsets through the regions,
/// drops unmapped bytes, and writes the overrides before finishing.
pub struct RemapSink<'a> {
    inner: &'a mut dyn crate::reader::BlockSink,
    regions: Vec<Region>,
    overrides: Vec<(u64, Vec<u8>)>,
    /// Read-back mode: target bytes later replaced by an override are not passed on (the
    /// disk holds the override there, which `finish` passes on and so gets compared).
    mask_overrides: bool,
}

impl<'a> RemapSink<'a> {
    pub fn new(inner: &'a mut dyn crate::reader::BlockSink, plan: &LayoutPlan) -> RemapSink<'a> {
        let mut regions = plan.regions.clone();
        regions.sort_by_key(|r| r.src);
        RemapSink { inner, regions, overrides: plan.overrides.clone(), mask_overrides: false }
    }

    /// Same mapping for a read-back pass (`inner` compares instead of writing): every target
    /// byte is passed on exactly once, with its final content.
    pub fn readback(inner: &'a mut dyn crate::reader::BlockSink, plan: &LayoutPlan) -> RemapSink<'a> {
        let mut r = RemapSink::new(inner, plan);
        r.mask_overrides = true;
        r
    }

    /// Passes `data` at target offset `dst` on, minus the override ranges in read-back mode.
    fn emit(&mut self, dst: u64, data: &[u8]) -> std::io::Result<()> {
        if !self.mask_overrides {
            return self.inner.write_at(dst, data);
        }
        let mut cuts: Vec<(u64, u64)> = self
            .overrides
            .iter()
            .map(|(o, b)| (*o, *o + b.len() as u64))
            .filter(|(a, b)| *a < dst + data.len() as u64 && *b > dst)
            .collect();
        cuts.sort_unstable();
        let mut at = dst;
        let end = dst + data.len() as u64;
        for (a, b) in cuts {
            if a > at {
                self.inner.write_at(at, &data[(at - dst) as usize..(a.min(end) - dst) as usize])?;
            }
            at = at.max(b);
            if at >= end {
                return Ok(());
            }
        }
        if at < end {
            self.inner.write_at(at, &data[(at - dst) as usize..])?;
        }
        Ok(())
    }
}

impl crate::reader::BlockSink for RemapSink<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let end = offset + data.len() as u64;
        for i in 0..self.regions.len() {
            let r = self.regions[i];
            let (s, e) = (offset.max(r.src), end.min(r.src + r.len));
            if s < e {
                let piece = &data[(s - offset) as usize..(e - offset) as usize];
                self.emit(r.dst + (s - r.src), piece)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> std::io::Result<()> {
        for (off, bytes) in &self.overrides {
            self.inner.write_at(*off, bytes)?;
        }
        self.inner.finish()
    }
}
