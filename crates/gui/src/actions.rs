//! What the buttons do: ask, then start a job. All disk work goes through `wincore::jobs`.

use super::*;
use crate::ask::{ask, Ask};

pub fn act_savedrv(hwnd: HWND) {
    let disk = if wincore::pe::is_winpe() {
        let Some(d) = selected_target() else { return };
        if !still_there(hwnd, &d) {
            return;
        }
        Some(d.number)
    } else {
        None
    };
    let Some(stick) = wincore::savedrivers::stick_roots().into_iter().next() else {
        error(hwnd, &format!("No rescue stick found (a drive with {} in its root). Plug in the rescue stick, then try again.", wincore::pe::MEDIA_MARKER));
        return;
    };
    let msg = match disk {
        Some(n) => format!(
            "Save the drivers that the Windows on disk {n} has for this PC's storage and network controllers to the rescue stick ({}drivers\\saved)?\n\n\
             Disk {n} is only read. The rescue environment loads these drivers when it starts, and \"Add drivers for this PC\" adds them to a restored Windows.",
            stick.display()
        ),
        None => format!(
            "Save this PC's storage and network drivers to the rescue stick ({}drivers\\saved\\{})?\n\n\
             Windows' own drivers are not copied (the rescue environment has them). With these on the stick the rescue environment sees this PC's \
             disks and network, and \"Add drivers for this PC\" can add them to a restored Windows.",
            stick.display(),
            std::env::var("COMPUTERNAME").unwrap_or_default()
        ),
    };
    if !ask(hwnd, &Ask { title: "Copy drivers to the rescue stick?", body: &msg, warnings: &[], yes: "Copy drivers", no: "Cancel", danger: false }) {
        return;
    }
    start_job(
        JobKind::SaveDrivers,
        "Copy drivers to the rescue stick",
        Box::new(move |ui| {
            let reports = match disk {
                Some(n) => wincore::savedrivers::save_from_disk(n, None)?,
                None => vec![wincore::savedrivers::save_this_pc(None)?],
            };
            let lines: Vec<String> = reports.iter().flat_map(|r| r.lines()).collect();
            for l in &lines {
                ui.message(l);
            }
            Ok(lines.join("\n"))
        }),
    );
}

const IMG_FILTER: &[(&str, &str)] = &[("Image Rescue backups (*.cimg)", "*.cimg"), ("All files", "*.*")];
const BACKUP_FILTER: &[(&str, &str)] =
    &[("Image Rescue backups (*.cimg)", "*.cimg"), ("Macrium Reflect backups (*.mrimg)", "*.mrimg"), ("All files", "*.*")];
pub fn act_backup(hwnd: HWND) {
    let Some(d) = selected_source() else { return };
    if !still_there(hwnd, &d) {
        return;
    }
    // Locked BitLocker partitions: ask for the recovery key first (rescue environment, or a
    // drive Windows did not unlock).
    if !dialogs::unlock_bitlocker(hwnd, d.number) {
        log_line("backup cancelled: a BitLocker partition is still locked");
        return;
    }
    let preset = chosen_preset();
    let names = ["Fast", "Balanced", "Maximum", "Ultra"];
    let want_mr = with_app(|a| combo_sel(a.c.format)).unwrap_or(0) == 1;
    let ext = if want_mr { "mrimg" } else { "cimg" };
    let mut filter = BACKUP_FILTER.to_vec();
    if want_mr {
        filter.swap(0, 1);
    }
    let suggested = format!("disk{}-{}.{ext}", d.number, date_stamp());
    let Some((mut out, kind)) = file_dialog_ex(hwnd, true, "Choose where to save the backup", &filter, ext, &suggested) else {
        return;
    };
    // Type "Macrium Reflect backups" chosen in the dialog: a prefilled name still ends in .cimg.
    let macrium_type = filter.get((kind as usize).wrapping_sub(1)).is_some_and(|f| f.1 == "*.mrimg");
    if macrium_type && !wincore::jobs::is_mrimg(&out) {
        out.set_extension("mrimg");
        if out.exists() && !confirm(hwnd, &format!("{} already exists. Replace it?", out.display())) {
            return;
        }
    }
    let mr = wincore::jobs::is_mrimg(&out);
    // Macrium has two levels: the Fast preset maps to Medium, the others to High.
    let mr_compression: u8 = if preset == 0 { 1 } else { 2 };
    let pe = wincore::pe::is_winpe();
    let check = wincore::jobs::check_backup_for(d.number, &out, mr_compression, !pe);
    if !check.refusals.is_empty() {
        error(hwnd, &format!("The backup cannot be saved there:\n\n{}", check.refusals.join("\n\n")));
        return;
    }
    let msg = format!(
        "{} {}, {}\n\nSave to: {}\nFile type: {}. Compression: {}.\n\nIn use on the disk: {}. Free at the destination: {}.\nCondition of the disk: {}.\n\n\
         The disk is only read{}. The backup is checked for damage afterwards.{}",
        d.vendor, d.model, fmt_bytes(d.size), out.display(),
        if mr { "Macrium Reflect (.mrimg)" } else { "Image Rescue (.cimg)" },
        if mr { if mr_compression == 1 { "Medium" } else { "High" } } else { names[preset.min(3)] },
        fmt_bytes(check.used),
        check.free.map(fmt_bytes).unwrap_or_else(|| "unknown".into()),
        match &check.health {
            wincore::damage::Health::Problems(_) => "it reports problems, see below".into(),
            h => h.text(),
        },
        if pe { "" } else { " (through a snapshot, so you can keep working)" },
        if out.exists() { " The older backup of this name is replaced only after that; until then both need space." } else { "" }
    );
    let warnings: Vec<String> = check.warnings.iter().map(|w| format!("WARNING: {w}")).collect();
    if !ask(hwnd, &Ask { title: &format!("Back up disk {}?", d.number), body: msg.trim(), warnings: &warnings, yes: "Back up", no: "Cancel", danger: false }) {
        return;
    }
    if !still_there(hwnd, &d) {
        return;
    }
    start_backup(d.number, out, wincore::jobs::Preset::ALL[preset.min(3)], mr_compression);
}

fn start_backup(n: u32, out: PathBuf, p: wincore::jobs::Preset, mr_compression: u8) {
    let pe = wincore::pe::is_winpe();
    start_job(
        JobKind::Backup,
        &format!("Back up disk {n} to {}", out.display()),
        Box::new(move |ui| {
            let o = wincore::jobs::BackupOptions { preset: p, snapshot: !pe, verify: true, mr_compression, damaged_limit: wincore::damage::LIMIT };
            let r = wincore::jobs::backup(n, &out, &o, ui)?;
            let mut s = format!(
                "Backup finished and checked: {} of data stored in {} ({:.2}x) in {}.\n{}",
                fmt_bytes(r.data_bytes),
                fmt_bytes(r.file_bytes),
                r.data_bytes as f64 / r.file_bytes.max(1) as f64,
                fmt_dur(r.seconds),
                out.display()
            );
            if let Some(l) = wincore::jobs::unreadable_line(&r.unreadable) {
                s.push_str(&format!("\n\nWARNING: {l}.\n{}\nThe whole list is in {}.backup.log.", r.damage.join("\n"), out.display()));
            } else if !r.damage.is_empty() {
                s.push_str(&format!("\n\nWARNING: {}", r.damage.join("\n")));
            }
            // Warnings that change what the image is (e.g. BitLocker stored decrypted) belong in the result box.
            for w in r.plan_lines.iter().filter(|l| l.starts_with("warning:") && (l.contains("BitLocker") || l.contains("power cut") || wincore::jobs::spoils_files(l))) {
                // Files in the backup may be damaged: the headline must not be a plain "Done".
                s.push_str(if wincore::jobs::spoils_files(w) { "\n\nWARNING: " } else { "\n\n" });
                s.push_str(w.trim_start_matches("warning: "));
            }
            Ok(s)
        }),
    );
}

pub fn act_usb(hwnd: HWND) {
    refresh_disks();
    // Only USB sticks/drives and memory cards (and test virtual disks) are offered.
    let disks = disks();
    let targets: Vec<(u32, String)> = {
        disks
            .iter()
            .filter(|r| [7, 12, 13, wincore::target::BUS_FILE_BACKED_VIRTUAL].contains(&r.info.bus_type))
            .map(|r| {
                let d = &r.info;
                (d.number, format!("Disk {} - {} {} [{}], {}", d.number, d.vendor, d.model, d.bus_name(), fmt_bytes(d.size)))
            })
            .collect()
    };
    if targets.is_empty() {
        info(hwnd, "No USB stick found. Plug one in, wait a moment and click this button again.");
        return;
    }
    let iso = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("ImageRescue-rescue.iso"))).filter(|p| p.is_file());
    let Some(prep) = dialogs::rescue_usb(hwnd, iso, targets) else {
        log_line("rescue USB cancelled; nothing was written");
        return;
    };
    let n = prep.check.disk.number;
    start_job(JobKind::Usb, &format!("Create rescue USB stick on disk {n}"), Box::new(move |ui| wincore::usb::write_usb(&prep, ui)));
}

pub fn act_repair(hwnd: HWND) {
    let Some(d) = selected_target() else { return };
    if !still_there(hwnd, &d) {
        return;
    }
    let Some(prep) = dialogs::repair_boot(hwnd, d.number) else {
        log_line("boot repair cancelled; nothing was written");
        return;
    };
    let n = d.number;
    start_job(JobKind::Repair, &format!("Rebuild boot files on disk {n}"), Box::new(move |ui| wincore::wim::repair_boot(&prep, ui)));
}

pub fn act_hw(hwnd: HWND) {
    let Some(d) = selected_target() else { return };
    if !still_there(hwnd, &d) {
        return;
    }
    open_hw(hwnd, d.number);
}

/// "Add drivers for this PC" for disk `n`.
pub fn open_hw(hwnd: HWND, n: u32) {
    let Some(prep) = dialogs::new_hardware(hwnd, n) else {
        log_line("prepare for new hardware cancelled; nothing was written");
        return;
    };
    start_job(JobKind::Repair, &format!("Add drivers for this PC to the Windows on disk {n}"), Box::new(move |ui| wincore::redeploy::prepare_for_hardware(&prep, ui)));
}

pub fn act_clone(hwnd: HWND) {
    let (Some(src), Some(dst)) = (selected_source(), selected_target()) else { return };
    if !still_there(hwnd, &src) || !still_there(hwnd, &dst) {
        return;
    }
    if !dialogs::unlock_bitlocker(hwnd, src.number) {
        log_line("clone cancelled: a BitLocker partition is still locked");
        return;
    }
    let (prep, snapshot, readback) = match dialogs::confirm_clone(hwnd, src.number, dst.number) {
        Some(dialogs::CloneChoice::Clone(p, s, r)) => (p, s, r),
        Some(dialogs::CloneChoice::Shrink) => {
            shrink_job(hwnd, wincore::shrink::ShrinkSource::Disk(src.number), dst.number);
            return;
        }
        None => {
            log_line("clone cancelled at the confirmation screen; nothing was written");
            return;
        }
    };
    let (s, n) = (src.number, prep.check.disk.number);
    start_job(
        JobKind::Clone,
        &format!("Clone disk {s} onto disk {n}"),
        Box::new(move |ui| {
            let r = wincore::jobs::clone_disk(&prep, snapshot, false, readback, ui)?;
            if !r.boot.problems.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let mut m = format!(
                "Clone finished: {} copied from disk {s} to disk {n} in {}.",
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            m.push_str(&readback_line(&r));
            if let Some(g) = r.grow {
                m.push_str(&format!("\nGrow: {g}"));
            }
            Ok(m)
        }),
    );
}

pub fn act_browse(hwnd: HWND, img: PathBuf) {
    let (size, data) = match wincore::jobs::open_image(&img) {
        Ok((i, _)) => (i.header.disk_size, i.footer.used_bytes),
        Err(e) => {
            error(hwnd, &format!("Cannot open {}:\n{e}", img.display()));
            return;
        }
    };
    let stem = img.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "image".into());
    let Some(out) = file_dialog(hwnd, true, "Choose where to put the temporary virtual disk", &[("Virtual disks (*.vhdx)", "*.vhdx")], "vhdx", &format!("{stem}-browse.vhdx"))
    else {
        return;
    };
    if out.exists() {
        error(hwnd, &format!("{} already exists. Choose another name.", out.display()));
        return;
    }
    let msg = format!(
        "{}\n\nTo view the files, the backup is unpacked into a new virtual disk file\n{}\n(a {} disk; the file grows to about {}, so that much free space is needed there), \
         then attached read-only and opened in Explorer. Copy out any files you need.\n\n\
         When done: \"Detach a virtual disk...\" (under \"Other tools\") and pick that file, then delete it. \
         The file can also be booted in Hyper-V (detach it first).",
        img.display(),
        out.display(),
        fmt_bytes(size),
        fmt_bytes(data)
    );
    if !ask(hwnd, &Ask { title: "View the files in this backup?", body: &msg, warnings: &[], yes: "Unpack and open", no: "Cancel", danger: false }) {
        return;
    }
    let pe = wincore::pe::is_winpe();
    start_job(
        JobKind::Browse,
        &format!("View files in {} (unpacked to {})", img.display(), out.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::export_vhdx(&img, &out, true, ui)?;
            if !pe {
                for c in &r.letters {
                    let _ = std::process::Command::new(windows_dir().join("explorer.exe")).arg(format!("{c}:\\")).spawn();
                }
            }
            let opened = format!(
                "The backup is open read-only as disk {}{}.\n\nClose it with \"Detach a virtual disk...\" under \"Other tools\" ({}) and delete the file when done.",
                r.disk,
                if r.letters.is_empty() { String::new() } else { format!(", volumes {}", r.letters.iter().map(|c| format!("{c}:")).collect::<Vec<_>>().join(" ")) },
                out.display()
            );
            Ok(opened + &damage_text(&r.damage))
        }),
    );
}

/// What a backup lacks since it was made, for a result.
fn damage_text(damage: &[String]) -> String {
    if damage.is_empty() { String::new() } else { format!("\n\nWARNING: {}", damage.join("\n")) }
}

pub fn act_import(hwnd: HWND, input: PathBuf) {
    let img = match imgcore::mrimg::MrImage::open(&input) {
        Ok(i) => i,
        Err(e) => {
            info(hwnd, &format!("This Macrium backup cannot be converted:\n\n{e}\n\nFallback: restore it with Macrium into a virtual disk, then back that disk up here (see MACRIUM-IMPORT.md in the kit)."));
            return;
        }
    };
    let preset = chosen_preset();
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "macrium".into());
    let Some(out) = file_dialog(hwnd, true, "Choose where to save the converted backup", IMG_FILTER, "cimg", &format!("{stem}.cimg")) else { return };
    let mut msg = format!("{}\n\n", wincore::jobs::mrimg_summary(&img).join("\n"));
    msg.push_str(&format!(
        "Output: {}\nNeeds up to {} of free space. The Macrium file is only read; every block is checked against its MD5, and the new file is checked for damage afterwards.",
        out.display(),
        fmt_bytes(img.stored_bytes())
    ));
    if !ask(hwnd, &Ask { title: "Convert this Macrium backup to .cimg?", body: &msg, warnings: &[], yes: "Convert", no: "Cancel", danger: false }) {
        return;
    }
    let p = wincore::jobs::Preset::ALL[preset.min(3)];
    start_job(
        JobKind::Import,
        &format!("Convert {} to {}", input.display(), out.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::import_mrimg(&input, &out, p, true, ui)?;
            Ok(format!(
                "Converted and checked: {} of data stored in {} ({:.2}x) in {}.\n{}",
                fmt_bytes(r.data_bytes),
                fmt_bytes(r.file_bytes),
                r.data_bytes as f64 / r.file_bytes.max(1) as f64,
                fmt_dur(r.seconds),
                out.display()
            ))
        }),
    );
}

pub fn act_verify(img: PathBuf) {
    start_job(
        JobKind::Verify,
        &format!("Check {} for damage", img.display()),
        Box::new(move |ui| {
            if wincore::jobs::is_mrimg(&img) {
                let m = imgcore::mrimg::MrImage::open(&img).map_err(|e| format!("cannot open the image: {e}"))?;
                wincore::jobs::verify_mrimg(&m, ui)?;
            } else {
                wincore::jobs::verify(&img, ui)?;
                let damage = wincore::jobs::recorded_damage(&wincore::jobs::open_image(&img)?.0);
                if !damage.is_empty() {
                    return Ok(format!("The file is as it was written: {}{}", img.display(), damage_text(&damage)));
                }
            }
            Ok(format!("No damage found: {}", img.display()))
        }),
    );
}

/// Restore / clone onto a disk smaller than the source's layout: shows the shrink plan and runs it.
pub fn shrink_job(hwnd: HWND, src: wincore::shrink::ShrinkSource, n: u32) {
    let clone = matches!(src, wincore::shrink::ShrinkSource::Disk(_));
    let what = match &src {
        wincore::shrink::ShrinkSource::Disk(s) => format!("Clone disk {s}"),
        wincore::shrink::ShrinkSource::Image(p) | wincore::shrink::ShrinkSource::Mrimg(p) => format!("Restore {}", p.display()),
    };
    let Some((prep, readback)) = dialogs::shrink_restore(hwnd, src, n) else {
        log_line(&format!("{} cancelled at the confirmation screen; nothing was written", if clone { "clone" } else { "restore" }));
        return;
    };
    start_job(
        if clone { JobKind::Clone } else { JobKind::Restore },
        &format!("{what} onto disk {n} (made smaller to fit)"),
        Box::new(move |ui| {
            let (r, msg) = wincore::shrink::restore_shrink(&prep, readback, ui)?;
            if !r.boot.problems.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let msg = msg[..1].to_uppercase() + &msg[1..];
            let mut s = format!(
                "{} finished: {} written to disk {n} in {}.\n{msg}.",
                if clone { "Clone" } else { "Restore" },
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            if let Some(g) = &r.grow {
                s.push_str(&format!("\nGrow: {g}"));
            }
            s.push_str(&readback_line(&r));
            Ok(s)
        }),
    );
}

pub fn act_restore(hwnd: HWND) {
    let Some(d) = selected_target() else { return };
    if !still_there(hwnd, &d) {
        return;
    }
    // The image chosen on the page; none yet (or its drive was unplugged): ask now.
    let chosen = with_app(|a| a.image.as_ref().map(|e| e.path.clone())).flatten().filter(|p| p.is_file());
    let Some(img) = chosen.or_else(|| choose_image(hwnd)) else { return };
    if img.extension().is_some_and(|e| e.eq_ignore_ascii_case("mrimg")) {
        // Macrium image: written straight onto the disk, no conversion to .cimg.
        let src = wincore::shrink::ShrinkSource::Mrimg(img.clone());
        if wincore::shrink::needs_shrink_src(&src, d.number) {
            shrink_job(hwnd, src, d.number);
            return;
        }
        let Some((prep, verify_first, readback)) = dialogs::confirm_mrimg_restore(hwnd, &img, d.number) else {
            log_line("restore cancelled at the confirmation screen; nothing was written");
            return;
        };
        let n = d.number;
        start_job(
            JobKind::Restore,
            &format!("Restore {} onto disk {n}", img.display()),
            Box::new(move |ui| {
                let r = wincore::jobs::restore_mrimg(&prep, verify_first, false, readback, ui)?;
                if !r.boot.problems.is_empty() {
                    *HW_OFFER.lock().unwrap() = Some(n);
                }
                let mut s = format!("Restore finished: {} restored to disk {n} in {}.", fmt_bytes(r.data_bytes + r.zero_bytes), fmt_dur(r.seconds));
                s.push_str(&readback_line(&r));
                if let Some(g) = r.grow {
                    s.push_str(&format!("\nGrow: {g}"));
                }
                Ok(s)
            }),
        );
        return;
    }
    if wincore::shrink::needs_shrink(&img, d.number) {
        // The layout does not fit: offer shrink on restore instead of a refused summary.
        shrink_job(hwnd, wincore::shrink::ShrinkSource::Image(img), d.number);
        return;
    }
    let Some((prep, verify_first, readback)) = dialogs::confirm_restore(hwnd, &img, d.number) else {
        log_line("restore cancelled at the confirmation screen; nothing was written");
        return;
    };
    let n = d.number;
    start_job(
        JobKind::Restore,
        &format!("Restore {} onto disk {n}", img.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::restore_to_disk(&prep, verify_first, false, readback, ui)?;
            if !r.boot.problems.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let mut s = format!(
                "Restore finished: {} restored to disk {n} in {}.",
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            if let Some(g) = &r.grow {
                s.push_str(&format!("\nGrow: {g}"));
            }
            s.push_str(&readback_line(&r));
            s.push_str(&format!("\nA log was written to {}.restore.log", prep.image_path.display()));
            Ok(s)
        }),
    );
}

pub fn act_apply(hwnd: HWND) {
    let Some(d) = selected_target() else { return };
    if !still_there(hwnd, &d) {
        return;
    }
    let Some(prep) = dialogs::apply_wim(hwnd, d.number) else {
        log_line("Windows installation cancelled at the confirmation screen; nothing was written");
        return;
    };
    let n = d.number;
    start_job(
        JobKind::Apply,
        &format!("Install Windows from {} (number {}) on disk {n}", prep.wim.display(), prep.image.index),
        Box::new(move |ui| wincore::wim::apply_to_disk(&prep, ui)),
    );
}

pub fn act_newvhd(hwnd: HWND) {
    let Some(n) = dialogs::new_test_disk(hwnd) else { return };
    refresh_disks();
    set_page(Page::Restore);
    select_target(n);
}

pub fn act_detach(hwnd: HWND) {
    let Some(p) = file_dialog(hwnd, false, "Choose the virtual disk to detach", &[("Virtual disks (*.vhdx)", "*.vhdx")], "vhdx", "") else { return };
    match wincore::vhd::detach(&p) {
        Ok(()) => {
            log_line(&format!("detached {}", p.display()));
            refresh_disks();
            info(hwnd, &format!("Detached {}.\nIt can now be used by a Hyper-V virtual machine.", p.display()));
        }
        Err(e) => error(hwnd, &format!("Could not detach {}:\n{e}", p.display())),
    }
}

/// Question for stopping a running job: title, what happens, button.
pub fn stop_question(kind: JobKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        JobKind::Usb => (
            "Stop writing the rescue USB stick?",
            "While the rescue media is still being built, nothing has been written to the stick yet. Once writing has started, the stick is left incomplete until it is written again.",
            "Stop",
        ),
        JobKind::Clone => ("Stop the clone?", "The target disk will be left incomplete and unusable until it is cloned or restored again.", "Stop the clone"),
        JobKind::Restore => (
            "Stop the restore?",
            "The target disk will be left incomplete and unusable until it is restored again. Starting the same restore again continues where it stopped.",
            "Stop the restore",
        ),
        JobKind::Rescue => ("Stop building the rescue ISO?", "The unfinished file is not usable.", "Stop"),
        JobKind::Apply => ("Stop installing Windows?", "The target disk will be left incomplete and will not boot.", "Stop"),
        JobKind::Repair => ("Stop this task?", "The disk's boot files or drivers may be left incomplete. Run the task again before starting from that disk.", "Stop"),
        JobKind::Import => ("Stop the conversion?", "The unfinished file is deleted; if it is complete and only being checked, it stays, with a name that ends in .partial. The Macrium file is not changed.", "Stop"),
        JobKind::Backup => ("Stop the backup?", "The unfinished file is deleted; if it is complete and only being checked, it stays, with a name that ends in .partial. The disk itself is not affected.", "Stop the backup"),
        JobKind::Browse => ("Stop unpacking the backup?", "The unfinished virtual disk file is not usable.", "Stop"),
        JobKind::SaveDrivers => ("Stop copying the drivers?", "The rescue stick keeps the drivers copied so far.", "Stop"),
        JobKind::Verify => ("Stop checking the backup?", "Nothing is changed. Whether the backup is damaged stays unknown until a check runs to its end.", "Stop"),
        JobKind::Drivers => ("Please wait", "This task cannot be interrupted; it finishes on its own.", "OK"),
    }
}

pub fn act_cancel(hwnd: HWND) {
    let Some(kind) = with_app(|a| a.job.as_ref().map(|j| j.kind)).flatten() else { return };
    if !can_stop(kind) {
        return;
    }
    // Everything healthy is saved: finishing is better than throwing it away.
    if let Some((st, d)) = trying_damaged() {
        let body = format!(
            "{:.2}% of the data is saved; only damaged areas of the disk are left.\n\n\"Finish now\" completes the job with what is saved and tells you which files are damaged.",
            wincore::damage::percent(st.saved, st.total)
        );
        match ask::ask3(hwnd, &Ask { title: "Finish with what is saved?", body: &body, warnings: &[], yes: "Finish now", no: "Give up the job...", danger: false }) {
            Some(true) => {
                d.finish.store(true, Ordering::Relaxed);
                log_line("finishing with what is saved");
                return;
            }
            Some(false) => {}
            None => return,
        }
    }
    let (title, body, yes) = stop_question(kind);
    if ask::ask_stop(hwnd, &Ask { title, body, warnings: &[], yes, no: "Keep running", danger: true }) {
        with_app(|a| {
            if let Some(j) = &a.job {
                // The same job: the question goes away when its job ends (`dismiss_stop`).
                j.cancel.store(true, Ordering::Relaxed);
                append_line(a.c.log, "cancelling...");
                set_text(a.c.detail, "Stopping...");
            }
        });
    }
}

pub fn act_tool(hwnd: HWND) {
    if wincore::pe::is_winpe() {
        let r = std::process::Command::new(windows_dir().join("System32\\cmd.exe")).args(["/c", "start", "Command prompt", "cmd.exe", "/k", "cd /d X:\\"]).spawn();
        if let Err(e) = r {
            error(hwnd, &format!("Cannot start the command prompt: {e}"));
        }
        return;
    }
    let Some(opts) = dialogs::rescue_iso(hwnd) else { return };
    start_job(
        JobKind::Rescue,
        &format!("Create rescue ISO {}", opts.out.display()),
        Box::new(move |ui| {
            let r = wincore::rescue::build_iso(&opts, ui)?;
            Ok(format!(
                "Rescue ISO created: {} ({}) in {}.\n\n{}\n\nWrite it to a USB stick with \"Create or update rescue USB...\".",
                opts.out.display(),
                fmt_bytes(r.iso_bytes),
                fmt_dur(r.seconds),
                r.summary.join("\n")
            ))
        }),
    );
}

pub fn start_driver_load() {
    start_job(
        JobKind::Drivers,
        "Loading drivers from the drivers folder (if any)",
        Box::new(|ui| {
            let lines = wincore::pe::load_drivers();
            for l in &lines {
                ui.message(l);
            }
            Ok(format!("{} driver(s) processed", lines.len()))
        }),
    );
}

/// Programs are started by full path: this one runs as administrator, and its own folder is searched first.
fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map_or_else(|| "C:\\Windows".into(), PathBuf::from)
}

pub fn date_stamp() -> String {
    let st = unsafe {
        let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    format!("{:04}{:02}{:02}-{:02}{:02}", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute)
}

/// Result-box line for a restore/clone read-back.
pub fn readback_line(r: &wincore::jobs::RestoreOutcome) -> String {
    r.delta.map(|d| format!("\nOnly what differed was written ({}).", wincore::jobs::delta_result(d))).unwrap_or_default()
        + &(match r.readback {
        Some(c) => format!("\nRead back from the disk and compared: {} identical.", fmt_bytes(c)),
        None => "\n(The disk was not read back.)".to_string(),
    })
    + &r.bootrefs.as_ref().map(|b| format!("\nBoot entries: {b}")).unwrap_or_default()
    // Files in use during a clone; rescue environment: may the restored Windows fail to start on this PC?
    + &r.warnings().iter().map(|l| format!("\n\nWARNING: {l}")).collect::<String>()
}
