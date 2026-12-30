//! Rescue USB writer (replaces Rufus): erases a USB stick, writes a new MBR with a FAT32 boot
//! partition (plus, optionally, an NTFS "Images" partition for backups on the rest), and copies
//! the rescue media files onto it (from a rescue ISO, or built right before from the Windows ADK
//! with no ISO in between), then reads every file back uncached and compares.
//!
//! UEFI firmware boots a removable FAT32 volume through `\EFI\Boot\bootx64.efi`, which is all
//! a WinPE ISO needs (same result as Rufus "ISO image mode" with MBR + FAT32).
//!
//! Safety (DESIGN section 5, rescue-USB exception added 2026-12-13): only USB / SD / MMC disks
//! (and VHD/VHDX for tests); never a disk holding Windows, the ISO, the running program, the
//! system partition or (in WinPE) the stick it booted from. Physical disks need the typed disk
//! number in the GUI, `--allow-physical` in the CLI. An older Image Rescue stick may be
//! rewritten from a running Windows. Fresh re-check + `DiskTarget::open` identity check before
//! the first write, as for restores.

use crate::disk::{query_disk, DiskInfo};
use crate::handle::{ioctl, open, wide, Handle};
use crate::jobs::{fmt_bytes, fmt_dur, JobUi, Stage};
use crate::rescue::{build_media, find_adk, BuiltMedia, RescueOptions};
use crate::target::{disks_of_path, protected_disks, volume_at, volumes_on_disk, volumes_or_refusal, DiskTarget, TargetCheck, BUS_FILE_BACKED_VIRTUAL};
use crate::wim::{existing_letter, run, TempLetter};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Storage::Vhd::*;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// format.com refuses FAT32 above 32 GB.
const FAT32_MAX: u64 = 32 * GIB;
const MBR_MAX: u64 = 2 * 1024 * GIB;
const BUS_USB: u32 = 7;
const BUS_SD: u32 = 12;
const BUS_MMC: u32 = 13;
const BOOT_LABEL: &str = "IMGRESCUE";
const DATA_LABEL: &str = "Images";
const CANCELLED: &str = "cancelled by the user; the stick is incomplete and will not boot (write it again)";

/// What the ISO holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsoInfo {
    pub files: u64,
    pub bytes: u64,
    pub largest: u64,
    pub efi_boot: bool,
    /// Image Rescue rescue media (has the marker file).
    pub ours: bool,
    /// Has `bootmgr` and `boot\\bootsect.exe`: the stick can also boot legacy BIOS PCs.
    pub bios: bool,
}

/// Where the stick's files come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbSource {
    /// A rescue ISO file (mounted read-only and copied).
    Iso(PathBuf),
    /// Built right before writing from the Windows ADK, like "Create rescue ISO..." but
    /// copied straight to the stick (`out` is not used).
    Build(RescueOptions),
}

pub struct UsbPrep {
    pub source: UsbSource,
    /// For `Build`: an estimate (the media is built only when writing).
    pub info: IsoInfo,
    pub check: TargetCheck,
    pub data_partition: bool,
    pub allow_physical: bool,
    /// (offset, length, MBR type, active)
    pub layout: Vec<(u64, u64, u8, bool)>,
    current: Vec<String>,
    /// Some = update mode: the existing stick's rescue files are replaced, nothing else.
    pub update: Option<Stick>,
}

impl UsbPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let i = &self.info;
        let mut v = vec![match &self.source {
            UsbSource::Iso(iso) => format!(
                "Rescue ISO: {} ({} files, {}{})",
                iso.display(),
                i.files,
                fmt_bytes(i.bytes),
                if i.ours { ", Image Rescue rescue media" } else { "" }
            ),
            UsbSource::Build(o) => format!(
                "Rescue media: built now from {} + Image Rescue{}{}), about {}. \
                 The build takes a few minutes; the stick is only touched after it succeeded.",
                build_base(o),
                if o.bootex { ", boot files signed with the 2023 certificate" } else { "" },
                o.drivers.as_ref().map(|d| format!(", drivers from {}", d.display())).unwrap_or_default(),
                fmt_bytes(i.bytes)
            ),
        }];
        v.push(format!(
            "Target: disk {} - {} {} [{}], serial '{}', {}, currently {}",
            d.number,
            d.vendor,
            d.model,
            d.bus_name(),
            d.serial,
            fmt_bytes(d.size),
            d.contents()
        ));
        v.extend(self.current.iter().cloned());
        if !self.layout.is_empty() {
            v.push("Afterwards (MBR, everything else erased):".into());
            for (k, (off, len, ty, _)) in self.layout.iter().enumerate() {
                v.push(if *ty == 0x0C {
                    format!("  partition {}: {} FAT32 \"{BOOT_LABEL}\" at {off}: rescue media files (active)", k + 1, fmt_bytes(*len))
                } else {
                    format!("  partition {}: {} NTFS \"{DATA_LABEL}\" at {off}: free space for backups", k + 1, fmt_bytes(*len))
                });
            }
            let used: u64 = self.layout.iter().map(|p| p.1).sum::<u64>() + MIB;
            if d.size > used + 2 * MIB {
                v.push(format!("  {} left unallocated at the end", fmt_bytes(d.size - used)));
            }
            v.push(if self.info.bios {
                "Boots on UEFI PCs (Secure Boot works with Microsoft-signed boot files) and legacy BIOS PCs, like Rufus with MBR + FAT32.".into()
            } else {
                "Boots on UEFI PCs (Secure Boot works with a signed ISO). Legacy BIOS: no (this ISO has no boot\\bootsect.exe; ISOs made by this version have it).".into()
            });
        }
        for w in &self.check.warnings {
            v.push(format!("note: {w}"));
        }
        for r in &self.check.refusals {
            v.push(format!("REFUSED: {r}"));
        }
        v
    }
}

// ---------------------------------------------------------------- ISO access

/// A rescue ISO attached read-only without a drive letter; detached on drop.
struct MountedIso {
    _h: Handle,
    root: PathBuf,
}

fn iso_storage() -> VIRTUAL_STORAGE_TYPE {
    VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_ISO,
        VendorId: windows_sys::core::GUID::from_u128(0xEC984AEC_A0F9_47E9_901F_71415A66345B),
    }
}

fn mount_iso(path: &Path) -> Result<MountedIso, String> {
    let mut sig = [0u8; 5];
    let ok = std::fs::File::open(path)
        .and_then(|mut f| {
            use std::io::Seek;
            f.seek(std::io::SeekFrom::Start(0x8001))?;
            f.read_exact(&mut sig)
        })
        .is_ok();
    if !ok || &sig != b"CD001" {
        return Err(format!("{} is not an ISO image", path.display()));
    }
    let w = wide(&path.to_string_lossy());
    let st = iso_storage();
    let mut h = null_mut();
    let rc = unsafe { OpenVirtualDisk(&st, w.as_ptr(), VIRTUAL_DISK_ACCESS_READ, OPEN_VIRTUAL_DISK_FLAG_NONE, null(), &mut h) };
    if rc != 0 {
        return Err(format!("cannot open the ISO: {}", std::io::Error::from_raw_os_error(rc as i32)));
    }
    let h = Handle(h);
    let mut ap: ATTACH_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
    ap.Version = ATTACH_VIRTUAL_DISK_VERSION_1;
    let flags = ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER;
    let rc = unsafe { AttachVirtualDisk(h.0, null_mut(), flags, 0, &ap, null()) };
    if rc != 0 {
        return Err(format!("cannot mount the ISO: {}", std::io::Error::from_raw_os_error(rc as i32)));
    }
    let mut buf = [0u16; 260];
    let mut bytes = (buf.len() * 2) as u32;
    let rc = unsafe { GetVirtualDiskPhysicalPath(h.0, &mut bytes, buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(format!("cannot locate the mounted ISO: {}", std::io::Error::from_raw_os_error(rc as i32)));
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    let dev = String::from_utf16_lossy(&buf[..n]); // \\.\CDROMn
    let num: u32 = dev
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .map_err(|_| format!("unexpected device path of the mounted ISO: '{dev}'"))?;
    for _ in 0..40 {
        if let Some(root) = cdrom_volume(num) {
            return Ok(MountedIso { _h: h, root: PathBuf::from(root) });
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("the mounted ISO did not show up as a volume".into())
}

/// `\\?\Volume{..}\` of CD-ROM device number `num`.
fn cdrom_volume(num: u32) -> Option<String> {
    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    const FILE_DEVICE_CD_ROM: u32 = 2;
    for (guid, _) in crate::volume::all_volumes() {
        let Ok(h) = open(guid.trim_end_matches('\\'), 0, 0) else { continue };
        let mut out = [0u8; 12];
        if ioctl(&h, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut out).is_ok() {
            let ty = u32::from_le_bytes(out[0..4].try_into().unwrap());
            let n = u32::from_le_bytes(out[4..8].try_into().unwrap());
            if ty == FILE_DEVICE_CD_ROM && n == num && Path::new(&guid).join(".").exists() {
                return Some(guid);
            }
        }
    }
    None
}

/// Every file under `root`, relative path + size (directories first so they can be created).
fn walk(root: &Path, rel: &Path, out: &mut Vec<(PathBuf, Option<u64>)>) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(root.join(rel))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let r = rel.join(e.file_name());
        let md = e.metadata()?;
        if md.is_dir() {
            out.push((r.clone(), None));
            walk(root, &r, out)?;
        } else {
            out.push((r, Some(md.len())));
        }
    }
    Ok(())
}

fn inspect(root: &Path) -> Result<(IsoInfo, Vec<(PathBuf, Option<u64>)>), String> {
    let mut list = Vec::new();
    walk(root, Path::new(""), &mut list).map_err(|e| format!("cannot read the rescue media files: {e}"))?;
    let sizes = list.iter().filter_map(|e| e.1);
    let info = IsoInfo {
        files: sizes.clone().count() as u64,
        bytes: sizes.clone().sum(),
        largest: sizes.max().unwrap_or(0),
        efi_boot: root.join("EFI\\Boot\\bootx64.efi").is_file(),
        ours: root.join(crate::pe::MEDIA_MARKER).is_file(),
        bios: root.join("bootmgr").is_file() && root.join("boot\\bootsect.exe").is_file(),
    };
    Ok((info, list))
}

/// What `build_media` will start from, for messages ("the Windows ADK (WinPE x64").
fn build_base(o: &RescueOptions) -> &'static str {
    if o.winre || find_adk().is_err() {
        "this PC's Windows Recovery Environment (x64"
    } else {
        "the Windows ADK (WinPE x64"
    }
}

/// Size of everything under `p` (files, count).
fn tree_size(p: &Path) -> (u64, u64) {
    let mut list = Vec::new();
    let _ = walk(p, Path::new(""), &mut list);
    let sizes = list.iter().filter_map(|e| e.1);
    (sizes.clone().sum(), sizes.count() as u64)
}

/// Cheap estimate of the media `build_media` would make (nothing is built): ADK Media folder
/// + winpe.wim + our programs + drivers, with some headroom for what DISM adds.
fn estimate_build(o: &RescueOptions) -> Result<IsoInfo, String> {
    if crate::pe::is_winpe() {
        return Err("the rescue media cannot be built in the rescue environment (no Windows ADK); choose a rescue ISO instead".into());
    }
    let adk = if o.winre { None } else { find_adk().ok() };
    let gui = o.exe_dir.join("ImageRescue.exe");
    if !gui.is_file() {
        return Err(format!("{} not found: it must be next to this program", gui.display()));
    }
    if let Some(d) = &o.drivers {
        if !d.is_dir() {
            return Err(format!("driver folder not found: {}", d.display()));
        }
    }
    let size = |p: PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let (media, files, base) = match &adk {
        Some(a) => {
            let (m, f) = tree_size(&a.pe.join("Media"));
            (m, f, size(a.wim.clone()))
        }
        None => {
            // This PC's WinRE: boot files from %SystemRoot%\Boot (fonts, BCDs, boot managers).
            let base = crate::rescue::winre_size()?;
            let boot = PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())).join("Boot");
            let (fonts, nf) = tree_size(&boot.join("Fonts"));
            (2 * fonts + 24 * MIB, 2 * nf + 80, base)
        }
    };
    let exes = size(gui) + size(o.exe_dir.join("cimg.exe"));
    let mut drivers = o.drivers.as_ref().map(|d| tree_size(d).0).unwrap_or(0);
    if o.this_pc {
        // Upper bound: WinPE already has some of them.
        drivers += crate::harvest::this_pc_packages(&|_| false).0.iter().map(|p| p.bytes).sum::<u64>();
    }
    let wim = base + exes + drivers + 64 * MIB;
    Ok(IsoInfo {
        files: files + 6,
        bytes: media + wim + 16 * MIB,
        largest: wim,
        efi_boot: true,
        ours: true,
        // WinRE: bootsect.exe comes from the image if it has one (known only after building).
        bios: adk.as_ref().is_none_or(|a| a.oscdimg.parent().is_some_and(|d| d.join("BCDBoot\\bootsect.exe").is_file())),
    })
}

// ---------------------------------------------------------------- check

/// Boot partition size needed for `media_bytes` of rescue media (room for a drivers folder).
fn boot_need(media_bytes: u64) -> u64 {
    (media_bytes + media_bytes / 4 + 256 * MIB).div_ceil(MIB) * MIB
}

fn layout_for(size: u64, iso_bytes: u64, data: bool) -> Result<(Vec<(u64, u64, u8, bool)>, Vec<String>), String> {
    let mut notes = Vec::new();
    // The last MiB stays unused: room for USB bridges that report a few sectors too many.
    let end = (size.min(MBR_MAX) / MIB).saturating_sub(1) * MIB;
    let need = boot_need(iso_bytes);
    let boot = need.max(2 * GIB);
    if data && end >= MIB + boot + GIB {
        return Ok((vec![(MIB, boot, 0x0C, true), (MIB + boot, end - MIB - boot, 0x07, false)], notes));
    }
    if data {
        notes.push("the stick is too small for a separate Images partition; one FAT32 partition is used".into());
    }
    let len = (end - MIB.min(end)).min(FAT32_MAX);
    if len < need {
        return Err(format!("the disk is too small: the ISO needs at least {}", fmt_bytes(need + MIB)));
    }
    if end - MIB > FAT32_MAX {
        notes.push("FAT32 partitions are limited to 32 GiB; the rest stays unallocated (tick the Images partition to use it)".into());
    }
    Ok((vec![(MIB, len, 0x0C, true)], notes))
}

fn volume_label(guid: &str) -> (String, String) {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let root = wide(&format!("{}\\", guid.trim_end_matches('\\')));
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let ok = unsafe {
        GetVolumeInformationW(root.as_ptr(), label.as_mut_ptr(), 261, null_mut(), null_mut(), null_mut(), fs.as_mut_ptr(), 261)
    };
    if ok == 0 {
        return (String::new(), "unreadable".into());
    }
    let s = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(0)]);
    (s(&label), s(&fs))
}

fn source_info(source: &UsbSource) -> Result<IsoInfo, String> {
    match source {
        UsbSource::Iso(iso) => Ok(inspect(&mount_iso(iso)?.root)?.0),
        UsbSource::Build(o) => estimate_build(o),
    }
}

/// Why this media cannot be put on a FAT32 stick.
fn media_problems(info: &IsoInfo) -> Vec<String> {
    let mut refusals = Vec::new();
    if !info.efi_boot {
        refusals.push("the ISO has no EFI\\Boot\\bootx64.efi, so it cannot boot a UEFI PC from a stick".into());
    }
    if info.largest >= 4 * GIB {
        refusals.push("the ISO holds a file of 4 GiB or more, which FAT32 cannot store".into());
    }
    refusals
}

/// Why this disk is not written: only USB sticks, cards and virtual disks, and real ones only when
/// asked for.
fn bus_problem(disk: &DiskInfo, allow_physical: bool) -> Option<String> {
    let n = disk.number;
    if disk.bus_type == BUS_FILE_BACKED_VIRTUAL {
        None
    } else if ![BUS_USB, BUS_SD, BUS_MMC].contains(&disk.bus_type) {
        Some(format!("disk {n} is a {} disk; only USB sticks/drives and memory cards are written", disk.bus_name()))
    } else if !allow_physical {
        Some(format!("disk {n} is a physical disk; confirm with --allow-physical"))
    } else {
        None
    }
}

/// Reasons that forbid rewriting: an older rescue stick may be rewritten, but only outside WinPE.
fn hard_reasons(why: &[String], winpe: bool) -> Vec<&String> {
    why.iter().filter(|w| winpe || w.as_str() != "rescue media").collect()
}

/// Why the `what` at `p`, which lies on `disks`, cannot be read while disk `n` is rewritten.
fn source_problem(what: &str, p: &Path, n: u32, disks: std::io::Result<Vec<u32>>) -> Option<String> {
    match disks {
        Ok(ds) if ds.contains(&n) => Some(format!("the {what} {} is on disk {n} itself", p.display())),
        Ok(_) => None,
        Err(e) => Some(format!("cannot find out on which disk the {what} {} is: {e}", p.display())),
    }
}

/// Read-only: inspects the ISO (mounted read-only for a moment) or estimates the media to
/// build, and checks disk `n`.
pub fn prepare_usb(source: &UsbSource, n: u32, data_partition: bool, allow_physical: bool) -> Result<UsbPrep, String> {
    let info = source_info(source)?;
    let disk = query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
    let mut refusals = Vec::new();
    let mut warnings = Vec::new();
    let mut read_from = |what: &str, p: &Path| refusals.extend(source_problem(what, p, n, disks_of_path(p)));
    let iso_or_build = match source {
        UsbSource::Iso(iso) => {
            read_from("ISO", iso);
            iso.clone()
        }
        UsbSource::Build(o) => {
            if let Some(d) = &o.drivers {
                read_from("drivers folder", d);
            }
            crate::rescue::build_root()
        }
    };
    refusals.extend(media_problems(&info));
    if !info.ours {
        warnings.push("this is not an Image Rescue rescue ISO (no marker file); the stick will not be protected from restores".into());
    }
    let (prot, problems) = protected_disks(&iso_or_build);
    if let Some(why) = prot.get(&n) {
        // An older Image Rescue stick may be rewritten; the stick WinPE booted from may not.
        let hard = hard_reasons(why, crate::pe::is_winpe());
        if hard.is_empty() {
            warnings.push(format!("disk {n} is an Image Rescue stick; it will be rewritten"));
        } else {
            refusals.push(format!("disk {n} holds the {}", hard.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
    }
    refusals.extend(problems);
    refusals.extend(bus_problem(&disk, allow_physical));
    if disk.size > MBR_MAX {
        refusals.push("disks over 2 TiB are not supported (MBR)".into());
    } else if disk.size > 256 * GIB {
        warnings.push(format!("disk {n} is large ({}): probably an external drive, not a stick. Everything on it is erased", fmt_bytes(disk.size)));
    }
    let layout = match layout_for(disk.size, info.bytes, data_partition) {
        Ok((l, notes)) => {
            warnings.extend(notes);
            l
        }
        Err(e) => {
            refusals.push(e);
            Vec::new()
        }
    };
    let volumes = volumes_or_refusal(n, &mut refusals);
    let mut current: Vec<String> = disk
        .partitions
        .iter()
        .map(|p| format!("  now: partition {} at {} size {}", p.number, p.offset, fmt_bytes(p.len)))
        .collect();
    for v in &volumes {
        let (label, fs) = volume_label(v);
        let letter = existing_letter(v).map(|l| format!("{l}: ")).unwrap_or_default();
        current.push(format!("  now: volume {letter}\"{label}\" ({fs}) will be erased"));
    }
    let check = TargetCheck { disk, volumes, refusals, warnings };
    Ok(UsbPrep { source: source.clone(), info, check, data_partition, allow_physical, layout, current, update: None })
}

// ---------------------------------------------------------------- write

/// Copies `src` to `dst` in 4 MiB pieces, then flushes it to the device.
fn copy_file(src: &Path, dst: &Path, done: &mut u64, total: u64, ui: &dyn JobUi) -> Result<(), String> {
    let mut i = std::fs::File::open(src).map_err(|e| format!("reading {}: {e}", src.display()))?;
    let mut o = std::fs::File::create(dst).map_err(|e| format!("creating {}: {e}", dst.display()))?;
    let mut buf = vec![0u8; 4 << 20];
    loop {
        if ui.cancelled() {
            return Err(CANCELLED.into());
        }
        let k = i.read(&mut buf).map_err(|e| format!("reading {}: {e}", src.display()))?;
        if k == 0 {
            break;
        }
        o.write_all(&buf[..k]).map_err(|e| format!("writing {}: {e}", dst.display()))?;
        *done += k as u64;
        ui.progress(Stage::Usb, *done, total);
    }
    o.sync_all().map_err(|e| format!("flushing {}: {e}", dst.display()))
}

fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = r.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// Reads `copy` back from the stick bypassing the cache and compares it with `orig`.
fn verify_file(orig: &Path, copy: &Path, done: &mut u64, total: u64, ui: &dyn JobUi) -> Result<(), String> {
    let mut a = std::io::BufReader::with_capacity(4 << 20, std::fs::File::open(orig).map_err(|e| format!("reading {}: {e}", orig.display()))?);
    let mut b = imgcore::uncached::open_reader(copy, true).map_err(|e| format!("reading back {}: {e}", copy.display()))?;
    let (mut x, mut y) = (vec![0u8; 4 << 20], vec![0u8; 4 << 20]);
    loop {
        if ui.cancelled() {
            return Err("verification cancelled; the stick was written but not verified".into());
        }
        let p = read_full(&mut a, &mut x).map_err(|e| format!("reading {}: {e}", orig.display()))?;
        let q = read_full(b.as_mut(), &mut y).map_err(|e| format!("reading back {}: {e}", copy.display()))?;
        if p != q || x[..p] != y[..q] {
            return Err(format!("VERIFY FAILED: {} differs from the rescue media (bad stick?)", copy.display()));
        }
        if p == 0 {
            return Ok(());
        }
        *done += p as u64;
        ui.progress(Stage::Verify, *done, total);
    }
}

/// The confirmed `prep` against a fresh check of the disk (and the ISO / estimate).
fn recheck(prep: &UsbPrep) -> Result<UsbPrep, String> {
    check_again(prep, false)
}

/// `recheck`; `new_volumes`: the disk was just brought online, so its volumes may be new. The disk
/// and its partitions must still be the confirmed ones.
fn check_again(prep: &UsbPrep, new_volumes: bool) -> Result<UsbPrep, String> {
    let n = prep.check.disk.number;
    let fresh = prepare_usb(&prep.source, n, prep.data_partition, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("disk {n} is now refused:\n{}\nNothing was written.", fresh.check.refusals.join("\n")));
    }
    if fresh.check.disk != prep.check.disk || (!new_volumes && fresh.check.volumes != prep.check.volumes) || fresh.layout != prep.layout || fresh.info != prep.info {
        return Err(format!("disk {n} or the rescue media changed since you confirmed; nothing was written"));
    }
    Ok(fresh)
}

/// Keeps the files being copied alive (ISO mounted / build folder) until the copy is verified.
enum Files {
    Iso(MountedIso),
    Built(BuiltMedia),
}

impl Files {
    fn root(&self) -> &Path {
        match self {
            Files::Iso(i) => &i.root,
            Files::Built(m) => &m.root,
        }
    }

    /// What is missing on media built now, for the result.
    fn warnings(&self) -> String {
        match self {
            Files::Iso(_) => String::new(),
            Files::Built(m) => crate::rescue::warnings(&m.summary).map(|w| format!("\n\n{w}")).collect(),
        }
    }
}

/// The files to write: the ISO mounted, or the media built now. The stick is not touched.
fn media_files(prep: &UsbPrep, ui: &dyn JobUi) -> Result<Files, String> {
    let n = prep.check.disk.number;
    match &prep.source {
        UsbSource::Iso(p) => Ok(Files::Iso(mount_iso(p)?)),
        UsbSource::Build(o) => {
            ui.message(&format!("building the rescue media from {}) (a few minutes; the stick is not touched yet)...", build_base(o)));
            let m = build_media(o, 7, ui).map_err(|e| {
                if ui.cancelled() {
                    format!("cancelled while building the rescue media; nothing was written to disk {n}")
                } else {
                    format!("building the rescue media failed; nothing was written to disk {n}:\n{e}")
                }
            })?;
            for l in &m.summary {
                ui.message(l);
            }
            Ok(Files::Built(m))
        }
    }
}

type FileList = Vec<(PathBuf, Option<u64>)>;

/// What is in the media folder; an ISO must still be the one that was confirmed.
fn files_of(prep: &UsbPrep, root: &Path) -> Result<(IsoInfo, FileList), String> {
    let (info, list) = inspect(root)?;
    if matches!(prep.source, UsbSource::Iso(_)) && info != prep.info {
        return Err("the ISO changed since you confirmed; nothing was written".into());
    }
    Ok((info, list))
}

/// Copies the media onto the boot partition `dst`, then reads every file back and compares it.
fn copy_all(root: &Path, dst: &Path, info: &IsoInfo, list: &FileList, ui: &dyn JobUi) -> Result<(), String> {
    ui.progress(Stage::Usb, 0, info.bytes);
    ui.message(&format!("copying {} files ({})...", info.files, fmt_bytes(info.bytes)));
    let mut done = 0;
    for (rel, size) in list {
        let to = dst.join(rel);
        if size.is_none() {
            std::fs::create_dir_all(&to).map_err(|e| format!("creating {}: {e}", to.display()))?;
            continue;
        }
        if to.exists() {
            remove_entry(&to).map_err(|e| format!("replacing {}: {e}", to.display()))?;
        }
        copy_file(&root.join(rel), &to, &mut done, info.bytes, ui)?;
    }
    ui.message("reading every file back from the stick (uncached) and comparing...");
    let mut done = 0;
    for (rel, _) in list.iter().filter(|f| f.1.is_some()) {
        verify_file(&root.join(rel), &dst.join(rel), &mut done, info.bytes, ui)?;
    }
    Ok(())
}

/// Why the new partition at `off` on disk `n` has no volume.
fn no_volume_reason(n: u32, off: u64) -> String {
    let whole = crate::volume::all_volumes()
        .into_iter()
        .any(|(_, ext)| ext.is_ok_and(|v| v.iter().any(|e| e.disk == n && e.offset == 0)));
    if whole {
        format!(
            "the new partition at {off} did not appear: Windows still treats disk {n} as one whole-disk volume (removable media). \
             Unplug the stick, plug it in again and write it again"
        )
    } else {
        format!("the new partition at {off} did not appear (unplug the stick, plug it in again and write it again)")
    }
}

pub fn write_usb(prep: &UsbPrep, ui: &dyn JobUi) -> Result<String, String> {
    if prep.update.is_some() {
        return update_usb(prep, ui);
    }
    let t0 = Instant::now();
    let n = prep.check.disk.number;
    recheck(prep)?;
    let files = media_files(prep, ui)?;
    let (info, list) = files_of(prep, files.root())?;
    if matches!(prep.source, UsbSource::Build(_)) {
        let room = prep.layout.first().map(|p| p.1).unwrap_or(0);
        if !info.efi_boot || info.largest >= 4 * GIB || boot_need(info.bytes) > room {
            return Err(format!(
                "the built media does not fit the confirmed layout ({} files, {}, largest {}); nothing was written to disk {n}",
                info.files,
                fmt_bytes(info.bytes),
                fmt_bytes(info.largest)
            ));
        }
    }
    // Again right before writing: the build took minutes and sticks get swapped.
    recheck(prep)?;
    if ui.cancelled() {
        return Err(format!("cancelled; nothing was written to disk {n}"));
    }
    // An offline stick shows its volumes only now: they are no change of the stick, but the last
    // check must see them.
    let notes = crate::target::bring_online(&prep.check.disk).map_err(|e| format!("{e}; nothing was written"))?;
    for note in &notes {
        ui.message(note);
    }
    let fresh = check_again(prep, !notes.is_empty())?;

    ui.progress(Stage::Usb, 0, info.bytes);
    ui.message(&format!("writing a new partition table to disk {n}..."));
    for note in fresh.check.volumes.iter().filter_map(|v| crate::trace::keep_logs_of(v)) {
        ui.message(&note);
    }
    let mut t = DiskTarget::open(&fresh.check).map_err(|e| format!("{e}; nothing was written"))?;
    for note in t.write_new_mbr(&fresh.layout).map_err(|e| format!("disk {n}: {e}"))? {
        ui.message(&note);
    }
    t.close();
    // Old GPT data behind an MBR leaves Windows-side "hidden/offline" marks on the new
    // partitions; reset them so the volumes come up.
    for e in crate::target::reset_partition_attributes(n, fresh.layout.len()) {
        ui.message(&format!("note: {e}"));
    }

    let offs: Vec<u64> = fresh.layout.iter().map(|p| p.0).collect();
    let vols: Vec<String> = offs
        .iter()
        .map(|o| volume_at(n, *o).ok_or_else(|| no_volume_reason(n, *o)))
        .collect::<Result<_, _>>()?;
    let now = query_disk(n).map_err(|e| format!("cannot re-check disk {n}: {e}"))?;
    if !now.same_device(&fresh.check.disk) || now.partitions.iter().map(|p| p.offset).collect::<Vec<_>>() != offs {
        return Err(format!("disk {n} does not look like the disk just partitioned; stopping before formatting"));
    }
    let boot = TempLetter::mount(&vols[0])?;
    ui.message(&format!("formatting the boot partition (FAT32) as {}...", boot.drive()));
    run("format.com", &[&boot.drive(), "/FS:FAT32", "/Q", "/Y", &format!("/V:{BOOT_LABEL}")]).map_err(|e| format!("formatting the boot partition: {e}"))?;
    let data = match vols.get(1) {
        Some(v) => {
            let d = TempLetter::mount(v)?;
            ui.message(&format!("formatting the Images partition (NTFS) as {}...", d.drive()));
            run("format.com", &[&d.drive(), "/FS:NTFS", "/Q", "/Y", &format!("/V:{DATA_LABEL}")]).map_err(|e| format!("formatting the Images partition: {e}"))?;
            Some(d)
        }
        None => None,
    };
    if ui.cancelled() {
        return Err(CANCELLED.into());
    }

    let dst = PathBuf::from(boot.root());
    copy_all(files.root(), &dst, &info, &list, ui)?;
    let missing = files.warnings();
    drop(files);
    // Legacy BIOS: MBR boot code (CREATE_DISK writes none) + a BOOTMGR boot sector, as
    // MakeWinPEMedia /UFD does.
    let bios = if info.bios { bootsect(&dst, &boot.drive(), ui) } else { "UEFI only" };
    let mut msg = format!(
        "Rescue USB ready on disk {n} ({}): {} files, {} copied and verified in {}.",
        boot.drive(),
        info.files,
        fmt_bytes(info.bytes),
        fmt_dur(t0.elapsed().as_secs_f64())
    );
    if let (Some(d), Some(p)) = (&data, fresh.layout.get(1)) {
        msg.push_str(&format!("\nImages partition for backups: {} ({}).", d.drive(), fmt_bytes(p.1)));
    }
    msg.push_str(&format!("\nBoots: {bios}. Start the PC from it with the firmware boot menu."));
    msg.push_str(&missing);
    // The stick keeps its drive letters.
    std::mem::forget(boot);
    if let Some(d) = data {
        std::mem::forget(d);
    }
    Ok(msg)
}

// ---------------------------------------------------------------- update an existing stick

/// An Image Rescue stick as `write_usb` makes it: MBR, the first partition FAT32
/// "IMGRESCUE" with the marker file in its root, optionally an NTFS "Images" partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stick {
    /// Boot volume (GUID path with trailing backslash).
    pub boot_vol: String,
    /// Capacity of the boot volume's file system.
    pub boot_capacity: u64,
    /// What stays on the boot volume: `drivers\` (incl. saved drivers) and the marker.
    pub kept_bytes: u64,
    /// The other volumes on the stick (Images), never touched by an update: (letter, label, used).
    pub others: Vec<String>,
}

/// Disk `n` as an Image Rescue stick, or why it is not one. Read-only.
pub fn existing_stick(n: u32) -> Result<Stick, String> {
    let disk = query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
    if disk.style != crate::disk::Style::Mbr {
        return Err(format!("disk {n} is not an Image Rescue stick (not MBR)"));
    }
    let mut parts = disk.partitions.clone();
    parts.sort_by_key(|p| p.offset);
    let first = parts.first().ok_or_else(|| format!("disk {n} has no partitions"))?;
    let vol = crate::target::volume_now(n, first.offset).ok_or_else(|| format!("the first partition of disk {n} has no volume"))?;
    let vol = format!("{}\\", vol.trim_end_matches('\\'));
    let (label, fs) = volume_label(&vol);
    if !label.eq_ignore_ascii_case(BOOT_LABEL) || !fs.eq_ignore_ascii_case("FAT32") || !Path::new(&format!("{vol}{}", crate::pe::MEDIA_MARKER)).is_file() {
        return Err(format!("disk {n} is not an Image Rescue stick (its first partition is not the FAT32 \"{BOOT_LABEL}\" rescue partition)"));
    }
    let boot_capacity = crate::volume::sizes(&vol).map(|s| s.0).unwrap_or(first.len);
    let kept_bytes = tree_size(&PathBuf::from(format!("{vol}drivers"))).0
        + std::fs::metadata(format!("{vol}{}", crate::pe::MEDIA_MARKER)).map(|m| m.len()).unwrap_or(0);
    let others = volumes_on_disk(n)
        .map_err(|e| format!("the volumes on disk {n} cannot be determined: {e}"))?
        .into_iter()
        .filter(|v| v.trim_end_matches('\\') != vol.trim_end_matches('\\'))
        .map(|v| {
            let (label, fs) = volume_label(&v);
            let letter = existing_letter(&v).map(|l| format!("{l}: ")).unwrap_or_default();
            let used = crate::volume::used(&v).map(|n| format!(", {} used", fmt_bytes(n))).unwrap_or_default();
            format!("{letter}\"{label}\" ({fs}{used})")
        })
        .collect();
    Ok(Stick { boot_vol: vol, boot_capacity, kept_bytes, others })
}

/// The volume (GUID path, trailing backslash) holding `p`, if local.
fn volume_of(p: &Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeNameForVolumeMountPointW, GetVolumePathNameW};
    let mut root = [0u16; 512];
    if unsafe { GetVolumePathNameW(wide(&p.to_string_lossy()).as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let mut name = [0u16; 128];
    if unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32) } == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(0)]))
}

/// Room the new media needs on the boot volume next to what is kept (FAT32 cluster slack).
fn update_need(media: u64, kept: u64) -> u64 {
    media + media / 20 + kept + 64 * MIB
}

/// Read-only: plans replacing the rescue files of the Image Rescue stick on disk `n` with the
/// new media, keeping its partitions, the Images partition and the boot partition's `drivers`
/// folder (drivers saved there) as they are. Nothing is repartitioned or formatted.
pub fn prepare_usb_update(source: &UsbSource, n: u32, allow_physical: bool) -> Result<UsbPrep, String> {
    let info = source_info(source)?;
    let disk = query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
    let mut refusals = Vec::new();
    let mut warnings = Vec::new();
    let stick = match existing_stick(n) {
        Ok(s) => Some(s),
        Err(e) => {
            refusals.push(format!("{e}; only an existing Image Rescue stick can be updated (write it fresh instead)"));
            None
        }
    };
    // Reading the ISO / drivers from the stick's Images partition is fine; from its boot
    // partition (which gets rewritten) it is not.
    let iso_or_build = match source {
        UsbSource::Iso(iso) => iso.clone(),
        UsbSource::Build(_) => crate::rescue::build_root(),
    };
    let mut from: Vec<(&str, PathBuf)> = Vec::new();
    match source {
        UsbSource::Iso(iso) => from.push(("ISO", iso.clone())),
        UsbSource::Build(o) => {
            if let Some(d) = &o.drivers {
                from.push(("drivers folder", d.clone()));
            }
        }
    }
    if let Some(s) = &stick {
        for (what, p) in &from {
            if volume_of(p).is_some_and(|v| v.trim_end_matches('\\').eq_ignore_ascii_case(s.boot_vol.trim_end_matches('\\'))) {
                refusals.push(format!("the {what} {} is on the stick's boot partition, which is rewritten", p.display()));
            } else if let Err(e) = disks_of_path(p) {
                refusals.push(format!("cannot find out on which disk the {what} {} is: {e}", p.display()));
            }
        }
    }
    refusals.extend(media_problems(&info));
    if !info.ours {
        refusals.push("this is not an Image Rescue rescue ISO (no marker file)".into());
    }
    let (prot, problems) = protected_disks(&iso_or_build);
    if let Some(why) = prot.get(&n) {
        let hard: Vec<&String> = why.iter().filter(|w| w.as_str() != "rescue media" && w.as_str() != "image file").collect();
        if !hard.is_empty() {
            refusals.push(format!("disk {n} holds the {}", hard.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
    }
    refusals.extend(problems);
    refusals.extend(bus_problem(&disk, allow_physical));
    let mut current = Vec::new();
    if let Some(s) = &stick {
        let need = update_need(info.bytes, s.kept_bytes);
        if need > s.boot_capacity {
            refusals.push(format!(
                "the rescue partition holds {} but the new media and the kept drivers need about {}: write the stick fresh instead (that erases the Images partition)",
                fmt_bytes(s.boot_capacity),
                fmt_bytes(need)
            ));
        }
        let letter = existing_letter(&s.boot_vol).map(|l| format!("{l}: ")).unwrap_or_default();
        current.push(format!(
            "Update: the rescue files on the boot partition {letter}\"{BOOT_LABEL}\" ({}) are replaced; its drivers folder ({}) is kept",
            fmt_bytes(s.boot_capacity),
            fmt_bytes(s.kept_bytes)
        ));
        for o in &s.others {
            current.push(format!("  kept as it is: {o}"));
        }
        current.push("Nothing is repartitioned or formatted.".into());
        if !info.bios {
            warnings.push("this media has no boot\\bootsect.exe: the stick keeps booting UEFI PCs only".into());
        }
    }
    let check = TargetCheck { disk, volumes: stick.iter().map(|s| s.boot_vol.clone()).collect(), refusals, warnings };
    Ok(UsbPrep { source: source.clone(), info, check, data_partition: false, allow_physical, layout: Vec::new(), current, update: stick })
}

/// Clears read-only / hidden / system so the entry can be deleted, then deletes it (a folder
/// with everything in it).
fn remove_entry(p: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_NORMAL};
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() {
        for e in std::fs::read_dir(p)? {
            remove_entry(&e?.path())?;
        }
        unsafe { SetFileAttributesW(wide(&p.to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
        std::fs::remove_dir(p)
    } else {
        unsafe { SetFileAttributesW(wide(&p.to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
        std::fs::remove_file(p)
    }
}

/// Runs `bootsect /nt60 <drive> /mbr` from a temp copy of the media's bootsect.exe (BIOS boot
/// code; touches only the MBR code area and the boot sector, never the partition table).
fn bootsect(media_root: &Path, drive: &str, ui: &dyn JobUi) -> &'static str {
    ui.message("writing the BIOS boot code (bootsect /nt60 /mbr)...");
    let tmp = std::env::temp_dir().join(format!("ImageRescue-bootsect-{}.exe", std::process::id()));
    if let Err(e) = std::fs::copy(media_root.join("boot\\bootsect.exe"), &tmp) {
        ui.message(&format!("cannot copy bootsect.exe ({e}); the stick boots on UEFI PCs only"));
        return "UEFI only (bootsect failed)";
    }
    let r = crate::trace::output(crate::quiet(&mut std::process::Command::new(&tmp)).args(["/nt60", drive, "/mbr", "/force"]));
    let _ = std::fs::remove_file(&tmp);
    match r {
        Ok(o) if o.status.success() => "UEFI and legacy BIOS",
        Ok(o) => {
            ui.message(&format!("bootsect failed (exit {}); the stick boots on UEFI PCs only", o.status.code().unwrap_or(-1)));
            "UEFI only (bootsect failed)"
        }
        Err(e) => {
            ui.message(&format!("cannot run bootsect ({e}); the stick boots on UEFI PCs only"));
            "UEFI only (bootsect failed)"
        }
    }
}

/// Update mode of `write_usb`: file-level work on the boot volume only (no disk lock, no
/// partition table, no format); the Images partition is never opened.
fn update_usb(prep: &UsbPrep, ui: &dyn JobUi) -> Result<String, String> {
    let t0 = Instant::now();
    let n = prep.check.disk.number;
    let recheck_update = || -> Result<UsbPrep, String> {
        let fresh = prepare_usb_update(&prep.source, n, prep.allow_physical)?;
        if fresh.refused() {
            return Err(format!("disk {n} is now refused:\n{}\nNothing was written.", fresh.check.refusals.join("\n")));
        }
        if fresh.check.disk != prep.check.disk || fresh.update.as_ref().map(|s| &s.boot_vol) != prep.update.as_ref().map(|s| &s.boot_vol) || fresh.info != prep.info {
            return Err(format!("disk {n} or the rescue media changed since you confirmed; nothing was written"));
        }
        Ok(fresh)
    };
    recheck_update()?;
    let files = media_files(prep, ui)?;
    let (info, list) = files_of(prep, files.root())?;
    let fresh = recheck_update()?;
    let stick = fresh.update.as_ref().ok_or("internal: no stick")?;
    if !info.efi_boot || info.largest >= 4 * GIB || update_need(info.bytes, stick.kept_bytes) > stick.boot_capacity {
        return Err(format!("the media ({}) does not fit the stick's rescue partition next to its drivers; nothing was written", fmt_bytes(info.bytes)));
    }
    if ui.cancelled() {
        return Err(format!("cancelled; nothing was written to disk {n}"));
    }
    let partial = |e: String| format!("{e}\nThe stick's Images partition and drivers folder were not touched, but the rescue files are incomplete: run the update again.");
    let boot = TempLetter::mount(&stick.boot_vol)?;
    let dst = PathBuf::from(boot.root());
    ui.message(&format!("removing the old rescue files from {} (keeping drivers\\)...", boot.drive()));
    let keep = |name: &str| name.eq_ignore_ascii_case("drivers") || name.eq_ignore_ascii_case(crate::pe::MEDIA_MARKER) || name.eq_ignore_ascii_case("System Volume Information")
        || name.eq_ignore_ascii_case(crate::trace::DIR) || name.eq_ignore_ascii_case("ImageRescue-clone.log");
    for e in std::fs::read_dir(&dst).map_err(|e| format!("reading {}: {e}", dst.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        if keep(&e.file_name().to_string_lossy()) {
            continue;
        }
        remove_entry(&e.path()).map_err(|x| partial(format!("removing {}: {x}", e.path().display())))?;
    }
    copy_all(files.root(), &dst, &info, &list, ui).map_err(partial)?;
    let bios = if info.bios { bootsect(&dst, &boot.drive(), ui) } else { "UEFI only" };
    let missing = files.warnings();
    drop(files);
    let mut msg = format!(
        "Rescue USB updated on disk {n} ({}): {} files, {} copied and verified in {}. The drivers folder was kept.",
        boot.drive(),
        info.files,
        fmt_bytes(info.bytes),
        fmt_dur(t0.elapsed().as_secs_f64())
    );
    for o in &stick.others {
        msg.push_str(&format!("\nNot touched: {o}."));
    }
    msg.push_str(&format!("\nBoots: {bios}."));
    msg.push_str(&missing);
    std::mem::forget(boot);
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_whose_disk_is_unknown_is_refused() {
        let at = |disks| source_problem("drivers folder", Path::new("d"), 5, disks);
        assert!(at(Ok(vec![5])).is_some());
        assert!(at(Err(std::io::Error::from_raw_os_error(1117))).is_some());
        // A network folder lies on no local disk.
        assert!(at(Ok(Vec::new())).is_none() && at(Ok(vec![1])).is_none());
    }

    #[test]
    fn a_rescue_stick_is_rewritten_only_in_windows() {
        let why = vec!["rescue media".to_string()];
        assert!(hard_reasons(&why, false).is_empty());
        assert_eq!(hard_reasons(&why, true).len(), 1);
        assert_eq!(hard_reasons(&["image file".to_string()], false).len(), 1);
    }
}
