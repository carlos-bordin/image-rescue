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

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

pub struct Hive {
    f: File,
    root: u32,
}

const MAX_CELL: usize = 1 << 20;
/// Limits for one key, whatever the file says: a damaged or crafted hive must end in an error
/// at once. The keys read here have a few thousand subkeys and some dozen values.
const MAX_SUBKEYS: usize = 100_000;
const MAX_LISTS: usize = 4096;
const MAX_VALUES: usize = 10_000;
/// Longest name in bytes (keys: 255 characters; values are looked up by short names).
const MAX_NAME: usize = 1024;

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
        self.cell_start(off, MAX_CELL)
    }

    /// The first `most` bytes of a cell, or all of a shorter one.
    fn cell_start(&self, off: u32, most: usize) -> io::Result<Vec<u8>> {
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
        let mut b = vec![0u8; len.min(most)];
        read_exact_at(&self.f, &mut b, pos + 4)?;
        Ok(b)
    }

    /// Name of the key at `off`.
    fn name_at(&self, off: u32) -> io::Result<String> {
        self.key_name(&self.cell_start(off, 0x4C + MAX_NAME)?)
    }

    fn key_name(&self, nk: &[u8]) -> io::Result<String> {
        if nk.get(0..2) != Some(b"nk") {
            return Err(bad());
        }
        let ascii = u16_at(nk, 2)? & 0x20 != 0;
        let n = u16_at(nk, 0x48)? as usize;
        Ok(name_of(nk.get(0x4C..0x4C + n).ok_or_else(bad)?, ascii))
    }

    /// Subkey cell offsets of the key `nk`.
    fn subkey_cells(&self, nk: &[u8]) -> io::Result<Vec<u32>> {
        let mut out = Vec::new();
        let n = u32_at(nk, 0x14)? as usize;
        if n > 0 {
            self.list(u32_at(nk, 0x1C)?, &mut out, 0, n.min(MAX_SUBKEYS))?;
        }
        Ok(out)
    }

    /// Subkey cell offsets listed by the list cell at `off`, at most `max` in `out`. An "ri"
    /// list holds the other kinds, never another "ri", and none twice.
    fn list(&self, off: u32, out: &mut Vec<u32>, depth: u32, max: usize) -> io::Result<()> {
        let l = self.cell(off)?;
        let n = u16_at(&l, 2)? as usize;
        // Checked before anything is added.
        let too_many = if l.get(0..2) == Some(b"ri") { n > MAX_LISTS } else { out.len() + n > max };
        if too_many {
            return Err(bad());
        }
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
                let mut seen = HashSet::new();
                for i in 0..n {
                    let sub = u32_at(&l, 4 + i * 4)?;
                    if !seen.insert(sub) {
                        return Err(bad());
                    }
                    self.list(sub, out, depth + 1, max)?;
                }
            }
            _ => return Err(bad()),
        }
        Ok(())
    }

    fn subkey(&self, nk_off: u32, name: &str) -> io::Result<Option<u32>> {
        let nk = self.cell(nk_off)?;
        for s in self.subkey_cells(&nk)? {
            if self.name_at(s)?.eq_ignore_ascii_case(name) {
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
        self.subkey_cells(&nk)?.into_iter().map(|s| self.name_at(s)).collect()
    }

    /// (type, data) of value `name` of the key at `path` ("" = the default value).
    pub fn value(&self, path: &str, name: &str) -> io::Result<Option<(u32, Vec<u8>)>> {
        let Some(k) = self.key(path)? else { return Ok(None) };
        let nk = self.cell(k)?;
        let count = u32_at(&nk, 0x24)? as usize;
        if count == 0 {
            return Ok(None);
        }
        if count > MAX_VALUES {
            return Err(bad());
        }
        let vl = self.cell(u32_at(&nk, 0x28)?)?;
        for i in 0..count {
            let vk = self.cell_start(u32_at(&vl, i * 4)?, 0x14 + MAX_NAME)?;
            if vk.get(0..2) != Some(b"vk") {
                return Err(bad());
            }
            let nlen = u16_at(&vk, 2)? as usize;
            if nlen > MAX_NAME {
                continue; // not one of the short names looked up here
            }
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

    /// A cell (its size, then `body`); returns its offset as other cells name it.
    fn put(f: &mut Vec<u8>, body: &[u8]) -> u32 {
        let at = (f.len() - 4096) as u32;
        f.extend_from_slice(&(-(body.len() as i32 + 4)).to_le_bytes());
        f.extend_from_slice(body);
        at
    }

    fn list_of(kind: &[u8; 2], cells: &[u32]) -> Vec<u8> {
        let mut b = kind.to_vec();
        b.extend_from_slice(&(cells.len() as u16).to_le_bytes());
        b.extend(cells.iter().flat_map(|c| c.to_le_bytes()));
        b
    }

    fn key(name: &str, subkeys: u32, list: u32) -> Vec<u8> {
        let mut nk = vec![0u8; 0x4C];
        nk[..2].copy_from_slice(b"nk");
        nk[2] = 0x20;
        nk[0x14..0x18].copy_from_slice(&subkeys.to_le_bytes());
        nk[0x1C..0x20].copy_from_slice(&list.to_le_bytes());
        nk[0x48..0x4A].copy_from_slice(&(name.len() as u16).to_le_bytes());
        nk.extend_from_slice(name.as_bytes());
        nk
    }

    /// Hive whose root says it has `count` subkeys: `lists` lists that name keys k0, k1, ..
    /// (`each` per list); `same` = the first list again and again.
    fn hive(count: u32, lists: usize, each: usize, same: bool) -> Hive {
        let mut f = vec![0u8; 4096];
        f[..4].copy_from_slice(b"regf");
        let mut leaves = Vec::new();
        for l in 0..lists {
            if same && l > 0 {
                leaves.push(leaves[0]);
                continue;
            }
            let keys: Vec<u32> = (0..each).map(|k| put(&mut f, &key(&format!("k{}", l * each + k), 0, 0))).collect();
            leaves.push(put(&mut f, &list_of(b"li", &keys)));
        }
        let top = put(&mut f, &list_of(b"ri", &leaves));
        let root = put(&mut f, &key("root", count, top));
        f[0x24..0x28].copy_from_slice(&root.to_le_bytes());
        static NO: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let no = NO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ir-regf-{}-{no}", std::process::id()));
        std::fs::write(&path, &f).unwrap();
        let h = Hive::open(&path).unwrap();
        // Opened with delete sharing: the file goes away when `h` is closed.
        std::fs::remove_file(&path).unwrap();
        h
    }

    #[test]
    fn a_list_of_lists_is_read() {
        let h = hive(30, 3, 10, false);
        assert_eq!(h.subkeys("").unwrap().len(), 30);
        assert!(h.key("K29").unwrap().is_some());
        assert!(h.key("k30").unwrap().is_none());
    }

    #[test]
    fn a_list_named_many_times_is_an_error_at_once() {
        let h = hive(u32::MAX, 4000, 2000, true);
        let t = std::time::Instant::now();
        assert!(h.key("nothing").is_err());
        assert!(t.elapsed().as_secs() < 2, "{:?}", t.elapsed());
    }

    #[test]
    fn more_subkeys_than_the_key_says_is_an_error() {
        let h = hive(19, 2, 10, false);
        assert!(h.subkeys("").is_err());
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
