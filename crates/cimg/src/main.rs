use imgcore::format::{Extent, ExtentKind};
use imgcore::{
    create_image, salvage, BlockSource, Compression, CreateOptions, FileSink, FileSource, Image,
    RestoreOptions, VerifyLevel,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
cimg - disk image tool (development CLI)

USAGE:
  cimg create  <source-file> <out.cimg> [--preset max|balanced|fast] [--threads N]
                                        [--pack-mib N] [--cdc MIN,AVG,MAX] [--no-verify]
  cimg info    <image.cimg>
  cimg verify  <image.cimg> [--quick|--structural|--full] [--cached]
  cimg restore <image.cimg> <target-file> [--target-size BYTES] [--grow PART#] [--zero-unallocated] [--skip-verify]
  cimg salvage <image.cimg>
  cimg restore-disk <image.cimg> <disk#> [--yes] [--grow PART#] [--allow-physical]
                                        [--zero-unallocated] [--skip-verify]

Sources and targets are plain files for now (raw disk support comes with the
elevated Windows layer). 'create' verifies the written image uncached unless
--no-verify is given; 'restore' runs a full verify first unless --skip-verify.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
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

fn positional(args: &[String]) -> Vec<&String> {
    let value_flags = ["--preset", "--threads", "--pack-mib", "--cdc", "--level", "--window-log", "--target-size", "--grow"];
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if value_flags.contains(&a.as_str()) {
            skip = true;
        } else if !a.starts_with("--") {
            out.push(a);
        }
    }
    out
}

fn fmt_bytes(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", units[u])
}

fn fmt_dur(secs: f64) -> String {
    let s = secs as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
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
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    let pos = positional(rest);
    match cmd {
        "create" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let (src, out) = (PathBuf::from(pos[0]), PathBuf::from(pos[1]));
            let mut o = CreateOptions::default();
            o.compression = match opt(rest, "--preset").unwrap_or("max") {
                "ultra" => Compression::ultra(),
                "max" => Compression::max(),
                "balanced" => Compression::balanced(),
                "fast" => Compression::fast(),
                other => return Err(format!("unknown preset '{other}'").into()),
            };
            if let Some(t) = opt(rest, "--threads") {
                o.threads = t.parse()?;
            }
            if let Some(l) = opt(rest, "--level") {
                o.compression.level = l.parse()?;
            }
            if let Some(w) = opt(rest, "--window-log") {
                o.compression.window_log = w.parse()?;
            }
            if let Some(p) = opt(rest, "--pack-mib") {
                o.pack_bytes = p.parse::<usize>()? << 20;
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
            println!("format        {}", "cimg 1.x");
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
            Ok(())
        }
        "restore" => {
            if pos.len() != 2 {
                return Err(USAGE.into());
            }
            let img = Image::open(&PathBuf::from(pos[0]))?;
            if !flag(rest, "--skip-verify") {
                let mut p = progress_printer("pre-check");
                img.verify(VerifyLevel::Full, true, &mut p)?;
            }
            let target = PathBuf::from(pos[1]);
            let size = match opt(rest, "--target-size") {
                Some(v) => v.parse::<u64>().map_err(|_| "--target-size wants bytes")?,
                None => img.header.disk_size,
            };
            let plan = plan_for(&img, size, grow_opt(rest)?)?;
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
            let img = Image::open(&img_path)?;
            let n: u32 = pos[1].parse().map_err(|_| "disk number expected")?;
            let go = flag(rest, "--yes");
            // Verify first so check -> lock -> write happen back to back (disk numbers get reused).
            if go && !flag(rest, "--skip-verify") {
                let mut p = progress_printer("pre-check");
                img.verify(VerifyLevel::Full, true, &mut p)?;
            }
            let opts = wincore::target::CheckOptions {
                allow_physical: flag(rest, "--allow-physical"),
            };
            let grow = grow_opt(rest)?;
            let mut plan: Option<imgcore::layout::LayoutPlan> = None;
            let check = wincore::target::check_target(
                n,
                &img_path,
                img.header.sector_size,
                &mut |size| {
                    let p = plan_for(&img, size, grow).map_err(|e| e.to_string())?;
                    let notes = p.notes.clone();
                    plan = Some(p);
                    Ok(notes)
                },
                &opts,
            )?;
            let d = &check.disk;
            println!(
                "target disk {}: {} {} [{}] serial '{}', {} ({} B sectors), {:?}",
                d.number, d.vendor, d.model, d.bus_name(), d.serial, fmt_bytes(d.size), d.sector_size, d.style
            );
            for p in &d.partitions {
                println!("  partition {} at {} size {} {}", p.number, p.offset, fmt_bytes(p.len), p.name);
            }
            for v in &check.volumes {
                println!("  volume {v} will be locked and dismounted");
            }
            println!(
                "image: {} disk, {} data, {} B sectors",
                fmt_bytes(img.header.disk_size),
                fmt_bytes(img.footer.used_bytes),
                img.header.sector_size
            );
            for w in &check.warnings {
                println!("layout: {w}");
            }
            if let Some(p) = &plan {
                for (num, off, len) in &p.target_parts {
                    println!("  after restore: partition {num} at {off} size {}", fmt_bytes(*len));
                }
            }
            if !check.refusals.is_empty() {
                for r in &check.refusals {
                    eprintln!("refused: {r}");
                }
                return Err("target refused, nothing was written".into());
            }
            if !go {
                println!("EVERYTHING ON DISK {n} WILL BE OVERWRITTEN. Re-run with --yes to restore.");
                return Ok(());
            }
            // Restore log next to the image (DESIGN.md section 5).
            let log_path = PathBuf::from(format!("{}.restore.log", img_path.display()));
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_secs())
                .unwrap_or(0);
            use std::io::Write as _;
            writeln!(
                log,
                "[{unix}] restore {} -> disk {} ({} {} serial '{}', {} B, bus {}), args {:?}",
                img_path.display(), d.number, d.vendor, d.model, d.serial, d.size, d.bus_name(), rest
            )?;
            let t0 = Instant::now();
            let result = (|| -> Result<imgcore::RestoreReport, Box<dyn std::error::Error>> {
                let plan = plan.as_ref().ok_or("no layout plan")?;
                let dev = wincore::target::DiskTarget::open(&check)?;
                let mut aligned = imgcore::AlignedSink::new(dev, 8 << 20);
                let mut sink = imgcore::layout::RemapSink::new(&mut aligned, plan);
                let mut p = progress_printer("restore");
                let r = img.restore(
                    &mut sink,
                    &RestoreOptions {
                        zero_unallocated: flag(rest, "--zero-unallocated"),
                    },
                    &mut p,
                )?;
                drop(sink);
                aligned.into_device().close();
                Ok(r)
            })();
            match result {
                Ok(r) => {
                    let msg = format!(
                        "restored {} data + {} zeros to disk {n} in {}",
                        fmt_bytes(r.data_bytes),
                        fmt_bytes(r.zero_bytes),
                        fmt_dur(t0.elapsed().as_secs_f64())
                    );
                    writeln!(log, "[{unix}] OK: {msg}")?;
                    println!("{msg}");
                    if let (Some(g), Some(p)) = (grow, &plan) {
                        let off = p.target_parts.iter().find(|t| t.0 == g).map(|t| t.1).unwrap_or(0);
                        let line = match wincore::target::extend_partition(&check.disk, off) {
                            Ok(s) => s,
                            Err(s) => format!("restore is complete, but grow was skipped: {s}"),
                        };
                        writeln!(log, "[{unix}] grow: {line}")?;
                        println!("{line}");
                    }
                    Ok(())
                }
                Err(e) => {
                    let _ = writeln!(log, "[{unix}] FAILED: {e}");
                    Err(e)
                }
            }
        }
        "disks" => {
            if let Err(e) = wincore::disk::query_disk(0) {
                eprintln!("query_disk(0): {e}");
            }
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
                        "   #{} offset {:>14} len {:>12}  {} {}{}",
                        p.number,
                        p.offset,
                        fmt_bytes(p.len),
                        if p.type_guid.is_empty() { format!("type {:#04x}", p.mbr_type) } else { p.type_guid.clone() },
                        p.name,
                        ""
                    );
                }
            }
            Ok(())
        }
        "plan" | "backup" => {
            // cimg plan <disk#> [--no-vss]
            // cimg backup <disk#> <out.cimg> [--no-vss] [--preset ..] [--no-verify]
            let want = if cmd == "plan" { 1 } else { 2 };
            if pos.len() != want {
                return Err(USAGE.into());
            }
            let n: u32 = pos[0].parse()?;
            let disk = wincore::disk::query_disk(n)?;
            let popts = wincore::analyze::PlanOptions {
                snapshot: !flag(rest, "--no-vss"),
                ..Default::default()
            };
            eprintln!("planning disk {n} ({})...", if popts.snapshot { "VSS snapshot" } else { "live read" });
            let mut plan = wincore::analyze::plan_disk(&disk, &popts)?;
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
            if cmd == "plan" {
                return Ok(());
            }
            let out = PathBuf::from(pos[1]);
            let mut o = CreateOptions::default();
            o.sector_size = disk.sector_size;
            o.compression = match opt(rest, "--preset").unwrap_or("max") {
                "ultra" => Compression::ultra(),
                "max" => Compression::max(),
                "balanced" => Compression::balanced(),
                "fast" => Compression::fast(),
                other => return Err(format!("unknown preset '{other}'").into()),
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            o.meta_json = wincore::analyze::meta_json(&disk, &plan, &o.tool, now);
            let extents = std::mem::take(&mut plan.extents);
            // Move the source out; the snapshot set stays alive in `plan` until the image is done.
            let source = std::mem::replace(
                &mut plan.source,
                wincore::analyze::CompositeSource::empty(),
            );
            let t0 = Instant::now();
            let mut prog = progress_printer("backup");
            let s = create_image(Box::new(source), extents, &out, &o, &mut prog)?;
            println!(
                "image {}  ({} data -> {}, {:.2}x) in {}",
                out.display(),
                fmt_bytes(s.data_bytes),
                fmt_bytes(s.file_bytes),
                s.data_bytes as f64 / s.file_bytes.max(1) as f64,
                fmt_dur(t0.elapsed().as_secs_f64())
            );
            drop(plan); // deletes the VSS snapshots
            if !flag(rest, "--no-verify") {
                let img = Image::open(&out)?;
                let mut p = progress_printer("verify");
                img.verify(VerifyLevel::Full, true, &mut p)?;
                println!("verified: full check passed (read back uncached)");
            }
            Ok(())
        }
        "bitmap" => {
            // cimg bitmap <\\.\C: or volume/snapshot path>
            if pos.len() != 1 {
                return Err(USAGE.into());
            }
            let h = wincore::handle::open(pos[0], wincore::handle::GENERIC_READ, 0)?;
            let nd = wincore::ntfs::volume_data(&h)?;
            let runs = wincore::ntfs::used_cluster_runs(&h, nd.total_clusters)?;
            let used: u64 = runs.iter().map(|r| r.1).sum();
            println!(
                "cluster {} B, {} clusters, used {} ({}), {} runs",
                nd.bytes_per_cluster,
                nd.total_clusters,
                used,
                fmt_bytes(used * nd.bytes_per_cluster as u64),
                runs.len()
            );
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
            if let Some(why) = r.stopped_because {
                println!("scan stopped: {why}");
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// Layout plan for restoring `img` onto `target_size` bytes (identity when the size matches).
fn plan_for(
    img: &Image,
    target_size: u64,
    grow: Option<u32>,
) -> Result<imgcore::layout::LayoutPlan, imgcore::Error> {
    if target_size == img.header.disk_size && grow.is_none() {
        return Ok(imgcore::layout::LayoutPlan {
            target_size,
            regions: vec![imgcore::layout::Region { src: 0, len: target_size, dst: 0 }],
            overrides: Vec::new(),
            target_parts: Vec::new(),
            notes: vec!["same size as the source disk: exact copy".into()],
        });
    }
    let src = imgcore::layout::SourceLayout::parse(
        img.header.sector_size as u64,
        img.header.disk_size,
        &mut |o, l| img.read_disk_range(o, l),
    )?;
    if let Some(g) = grow {
        let p = src
            .parts
            .iter()
            .find(|p| p.number == g)
            .ok_or_else(|| imgcore::Error::Format(format!("no partition {g} in the image")))?;
        let boot = img.read_disk_range(p.offset, 512)?;
        if &boot[3..11] != b"NTFS    " {
            return Err(imgcore::Error::Format(format!("partition {g} is not NTFS; only NTFS can be grown")));
        }
    }
    let mut plan = src.plan_with(target_size, grow)?;
    let recovery = imgcore::layout::guid_bytes("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC");
    let moved_recovery = src.parts.iter().any(|p| {
        p.type_raw == recovery
            && plan.target_parts.iter().any(|t| t.0 == p.number && t.1 != p.offset)
    });
    if moved_recovery {
        plan.notes.push(
            "the recovery (WinRE) partition moves; WinRE re-registration after a move is not verified yet (check `reagentc /info` after booting)".into(),
        );
    }
    Ok(plan)
}

fn grow_opt(rest: &[String]) -> Result<Option<u32>, Box<dyn std::error::Error>> {
    match opt(rest, "--grow") {
        Some(v) => Ok(Some(v.parse().map_err(|_| "--grow wants a partition number")?)),
        None => Ok(None),
    }
}
