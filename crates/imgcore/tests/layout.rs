use imgcore::format::{Extent, ExtentKind};
use imgcore::layout::{check_gpt, guid_bytes, LayoutPlan, RemapSink, SourceLayout};
use imgcore::*;

const MIB: u64 = 1 << 20;
const BASIC: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const LDM_DATA: &str = "AF9B60A0-1431-4F62-BC68-3311714A69AD";

struct Rng(u64);
impl Rng {
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n)
            .map(|_| {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0 as u8
            })
            .collect()
    }
}

/// Builds a GPT disk (primary + backup, 128 entries x 128 B) with random partition contents.
/// Written independently of the planner, straight from the UEFI spec layout.
fn gpt_disk(size: u64, sector: u64, parts: &[(u64, u64, &str)], hybrid: bool) -> Vec<u8> {
    let mut d = Rng(size ^ sector).bytes(size as usize); // garbage everywhere, incl. gaps
    let last = size / sector - 1;
    let es = (128 * 128u64).div_ceil(sector);
    let mut ent = vec![0u8; (es * sector) as usize];
    for (i, (off, len, ty)) in parts.iter().enumerate() {
        let e = &mut ent[i * 128..(i + 1) * 128];
        e[0..16].copy_from_slice(&guid_bytes(ty));
        e[16..32].copy_from_slice(&[i as u8 + 1; 16]);
        e[32..40].copy_from_slice(&(off / sector).to_le_bytes());
        e[40..48].copy_from_slice(&((off + len) / sector - 1).to_le_bytes());
    }
    let ecrc = crc32fast::hash(&ent[..128 * 128]);
    let header = |my: u64, alt: u64, elba: u64| {
        let mut h = vec![0u8; sector as usize];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alt.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + es).to_le_bytes());
        h[48..56].copy_from_slice(&(last - es - 1).to_le_bytes());
        h[56..72].copy_from_slice(&[0xAB; 16]);
        h[72..80].copy_from_slice(&elba.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&ecrc.to_le_bytes());
        let c = crc32fast::hash(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        h
    };
    let s = sector as usize;
    let mut mbr = vec![0u8; s];
    mbr[446 + 4] = 0xEE;
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(last.min(u32::MAX as u64) as u32).to_le_bytes());
    if hybrid {
        mbr[446 + 16 + 4] = 0x07;
    }
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    d[..s].copy_from_slice(&mbr);
    d[s..2 * s].copy_from_slice(&header(1, last, 2));
    d[2 * s..2 * s + ent.len()].copy_from_slice(&ent);
    let be = (last - es) as usize * s;
    d[be..be + ent.len()].copy_from_slice(&ent);
    d[last as usize * s..].copy_from_slice(&header(last, 1, last - es));
    assert!(check_gpt(&d, s).is_ok(), "test builder made a bad GPT");
    d
}

fn mbr_disk(size: u64, parts: &[(u64, u64, u8)]) -> Vec<u8> {
    let mut d = Rng(size).bytes(size as usize);
    let m = &mut d[..512];
    m[446..510].fill(0);
    for (i, (off, len, ty)) in parts.iter().enumerate() {
        let o = 446 + 16 * i;
        m[o + 4] = *ty;
        m[o + 8..o + 12].copy_from_slice(&((off / 512) as u32).to_le_bytes());
        m[o + 12..o + 16].copy_from_slice(&((len / 512) as u32).to_le_bytes());
    }
    m[510] = 0x55;
    m[511] = 0xAA;
    d
}

fn image_of(disk: &[u8], sector: u32, dir: &std::path::Path) -> Image {
    let p = dir.join("src.cimg");
    let opts = CreateOptions {
        compression: Compression::fast(),
        pack_bytes: 1 << 20,
        cdc_min: 2048,
        cdc_avg: 8192,
        cdc_max: 32768,
        threads: 2,
        sector_size: sector,
        ..CreateOptions::default()
    };
    let ext = vec![Extent::new(0, disk.len() as u64, ExtentKind::Data)];
    create_image(Box::new(MemSource(disk.to_vec())), ext, &p, &opts, &mut |_, _| {}).unwrap();
    Image::open(&p).unwrap()
}

fn layout_of(img: &Image) -> imgcore::Result<SourceLayout> {
    SourceLayout::parse(img.header.sector_size as u64, img.header.disk_size, &mut |o, l| {
        img.read_disk_range(o, l)
    })
}

/// Restores through the plan into a target filled with 0x5A; returns the target bytes.
fn restore_to(img: &Image, target_size: u64, dir: &std::path::Path) -> imgcore::Result<Vec<u8>> {
    let plan = layout_of(img)?.plan(target_size)?;
    let t = dir.join("target.bin");
    std::fs::write(&t, vec![0x5Au8; target_size as usize]).unwrap();
    let mut fs = FileSink::open_existing(&t).unwrap();
    let mut sink = RemapSink::new(&mut fs, &plan);
    img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {})?;
    Ok(std::fs::read(&t).unwrap())
}

fn same_parts(src: &[u8], dst: &[u8], parts: &[(u64, u64)]) {
    for &(off, len) in parts {
        let (o, l) = (off as usize, len as usize);
        assert!(src[o..o + l] == dst[o..o + l], "partition at {off} differs");
    }
}

fn gpt_case(sector: u64, src_size: u64, target: u64, parts: &[(u64, u64, &str)]) -> imgcore::Result<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk(src_size, sector, parts, false);
    let img = image_of(&disk, sector as u32, dir.path());
    let out = restore_to(&img, target, dir.path())?;
    check_gpt(&out, sector as usize).unwrap_or_else(|e| panic!("target GPT: {e}"));
    let pr: Vec<(u64, u64)> = parts.iter().map(|p| (p.0, p.1)).collect();
    same_parts(&disk, &out, &pr);
    // Gaps between the GPT and the first partition are kept too (boot code, alignment).
    assert!(disk[..parts[0].0 as usize][2 * sector as usize + 16384..] == out[..parts[0].0 as usize][2 * sector as usize + 16384..]);
    Ok(out)
}

#[test]
fn gpt_to_larger_target() {
    let out = gpt_case(512, 64 * MIB, 96 * MIB, &[(MIB, 8 * MIB, BASIC), (9 * MIB, 54 * MIB, BASIC)]).unwrap();
    // The old backup GPT (end of the 64 MiB source) must not be copied into the middle.
    let old_last = (64 * MIB / 512 - 1) as usize;
    assert!(out[old_last * 512..old_last * 512 + 8] != *b"EFI PART");
    // LastUsableLBA reaches the new end.
    let lu = u64::from_le_bytes(out[512 + 48..512 + 56].try_into().unwrap());
    assert_eq!(lu, 96 * MIB / 512 - 34);
    // Protective MBR covers the new disk.
    let ee = u32::from_le_bytes(out[446 + 12..446 + 16].try_into().unwrap()) as u64;
    assert_eq!(ee, 96 * MIB / 512 - 1);
}

#[test]
fn gpt_to_smaller_target_that_fits() {
    gpt_case(512, 64 * MIB, 41 * MIB, &[(MIB, 8 * MIB, BASIC), (9 * MIB, 31 * MIB, BASIC)]).unwrap();
}

#[test]
fn gpt_smaller_target_that_does_not_fit_is_refused() {
    let e = gpt_case(512, 64 * MIB, 40 * MIB, &[(MIB, 8 * MIB, BASIC), (9 * MIB, 31 * MIB, BASIC)]);
    assert!(e.is_err(), "40 MiB has no room for the backup GPT after a partition ending at 40 MiB");
}

#[test]
fn gpt_4kn_to_larger_target() {
    let out = gpt_case(4096, 64 * MIB, 80 * MIB, &[(MIB, 8 * MIB, BASIC), (9 * MIB, 50 * MIB, BASIC)]).unwrap();
    let lu = u64::from_le_bytes(out[4096 + 48..4096 + 56].try_into().unwrap());
    assert_eq!(lu, 80 * MIB / 4096 - 1 - 4 - 1, "4Kn backup area is 4 entry sectors + header");
}

#[test]
fn gpt_same_size_is_exact_copy() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk(32 * MIB, 512, &[(MIB, 30 * MIB, BASIC)], false);
    let img = image_of(&disk, 512, dir.path());
    let out = restore_to(&img, 32 * MIB, dir.path()).unwrap();
    assert!(out == disk);
}

#[test]
fn hybrid_mbr_and_dynamic_disks_refused_when_size_differs() {
    let dir = tempfile::tempdir().unwrap();
    let hyb = gpt_disk(32 * MIB, 512, &[(MIB, 8 * MIB, BASIC)], true);
    let img = image_of(&hyb, 512, dir.path());
    assert!(layout_of(&img).unwrap().plan(48 * MIB).is_err());
    assert!(layout_of(&img).unwrap().plan(32 * MIB).is_ok());

    let dir2 = tempfile::tempdir().unwrap();
    let ldm = gpt_disk(32 * MIB, 512, &[(MIB, 8 * MIB, LDM_DATA)], false);
    let img = image_of(&ldm, 512, dir2.path());
    assert!(layout_of(&img).unwrap().plan(48 * MIB).is_err());

    let dir3 = tempfile::tempdir().unwrap();
    let dynm = mbr_disk(32 * MIB, &[(MIB, 8 * MIB, 0x42)]);
    let img = image_of(&dynm, 512, dir3.path());
    assert!(layout_of(&img).unwrap().plan(48 * MIB).is_err());
}

#[test]
fn mbr_larger_and_smaller() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 8 * MIB, 0x07u8), (9 * MIB, 20 * MIB, 0x07)];
    let disk = mbr_disk(64 * MIB, &parts);
    let img = image_of(&disk, 512, dir.path());
    for target in [96 * MIB, 29 * MIB] {
        let out = restore_to(&img, target, dir.path()).unwrap();
        assert!(out[..29 * MIB as usize] == disk[..29 * MIB as usize], "target {target}");
    }
    assert!(restore_to(&img, 28 * MIB, dir.path()).is_err());
}

const RECOVERY: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";

fn gpt_entry_lbas(disk: &[u8], sector: usize, slot: usize) -> (u64, u64) {
    let elba = u64::from_le_bytes(disk[sector + 72..sector + 80].try_into().unwrap()) as usize;
    let o = elba * sector + slot * 128;
    (
        u64::from_le_bytes(disk[o + 32..o + 40].try_into().unwrap()),
        u64::from_le_bytes(disk[o + 40..o + 48].try_into().unwrap()),
    )
}

fn restore_with(img: &Image, target: u64, grow: Option<u32>, dir: &std::path::Path) -> imgcore::Result<Vec<u8>> {
    let plan = layout_of(img)?.plan_with(target, grow)?;
    let t = dir.join("g.bin");
    std::fs::write(&t, vec![0x5Au8; target as usize]).unwrap();
    let mut fs = FileSink::open_existing(&t).unwrap();
    let mut sink = RemapSink::new(&mut fs, &plan);
    img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {})?;
    Ok(std::fs::read(&t).unwrap())
}

#[test]
fn gpt_grow_moves_trailing_partitions_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 8 * MIB, BASIC), (9 * MIB, 40 * MIB, BASIC), (49 * MIB, 8 * MIB, RECOVERY)];
    let disk = gpt_disk(64 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    let out = restore_with(&img, 96 * MIB, Some(2), dir.path()).unwrap();
    check_gpt(&out, 512).unwrap();
    same_parts(&disk, &out, &[(MIB, 8 * MIB), (9 * MIB, 40 * MIB)]);
    // usable end = 96 MiB - 33 sectors; room = that - 57 MiB -> 38 MiB (1 MiB aligned)
    let new_off = (49 + 38) * MIB;
    assert!(out[new_off as usize..(new_off + 8 * MIB) as usize] == disk[(49 * MIB) as usize..(57 * MIB) as usize]);
    assert_eq!(gpt_entry_lbas(&out, 512, 2), (new_off / 512, (new_off + 8 * MIB) / 512 - 1));
    assert_eq!(gpt_entry_lbas(&out, 512, 1), (9 * MIB / 512, 49 * MIB / 512 - 1), "grown partition entry unchanged");
    // Backup entries carry the moved partition too.
    let last = out.len() / 512 - 1;
    let belba = u64::from_le_bytes(out[last * 512 + 72..last * 512 + 80].try_into().unwrap()) as usize;
    let pe = u64::from_le_bytes(out[512 * 2 + 2 * 128 + 32..512 * 2 + 2 * 128 + 40].try_into().unwrap());
    let be = u64::from_le_bytes(out[belba * 512 + 2 * 128 + 32..belba * 512 + 2 * 128 + 40].try_into().unwrap());
    assert_eq!(pe, be);
}

#[test]
fn gpt_grow_last_partition_moves_nothing_and_needs_room() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 8 * MIB, BASIC), (9 * MIB, 40 * MIB, BASIC)];
    let disk = gpt_disk(64 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    let src = layout_of(&img).unwrap();
    let p = src.plan_with(96 * MIB, Some(2)).unwrap();
    assert_eq!(p.regions.len(), 1);
    assert!(src.plan_with(96 * MIB, Some(7)).is_err(), "unknown partition");
    // Source with partitions reaching the end: same size has no room.
    let full = gpt_disk(64 * MIB, 512, &[(MIB, 63 * MIB - 33 * 512, BASIC)], false);
    let dir2 = tempfile::tempdir().unwrap();
    let img2 = image_of(&full, 512, dir2.path());
    assert!(layout_of(&img2).unwrap().plan_with(64 * MIB, Some(1)).is_err());
}

#[test]
fn mbr_grow_updates_moved_start() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 20 * MIB, 0x07u8), (21 * MIB, 4 * MIB, 0x27)];
    let disk = mbr_disk(32 * MIB, &parts);
    let img = image_of(&disk, 512, dir.path());
    let out = restore_with(&img, 64 * MIB, Some(1), dir.path()).unwrap();
    let start = u32::from_le_bytes(out[446 + 16 + 8..446 + 16 + 12].try_into().unwrap()) as u64 * 512;
    assert_eq!(start, 21 * MIB + 39 * MIB);
    assert!(out[start as usize..(start + 4 * MIB) as usize] == disk[(21 * MIB) as usize..(25 * MIB) as usize]);
    assert!(out[(MIB) as usize..(21 * MIB) as usize] == disk[(MIB) as usize..(21 * MIB) as usize]);
    let ext = mbr_disk(32 * MIB, &[(MIB, 20 * MIB, 0x07), (21 * MIB, 4 * MIB, 0x0F)]);
    let dir2 = tempfile::tempdir().unwrap();
    let img2 = image_of(&ext, 512, dir2.path());
    assert!(layout_of(&img2).unwrap().plan_with(64 * MIB, Some(1)).is_err());
}

#[test]
fn boot_mode_from_layout() {
    const ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    let parse = |d: &Vec<u8>| SourceLayout::parse(512, d.len() as u64, &mut |o, l| Ok(d[o as usize..o as usize + l].to_vec())).unwrap();
    let uefi = gpt_disk(32 * MIB, 512, &[(MIB, 4 * MIB, ESP), (5 * MIB, 20 * MIB, BASIC)], false);
    assert_eq!(parse(&uefi).boot_mode(), Some("UEFI"));
    let data = gpt_disk(32 * MIB, 512, &[(MIB, 20 * MIB, BASIC)], false);
    assert_eq!(parse(&data).boot_mode(), None);
    let bios = mbr_disk(32 * MIB, &[(MIB, 20 * MIB, 0x07)]);
    assert_eq!(parse(&bios).boot_mode(), Some("BIOS"));
    let mbr_uefi = mbr_disk(32 * MIB, &[(MIB, 4 * MIB, 0xEF), (5 * MIB, 20 * MIB, 0x07)]);
    assert_eq!(parse(&mbr_uefi).boot_mode(), Some("UEFI"));
}

/// Like `restore_to`, with `grow` (partitions after it move to the end of the target).
fn restore_grow(img: &Image, target_size: u64, grow: u32, dir: &std::path::Path) -> imgcore::Result<(Vec<u8>, imgcore::layout::LayoutPlan)> {
    let plan = layout_of(img)?.plan_with(target_size, Some(grow))?;
    let t = dir.join("target.bin");
    std::fs::write(&t, vec![0x5Au8; target_size as usize]).unwrap();
    let mut fs = FileSink::open_existing(&t).unwrap();
    let mut sink = RemapSink::new(&mut fs, &plan);
    img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {})?;
    Ok((std::fs::read(&t).unwrap(), plan))
}

/// After a shrink: data partition 2 ends at 15 MiB, a gap, recovery partition 3 at 25 MiB.
/// Onto a 24 MiB target the recovery partition moves left; everything else stays.
#[test]
fn gpt_compaction_onto_smaller_target() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 4 * MIB, BASIC), (5 * MIB, 10 * MIB, BASIC), (25 * MIB, 3 * MIB, BASIC)];
    let disk = gpt_disk(32 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    let (out, plan) = restore_grow(&img, 24 * MIB, 2, dir.path()).unwrap();
    check_gpt(&out, 512).unwrap_or_else(|e| panic!("target GPT: {e}"));
    same_parts(&disk, &out, &[(MIB, 4 * MIB), (5 * MIB, 10 * MIB)]);
    let moved = plan.target_parts.iter().find(|t| t.0 == 3).unwrap().1;
    assert!((15 * MIB..25 * MIB).contains(&moved) && moved % MIB == 0, "recovery moved to {moved}");
    assert!(moved + 3 * MIB <= 24 * MIB - 33 * 512);
    assert!(disk[25 * MIB as usize..28 * MIB as usize] == out[moved as usize..(moved + 3 * MIB) as usize], "recovery data moved intact");
    // Entry 3 of the new table points at the new place.
    let ent = 2 * 512 + 2 * 128;
    let first = u64::from_le_bytes(out[ent + 32..ent + 40].try_into().unwrap());
    assert_eq!(first * 512, moved);
    // The data partition was not overwritten by the moved one.
    assert!(moved >= 15 * MIB);
}

/// The same source onto a target where even the compacted layout does not fit.
#[test]
fn gpt_compaction_that_does_not_fit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 4 * MIB, BASIC), (5 * MIB, 10 * MIB, BASIC), (25 * MIB, 3 * MIB, BASIC)];
    let disk = gpt_disk(32 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    assert!(restore_grow(&img, 18 * MIB, 2, dir.path()).is_err());
}

/// MBR: the same compaction; the start LBA of the moved partition is rewritten.
#[test]
fn mbr_compaction_onto_smaller_target() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 10 * MIB, 0x07), (25 * MIB, 3 * MIB, 0x27)];
    let disk = mbr_disk(32 * MIB, &parts);
    let img = image_of(&disk, 512, dir.path());
    let (out, plan) = restore_grow(&img, 20 * MIB, 1, dir.path()).unwrap();
    let moved = plan.target_parts.iter().find(|t| t.0 == 2).unwrap().1;
    assert!(moved >= 11 * MIB && moved + 3 * MIB <= 20 * MIB, "moved to {moved}");
    let lba = u32::from_le_bytes(out[446 + 16 + 8..446 + 16 + 12].try_into().unwrap()) as u64;
    assert_eq!(lba * 512, moved);
    assert!(disk[25 * MIB as usize..28 * MIB as usize] == out[moved as usize..(moved + 3 * MIB) as usize]);
    same_parts(&disk, &out, &[(MIB, 10 * MIB)]);
}

#[test]
fn shrink_room_matches_the_planner() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 4 * MIB, BASIC), (5 * MIB, 22 * MIB, BASIC), (27 * MIB, 3 * MIB, BASIC)];
    let disk = gpt_disk(32 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    let l = layout_of(&img).unwrap();
    let room = l.shrink_room(24 * MIB, 2).unwrap();
    // Recovery (3 MiB) moves 7 MiB left to 20 MiB (whole-MiB moves, ends before the backup
    // GPT at 24 MiB - 33 sectors): partition 2 (at 5 MiB) may keep 15 MiB.
    assert_eq!(room, 15 * MIB);
    // A source whose partition 2 already has that length plans onto 24 MiB; one MiB more does not.
    for (len, ok) in [(room, true), (room + MIB, false)] {
        let d2 = gpt_disk(32 * MIB, 512, &[(MIB, 4 * MIB, BASIC), (5 * MIB, len, BASIC), (27 * MIB, 3 * MIB, BASIC)], false);
        let i2 = image_of(&d2, 512, dir.path());
        assert_eq!(layout_of(&i2).unwrap().plan_with(24 * MIB, Some(2)).is_ok(), ok, "len {len}");
    }
}

/// The read-back records the write pass through a masked remap (every target byte written
/// once, overrides last): same disk content as the plain remap, the hash log has no
/// overlapping writes, and it checks out against what is on the target.
#[test]
fn masked_write_pass_equals_plain_and_hash_readback_passes() {
    struct Dev(Vec<u8>);
    impl SectorDevice for Dev {
        fn sector_size(&self) -> usize {
            512
        }
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_sectors(&mut self, o: u64, b: &mut [u8]) -> std::io::Result<()> {
            b.copy_from_slice(&self.0[o as usize..o as usize + b.len()]);
            Ok(())
        }
        fn write_sectors(&mut self, o: u64, b: &[u8]) -> std::io::Result<()> {
            self.0[o as usize..o as usize + b.len()].copy_from_slice(b);
            Ok(())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let parts = [(MIB, 8 * MIB, BASIC), (9 * MIB, 40 * MIB, BASIC), (49 * MIB, 8 * MIB, RECOVERY)];
    let disk = gpt_disk(64 * MIB, 512, &parts, false);
    let img = image_of(&disk, 512, dir.path());
    let target = 96 * MIB;
    let plain = restore_with(&img, target, Some(2), dir.path()).unwrap();
    let plan = layout_of(&img).unwrap().plan_with(target, Some(2)).unwrap();
    assert!(!plan.overrides.is_empty());
    let mut w = AlignedSink::new(Dev(vec![0x5A; target as usize]), 1 << 20);
    let recs = {
        let mut log = HashLog::new(&mut w);
        let mut sink = RemapSink::readback(&mut log, &plan);
        img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {}).unwrap();
        log.recs
    };
    let mut dev = w.into_device();
    assert!(dev.0 == plain, "masked write pass must give the same disk");
    let st = verify_written(&mut dev, recs, None, None, 1 << 20, &mut |_, _| {}, &|| false).unwrap();
    assert!(st.compared > 0);
}

/// BIOS startup code adds the partition start kept in its boot sector.
#[test]
fn a_moved_mbr_partition_gets_its_new_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = mbr_disk(32 * MIB, &[(MIB, 8 * MIB, 7), (9 * MIB, 8 * MIB, 7)]);
    let at = 9 * MIB as usize;
    disk[at + 3..at + 11].copy_from_slice(b"NTFS    ");
    disk[at + 0x1C..at + 0x20].copy_from_slice(&((9 * MIB / 512) as u32).to_le_bytes());
    disk[at + 510..at + 512].copy_from_slice(&[0x55, 0xAA]);
    let img = image_of(&disk, 512, dir.path());
    let mut plan = layout_of(&img).unwrap().plan_with(48 * MIB, Some(1)).unwrap();
    plan.move_boot_sectors(512, &mut |o, l| img.read_disk_range(o, l));
    let new = plan.target_parts[1].1 as usize;
    assert!(new > at);
    let t = dir.path().join("moved.bin");
    let mut fs = FileSink::create(&t, 48 * MIB).unwrap();
    img.restore(&mut RemapSink::new(&mut fs, &plan), &RestoreOptions::default(), &mut |_, _| {}).unwrap();
    let out = std::fs::read(&t).unwrap();
    assert_eq!(out[new + 0x1C..new + 0x20], ((new / 512) as u32).to_le_bytes());
    let len = 8 * MIB as usize;
    assert!(out[new..new + 0x1C] == disk[at..at + 0x1C] && out[new + 0x20..new + len] == disk[at + 0x20..at + len]);
}

/// BitLocker To Go looks like FAT32 on the disk: its encrypted sector must not replace the
/// decrypted one, which is read when the copy is made.
#[test]
fn a_moved_bitlocker_to_go_partition_keeps_its_sector() {
    let dir = tempfile::tempdir().unwrap();
    let disk = mbr_disk(32 * MIB, &[(MIB, 8 * MIB, 7), (9 * MIB, 8 * MIB, 0x0C)]);
    let mut plan = layout_of(&image_of(&disk, 512, dir.path())).unwrap().plan_with(48 * MIB, Some(1)).unwrap();
    let new = plan.target_parts[1].1;
    let start = (9 * MIB / 512) as u32;
    let sector = |name: &[u8], at: usize, id: bool| {
        let mut b = vec![0u8; 512];
        b[at..at + name.len()].copy_from_slice(name);
        b[0x1C..0x20].copy_from_slice(&start.to_le_bytes());
        if id {
            b[424..440].copy_from_slice(&[0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0, 0x01]);
        }
        b[510..].copy_from_slice(&[0x55, 0xAA]);
        b
    };
    let at_new = |p: &LayoutPlan| p.overrides.iter().filter(|o| o.0 == new).map(|o| o.1.clone()).collect::<Vec<_>>();
    plan.move_boot_sectors(512, &mut |_, _| Ok(sector(b"FAT32   ", 82, true)));
    assert!(at_new(&plan).is_empty(), "the encrypted sector would be written");
    for _ in 0..2 {
        plan.move_boot_sectors(512, &mut |_, _| Ok(sector(b"NTFS    ", 3, false)));
        let v = at_new(&plan);
        assert_eq!(v.len(), 1, "written once");
        assert_eq!((&v[0][3..11], &v[0][0x1C..0x20]), (&b"NTFS    "[..], &((new / 512) as u32).to_le_bytes()[..]));
    }
    // Not readable now: what was known stays.
    plan.move_boot_sectors(512, &mut |_, _| Err(Error::Invalid("x".into())));
    assert_eq!(at_new(&plan).len(), 1);
}

/// A disk without partitions in its table: nothing may be left out without a word.
#[test]
fn no_partitions_in_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let disk = mbr_disk(32 * MIB, &[]);
    let img = image_of(&disk, 512, dir.path());
    let out = restore_to(&img, 48 * MIB, dir.path()).unwrap();
    assert!(out[..disk.len()] == disk[..], "everything is copied");
    assert!(restore_to(&img, 24 * MIB, dir.path()).is_err());
    let gpt = gpt_disk(32 * MIB, 512, &[], false);
    let img = image_of(&gpt, 512, dir.path());
    assert!(layout_of(&img).unwrap().plan(48 * MIB).is_err());
}

/// The same without any table (first sector not signed); a GPT that lost its MBR is not that case.
#[test]
fn no_table_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = mbr_disk(32 * MIB, &[]);
    disk[..512].fill(0);
    let img = image_of(&disk, 512, dir.path());
    let out = restore_to(&img, 48 * MIB, dir.path()).unwrap();
    assert!(out[..disk.len()] == disk[..], "everything is copied");
    assert!(restore_to(&img, 24 * MIB, dir.path()).is_err());
    let mut gpt = gpt_disk(32 * MIB, 512, &[], false);
    gpt[..512].fill(0);
    let img = image_of(&gpt, 512, dir.path());
    assert!(layout_of(&img).is_err());
}

/// The GPT of `disk` with new places for its partitions (first and last sector), CRCs right.
fn with_entries(disk: &[u8], places: &[(u64, u64)]) -> Vec<u8> {
    let mut d = disk.to_vec();
    for (i, (first, last)) in places.iter().enumerate() {
        d[1024 + i * 128 + 32..][..8].copy_from_slice(&first.to_le_bytes());
        d[1024 + i * 128 + 40..][..8].copy_from_slice(&last.to_le_bytes());
    }
    fix_crcs(&mut d);
    d
}

fn fix_crcs(d: &mut [u8]) {
    let c = crc32fast::hash(&d[1024..1024 + 128 * 128]);
    d[512 + 88..512 + 92].copy_from_slice(&c.to_le_bytes());
    d[512 + 16..512 + 20].fill(0);
    let c = crc32fast::hash(&d[512..512 + 92]);
    d[512 + 16..512 + 20].copy_from_slice(&c.to_le_bytes());
}

fn parse(d: &[u8]) -> imgcore::Result<SourceLayout> {
    SourceLayout::parse(512, d.len() as u64, &mut |o, n| {
        let o = usize::try_from(o).unwrap_or(usize::MAX);
        d.get(o..o.saturating_add(n)).map(|b| b.to_vec()).ok_or_else(|| Error::Format("outside the disk".into()))
    })
}

#[test]
fn a_partition_with_wrapping_sector_numbers_is_refused() {
    let d = gpt_disk(64 * MIB, 512, &[(MIB, 40 * MIB, BASIC)], false);
    // Modulo 2^64 bytes this is a partition of 1 MiB, which would fit on 8 MiB.
    let far = with_entries(&d, &[(2048, (1 << 55) + 4095)]);
    assert!(parse(&far).and_then(|l| l.plan(8 * MIB)).is_err());
}

#[test]
fn a_partition_that_ends_after_the_disk_needs_a_target_of_the_same_size() {
    let d = with_entries(&gpt_disk(16 * MIB, 512, &[(MIB, 4 * MIB, BASIC)], false), &[(2048, 40 * 2048)]);
    let l = parse(&d).unwrap();
    assert!(l.plan(16 * MIB).is_ok(), "an exact copy needs no plan");
    assert!(l.plan(64 * MIB).is_err());
    assert!(l.shrink_room(12 * MIB, 1).is_err());
}

/// Whatever a table with right checksums says: no wrap (tests are built with overflow checks),
/// and a plan only for partitions that lie inside both disks.
#[test]
fn changed_tables_never_give_a_plan_outside_the_disk() {
    const ODD: [u64; 9] = [0, 1, 0xffff_ffff, 1 << 32, 1 << 54, 1 << 55, 1 << 63, u64::MAX - 1, u64::MAX];
    let size = 8 * MIB;
    let good = gpt_disk(size, 512, &[(MIB, MIB, BASIC), (2 * MIB, 2 * MIB, BASIC), (5 * MIB, MIB, BASIC)], false);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut num = |below: u64| u64::from_le_bytes(rng.bytes(8).try_into().unwrap()) % below;
    let mut planned = 0;
    for _ in 0..20_000 {
        let mut d = good[..34 * 512].to_vec();
        for _ in 0..1 + num(3) {
            // A field of an entry (first, last) or of the header (from MyLBA to the entry size).
            let at = if num(3) > 0 { 1024 + num(3) * 128 + 32 + num(2) * 8 } else { 512 + 24 + num(8) * 8 } as usize;
            let v = match num(3) {
                0 => num(16384),
                1 => ODD[num(9) as usize],
                _ => ODD[num(9) as usize].wrapping_add(num(16384)),
            };
            d[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        fix_crcs(&mut d);
        let read = &mut |o: u64, n: usize| {
            let o = usize::try_from(o).unwrap_or(usize::MAX);
            d.get(o..o.saturating_add(n)).map(|b| b.to_vec()).ok_or_else(|| Error::Format("outside".into()))
        };
        let Ok(l) = SourceLayout::parse(512, size, read) else { continue };
        for target in [0, 512, 4 * MIB, 16 * MIB] {
            let _ = l.shrink_room(target, 1);
            for grow in [None, Some(1), Some(2)] {
                let Ok(p) = l.plan_with(target, grow) else { continue };
                planned += 1;
                assert!(l.parts.iter().all(|p| p.offset + p.len <= size));
                assert!(p.target_parts.iter().all(|&(_, o, n)| o + n <= target), "{:?}", p.target_parts);
            }
        }
    }
    assert!(planned > 1000, "only {planned} plans: the test reaches too little");
}

/// Linux live sticks: the files lie in an area whose entry has no type, a small EFI partition inside.
#[test]
fn an_area_without_a_type_is_kept_on_another_size() {
    let d = mbr_disk(16 * MIB, &[(0, 12 * MIB, 0), (2 * MIB, MIB, 0xEF)]);
    let l = parse(&d).unwrap();
    let kept = |target| l.plan(target).map(|p| p.regions.iter().map(|r| r.len).sum::<u64>());
    assert_eq!(kept(32 * MIB).unwrap(), 12 * MIB);
    assert!(kept(8 * MIB).is_err());
    assert!(l.plan_with(32 * MIB, Some(2)).is_err() && l.shrink_room(14 * MIB, 2).is_err());
    // Left over inside a partition: it changes nothing.
    let d = mbr_disk(16 * MIB, &[(MIB, 8 * MIB, 7), (2 * MIB, MIB, 0)]);
    assert!(parse(&d).unwrap().plan_with(32 * MIB, Some(1)).is_ok());
}

/// A newer backup of the same disk under the same name is another image, a copy of a file is not.
#[test]
fn an_image_is_told_from_its_successor() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let d = gpt_disk(8 * MIB, 512, &[(MIB, 4 * MIB, BASIC)], false);
    let (one, two) = (image_of(&d, 512, a.path()), image_of(&d, 512, b.path()));
    assert_ne!(one.identity(), two.identity());
    std::fs::copy(a.path().join("src.cimg"), b.path().join("copy.cimg")).unwrap();
    assert_eq!(one.identity(), Image::open(&b.path().join("copy.cimg")).unwrap().identity());
}
