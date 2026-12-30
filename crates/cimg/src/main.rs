use imgcore::format::{Extent, ExtentKind};
use imgcore::{
    create_image, salvage, BlockSource, Compression, CreateOptions, FileSink, FileSource, Image,
    RestoreOptions, VerifyLevel,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use wincore::jobs::{fmt_bytes, fmt_dur, same_file};
use wincore::trace;

const USAGE: &str = "\
cimg - disk image tool (development CLI)

USAGE:
  cimg create  <source-file> <out.cimg> [--preset fast|balanced|max|ultra] [--threads N] [--level N] [--window-log N]
                                        [--pack-mib N] [--group-mib N] [--cdc MIN,AVG,MAX] [--no-verify]
  cimg info    <image.cimg>
  cimg verify  <image.cimg> [--quick|--structural|--full] [--cached]
  cimg restore <image.cimg> <target-file> [--target-size BYTES] [--grow PART#] [--zero-unallocated] [--skip-verify]
  cimg salvage <image.cimg>
  cimg vhd-create <path.vhdx> <bytes> [--sector 512|4096]   (test target, attached)
  cimg vhd-detach <path.vhdx>
  cimg rescue-iso <out.iso> [--bootex] [--drivers <folder>] [--no-pc-drivers]   (WinPE rescue ISO; needs the ADK;
                                        this PC's storage/network drivers missing in WinPE are added unless --no-pc-drivers)
  cimg disks   (the disks of this PC and their partitions)
  cimg plan <disk#> [--no-vss]   (read-only: what a backup of the disk would store)
  cimg backup <disk#> <out.cimg|out.mrimg> [--no-vss] [--preset fast|balanced|max|ultra] [--mr-compression none|medium|high]
                     [--no-verify] [--damaged-minutes N]   (N: how long bad areas of a failing disk are tried once the rest is saved; normally 120)
  cimg read-speed <disk#> [--no-vss]   (read-only: how fast the disk is read with 1, 2 and 8 reads at once)
  cimg clone <src#> <dst#> [--yes] [--grow PART#] [--no-vss] [--allow-physical] [--zero-unallocated] [--no-readback]   (disk to disk, no image file; dry run without --yes)
                     [--shrink <PART#|auto> [--work <folder>]]   (target smaller than the source: GPT only; also for restore-disk of .mrimg)
  cimg export-vhdx <image.cimg> <out.vhdx> [--browse]   (restore into a new VHDX; --browse attaches it read-only)
  cimg mrimg-info <file.mrimg> [--verify]   (Macrium Reflect image: layout; --verify decodes + MD5-checks every block)
  cimg import-mrimg <in.mrimg> <out.cimg> [--preset ..] [--no-verify]
  cimg wim-info <file.wim|.esd>
  cimg bitlocker-unlock <disk#>   (asks for the 48-digit recovery key of each locked BitLocker partition on stdin)
  cimg secboot-check <bootmgr.efi>... | --disk <disk#>   (read-only: signer CA vs this PC's Secure Boot db/dbx)
  cimg wim-apply <file.wim|.esd> <index> <disk#> [--yes] [--allow-physical]   (erase disk, UEFI/GPT, apply, bcdboot; dry run without --yes)
  cimg boot-repair <disk#> [--yes] [--allow-physical]   (rebuild the boot files: UEFI on GPT disks, legacy BIOS on MBR disks; dry run without --yes)
  cimg prepare-hw <disk#> [--drivers <folder>] [--yes] [--allow-physical]   (restored Windows onto other hardware: add drivers, storage drivers start at boot; dry run without --yes)
  cimg controllers   (this PC's firmware mode, storage controllers, driver packages for rescue media)
  cimg save-drivers [--from-disk <disk#>] [--to <folder>]   (save this PC's storage/network driver packages, from the running
                     Windows or read-only from the Windows on a disk, to the rescue stick's drivers\\saved\\<computer> or a folder)
  cimg boot-check <disk#> [--allow-physical]   (read-only: would the Windows on that disk start on this PC's storage controllers?)
  cimg net-map <\\\\server\\share> [--user U] [--password P] [--letter Z]   (network folder as a drive letter, for images on a NAS)
  cimg net-list | cimg net-unmap <Z:>
  cimg usb-write <rescue.iso> <disk#> [--yes] [--no-data] [--allow-physical]   (rescue USB stick without Rufus: MBR, FAT32 boot + NTFS Images partition; dry run without --yes)
  cimg usb-write <rescue.iso>|--build <disk#> --update [--yes] [--allow-physical]   (existing Image Rescue stick: replace only the rescue
                     files; the Images partition and the boot partition's drivers folder are kept, nothing is repartitioned or formatted)
  cimg usb-write --build <disk#> [--bootex] [--drivers <folder>] [--no-pc-drivers] [--winre] [--yes] [--no-data] [--allow-physical]   (same, but builds the rescue media first, no ISO: from the Windows ADK, or from this PC's WinRE when there is no ADK or with --winre)
  cimg restore-disk <image.cimg|.mrimg> <disk#> [--yes] [--grow PART#] [--allow-physical] [--no-readback]   (reads the disk back and compares unless --no-readback)
                                        [--zero-unallocated] [--skip-verify]
                                        [--delta|--no-delta]   (delta: read the disk first, write only what differs;
                                        on by default when the disk already has the image's partition layout; also for clone)
                                        [--shrink <PART#|auto> [--work <folder>]]   (disk smaller than the image's layout: the NTFS
                                        partition is shrunk by Windows in a temporary virtual disk, then copied over)

The source of 'create' and the target of 'restore' are plain files; 'backup', 'clone' and
'restore-disk' work on disks and need administrator rights. A written image is verified
uncached unless --no-verify is given; a restore verifies the image first unless --skip-verify.

Exit code: 0 = done, 1 = error or cancelled, 2 = done, but look at the warnings ('backup' with
unreadable areas; 'boot-check' and 'secboot-check' that found a problem).
";

/// The command finished, but found something a script should know about: exit code 2.
static ATTENTION: AtomicBool = AtomicBool::new(false);

fn attention(found: bool) {
    if found {
        ATTENTION.store(true, Ordering::Relaxed);
    }
}

fn exit_code(ok: bool) -> u8 {
    match (ok, ATTENTION.load(Ordering::Relaxed)) {
        (false, _) => 1,
        (true, true) => 2,
        (true, false) => 0,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    // Commands that change a disk, make or check a backup, or touch the network leave a session log.
    let logged = !matches!(args[0].as_str(), "create" | "restore" | "info" | "disks" | "wim-info" | "net-list" | "vhd-create") && options(&args[0]).is_some();
    let job = logged.then(|| {
        std::panic::set_hook(Box::new(|i| {
            eprintln!("{i}");
            trace::last_words("PANIC", &i.to_string());
        }));
        trace::begin("cimg");
        trace::catch_crashes();
        imgcore::retry::set_notifier(std::sync::Arc::new(|t: &str| {
            trace::line("retry", t);
            eprintln!("{t}");
        }));
        JOB.get_or_init(|| trace::Job::start(&args[0]))
    });
    if STOPPABLE.contains(&args[0].as_str()) {
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    }
    let r = run(&args);
    if let Some(job) = job {
        job.end(&r.as_ref().map(|_| String::new()).map_err(|e| e.to_string()), cancel().load(Ordering::Relaxed));
        job.after();
        trace::end(&format!("exit={}", exit_code(r.is_ok())));
    }
    if let Err(e) = &r {
        eprintln!("error: {e}");
    }
    ExitCode::from(exit_code(r.is_ok()))
}

/// Commands that look at the cancel flag while they work.
const STOPPABLE: [&str; 11] =
    ["backup", "clone", "restore-disk", "import-mrimg", "export-vhdx", "wim-apply", "boot-repair", "usb-write", "prepare-hw", "rescue-iso", "mrimg-info"];

/// Set by Ctrl+C, read by the jobs.
fn cancel() -> &'static Arc<AtomicBool> {
    static CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    CANCEL.get_or_init(Default::default)
}

#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

/// First Ctrl+C / Ctrl+Break: stop at a safe point. The second one ends the program.
unsafe extern "system" fn on_ctrl(kind: u32) -> i32 {
    if kind > 1 || cancel().swap(true, Ordering::Relaxed) {
        return 0;
    }
    eprintln!("\nstopping at the next safe point (Ctrl+C again ends at once)...");
    1
}

/// The command as a job of the session log.
static JOB: std::sync::OnceLock<trace::Job> = std::sync::OnceLock::new();

/// `--shrink <PART#|auto> [--work <folder>]`: shrink a partition in a temporary copy, then
/// write that onto the smaller disk `n` (image, Macrium image or clone).
fn run_shrink(src: wincore::shrink::ShrinkSource, n: u32, sv: &str, rest: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    for f in ["--no-vss", "--grow", "--zero-unallocated", "--skip-verify", "--delta", "--no-delta"] {
        if flag(rest, f) {
            return Err(format!("{f} cannot be used together with --shrink").into());
        }
    }
    let part = if sv == "auto" { None } else { Some(sv.parse().map_err(|_| "--shrink wants a partition number or auto")?) };
    let work = opt(rest, "--work").map(std::path::PathBuf::from);
    let prep = wincore::shrink::prepare_shrink(&src, n, part, work.as_deref(), flag(rest, "--allow-physical"))?;
    show(&prep.summary());
    if prep.refused() {
        return Err("refused, nothing was written".into());
    }
    if !flag(rest, "--yes") {
        println!("EVERYTHING ON DISK {n} WILL BE OVERWRITTEN. Re-run with --yes.");
        return Ok(());
    }
    let (r, msg) = wincore::shrink::restore_shrink(&prep, !flag(rest, "--no-readback"), &CliUi::new())?;
    println!("{msg}");
    copy_warnings(&r);
    Ok(())
}

/// What may be wrong with the files of a finished copy, as the window shows it.
fn copy_warnings(r: &wincore::jobs::RestoreOutcome) {
    attention(!r.copy_warnings.is_empty());
    for w in &r.copy_warnings {
        println!("WARNING: {w}");
    }
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

/// The options of a command: switches, and those followed by a value. None: no such command.
fn options(cmd: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match cmd {
        "create" => (&["--no-verify"], &["--preset", "--threads", "--level", "--window-log", "--group-mib", "--pack-mib", "--cdc"]),
        "verify" => (&["--quick", "--structural", "--full", "--cached"], &[]),
        "restore" => (&["--zero-unallocated", "--skip-verify"], &["--target-size", "--grow"]),
        "restore-disk" => (
            &["--yes", "--allow-physical", "--no-readback", "--zero-unallocated", "--skip-verify", "--delta", "--no-delta"],
            &["--grow", "--shrink", "--work"],
        ),
        "clone" => (
            &["--yes", "--allow-physical", "--no-readback", "--zero-unallocated", "--no-vss", "--delta", "--no-delta"],
            &["--grow", "--shrink", "--work"],
        ),
        "plan" | "read-speed" => (&["--no-vss"], &[]),
        "backup" => (&["--no-vss", "--no-verify"], &["--preset", "--mr-compression", "--damaged-minutes"]),
        "vhd-create" => (&[], &["--sector"]),
        "mrimg-info" => (&["--verify"], &[]),
        "export-vhdx" => (&["--browse"], &[]),
        "import-mrimg" => (&["--no-verify"], &["--preset"]),
        "secboot-check" => (&[], &["--disk"]),
        "wim-apply" | "boot-repair" => (&["--yes", "--allow-physical"], &[]),
        "boot-check" => (&["--allow-physical"], &[]),
        "usb-write" => (&["--yes", "--allow-physical", "--no-data", "--update", "--build", "--bootex", "--no-pc-drivers", "--winre"], &["--drivers"]),
        "prepare-hw" => (&["--yes", "--allow-physical"], &["--drivers"]),
        "net-map" => (&[], &["--user", "--password", "--letter"]),
        "save-drivers" => (&[], &["--from-disk", "--to"]),
        "rescue-iso" => (&["--bootex", "--no-pc-drivers"], &["--drivers"]),
        "info" | "salvage" | "disks" | "vhd-detach" | "bitlocker-unlock" | "wim-info" | "net-list" | "net-unmap" | "controllers" => (&[], &[]),
        _ => return None,
    })
}

/// The arguments that are not options. An option the command does not know is an error, never
/// ignored: a misspelt one may be what keeps a disk from being erased.
fn positional<'a>(cmd: &str, args: &'a [String]) -> Result<Vec<&'a String>, String> {
    let (switches, values) = options(cmd).ok_or(USAGE)?;
    let mut out = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            if seen.contains(&a.as_str()) {
                return Err(format!("{a} is given twice"));
            }
            seen.push(a);
        }
        if values.contains(&a.as_str()) {
            // A password may look like an option.
            if it.next().is_none_or(|v| v.starts_with("--") && a != "--password") {
                return Err(format!("{a} needs a value"));
            }
        } else if a.starts_with('-') && !switches.contains(&a.as_str()) {
            return Err(format!("'{cmd}' has no option {} ('cimg help' lists them)", a.split('=').next().unwrap_or(a)));
        } else if !a.starts_with('-') {
            out.push(a);
        }
    }
    for (a, b) in CONTRARY {
        if seen.contains(&a) && seen.contains(&b) {
            return Err(format!("{a} and {b} cannot be used together"));
        }
    }
    Ok(out)
}

/// Options that contradict each other, or of which one would be ignored.
const CONTRARY: [(&str, &str); 5] =
    [("--quick", "--structural"), ("--quick", "--full"), ("--quick", "--cached"), ("--structural", "--full"), ("--delta", "--no-delta")];

/// Prints what a job is about to do.
fn show(lines: &[String]) {
    for l in lines {
        if l.starts_with("REFUSED") {
            eprintln!("{l}");
        } else {
            println!("{l}");
        }
    }
}

/// Snapshots are taken unless switched off; Windows PE has none.
fn snapshot(rest: &[String]) -> bool {
    !flag(rest, "--no-vss") && !wincore::pe::is_winpe()
}

/// Progress printer with throughput and ETA, rate-limited.
fn progress_printer(label: &'static str) -> impl FnMut(u64, u64) {
    let start = Instant::now();
    let mut last = Instant::now();
    move |done, total| {
        if last.elapsed().as_millis() < 500 && done != total {
            return;
        }
        last = Instant::now();
        let el = start.elapsed().as_secs_f64().max(0.001);
        let rate = done as f64 / el;
        let eta = if rate > 0.0 && total > done {
            (total - done) as f64 / rate
        } else {
            0.0
        };
        let pct = if total > 0 { done as f64 * 100.0 / total as f64 } else { 100.0 };
        eprint!(
            "\r{label}: {pct:5.1}%  {}/{}  {}/s  ETA {}   ",
            fmt_bytes(done),
            fmt_bytes(total),
            fmt_bytes(rate as u64),
            fmt_dur(eta)
        );
        if done == total {
            eprintln!();
        }
    }
}

fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (cmd, rest) = args.split_first().ok_or(USAGE)?;
    let cmd = cmd.as_str();
    let pos = positional(cmd, rest)?;
    // The other commands count theirs themselves.
    let want = match cmd {
        "disks" | "controllers" | "net-list" | "save-drivers" => Some(0),
        "secboot-check" if flag(rest, "--disk") => Some(0),
        "bitlocker-unlock" | "boot-check" | "net-map" | "net-unmap" => Some(1),
        _ => None,
    };
    if want.is_some_and(|w| w != pos.len()) {
        return Err(format!("'{cmd}' takes {} argument(s) besides its options ('cimg help')", want.unwrap_or(0)).into());
    }
    if flag(rest, "--work") && !flag(rest, "--shrink") {
        return Err("--work is used only with --shrink".into());
    }
    if cmd == "backup" && pos.len() == 2 {
        let mr = pos[1].to_ascii_lowercase().ends_with(".mrimg");
        for (f, wrong) in [("--preset", mr), ("--mr-compression", !mr)] {
            if wrong && flag(rest, f) {
                return Err(format!("{f} has no effect on a {} backup", if mr { ".mrimg" } else { ".cimg" }).into());
            }
        }
    }
    match cmd {
        "create" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let (src, out) = (PathBuf::from(pos[0]), PathBuf::from(pos[1]));
            if same_file(&src, &out) {
                return Err("the image would replace its own source; choose another name".into());
            }
            let mut o = CreateOptions::default();
            o.compression = match opt(rest, "--preset").unwrap_or("max") {
                "ultra" => Compression::ultra(),
                "max" => Compression::max(),
                "balanced" => Compression::balanced(),
                "fast" => Compression::quick(),
                other => return Err(format!("unknown preset '{other}'").into()),
            };
            o.pack_bytes = o.compression.pack_bytes();
            if let Some(t) = opt(rest, "--threads") {
                o.threads = t.parse()?;
            }
            if let Some(l) = opt(rest, "--level") {
                o.compression.level = l.parse()?;
            }
            if let Some(w) = opt(rest, "--window-log") {
                o.compression.window_log = w.parse()?;
            }
            if let Some(p) = opt(rest, "--group-mib") {
                o.group_bytes = p.parse::<usize>()? << 20;
            }
            if let Some(p) = opt(rest, "--pack-mib") {
                o.pack_bytes = p.parse::<usize>()? << 20;
            }
            if o.group_bytes > 0 && o.group_bytes < 2 * o.pack_bytes {
                return Err(format!("--group-mib must be 0 or at least twice the pack size ({} MiB)", (2 * o.pack_bytes) >> 20).into());
            }
            if let Some(c) = opt(rest, "--cdc") {
                let v: Vec<u32> = c.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?;
                if v.len() != 3 {
                    return Err("--cdc needs MIN,AVG,MAX in bytes".into());
                }
                (o.cdc_min, o.cdc_avg, o.cdc_max) = (v[0], v[1], v[2]);
            }
            let source = FileSource::open(&src)?;
            let size = source.size();
            let extents = vec![Extent::new(0, size, ExtentKind::Data)];
            let t0 = Instant::now();
            let mut prog = progress_printer("create");
            let s = create_image(Box::new(source), extents, &out, &o, &mut prog)?;
            let el = t0.elapsed().as_secs_f64();
            println!(
                "created {}\n  disk {}  data {}  zero {}  unallocated {}\n  unique {} in {} chunks ({} refs), {} packs\n  image {}  ratio {:.2}x of data  ({:.1} MiB/s of data, {})",
                out.display(),
                fmt_bytes(s.disk_size),
                fmt_bytes(s.data_bytes),
                fmt_bytes(s.zero_bytes),
                fmt_bytes(s.unallocated_bytes),
                fmt_bytes(s.unique_bytes),
                s.unique_chunks,
                s.ref_count,
                s.packs,
                fmt_bytes(s.file_bytes),
                s.data_bytes as f64 / s.file_bytes.max(1) as f64,
                s.data_bytes as f64 / (1 << 20) as f64 / el.max(0.001),
                fmt_dur(el)
            );
            if !flag(rest, "--no-verify") {
                let img = Image::open(&out)?;
                let mut p = progress_printer("verify");
                img.verify(VerifyLevel::Full, true, &mut p)?;
                println!("verified: full check passed (read back uncached)");
            }
            Ok(())
        }
        "info" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let img = Image::open(&PathBuf::from(pos[0]))?;
            let h = &img.header;
            let f = &img.footer;
            println!("format        cimg 1.x");
            println!("tool          {}", h.tool);
            println!("disk          {}  (sector {})", fmt_bytes(h.disk_size), h.sector_size);
            println!("used data     {}", fmt_bytes(f.used_bytes));
            println!("unique chunks {}  refs {}", f.unique_chunks, f.ref_count);
            println!("image file    {}", fmt_bytes(img.file_len));
            println!("chunking      {}/{}/{} B  pack {} KiB", h.cdc_min, h.cdc_avg, h.cdc_max, h.pack_kib);
            println!("meta          {}", img.meta_json()?);
            Ok(())
        }
        "verify" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let img = Image::open(&PathBuf::from(pos[0]))?;
            if flag(rest, "--quick") {
                println!("quick check passed (header and footer are valid)");
                return Ok(());
            }
            let level = if flag(rest, "--structural") {
                VerifyLevel::Structural
            } else {
                VerifyLevel::Full
            };
            let mut p = progress_printer("verify");
            let r = img.verify(level, !flag(rest, "--cached"), &mut p)?;
            println!(
                "{:?} check passed: {} packs, {} unique chunks{}",
                level,
                r.packs,
                r.unique_chunks,
                if level == VerifyLevel::Full {
                    format!(", {} chunk hashes verified", r.chunks_hashed)
                } else {
                    String::new()
                }
            );
            let damage = wincore::jobs::recorded_damage(&img);
            if !damage.is_empty() {
                println!("WARNING: {}", damage.join("\n"));
                attention(true);
            }
            Ok(())
        }
        "restore" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let target = PathBuf::from(pos[1]);
            if pos[1].starts_with(r"\\.\") || pos[1].starts_with(r"\\?\") {
                return Err("the target must be a plain file; use restore-disk for a disk".into());
            }
            if same_file(&PathBuf::from(pos[0]), &target) {
                return Err("the restored disk would replace the image itself; choose another name".into());
            }
            let (img, notes) = Image::open_or_recover(&PathBuf::from(pos[0]))?;
            for n in &notes {
                println!("warning: {n}");
            }
            if !flag(rest, "--skip-verify") {
                let mut p = progress_printer("pre-check");
                img.verify(VerifyLevel::Full, true, &mut p)?;
            }
            let size = match opt(rest, "--target-size") {
                Some(v) => v.parse::<u64>().map_err(|_| "--target-size wants bytes")?,
                None => img.header.disk_size,
            };
            let plan = wincore::jobs::plan_for(&img, size, grow_opt(rest)?)?;
            for n in &plan.notes {
                println!("layout: {n}");
            }
            let mut file_sink = FileSink::create(&target, size)?;
            let mut sink = imgcore::layout::RemapSink::new(&mut file_sink, &plan);
            let mut p = progress_printer("restore");
            let t0 = Instant::now();
            let r = img.restore(
                &mut sink,
                &RestoreOptions {
                    zero_unallocated: flag(rest, "--zero-unallocated"),
                    ..Default::default()
                },
                &mut p,
            )?;
            println!(
                "restored {} data + {} zeros to {} in {}",
                fmt_bytes(r.data_bytes),
                fmt_bytes(r.zero_bytes),
                target.display(),
                fmt_dur(t0.elapsed().as_secs_f64())
            );
            Ok(())
        }
        "restore-disk" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let img_path = PathBuf::from(pos[0]);
            let n: u32 = pos[1].parse().map_err(|_| "disk number expected")?;
            let ui = CliUi::new();
            let go = flag(rest, "--yes");
            let mrimg = img_path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mrimg"));
            if let Some(sv) = opt(rest, "--shrink") {
                // Target smaller than the image's layout: shrink a partition in a temporary copy.
                let src = if mrimg { wincore::shrink::ShrinkSource::Mrimg(img_path.clone()) } else { wincore::shrink::ShrinkSource::Image(img_path.clone()) };
                return run_shrink(src, n, sv, rest);
            }
            if mrimg {
                // Macrium image straight onto the disk (no .cimg in between).
                let mut prep = wincore::jobs::prepare_mrimg_restore(&img_path, n, grow_opt(rest)?, flag(rest, "--allow-physical"))?;
                prep.delta = delta_opt(rest, prep.delta);
                show(&prep.summary());
                if prep.refused() {
                    return Err("target refused, nothing written".into());
                }
                if !go {
                    println!("EVERYTHING ON DISK {n} WILL BE OVERWRITTEN. Re-run with --yes to restore.");
                    return Ok(());
                }
                wincore::jobs::restore_mrimg(&prep, !flag(rest, "--skip-verify"), flag(rest, "--zero-unallocated"), !flag(rest, "--no-readback"), &ui)?;
                return Ok(());
            }
            let mut prep = wincore::jobs::prepare_restore(&img_path, n, grow_opt(rest)?, flag(rest, "--allow-physical"))?;
            prep.delta = delta_opt(rest, prep.delta);
            show(&prep.summary());
            if prep.refused() {
                return Err("target refused, nothing was written".into());
            }
            if !go {
                println!("EVERYTHING ON DISK {n} WILL BE OVERWRITTEN. Re-run with --yes to restore.");
                return Ok(());
            }
            wincore::jobs::restore_to_disk(&prep, !flag(rest, "--skip-verify"), flag(rest, "--zero-unallocated"), !flag(rest, "--no-readback"), &ui)?;
            Ok(())
        }
        "disks" => {
            for d in wincore::disk::list_disks() {
                println!(
                    "Disk {}: {} {} [{}] {}  {} sector {}  {:?}  serial {}",
                    d.number,
                    d.vendor,
                    d.model,
                    d.bus_name(),
                    fmt_bytes(d.size),
                    if d.removable { "removable" } else { "fixed" },
                    d.sector_size,
                    d.style,
                    d.serial
                );
                for p in &d.partitions {
                    println!(
                        "   #{} offset {:>14} len {:>12}  {} {}",
                        p.number,
                        p.offset,
                        fmt_bytes(p.len),
                        if p.type_guid.is_empty() { format!("type {:#04x}", p.mbr_type) } else { p.type_guid.clone() },
                        p.name
                    );
                }
            }
            Ok(())
        }
        "plan" | "backup" => {
            // cimg plan <disk#> [--no-vss]
            // cimg backup <disk#> <out.cimg|out.mrimg> [--no-vss] [--damaged-minutes N] [--preset ..] [--mr-compression none|medium|high] [--no-verify]
            let want = if cmd == "plan" { 1 } else { 2 };
            if pos.len() != want {
                return Err(USAGE.into());
            }
            let n: u32 = pos[0].parse()?;
            if cmd == "backup" {
                let out = PathBuf::from(pos[1]);
                let preset = wincore::jobs::Preset::parse(opt(rest, "--preset").unwrap_or("max"))
                    .ok_or("unknown preset (fast|balanced|max|ultra)")?;
                let ui = CliUi::new();
                let r = wincore::jobs::backup(
                    n,
                    &out,
                    &wincore::jobs::BackupOptions {
                        preset,
                        snapshot: snapshot(rest),
                        verify: !flag(rest, "--no-verify"),
                        mr_compression: match opt(rest, "--mr-compression").unwrap_or("high") {
                            "none" => 0,
                            "medium" => 1,
                            "high" => 2,
                            _ => return Err("unknown --mr-compression (none|medium|high)".into()),
                        },
                        damaged_limit: damaged_limit(rest)?,
                    },
                    &ui,
                )?;
                attention(!r.unreadable.is_empty());
                return Ok(());
            }
            let disk = wincore::disk::query_source(n)?;
            let popts = wincore::analyze::PlanOptions {
                snapshot: snapshot(rest),
                ..Default::default()
            };
            eprintln!("planning disk {n} ({})...", if popts.snapshot { "VSS snapshot" } else { "live read" });
            let plan = wincore::analyze::plan_disk(&disk, &popts, &CliUi::new())?;
            for (part, w) in &plan.windows {
                println!("partition {part}: {}", w.describe());
            }
            let mut by_kind = [0u64; 3];
            for e in &plan.extents {
                by_kind[e.kind as usize] += e.len;
            }
            println!(
                "plan: {} extents; data {}  zero {}  unallocated {}",
                plan.extents.len(),
                fmt_bytes(by_kind[0]),
                fmt_bytes(by_kind[1]),
                fmt_bytes(by_kind[2])
            );
            for p in &plan.notes {
                println!(
                    "  #{} {:>6} {:>12}  stored {:>12}  excluded {:>10}{}",
                    p.number,
                    p.fs,
                    fmt_bytes(p.len),
                    fmt_bytes(p.stored_bytes),
                    fmt_bytes(p.excluded_bytes),
                    if p.snapshotted { "  [snapshot]" } else { "" }
                );
            }
            for w in &plan.warnings {
                println!("  warning: {w}");
            }
            Ok(())
        }
        "read-speed" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            read_speed(pos[0].parse().map_err(|_| "disk number expected")?, snapshot(rest))
        }
        "vhd-create" => {
            // cimg vhd-create <path.vhdx> <bytes> [--sector 512|4096]
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let size: u64 = pos[1].parse().map_err(|_| "size in bytes expected")?;
            let sector: u32 = opt(rest, "--sector").unwrap_or("512").parse()?;
            let n = wincore::vhd::create_and_attach(std::path::Path::new(pos[0]), size, sector)?;
            println!("created and attached as disk {n}");
            Ok(())
        }
        "mrimg-info" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let img = imgcore::mrimg::MrImage::open(&PathBuf::from(pos[0]))?;
            for l in wincore::jobs::mrimg_summary(&img) {
                println!("{l}");
            }
            if flag(rest, "--verify") {
                wincore::jobs::verify_mrimg(&img, &CliUi::new())?;
            }
            Ok(())
        }
        "clone" => {
            // cimg clone <src#> <dst#> [--yes] [--grow N] [--no-vss] [--allow-physical] [--zero-unallocated]
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let src: u32 = pos[0].parse().map_err(|_| "source disk number expected")?;
            let dst: u32 = pos[1].parse().map_err(|_| "target disk number expected")?;
            if let Some(sv) = opt(rest, "--shrink") {
                return run_shrink(wincore::shrink::ShrinkSource::Disk(src), dst, sv, rest);
            }
            let mut prep = wincore::jobs::prepare_clone(src, dst, grow_opt(rest)?, flag(rest, "--allow-physical"))?;
            prep.delta = delta_opt(rest, prep.delta);
            show(&prep.summary());
            if prep.refused() {
                return Err("clone refused, nothing written".into());
            }
            if !flag(rest, "--yes") {
                println!("EVERYTHING ON DISK {dst} WILL BE OVERWRITTEN. Re-run with --yes to clone.");
                return Ok(());
            }
            let ui = CliUi::new();
            let r = wincore::jobs::clone_disk(&prep, snapshot(rest), flag(rest, "--zero-unallocated"), !flag(rest, "--no-readback"), &ui)?;
            copy_warnings(&r);
            Ok(())
        }
        "export-vhdx" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let ui = CliUi::new();
            let r = wincore::jobs::export_vhdx(&PathBuf::from(pos[0]), &PathBuf::from(pos[1]), flag(rest, "--browse"), &ui)?;
            attention(!r.damage.is_empty());
            if flag(rest, "--browse") {
                println!("browse: disk {} (read-only), volumes {:?}; close with 'cimg vhd-detach {}'", r.disk, r.letters, pos[1]);
            } else {
                println!("exported to {} (detached)", pos[1]);
            }
            Ok(())
        }
        "import-mrimg" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let preset = wincore::jobs::Preset::parse(opt(rest, "--preset").unwrap_or("max"))
                .ok_or("unknown preset (fast|balanced|max|ultra)")?;
            let ui = CliUi::new();
            wincore::jobs::import_mrimg(&PathBuf::from(pos[0]), &PathBuf::from(pos[1]), preset, !flag(rest, "--no-verify"), &ui)?;
            Ok(())
        }
        "bitlocker-unlock" => {
            let n: u32 = pos.first().ok_or(USAGE)?.parse().map_err(|_| "disk number expected")?;
            wincore::disk::query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
            let parts = wincore::bitlocker::partitions(n);
            let mut locked = false;
            if parts.is_empty() {
                println!("disk {n} has no BitLocker partition");
                return Ok(());
            }
            for p in parts {
                if p.unlocked {
                    println!("partition {}: unlocked", p.number);
                    continue;
                }
                let Some(vol) = p.volume else {
                    println!("partition {}: locked, but Windows shows no volume for it", p.number);
                    locked = true;
                    continue;
                };
                eprint!("recovery key for partition {} ({}): ", p.number, fmt_bytes(p.len));
                let mut key = String::new();
                std::io::stdin().read_line(&mut key).map_err(|e| e.to_string())?;
                wincore::bitlocker::unlock(&vol, key.trim())?;
                println!("partition {}: unlocked", p.number);
            }
            if locked {
                return Err("a partition is still locked".into());
            }
            Ok(())
        }
        "secboot-check" => {
            if let Some(d) = opt(rest, "--disk") {
                let n: u32 = d.parse().map_err(|_| "disk number expected")?;
                wincore::disk::query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
                wincore::secboot::read_firmware()?;
                let v = wincore::secboot::check_disk(n);
                if v.is_empty() {
                    println!("disk {n}: no EFI system partition with a Windows boot manager");
                }
                for l in v {
                    attention(l.starts_with("WARNING"));
                    println!("{l}");
                }
                return Ok(());
            }
            if pos.is_empty() {
                return Err(USAGE.into());
            }
            let fw = wincore::secboot::read_firmware()?;
            println!(
                "firmware: Secure Boot {}, db {} certificate(s) {:?}, dbx {} hash(es) + {} certificate(s)",
                if fw.secure_boot_on { "on" } else { "off" },
                fw.db.certs.len(),
                fw.db.certs.iter().map(|c| wincore::secboot::Cert::cn(&c.subject)).collect::<Vec<_>>(),
                fw.dbx.sha256.len(),
                fw.dbx.certs.len()
            );
            for f in pos {
                let b = std::fs::read(f).map_err(|e| format!("{f}: {e}"))?;
                let l = wincore::secboot::describe(f, &b, &fw);
                attention(l.starts_with("WARNING"));
                println!("{l}");
            }
            Ok(())
        }
        "wim-info" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            for i in wincore::wim::list_images(std::path::Path::new(pos[0]))? {
                println!("  index {}: {} ({})  {}", i.index, i.name, i.size_text(), i.description);
            }
            Ok(())
        }
        "wim-apply" => {
            if pos.len() != 3 {
                return Err(USAGE.into());
            }
            let index: u32 = pos[1].parse().map_err(|_| "index must be a number")?;
            let n: u32 = pos[2].parse().map_err(|_| "disk number expected")?;
            let prep = wincore::wim::prepare_apply(std::path::Path::new(pos[0]), index, n, flag(rest, "--allow-physical"))?;
            show(&prep.summary());
            if prep.refused() {
                return Err("target refused; nothing was written".into());
            }
            if !flag(rest, "--yes") {
                println!("dry run: nothing was written. Add --yes to erase disk {n} and apply.");
                return Ok(());
            }
            let msg = wincore::wim::apply_to_disk(&prep, &CliUi::new())?;
            println!("{msg}");
            Ok(())
        }
        "usb-write" => {
            // cimg usb-write <rescue.iso> <disk#> ... | cimg usb-write --build <disk#> [--bootex] [--drivers <folder>] ...
            let build = flag(rest, "--build");
            if pos.len() != if build { 1 } else { 2 } {
                return Err(USAGE.into());
            }
            for f in ["--bootex", "--drivers", "--no-pc-drivers", "--winre"] {
                if !build && flag(rest, f) {
                    return Err(format!("{f} works only with --build: an ISO is written as it is").into());
                }
            }
            if flag(rest, "--update") && flag(rest, "--no-data") {
                return Err("--no-data cannot be used with --update (the Images partition is kept)".into());
            }
            let n: u32 = pos[pos.len() - 1].parse().map_err(|_| "disk number expected")?;
            let source = if build {
                let exe = std::env::current_exe()?;
                wincore::usb::UsbSource::Build(wincore::rescue::RescueOptions {
                    out: std::path::PathBuf::new(),
                    bootex: flag(rest, "--bootex"),
                    drivers: opt(rest, "--drivers").map(std::path::PathBuf::from),
                    this_pc: !flag(rest, "--no-pc-drivers"),
                    exe_dir: exe.parent().unwrap_or(std::path::Path::new(".")).to_path_buf(),
                    winre: flag(rest, "--winre"),
                })
            } else {
                wincore::usb::UsbSource::Iso(std::path::PathBuf::from(pos[0]))
            };
            let prep = if flag(rest, "--update") {
                wincore::usb::prepare_usb_update(&source, n, flag(rest, "--allow-physical"))?
            } else {
                wincore::usb::prepare_usb(&source, n, !flag(rest, "--no-data"), flag(rest, "--allow-physical"))?
            };
            show(&prep.summary());
            if prep.refused() {
                return Err("disk refused; nothing was written".into());
            }
            if !flag(rest, "--yes") {
                if prep.update.is_some() {
                    println!("dry run: nothing written. Add --yes to update the rescue files on disk {n} (Images partition and drivers kept).");
                } else {
                    println!("dry run: nothing written. Add --yes to erase disk {n} and write the rescue stick.");
                }
                return Ok(());
            }
            println!("{}", wincore::usb::write_usb(&prep, &CliUi::new())?);
            Ok(())
        }
        "prepare-hw" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let n: u32 = pos[0].parse().map_err(|_| "disk number expected")?;
            let drivers = opt(rest, "--drivers").map(std::path::PathBuf::from).or_else(wincore::redeploy::default_drivers_folder);
            let prep = wincore::redeploy::prepare_hw(n, drivers.as_deref(), flag(rest, "--allow-physical"))?;
            show(&prep.summary());
            if prep.refused() {
                return Err("disk refused; nothing was written".into());
            }
            if !flag(rest, "--yes") {
                println!("dry run: nothing written. Add --yes to change the Windows on disk {n}.");
                return Ok(());
            }
            println!("{}", wincore::redeploy::prepare_for_hardware(&prep, &CliUi::new())?);
            Ok(())
        }
        "net-map" => {
            let unc = pos.first().ok_or("net-map needs \\\\server\\share")?;
            let letter = match opt(rest, "--letter") {
                Some(l) => Some(l.chars().next().ok_or("bad --letter")?),
                None => None,
            };
            let d = wincore::net::map(unc, opt(rest, "--user"), opt(rest, "--password"), letter)?;
            println!("{d} = {unc}");
            Ok(())
        }
        "net-list" => {
            let m = wincore::net::mapped_drives();
            if m.is_empty() {
                println!("no network drives");
            }
            for (l, r) in m {
                println!("{l} = {r}");
            }
            Ok(())
        }
        "net-unmap" => {
            wincore::net::unmap(pos.first().ok_or("net-unmap needs a drive letter")?)?;
            println!("disconnected");
            Ok(())
        }
        "boot-check" => {
            let n: u32 = pos.first().ok_or(USAGE)?.parse().map_err(|_| "disk number expected")?;
            let v = wincore::redeploy::boot_check(n, flag(rest, "--allow-physical"))?;
            let Some(v) = v else {
                println!("no Windows found on disk {n}");
                return Ok(());
            };
            if v.is_empty() {
                println!("no problem found for this PC's storage controllers");
            }
            attention(!v.is_empty());
            for l in v {
                println!("warning: {l}");
            }
            Ok(())
        }
        "save-drivers" => {
            let to = opt(rest, "--to").map(PathBuf::from);
            let reports = match opt(rest, "--from-disk") {
                Some(n) => wincore::savedrivers::save_from_disk(n.parse().map_err(|_| "disk number expected")?, to.as_deref())?,
                None => vec![wincore::savedrivers::save_this_pc(to.as_deref())?],
            };
            for r in reports {
                for l in r.lines() {
                    println!("{l}");
                }
            }
            Ok(())
        }
        "controllers" => {
            println!("this PC started in {} mode", wincore::pe::firmware_mode().unwrap_or("(unknown)"));
            for c in wincore::redeploy::storage_controllers()? {
                println!("{} [{}] {}", c.desc, c.kind, c.hwid);
            }
            println!("driver packages for the rescue media (storage, network, USB):");
            let (pkgs, notes) = wincore::harvest::this_pc_packages(&|_| false);
            for p in pkgs {
                println!("  {} [{}] {} ({}): {}", p.inf, p.class, p.folder.display(), fmt_bytes(p.bytes), p.devices.join(", "));
            }
            for n in notes {
                println!("  note: {n}");
            }
            Ok(())
        }
        "boot-repair" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let n: u32 = pos[0].parse().map_err(|_| "disk number expected")?;
            let prep = wincore::wim::prepare_boot_repair(n, flag(rest, "--allow-physical"))?;
            show(&prep.summary());
            if prep.refused() {
                return Err("disk refused; nothing was written".into());
            }
            if !flag(rest, "--yes") {
                println!("dry run: nothing written. Add --yes to rebuild the boot files on disk {n}.");
                return Ok(());
            }
            println!("{}", wincore::wim::repair_boot(&prep, &CliUi::new())?);
            Ok(())
        }
        "rescue-iso" => {
            // cimg rescue-iso <out.iso> [--bootex] [--drivers <folder>]
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let exe = std::env::current_exe()?;
            let opts = wincore::rescue::RescueOptions {
                out: std::path::PathBuf::from(pos[0]),
                bootex: flag(rest, "--bootex"),
                drivers: opt(rest, "--drivers").map(std::path::PathBuf::from),
                this_pc: !flag(rest, "--no-pc-drivers"),
                exe_dir: exe.parent().unwrap_or(std::path::Path::new(".")).to_path_buf(),
                winre: false,
            };
            let r = wincore::rescue::build_iso(&opts, &CliUi::new())?;
            for l in &r.summary {
                println!("  {l}");
            }
            println!("rescue ISO written: {} ({}) in {}", opts.out.display(), fmt_bytes(r.iso_bytes), fmt_dur(r.seconds));
            Ok(())
        }
        "vhd-detach" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            wincore::vhd::detach(std::path::Path::new(pos[0]))?;
            println!("detached");
            Ok(())
        }
        "salvage" => {
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let r = salvage(&PathBuf::from(pos[0]))?;
            println!(
                "valid packs {}  chunks {}  data {}  valid up to byte {}  footer {}",
                r.packs.len(),
                r.unique_chunks,
                fmt_bytes(r.uncompressed_bytes),
                r.valid_end,
                if r.footer_found { "present" } else { "missing" }
            );
            for (a, b, why) in &r.damage {
                println!("damaged: bytes {a}..{b} ({}): {why}", fmt_bytes(b - a));
            }
            for (found, what) in [(r.header.is_some(), "header"), (r.diskmap_found, "disk map"), (r.stream_found, "stream"), (r.index_found, "index")] {
                if !found {
                    println!("missing or damaged: {what}");
                }
            }
            // `maps` reads the disk map, stream and index: without them nothing can be restored.
            match Image::open_or_recover(&PathBuf::from(pos[0])).and_then(|(img, notes)| Ok((img.maps()?.index.packs.len(), notes))) {
                Ok((_, notes)) if notes.is_empty() && r.damage.is_empty() => println!("the image is structurally intact"),
                Ok((n, _)) if n != r.packs.len() => println!("part of the disk's data is damaged: a restore stops at the first damaged pack"),
                Ok(_) => println!("the image can still be restored (skip the verification before the restore)"),
                Err(e) => return Err(format!("the image cannot be restored: {e}").into()),
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// `--delta` forces delta write on, `--no-delta` off; else the job's choice (on when the
/// target already has the same partition layout).
fn delta_opt(rest: &[String], default: bool) -> bool {
    if flag(rest, "--no-delta") {
        false
    } else {
        flag(rest, "--delta") || default
    }
}

/// Reads the same parts of a disk's used space with 1, 2 and 8 reads at once, three times each.
fn read_speed(n: u32, snapshot: bool) -> Result<(), Box<dyn std::error::Error>> {
    const PART: u64 = 32 << 20;
    let disk = wincore::disk::query_disk(n)?;
    let mut plan = wincore::analyze::plan_disk(&disk, &wincore::analyze::PlanOptions { snapshot, ..Default::default() }, &CliUi::new())?;
    let data: Vec<(u64, u64)> = plan.extents.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| (e.offset, e.len)).collect();
    // 32 parts, evenly spread over the used space.
    let step = (data.iter().map(|r| r.1).sum::<u64>() / 32).max(PART);
    let (mut ranges, mut done) = (Vec::new(), 0u64);
    for &(o, l) in &data {
        for k in done / step..=(done + l - 1) / step {
            let (a, b) = ((k * step).max(done), (k * step + PART).min(done + l));
            if a < b {
                ranges.push((o + a - done, b - a));
            }
        }
        done += l;
    }
    let total: u64 = ranges.iter().map(|r| r.1).sum();
    println!("disk {n} {} ({}): {} in {} pieces; a .cimg backup or a clone uses {} read(s) at once", disk.model, disk.bus_name(), fmt_bytes(total), ranges.len(), wincore::disk::reads_at_once(&disk));
    for _ in 0..3 {
        for reads in [1, 2, 8] {
            plan.source.set_reads(reads);
            let t = Instant::now();
            imgcore::damaged::read_ranges(&mut plan.source, &ranges, 1 << 20, None, &mut |_, _| Ok(()))?;
            print!("  {reads}: {:>5.0} MiB/s", total as f64 / (1 << 20) as f64 / t.elapsed().as_secs_f64().max(1e-6));
        }
        println!();
    }
    plan.finish(true);
    Ok(())
}

/// How long damaged places of a failing disk are tried once the rest is saved.
fn damaged_limit(rest: &[String]) -> Result<std::time::Duration, Box<dyn std::error::Error>> {
    match opt(rest, "--damaged-minutes") {
        Some(v) => Ok(std::time::Duration::from_secs(60 * v.parse::<u32>().map_err(|_| "--damaged-minutes wants a number of minutes")? as u64)),
        None => Ok(wincore::damage::LIMIT),
    }
}

fn grow_opt(rest: &[String]) -> Result<Option<u32>, Box<dyn std::error::Error>> {
    match opt(rest, "--grow") {
        Some(v) => Ok(Some(v.parse().map_err(|_| "--grow wants a partition number")?)),
        None => Ok(None),
    }
}

/// Console front end for wincore jobs: progress line with ETA per stage, messages on stdout.
struct CliUi {
    printer: std::sync::Mutex<(Option<wincore::jobs::Stage>, Box<dyn FnMut(u64, u64) + Send>)>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the state of a damaged disk was last printed.
    told: std::sync::Mutex<Option<std::time::Instant>>,
}

impl CliUi {
    fn new() -> CliUi {
        CliUi {
            printer: std::sync::Mutex::new((None, Box::new(|_, _| {}))),
            cancel: cancel().clone(),
            told: Default::default(),
        }
    }
}

impl wincore::jobs::JobUi for CliUi {
    fn progress(&self, stage: wincore::jobs::Stage, done: u64, total: u64) {
        if let Some(j) = JOB.get() {
            j.progress(stage, done, total);
        }
        if matches!(stage, wincore::jobs::Stage::Plan | wincore::jobs::Stage::Grow | wincore::jobs::Stage::Rescue | wincore::jobs::Stage::Apply) {
            return;
        }
        let mut g = self.printer.lock().unwrap();
        if g.0 != Some(stage) {
            *g = (Some(stage), Box::new(progress_printer(stage.label())));
        }
        (g.1)(done, total);
    }
    fn message(&self, text: &str) {
        trace::line("msg", text);
        println!("{text}");
    }
    fn damage(&self, st: &imgcore::DamageStatus, _: &std::sync::Arc<imgcore::Damage>) {
        if let Some(j) = JOB.get() {
            j.damage(st);
        }
        let mut g = self.told.lock().unwrap();
        if g.is_none_or(|t| t.elapsed().as_secs() >= 15) {
            *g = Some(std::time::Instant::now());
            println!("{}", wincore::damage::status_text(st).replace('\n', ". "));
        }
    }
    fn cancel_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.cancel.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Vec<String>, String> {
        let a: Vec<String> = line.split(' ').map(String::from).collect();
        positional(&a[0], &a[1..]).map(|v| v.into_iter().cloned().collect())
    }

    #[test]
    fn unknown_options_and_missing_values_are_errors() {
        assert_eq!(parse("usb-write x.iso 3 --update --yes").unwrap(), ["x.iso", "3"]);
        assert!(parse("usb-write x.iso 3 --updat --yes").unwrap_err().contains("--updat"));
        assert!(parse("usb-write x.iso 3 -yes").is_err());
        assert_eq!(parse("restore-disk --grow 3 a.cimg 5").unwrap(), ["a.cimg", "5"]);
        assert!(parse("restore-disk a.cimg 5 --grow --yes").unwrap_err().contains("needs a value"));
        assert!(parse("restore-disk a.cimg 5 --grow").is_err());
        assert!(parse("clone 1 2 --skip-verify").is_err());
        assert_eq!(parse("net-map x --password --odd --user u").unwrap(), ["x"]);
        assert!(parse("no-such-command").is_err());
        assert!(!parse("net-map x --password=geheim").unwrap_err().contains("geheim"));
    }

    #[test]
    fn a_finding_has_its_own_exit_code() {
        attention(false);
        assert_eq!((exit_code(true), exit_code(false)), (0, 1));
        attention(true);
        assert_eq!((exit_code(true), exit_code(false)), (2, 1));
    }

    /// Refused before anything is opened.
    #[test]
    fn what_would_be_ignored_is_refused() {
        let err = |line: &str| run(&line.split(' ').map(String::from).collect::<Vec<_>>()).unwrap_err().to_string();
        assert!(err("disks 1").contains("takes 0"));
        assert!(err("secboot-check a.efi --disk 99").contains("takes 0"));
        assert!(err("net-unmap").contains("takes 1"));
        assert!(err("boot-check 98 99").contains("takes 1"));
        assert!(err("restore-disk a.cimg 99 --work x").contains("--shrink"));
        assert!(err("backup 99 a.mrimg --preset max").contains("no effect"));
        assert!(err("backup 99 a.cimg --mr-compression high").contains("no effect"));
        assert!(err("usb-write a.iso 99 --winre").contains("--build"));
        assert!(err("usb-write a.iso 99 --update --no-data").contains("--no-data"));
        assert!(err("verify a.cimg --quick --full").contains("cannot be used together"));
        assert!(err("verify a.cimg --quick --cached").contains("cannot be used together"));
        assert!(err("verify a.cimg --full --structural").contains("cannot be used together"));
        assert!(err("clone 98 99 --delta --no-delta").contains("cannot be used together"));
        assert!(err("restore-disk a.cimg 99 --grow 2 --grow 3").contains("--grow is given twice"));
        assert!(err("restore-disk a.cimg 99 --yes --yes").contains("--yes is given twice"));
    }

    /// Every option the usage text names for a command is known to it, and the other way round.
    #[test]
    fn the_usage_text_matches_the_options() {
        let mut named: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
        let mut cmd = "";
        for line in USAGE.lines() {
            for piece in line.split("cimg ").skip(usize::from(line.trim_start().starts_with("cimg "))) {
                let first = piece.split([' ', '|']).next().unwrap_or("");
                if options(first).is_some() {
                    cmd = first;
                    named.entry(cmd).or_default();
                }
            }
            if cmd.is_empty() || line.is_empty() {
                continue;
            }
            for w in line.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').filter(|w| w.starts_with("--") && w.len() > 2) {
                named.entry(cmd).or_default().push(w);
            }
            if line.starts_with("The source of") {
                break;
            }
        }
        for (cmd, words) in named {
            let (s, v) = options(cmd).unwrap();
            for w in words {
                assert!(s.contains(&w) || v.contains(&w), "{cmd}: {w} is in the usage text only");
            }
            for o in s.iter().chain(v) {
                assert!(USAGE.contains(o), "{cmd}: {o} is not in the usage text");
            }
        }
    }
}
