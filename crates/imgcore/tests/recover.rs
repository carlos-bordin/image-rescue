//! Damaged images, random access, bad sectors, partition table written last.
use imgcore::format::*;
use imgcore::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MIB: usize = 1 << 20;

fn noise(n: usize, mut s: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(n + 8);
    while v.len() < n {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v.extend_from_slice(&s.to_le_bytes());
    }
    v.truncate(n);
    v
}

fn opts() -> CreateOptions {
    CreateOptions {
        compression: Compression::fast(),
        pack_bytes: 256 * 1024,
        cdc_min: 2048,
        cdc_avg: 8192,
        cdc_max: 32768,
        threads: 2,
        meta_json: "{\"schema\":1,\"source_disk\":{\"sector_size\":4096}}".into(),
        ..Default::default()
    }
}

/// 8 MiB disk: data, a hole at 3..4 MiB, a zero run, a repeat of the start.
fn sample(dir: &Path) -> (Vec<u8>, PathBuf) {
    let mut d = noise(3 * MIB, 7);
    d.extend(vec![0u8; MIB]);
    d.extend(noise(2 * MIB, 9));
    d.extend(vec![0u8; MIB]);
    let head = d[..MIB].to_vec();
    d.extend(head);
    let e = |o: usize, l: usize, k| Extent::new((o * MIB) as u64, (l * MIB) as u64, k);
    let ext = vec![e(0, 3, ExtentKind::Data), e(3, 1, ExtentKind::Unallocated), e(4, 4, ExtentKind::Data)];
    let p = dir.join("a.cimg");
    create_image(Box::new(MemSource(d.clone())), ext, &p, &opts(), &mut |_, _| {}).unwrap();
    (d, p)
}

fn damaged(src: &Path, name: &str, at: &[u64]) -> PathBuf {
    let mut b = fs::read(src).unwrap();
    for &a in at {
        b[a as usize] ^= 0xFF;
    }
    let p = src.with_file_name(name);
    fs::write(&p, b).unwrap();
    p
}

fn restored(img: &Image, size: usize) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("t.bin");
    let mut sink = FileSink::create(&t, size as u64).unwrap();
    img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {})?;
    drop(sink);
    Ok(fs::read(&t).unwrap())
}

#[test]
fn salvage_goes_on_after_a_damaged_pack() {
    let dir = tempfile::tempdir().unwrap();
    let (_, p) = sample(dir.path());
    let img = Image::open(&p).unwrap();
    let packs = img.index().unwrap().packs;
    assert!(packs.len() > 5);
    let third = packs[2].file_offset;
    // Payload, sync word, and length field of the same pack.
    for (i, at) in [third + 5000, third, third + 12].into_iter().enumerate() {
        let r = salvage(&damaged(&p, &format!("s{i}.cimg"), &[at])).unwrap();
        assert_eq!(r.packs.len(), packs.len() - 1, "case {i}");
        assert_eq!(r.damage.len(), 1);
        assert_eq!((r.damage[0].0, r.damage[0].1), (third, packs[3].file_offset), "case {i}");
        assert!(r.footer_found && r.index_found && r.stream_found && r.diskmap_found);
    }
}

#[test]
fn damaged_index_footer_or_header_still_restores() {
    let dir = tempfile::tempdir().unwrap();
    let (disk, p) = sample(dir.path());
    let good = Image::open(&p).unwrap();
    let len = good.file_len;
    let cases: [(&str, Vec<u64>); 6] = [
        ("index", vec![good.footer.index_off + 30]),
        ("index-sync", vec![good.footer.index_off]),
        ("footer", vec![len - 60]),
        ("footer+index", vec![len - 60, good.footer.index_off + 30]),
        ("header", vec![20]),
        ("header+index", vec![20, good.footer.index_off + 30]),
    ];
    for (name, at) in cases {
        let q = damaged(&p, &format!("{name}.cimg"), &at);
        let (img, notes) = Image::open_or_recover(&q).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!notes.is_empty(), "{name}");
        assert_eq!(img.header.sector_size, if name.starts_with("header") { 4096 } else { 512 }, "{name}");
        assert!(restored(&img, disk.len()).unwrap() == disk, "{name}");
        assert!(img.read_disk_range(4 * MIB as u64 + 5, 9000).unwrap() == disk[4 * MIB + 5..4 * MIB + 9005], "{name}");
        // The strict paths still report the damage.
        assert!(Image::open(&q).and_then(|i| i.verify(VerifyLevel::Structural, false, &mut |_, _| {})).is_err(), "{name}");
    }
    let (_, notes) = Image::open_or_recover(&p).unwrap();
    assert!(notes.is_empty());
    // STREAM and DISKMAP cannot be derived from anything else.
    for off in [good.footer.stream_off + 20, good.footer.diskmap_off + 20] {
        let q = damaged(&p, "lost.cimg", &[off]);
        assert!(Image::open_or_recover(&q).and_then(|(i, _)| restored(&i, disk.len())).is_err());
    }
}

#[test]
fn unfinished_file_is_not_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let (_, p) = sample(dir.path());
    let b = fs::read(&p).unwrap();
    let q = p.with_file_name("cut.cimg");
    fs::write(&q, &b[..b.len() / 2]).unwrap();
    assert!(Image::open_or_recover(&q).is_err());
}

#[test]
fn verify_names_the_first_damaged_pack_and_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (_, p) = sample(dir.path());
    let img = Image::open(&p).unwrap();
    let e = img.verify_until(VerifyLevel::Full, false, &|| true, &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    // A wrong chunk hash with a right CRC: only the full level can see it.
    let packs = img.index().unwrap().packs;
    let mut b = fs::read(&p).unwrap();
    for k in [3usize, 5] {
        let a = packs[k].file_offset as usize;
        let l = u64_at(&b, a + 8) as usize;
        b[a + REC_HDR_LEN + PACK_HEAD_LEN] ^= 1;
        let crc = crc32fast::hash(&b[a..a + REC_HDR_LEN + l]);
        b[a + REC_HDR_LEN + l..a + REC_HDR_LEN + l + 4].copy_from_slice(&crc.to_le_bytes());
    }
    let q = p.with_file_name("h.cimg");
    fs::write(&q, b).unwrap();
    let e = Image::open(&q).unwrap().verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("pack 3"), "{e}");
}

#[test]
fn image_reader_matches_the_disk_and_caches_packs() {
    let dir = tempfile::tempdir().unwrap();
    let (disk, p) = sample(dir.path());
    let img = Image::open(&p).unwrap();
    let packs = img.index().unwrap().packs.len() as u64;
    let mut r = ImageReader::new(&img, 64 * MIB).unwrap();
    let mut s = 12345u64;
    for _ in 0..400 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let off = (s >> 20) as usize % disk.len();
        let len = ((s >> 7) as usize % 300_000).min(disk.len() - off);
        let mut b = vec![1u8; len];
        r.read(off as u64, &mut b).unwrap();
        assert!(b == disk[off..off + len], "{off}+{len}");
    }
    assert!(r.decoded <= packs, "{} decodes of {packs} packs", r.decoded);
    let mut small = ImageReader::new(&img, 0).unwrap();
    let mut b = vec![0u8; disk.len()];
    small.read(0, &mut b).unwrap();
    assert!(b == disk);
    assert!(small.read(disk.len() as u64 - 1, &mut [0; 2]).is_err());
}

struct Flaky {
    data: Vec<u8>,
    bad: Vec<u64>,
    code: i32,
}

impl BlockSource for Flaky {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
        if self.bad.iter().any(|&s| s < o + b.len() as u64 && s + 512 > o) {
            return Err(io::Error::from_raw_os_error(self.code));
        }
        b.copy_from_slice(&self.data[o as usize..o as usize + b.len()]);
        Ok(())
    }
}

#[test]
fn only_the_bad_sectors_are_lost() {
    let data = noise(4 * MIB, 3);
    let bad = vec![512 * 10, 512 * 11, 3 * MIB as u64];
    let src = || Flaky { data: data.clone(), bad: bad.clone(), code: 23 };
    let (mut s, log) = BadSectorSource::new(src(), 512, 1 << 20);
    let mut got = vec![0u8; data.len()];
    s.read_at(0, &mut got).unwrap();
    let mut want = data.clone();
    for &b in &bad {
        want[b as usize..b as usize + 512].fill(0);
    }
    assert!(got == want);
    assert_eq!(*log.lock().unwrap(), vec![(5120, 1024), (3 * MIB as u64, 512)]);
    // Too many, or an error that is not a bad sector (device gone): still a failure.
    assert!(BadSectorSource::new(src(), 512, 1000).0.read_at(0, &mut got).is_err());
    let gone = Flaky { data: data.clone(), bad: bad.clone(), code: 55 };
    assert!(BadSectorSource::new(gone, 512, 1 << 20).0.read_at(0, &mut got).is_err());

    // Through the writer, with the list in the metadata.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("b.cimg");
    let (s, log) = BadSectorSource::new(src(), 512, 1 << 20);
    let o = CreateOptions { meta_at_end: Some(std::sync::Arc::new(move || format!("{{\"bad\":{}}}", log.lock().unwrap().len()))), ..opts() };
    create_image(Box::new(s), vec![Extent::new(0, data.len() as u64, ExtentKind::Data)], &p, &o, &mut |_, _| {}).unwrap();
    let img = Image::open(&p).unwrap();
    img.verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap();
    assert_eq!(img.meta_json().unwrap(), "{\"bad\":2}");
    assert!(restored(&img, data.len()).unwrap() == want);
}

/// Records writes and stops working after `left` of them (power loss).
struct Dying {
    disk: Vec<u8>,
    left: usize,
}

impl BlockSink for Dying {
    fn write_at(&mut self, o: u64, d: &[u8]) -> io::Result<()> {
        if self.left == 0 {
            return Err(io::Error::other("power loss"));
        }
        self.left -= 1;
        self.disk[o as usize..o as usize + d.len()].copy_from_slice(d);
        Ok(())
    }
}

#[test]
fn partition_table_is_written_last() {
    let new = noise(3 * MIB, 5);
    let old = vec![0xAAu8; 3 * MIB];
    let run = |left: usize| {
        let mut d = Dying { disk: old.clone(), left };
        let mut t = TableLast::new(&mut d, 512, new.len() as u64);
        let r = (|| {
            for (i, c) in new.chunks(700_001).enumerate() {
                t.write_at((i * 700_001) as u64, c)?;
            }
            t.finish()
        })();
        (r.is_ok(), d.disk)
    };
    let mut n = 1;
    loop {
        let (ok, disk) = run(n);
        if ok {
            assert!(disk == new);
            break;
        }
        assert!(disk[..1024].iter().all(|&b| b == 0), "after {n} writes the disk must show no partitions");
        n += 1;
    }
    assert!(n > 4);
}
