//! Read-only parser for registry hive files ("regf"), just enough to read a few values of an
//! offline Windows (its `SYSTEM` / `SOFTWARE` hives) without `reg load`: no privilege games,
//! no hive left loaded, works on read-only VSS snapshots. Cells are read on demand, so a
//! 100 MB SOFTWARE hive costs a few dozen small reads.
//!
//! Layout used (offsets inside a cell, after its i32 size): base block 4096 bytes with "regf"
//! and the root key cell offset at 0x24; cell offsets are relative to 4096. Key ("nk"):
//! flags u16 @2 (0x20 = ASCII name), subkey count u32 @0x14, subkey list @0x1C, value count
//! @0x24, value list @0x28, name length u16 @0x48, name @0x4C. Subkey lists "lf"/"lh"
//! (offset+hash pairs), "li" (offsets), "ri" (offsets of lists). Value ("vk"): name length
//! @2, data size @4 (top bit = data inline in the offset field), data offset @8, type @0x0C,
//! flags @0x10 (1 = ASCII name), name @0x14. Big data ("db") is not needed and not read.
//! Values still only in the hive's .LOG files (not yet flushed) are not seen.

use std::fs::File;
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

pub struct Hive {
    f: File,
    root: u32,
}

const MAX_CELL: usize = 1 << 20;

fn u16_at(b: &[u8], o: usize) -> io::Result<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or_else(bad)
}
fn u32_at(b: &[u8], o: usize) -> io::Result<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(bad)
}
fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "damaged registry hive")
}

fn name_of(raw: &[u8], ascii: bool) -> String {
    if ascii {
        raw.iter().map(|&c| c as char).collect()
    } else {
        let w: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&w)
    }
}

impl Hive {
    /// Opens a hive file for reading (backup semantics: works on snapshot devices and with
    /// SeBackupPrivilege). A hive in use by a running Windows is locked and fails to open.
    pub fn open(path: &Path) -> io::Result<Hive> {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut b = [0u8; 0x30];
        read_exact_at(&f, &mut b, 0)?;
        if &b[0..4] != b"regf" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a registry hive"));
        }
        let root = u32_at(&b, 0x24)?;
        Ok(Hive { f, root })
    }

    fn cell(&self, off: u32) -> io::Result<Vec<u8>> {
        let pos = 4096 + off as u64;
        let mut h = [0u8; 4];
        read_exact_at(&self.f, &mut h, pos)?;
        let size = i32::from_le_bytes(h);
        if size >= 0 {
            return Err(bad()); // free cell
        }
        let len = (size.unsigned_abs() as usize).checked_sub(4).ok_or_else(bad)?;
        if len > MAX_CELL {
            return Err(bad());
        }
        let mut b = vec![0u8; len];
        read_exact_at(&self.f, &mut b, pos + 4)?;
        Ok(b)
    }

    fn key_name(&self, nk: &[u8]) -> io::Result<String> {
        if nk.get(0..2) != Some(b"nk") {
            return Err(bad());
        }
        let ascii = u16_at(nk, 2)? & 0x20 != 0;
        let n = u16_at(nk, 0x48)? as usize;
        Ok(name_of(nk.get(0x4C..0x4C + n).ok_or_else(bad)?, ascii))
    }

    /// Subkey cell offsets listed by the list cell at `off`, at most `max`. An "ri" list
    /// holds the other kinds, never another "ri".
    fn list(&self, off: u32, out: &mut Vec<u32>, depth: u32, max: usize) -> io::Result<()> {
        let l = self.cell(off)?;
        let n = u16_at(&l, 2)? as usize;
        match l.get(0..2) {
            Some(b"lf") | Some(b"lh") => {
                for i in 0..n {
                    out.push(u32_at(&l, 4 + i * 8)?);
                }
            }
            Some(b"li") => {
                for i in 0..n {
                    out.push(u32_at(&l, 4 + i * 4)?);
                }
            }
            Some(b"ri") if depth == 0 => {
                for i in 0..n {
                    self.list(u32_at(&l, 4 + i * 4)?, out, depth + 1, max)?;
                }
            }
            _ => return Err(bad()),
        }
        if out.len() > max {
            return Err(bad());
        }
        Ok(())
    }

    fn subkey(&self, nk_off: u32, name: &str) -> io::Result<Option<u32>> {
        let nk = self.cell(nk_off)?;
        if u32_at(&nk, 0x14)? == 0 {
            return Ok(None);
        }
        let mut subs = Vec::new();
        self.list(u32_at(&nk, 0x1C)?, &mut subs, 0, u32_at(&nk, 0x14)? as usize)?;
        for s in subs {
            if self.key_name(&self.cell(s)?)?.eq_ignore_ascii_case(name) {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// Cell offset of the key at `path` (backslash separated, relative to the hive root).
    pub fn key(&self, path: &str) -> io::Result<Option<u32>> {
        let mut k = self.root;
        for part in path.split('\\').filter(|p| !p.is_empty()) {
            match self.subkey(k, part)? {
                Some(s) => k = s,
                None => return Ok(None),
            }
        }
        Ok(Some(k))
    }

    /// Names of the subkeys of the key at `path`.
    pub fn subkeys(&self, path: &str) -> io::Result<Vec<String>> {
        let Some(k) = self.key(path)? else { return Ok(Vec::new()) };
        let nk = self.cell(k)?;
        if u32_at(&nk, 0x14)? == 0 {
            return Ok(Vec::new());
        }
        let mut subs = Vec::new();
        self.list(u32_at(&nk, 0x1C)?, &mut subs, 0, u32_at(&nk, 0x14)? as usize)?;
        subs.into_iter().map(|s| self.key_name(&self.cell(s)?)).collect()
    }

    /// (type, data) of value `name` of the key at `path` ("" = the default value).
    pub fn value(&self, path: &str, name: &str) -> io::Result<Option<(u32, Vec<u8>)>> {
        let Some(k) = self.key(path)? else { return Ok(None) };
        let nk = self.cell(k)?;
        let count = u32_at(&nk, 0x24)? as usize;
        if count == 0 {
            return Ok(None);
        }
        let vl = self.cell(u32_at(&nk, 0x28)?)?;
        for i in 0..count {
            let vk = self.cell(u32_at(&vl, i * 4)?)?;
            if vk.get(0..2) != Some(b"vk") {
                return Err(bad());
            }
            let nlen = u16_at(&vk, 2)? as usize;
            let ascii = u16_at(&vk, 0x10)? & 1 != 0;
            let vname = name_of(vk.get(0x14..0x14 + nlen).ok_or_else(bad)?, ascii);
            if !vname.eq_ignore_ascii_case(name) {
                continue;
            }
            let size = u32_at(&vk, 4)?;
            let ty = u32_at(&vk, 0x0C)?;
            let data = if size & 0x8000_0000 != 0 {
                let n = (size & 0x7FFF_FFFF) as usize;
                vk.get(8..8 + n.min(4)).ok_or_else(bad)?.to_vec()
            } else {
                let n = size as usize;
                let c = self.cell(u32_at(&vk, 8)?)?;
                if c.len() < n {
                    return Err(bad()); // big data ("db") or damage
                }
                c[..n].to_vec()
            };
            return Ok(Some((ty, data)));
        }
        Ok(None)
    }

    /// A REG_SZ / REG_EXPAND_SZ value as text.
    pub fn string(&self, path: &str, name: &str) -> Option<String> {
        let (ty, d) = self.value(path, name).ok()??;
        if ty != 1 && ty != 2 {
            return None;
        }
        let w: Vec<u16> = d.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        Some(String::from_utf16_lossy(&w))
    }

    /// A REG_DWORD value.
    pub fn dword(&self, path: &str, name: &str) -> Option<u32> {
        let (ty, d) = self.value(path, name).ok()??;
        (ty == 4 && d.len() >= 4).then(|| u32::from_le_bytes(d[..4].try_into().unwrap()))
    }
}

fn read_exact_at(f: &File, mut buf: &mut [u8], mut pos: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = f.seek_read(buf, pos)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "registry hive is truncated"));
        }
        buf = &mut buf[n..];
        pos += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(args: &[&str]) {
        let ok = std::process::Command::new("reg.exe").args(args).output().unwrap().status.success();
        assert!(ok, "reg {args:?} failed");
    }

    /// Builds a small hive with `reg save` (needs administrator rights) and reads it back.
    #[test]
    fn reads_values_of_a_saved_hive() {
        let key = format!("HKCU\\Software\\ImageRescueRegfTest{}", std::process::id());
        reg(&["add", &format!("{key}\\Sub\\Deeper"), "/v", "Name", "/t", "REG_SZ", "/d", "hello there", "/f"]);
        reg(&["add", &format!("{key}\\Sub"), "/v", "Num", "/t", "REG_DWORD", "/d", "305419896", "/f"]);
        let long = "x".repeat(300);
        reg(&["add", &format!("{key}\\Sub"), "/v", "Long", "/t", "REG_SZ", "/d", &long, "/f"]);
        for i in 0..40 {
            reg(&["add", &format!("{key}\\Many\\k{i:02}"), "/f"]);
        }
        let dir = std::env::temp_dir().join(format!("regf-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("t.hiv");
        let _ = std::fs::remove_file(&file);
        let saved = std::process::Command::new("reg.exe").args(["save", &key, &file.to_string_lossy(), "/y"]).output().unwrap().status.success();
        reg(&["delete", &key, "/f"]);
        if !saved {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipped: reg save needs an elevated shell");
            return;
        }
        let h = Hive::open(&file).unwrap();
        assert_eq!(h.string("Sub\\Deeper", "Name").as_deref(), Some("hello there"));
        assert_eq!(h.string("SUB\\deeper", "name").as_deref(), Some("hello there"));
        assert_eq!(h.dword("Sub", "Num"), Some(305419896));
        assert_eq!(h.string("Sub", "Long").as_deref(), Some(long.as_str()));
        assert_eq!(h.string("Sub", "Missing"), None);
        assert_eq!(h.dword("Sub\\Deeper", "Name"), None);
        assert!(h.key("Nope\\Nothing").unwrap().is_none());
        let mut subs = h.subkeys("Many").unwrap();
        subs.sort();
        assert_eq!(subs.len(), 40);
        assert_eq!(subs[7], "k07");
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
