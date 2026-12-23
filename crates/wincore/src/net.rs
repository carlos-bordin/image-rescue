//! Network folders (SMB shares) as drive letters, so backups can be written to and restored
//! from a NAS or another PC, in the rescue environment too (Macrium's "map network drive").
//! Native WNet calls only (no `net use`, no PowerShell): works in WinPE, where `wpeinit` starts
//! the network at boot when the network adapter has a driver.

use crate::handle::wide;
use std::io;
use windows_sys::Win32::NetworkManagement::WNet::*;
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

const DRIVE_REMOTE: u32 = 4;

/// Network drives of this session: `("Z:", "\\server\share")`.
pub fn mapped_drives() -> Vec<(String, String)> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i as u8) as char);
        if unsafe { GetDriveTypeW(wide(&format!("{letter}\\")).as_ptr()) } != DRIVE_REMOTE {
            continue;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let r = unsafe { WNetGetConnectionW(wide(&letter).as_ptr(), buf.as_mut_ptr(), &mut len) };
        let remote = if r == 0 {
            String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)])
        } else {
            "(disconnected)".into()
        };
        out.push((letter, remote));
    }
    out
}

/// Drive letters not in use, from Z: downwards (network drives conventionally sit at the end).
pub fn free_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (b'D'..=b'Z').rev().filter(|c| mask & (1 << (c - b'A')) == 0).map(|c| c as char).collect()
}

/// `\\server\share[\path]` with a non-empty server and share name.
pub fn valid_unc(unc: &str) -> bool {
    let Some(rest) = unc.strip_prefix(r"\\") else { return false };
    let mut parts = rest.split('\\');
    let server = parts.next().unwrap_or("");
    let share = parts.next().unwrap_or("");
    !server.is_empty() && !share.is_empty() && !unc.contains('/')
}

/// Connects `unc` as drive `letter` (first free one from Z: when None) with optional
/// credentials (`user` may be `DOMAIN\user`, `server\user` or `user@domain`). Not
/// remembered across logons. Returns the drive, e.g. "Z:".
pub fn map(unc: &str, user: Option<&str>, password: Option<&str>, letter: Option<char>) -> Result<String, String> {
    let unc = unc.trim().replace('/', "\\");
    let unc = unc.trim_end_matches('\\');
    if !valid_unc(unc) {
        return Err(format!(r"'{unc}' is not a network folder; write it as \\server\share (or \\192.168.1.10\share)"));
    }
    if let Some((l, _)) = mapped_drives().into_iter().find(|(_, r)| r.eq_ignore_ascii_case(unc)) {
        return Ok(l);
    }
    let letter = match letter {
        Some(c) => c.to_ascii_uppercase(),
        None => *free_letters().first().ok_or("no free drive letter")?,
    };
    if !free_letters().contains(&letter) {
        return Err(format!("drive letter {letter}: is already in use"));
    }
    let local = format!("{letter}:");
    let mut lw = wide(&local);
    let mut rw = wide(unc);
    let res = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpLocalName: lw.as_mut_ptr(),
        lpRemoteName: rw.as_mut_ptr(),
        ..Default::default()
    };
    let user = user.map(str::trim).filter(|u| !u.is_empty());
    let uw = user.map(wide);
    let pw = password.map(wide);
    let call = || unsafe {
        WNetAddConnection2W(
            &res,
            pw.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            uw.as_ref().map_or(std::ptr::null(), |u| u.as_ptr()),
            CONNECT_TEMPORARY,
        )
    };
    let mut r = call();
    // In the rescue environment the network may not be up yet (wpeinit started it in the
    // background, or a driver was loaded later): start it and try once more.
    if matches!(r, 53 | 1231 | 1222) && crate::pe::is_winpe() {
        let _ = crate::trace::output(crate::quiet(&mut std::process::Command::new(crate::system32("wpeutil.exe"))).arg("InitializeNetwork"));
        let _ = crate::trace::output(crate::quiet(&mut std::process::Command::new(crate::system32("wpeutil.exe"))).arg("WaitForNetwork"));
        r = call();
    }
    crate::trace::line("net", &format!("connect {unc} as {local} code={r}"));
    if r == 0 {
        return Ok(local);
    }
    let os = io::Error::from_raw_os_error(r as i32);
    let hint = match r {
        53 | 1231 | 1222 => {
            if crate::pe::is_winpe() {
                " (server not reachable: is the network cable in, and does the rescue media have this PC's network driver? Put it in the drivers folder of the stick, or rebuild the media on this PC)"
            } else {
                " (server not reachable: check the name or use its IP address)"
            }
        }
        67 => " (unknown server name, or the server has no share with that name)",
        86 | 1326 => " (wrong user name or password)",
        1219 => " (this PC is already connected to that server with another user name; disconnect that first)",
        5 => " (access denied for this user)",
        _ => "",
    };
    Err(format!("connecting {unc} failed: {os}{hint}"))
}

/// True when `unc` (`\\\\server\\share...`) names this PC (localhost, a loopback address or its
/// own computer name): such a share can sit on a local disk.
pub fn is_this_pc(unc: &str) -> bool {
    let server = unc.trim_start_matches('\\').split('\\').next().unwrap_or("").to_ascii_lowercase();
    let server = server.trim_end_matches('.');
    let me = std::env::var("COMPUTERNAME").unwrap_or_default().to_ascii_lowercase();
    server == "localhost"
        || server.starts_with("127.")
        || server == "::1"
        || server == "[::1]"
        || server.contains("0--1.ipv6-literal")
        || (!me.is_empty() && (server == me || server.starts_with(&format!("{me}."))))
}

/// Disconnects network drive `drive` ("Z:" or "Z").
pub fn unmap(drive: &str) -> Result<(), String> {
    let d = drive.trim().trim_end_matches('\\');
    let d = if d.len() == 1 { format!("{d}:") } else { d.to_string() };
    let r = unsafe { WNetCancelConnection2W(wide(&d).as_ptr(), 0, 1) };
    if r == 0 {
        Ok(())
    } else {
        Err(format!("disconnecting {d} failed: {}", io::Error::from_raw_os_error(r as i32)))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unc() {
        assert!(super::valid_unc(r"\\nas\backups"));
        assert!(super::valid_unc(r"\\192.168.1.10\b\pc1"));
        assert!(!super::valid_unc(r"\\nas"));
        assert!(!super::valid_unc(r"\\nas\"));
        assert!(!super::valid_unc(r"C:\x"));
        assert!(super::is_this_pc(r"\\127.0.0.1\C$"));
        assert!(super::is_this_pc(r"\\LOCALHOST\d"));
        assert!(!super::is_this_pc(r"\\nas\backups"));
    }
}
