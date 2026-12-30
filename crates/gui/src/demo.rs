//! Made-up disks, images and job states, to look at the screens without administrator rights
//! or real disks (`cargo build -p gui --features demo`). Never part of a normal build.
//! `IR_DEMO=<page>`: backup, restore, images, clone, repair, install, media, tools, running,
//! damaged, done, failed, ask. `IR_PE=1` shows the pages of the rescue environment.
//! Dialogs read real disks and need administrator rights: `IR_DEMO=dlg-<name>` with `IR_DISK`
//! (number of a scratch virtual disk), `IR_DISK2` and `IR_IMAGE`. Their result is thrown away.

use super::*;
use wincore::disk::{Partition, Style};
use wincore::diskview::{describe, PartKind};

const G: u64 = 1 << 30;
const M: u64 = 1 << 20;

fn disk(number: u32, size: u64, model: &str, serial: &str, bus: u32, parts: &[(u64, PartKind, Option<char>, &str, u64, &str)]) -> DiskRow {
    let mut at = M;
    let mut partitions = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        partitions.push(Partition { number: i as u32 + 1, offset: at, len: p.0, type_guid: String::new(), mbr_type: 7, name: String::new() });
        at += p.0;
    }
    let info = DiskInfo { number, size, sector_size: 512, style: Style::Gpt, vendor: String::new(), model: model.into(), serial: serial.into(), bus_type: bus, removable: false, partitions, table_error: None };
    let mut views = describe(&info, &[]);
    for (v, p) in views.iter_mut().zip(parts) {
        v.kind = p.1;
        v.letter = p.2;
        v.label = p.3.into();
        v.fs = "NTFS".into();
        v.used = (p.4 > 0).then_some(p.4);
        v.windows = p.5.into();
    }
    DiskRow { info, parts: views, status: String::new(), restorable: false, system: false }
}

pub fn disks() -> Vec<DiskRow> {
    use PartKind::*;
    let win = "Windows 11 Pro 24H2 (build 26100.2894), computer OFFICE-PC";
    let mut a = disk(
        0,
        954 * G,
        "Samsung SSD 990 PRO 1TB",
        "S6Z1NJ0W",
        17,
        &[(200 * M, System, None, "", 32 * M, ""), (16 * M, Reserved, None, "", 0, ""), (700 * G, Data, Some('C'), "Windows", 412 * G, ""), (200 * G, Data, Some('D'), "Data", 90 * G, ""), (900 * M, Recovery, None, "", 700 * M, "")],
    );
    a.status = "In use: running Windows, running program, system (boot) partition".into();
    a.system = true;
    let mut b = disk(1, 477 * G, "ADATA SM2P41C3Q", "0000_1234", 17, &[(512 * M, System, None, "", 30 * M, ""), (163 * G, Data, Some('E'), "", 92 * G, win), (948 * M, Recovery, None, "", 800 * M, "")]);
    b.status = "Real disk, needs the rescue USB stick".into();
    let mut c = disk(2, 64 * G, "Msft Virtual Disk", "", wincore::target::BUS_FILE_BACKED_VIRTUAL, &[]);
    c.status = "Virtual disk, can be overwritten".into();
    c.restorable = true;
    let mut d = disk(3, 58 * G, "SanDisk Ultra USB 3.0", "4C5300", 7, &[(2 * G, Data, Some('F'), "RESCUE", G, ""), (56 * G, Data, Some('G'), "Images", 40 * G, "")]);
    d.status = "In use: rescue media".into();
    if std::env::var_os("IR_PE").is_some() {
        // Started from the stick: only that one is in use.
        for r in [&mut a, &mut b] {
            (r.status, r.restorable, r.system) = ("Can be overwritten".into(), true, false);
        }
    }
    vec![a, b, c, d]
}

pub fn images() -> Vec<ImageEntry> {
    let e = |p: &str, t: u64, s: &str, w: &str, b: u64| ImageEntry { path: p.into(), mrimg: p.ends_with("mrimg"), file_bytes: b, taken_unix: t, source: s.into(), windows: w.into(), note: String::new(), problem: String::new() };
    vec![
        e("G:\\Images\\disk1-20261214-2007.cimg", 1797289666, "ADATA SM2P41C3Q (476.94 GiB)", "Windows 11 Pro 24H2 (build 26100.2894), computer OFFICE-PC", 58 * G),
        e("G:\\Images\\office-00-00.mrimg", 1797206400, "ADATA SM2P41C3Q (476.94 GiB), Macrium Reflect 8.0.6353", "", 61 * G),
    ]
}

pub fn show(hwnd: HWND) {
    let what = std::env::var("IR_DEMO").unwrap_or_default();
    let page = match what.as_str() {
        "restore" => Page::Restore,
        "images" => Page::Images,
        "clone" => Page::Clone,
        "install" => Page::Install,
        "repair" => Page::Repair,
        "media" => Page::Media,
        "tools" => Page::Tools,
        _ => Page::Backup,
    };
    set_page(page);
    if what == "restore" {
        set_image(images().remove(0));
        select_target(2);
    }
    if what == "clone" {
        select_target(2);
    }
    if let Some(name) = what.strip_prefix("dlg-") {
        dialog(hwnd, name);
    }
    if what == "ask" {
        let w = ["WARNING: the image is saved on the disk that is being backed up; if that disk fails, the image is lost too".to_string()];
        ask(hwnd, &Ask {
            title: "Back up disk 1?",
            body: "ADATA SM2P41C3Q, 476.94 GiB\n\nSave to: G:\\Images\\disk1-20261214-2007.cimg\nFile type: Image Rescue (.cimg). Compression: Maximum.\n\nIn use on the disk: 93.31 GiB. Free at the destination: 212.00 GiB.\n\nThe disk is only read (a VSS snapshot is used for NTFS volumes). The backup is checked for damage afterwards.",
            warnings: &w,
            yes: "Back up",
            no: "Cancel",
            danger: false,
        });
    }
    if what == "damaged" {
        start_job(JobKind::Backup, "Back up disk 1 to G:\\Images\\disk1-20261214-2007.cimg", Box::new(damaged_job));
    }
    if matches!(what.as_str(), "running" | "done" | "failed") {
        let end = what.clone();
        start_job(
            JobKind::Backup,
            "Back up disk 1 to G:\\Images\\disk1-20261214-2007.cimg",
            Box::new(move |ui| {
                for l in ["planning disk 1 (VSS snapshot)...", "partition 1 FAT32 512.00 MiB: stored 30.10 MiB, excluded 0.00 B", "partition 2 NTFS 163.39 GiB: stored 92.15 GiB, excluded 36.46 GiB"] {
                    ui.message(l);
                }
                ui.progress(Stage::Backup, 0, 93 * G);
                std::thread::sleep(std::time::Duration::from_millis(400));
                ui.progress(Stage::Backup, 39 * G, 93 * G);
                match end.as_str() {
                    "running" => {
                        std::thread::sleep(std::time::Duration::from_secs(60));
                        Err("demo".into())
                    }
                    "failed" => Err("read error on disk 1 at 41875931136: the device is not ready (os error 21)".into()),
                    _ => Ok("Backup finished and checked: 93.31 GiB of data stored in 58.20 GiB (1.60x) in 00:44:22.\nG:\\Images\\disk1-20261214-2007.cimg".into()),
                }
            }),
        );
    }
}

/// Shows one dialog. Nothing is written, whatever is clicked in it (except "Create and attach").
fn dialog(hwnd: HWND, name: &str) {
    let var = |n: &str| std::env::var(n).unwrap_or_default();
    let num = |n: &str| var(n).parse::<u32>().unwrap_or(u32::MAX - 1);
    let (disk, image) = (num("IR_DISK"), PathBuf::from(var("IR_IMAGE")));
    match name {
        "restore" => drop(dialogs::confirm_restore(hwnd, &image, disk)),
        "clone" => drop(dialogs::confirm_clone(hwnd, num("IR_DISK2"), disk)),
        "shrink" => drop(dialogs::shrink_restore(hwnd, wincore::shrink::ShrinkSource::Image(image), disk)),
        "install" => drop(dialogs::apply_wim(hwnd, disk)),
        "repair" => drop(dialogs::repair_boot(hwnd, disk)),
        "drivers" => drop(dialogs::new_hardware(hwnd, disk)),
        "usb" => drop(dialogs::rescue_usb(hwnd, None, vec![(disk, format!("Disk {disk}"))])),
        "iso" => drop(dialogs::rescue_iso(hwnd)),
        "newvhd" => drop(dialogs::new_test_disk(hwnd)),
        "network" => dialogs::network_folder(hwnd),
        "pick" => drop(dialogs::pick_image(hwnd, "Choose the backup to restore")),
        _ => {}
    }
}

/// A made-up disk with a damaged area, read for real.
struct Sick;
impl imgcore::BlockSource for Sick {
    fn size(&self) -> u64 {
        8 * G
    }
    fn read_at(&mut self, at: u64, b: &mut [u8]) -> std::io::Result<()> {
        if at < 5 * G + 40 * M && at + b.len() as u64 > 5 * G {
            std::thread::sleep(std::time::Duration::from_millis(20));
            return Err(std::io::Error::from_raw_os_error(23));
        }
        std::thread::sleep(std::time::Duration::from_micros(300));
        Ok(())
    }
}

fn damaged_job(ui: &GuiUi) -> Result<String, String> {
    use imgcore::ntfsmap::{Hit, Kind, Report};
    let d = Arc::new(imgcore::Damage::new(4096, wincore::damage::LIMIT));
    let cancel = ui.cancel_flag();
    let (r, _) = wincore::damage::watched(&d, ui, || {
        imgcore::damaged::read_ranges(&mut Sick, &[(0, 8 * G)], 1 << 20, Some(&d), &mut |at, _| {
            ui.progress(Stage::Backup, at, 8 * G);
            if cancel.load(Ordering::Relaxed) { Err(std::io::ErrorKind::Interrupted.into()) } else { Ok(()) }
        })
    });
    r.map_err(|e| e.to_string())?;
    for i in 0..20 {
        ui.progress(Stage::Verify, i * 400 * M, 8 * G);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let hit = |kind, path: &str| Hit { kind, path: path.into(), lost: 8 * M };
    let found = [wincore::damage::PartDamage {
        partition: 3,
        fs: "NTFS".into(),
        lost: 40 * M,
        report: Some(Report { hits: vec![hit(Kind::Windows, "Windows\\System32\\d3d11.dll"), hit(Kind::File, "Users\\Anna\\Pictures\\2023\\IMG_2041.jpg"), hit(Kind::File, "Users\\Anna\\Videos\\holiday.mp4")], lost_records: 0, elsewhere: 16 * M }),
        more: 0,
    }];
    Ok(format!(
        "Backup finished and checked: 93.31 GiB of data stored in 58.20 GiB (1.60x) in 00:44:22.\nG:\\Images\\disk1-20261214-2007.cimg\n\nWARNING: {}.\n{}",
        wincore::jobs::unreadable_line(&d.lost()).unwrap_or_default(),
        wincore::damage::lines(&found, 10).join("\n")
    ))
}
