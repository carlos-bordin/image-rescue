//! Windows-specific layer: physical disks, volumes, NTFS queries, snapshots.
#![cfg(windows)]

pub mod analyze;
pub mod bitlocker;
pub mod bootfix;
pub mod damage;
pub mod disk;
pub mod diskview;
pub mod handle;
pub mod harvest;
pub mod images;
pub mod jobs;
pub mod mrout;
pub mod ntfs;
pub mod pe;
pub mod net;
pub mod redeploy;
pub mod regf;
pub mod savedrivers;
pub mod secboot;
pub mod rescue;
pub mod shrink;
pub mod target;
pub mod volume;
pub mod vhd;
pub mod vss;
pub mod usb;
pub mod wim;
pub mod wininfo;


/// No console window for a helper program (DISM, format, reg, bcdboot...) started from the
/// GUI; output is still captured.
pub(crate) fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}
