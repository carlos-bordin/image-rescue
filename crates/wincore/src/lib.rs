//! Windows-specific layer: physical disks, volumes, NTFS queries, snapshots.
#![cfg(windows)]

pub mod analyze;
pub mod disk;
pub mod handle;
pub mod jobs;
pub mod ntfs;
pub mod pe;
pub mod redeploy;
pub mod rescue;
pub mod target;
pub mod volume;
pub mod vhd;
pub mod vss;
pub mod usb;
pub mod wim;

