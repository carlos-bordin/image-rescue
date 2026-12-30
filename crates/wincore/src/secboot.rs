//! Secure Boot check of a Windows boot manager (DESIGN 6.3 / 6.4), read-only, warn only:
//! which CA signed it (Authenticode certificates embedded in the PE file), whether that CA is
//! in this PC's firmware `db`, and whether its Authenticode hash or a certificate of its chain
//! is in `dbx` (revoked). Nothing here blocks a restore; the result is a line for the user.
//!
//! Parsing is a small DER walker (no CryptoAPI structs): the PE security directory holds a
//! WIN_CERTIFICATE with a PKCS#7 SignedData; its `certificates` field gives the chain, its
//! SpcIndirectDataContent the file's Authenticode digest. The hash computed here is checked
//! against that digest before it is compared with `dbx`.

use crate::handle::wide;

// ---------------------------------------------------------------- DER

/// One DER element: (tag, header length, content).
fn der(b: &[u8]) -> Option<(u8, usize, &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hl) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut v = 0usize;
        for i in 0..n {
            v = (v << 8) | *b.get(2 + i)? as usize;
        }
        (v, 2 + n)
    };
    Some((tag, hl, b.get(hl..hl + len)?))
}

/// Children of a constructed element's content.
fn children(mut c: &[u8]) -> Vec<(u8, &[u8], &[u8])> {
    let mut v = Vec::new();
    while let Some((t, hl, body)) = der(c) {
        let whole = &c[..hl + body.len()];
        v.push((t, body, whole));
        c = &c[hl + body.len()..];
    }
    v
}

/// A certificate's issuer and subject (DER of the Name) and its whole DER.
#[derive(Clone, Debug)]
pub struct Cert {
    pub der: Vec<u8>,
    pub issuer: Vec<u8>,
    pub subject: Vec<u8>,
}

impl Cert {
    pub fn parse(der_bytes: &[u8]) -> Option<Cert> {
        let (t, _, body) = der(der_bytes)?;
        if t != 0x30 {
            return None;
        }
        let tbs = children(body).into_iter().next()?;
        let mut f = children(tbs.1).into_iter();
        if f.next()?.0 == 0xA0 {
            f.next()?; // [0] version, then serial
        }
        let _sig_alg = f.next()?;
        let issuer = f.next()?.2.to_vec();
        let _validity = f.next()?;
        let subject = f.next()?.2.to_vec();
        let whole = &der_bytes[..der(der_bytes).map(|(_, hl, b)| hl + b.len())?];
        Some(Cert { der: whole.to_vec(), issuer, subject })
    }

    /// The common name (CN) of `name` (a Name DER), for messages.
    pub fn cn(name: &[u8]) -> String {
        const CN: &[u8] = &[0x55, 0x04, 0x03];
        let Some((_, _, body)) = der(name) else { return String::new() };
        for rdn in children(body) {
            for atv in children(rdn.1) {
                let parts = children(atv.1);
                if parts.len() == 2 && parts[0].0 == 0x06 && parts[0].1 == CN {
                    return String::from_utf8_lossy(parts[1].1).to_string();
                }
            }
        }
        String::new()
    }
}

/// What the PE file's signature holds.
#[derive(Debug, Default)]
pub struct Signature {
    pub certs: Vec<Cert>,
    /// SHA-256 Authenticode digest stated in the signature (None: other algorithm).
    pub digest: Option<[u8; 32]>,
}

const SHA256_OID: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];

/// The PKCS#7 SignedData DER: certificates and the stated digest.
pub fn parse_pkcs7(p7: &[u8]) -> Option<Signature> {
    // ContentInfo { oid signedData, [0] SignedData }
    let (_, _, ci) = der(p7)?;
    let ci = children(ci);
    let sd = children(ci.get(1)?.1);
    let sd = children(sd.first()?.1);
    let mut sig = Signature::default();
    // version, digestAlgorithms, encapContentInfo, [0] certificates?, [1] crls?, signerInfos
    if let Some(eci) = sd.get(2) {
        // encapContentInfo { oid SpcIndirectData, [0] SpcIndirectDataContent }
        let e = children(eci.1);
        if let Some(c) = e.get(1).and_then(|x| children(x.1).into_iter().next()) {
            // SpcIndirectDataContent { data, DigestInfo { AlgorithmIdentifier, OCTET STRING } }
            let parts = children(c.1);
            if let Some(di) = parts.get(1) {
                let di = children(di.1);
                let alg = di.first().map(|a| children(a.1)).unwrap_or_default();
                if alg.first().is_some_and(|o| o.0 == 0x06 && o.1 == SHA256_OID) {
                    if let Some(d) = di.get(1).filter(|d| d.0 == 0x04 && d.1.len() == 32) {
                        sig.digest = Some(d.1.try_into().unwrap());
                    }
                }
            }
        }
    }
    for x in sd.iter().filter(|x| x.0 == 0xA0) {
        for c in children(x.1) {
            if let Some(cert) = Cert::parse(c.2) {
                sig.certs.push(cert);
            }
        }
    }
    Some(sig)
}

// ---------------------------------------------------------------- PE

struct Pe {
    checksum_at: usize,
    secdir_at: usize,
    cert_off: usize,
    cert_len: usize,
}

fn pe_layout(b: &[u8]) -> Option<Pe> {
    let u16_at = |o: usize| b.get(o..o + 2).map(|x| u16::from_le_bytes(x.try_into().unwrap()));
    let u32_at = |o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    if u16_at(0)? != 0x5A4D {
        return None;
    }
    let pe = u32_at(0x3C)? as usize;
    if u32_at(pe)? != 0x0000_4550 {
        return None;
    }
    let opt = pe + 24;
    let dirs = match u16_at(opt)? {
        0x10B => opt + 96,
        0x20B => opt + 112,
        _ => return None,
    };
    let secdir_at = dirs + 4 * 8;
    Some(Pe { checksum_at: opt + 64, secdir_at, cert_off: u32_at(secdir_at)? as usize, cert_len: u32_at(secdir_at + 4)? as usize })
}

/// The PKCS#7 blobs of the file (WIN_CERTIFICATE entries of type PKCS_SIGNED_DATA).
fn pe_signatures(b: &[u8]) -> Vec<&[u8]> {
    let mut v = Vec::new();
    let Some(p) = pe_layout(b) else { return v };
    let mut w = p.cert_off.checked_add(p.cert_len).and_then(|e| b.get(p.cert_off..e)).unwrap_or_default();
    while w.len() >= 8 {
        let len = u32::from_le_bytes(w[0..4].try_into().unwrap()) as usize;
        if len < 8 || len > w.len() {
            break;
        }
        if u16::from_le_bytes(w[6..8].try_into().unwrap()) == 2 {
            v.push(&w[8..len]);
        }
        // Entries are 8-byte aligned.
        w = w.get(len.next_multiple_of(8)..).unwrap_or_default();
    }
    v
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptHash(alg: usize, secret: *const u8, cbsecret: u32, input: *const u8, cbinput: u32, out: *mut u8, cbout: u32) -> i32;
}

/// SHA-256 of the concatenation of `parts` (Windows CNG).
fn sha256(parts: &[&[u8]]) -> Option<[u8; 32]> {
    const BCRYPT_SHA256_ALG_HANDLE: usize = 0x41;
    let all: Vec<u8> = parts.concat();
    let mut out = [0u8; 32];
    (unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, all.as_ptr(), all.len() as u32, out.as_mut_ptr(), 32) } == 0).then_some(out)
}

/// Authenticode SHA-256 of a PE file: everything except the checksum, the security directory
/// entry and the certificate table (which Windows places at the end of the file).
pub fn authenticode_sha256(b: &[u8]) -> Option<[u8; 32]> {
    let p = pe_layout(b)?;
    let end = if p.cert_len > 0 && p.cert_off <= b.len() { p.cert_off } else { b.len() };
    if p.secdir_at + 8 > end || p.checksum_at + 4 > p.secdir_at {
        return None;
    }
    sha256(&[&b[..p.checksum_at], &b[p.checksum_at + 4..p.secdir_at], &b[p.secdir_at + 8..end]])
}

// ---------------------------------------------------------------- firmware

/// Entries of an EFI signature database (`db` / `dbx`).
#[derive(Debug, Default)]
pub struct SigDb {
    pub certs: Vec<Cert>,
    pub sha256: Vec<[u8; 32]>,
}

const EFI_CERT_X509: [u8; 16] = [0xa1, 0x59, 0xc0, 0xa5, 0xe4, 0x94, 0xa7, 0x4a, 0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b, 0xf0, 0x72];
const EFI_CERT_SHA256: [u8; 16] = [0x26, 0x16, 0xc4, 0xc1, 0x4c, 0x50, 0x92, 0x40, 0xac, 0xa9, 0x41, 0xf9, 0x36, 0x93, 0x43, 0x28];

/// Parses EFI_SIGNATURE_LIST records.
pub fn parse_sigdb(mut b: &[u8]) -> SigDb {
    let mut db = SigDb::default();
    while b.len() >= 28 {
        let ty: [u8; 16] = b[..16].try_into().unwrap();
        let list = u32::from_le_bytes(b[16..20].try_into().unwrap()) as usize;
        let hdr = u32::from_le_bytes(b[20..24].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(b[24..28].try_into().unwrap()) as usize;
        if list < 28 + hdr || list > b.len() || size < 16 {
            break;
        }
        let mut e = &b[28 + hdr..list];
        while e.len() >= size {
            let data = &e[16..size]; // after the owner GUID
            if ty == EFI_CERT_X509 {
                if let Some(c) = Cert::parse(data) {
                    db.certs.push(c);
                }
            } else if ty == EFI_CERT_SHA256 && data.len() == 32 {
                db.sha256.push(data.try_into().unwrap());
            }
            e = &e[size..];
        }
        b = &b[list..];
    }
    db
}

#[link(name = "kernel32")]
extern "system" {
    fn GetFirmwareEnvironmentVariableW(name: *const u16, guid: *const u16, buf: *mut u8, size: u32) -> u32;
}

const SECURITY_DB: &str = "{d719b2cb-3d3a-4596-a3bc-dad00e67656f}";
const EFI_GLOBAL: &str = "{8be4df61-93ca-11d2-aa0d-00e098032b8c}";

/// A firmware variable; None when there is none of that name.
fn firmware_var(name: &str, guid: &str) -> Result<Option<Vec<u8>>, String> {
    const NOT_FOUND: i32 = 203; // ERROR_ENVVAR_NOT_FOUND
    crate::ntfs::enable_privilege("SeSystemEnvironmentPrivilege");
    let mut buf = vec![0u8; 256 * 1024];
    let n = unsafe { GetFirmwareEnvironmentVariableW(wide(name).as_ptr(), wide(guid).as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        let e = std::io::Error::last_os_error();
        return if e.raw_os_error() == Some(NOT_FOUND) { Ok(None) } else { Err(format!("cannot read the firmware variable {name}: {e}")) };
    }
    buf.truncate(n as usize);
    Ok(Some(buf))
}

/// This PC's Secure Boot state and databases. Err when it did not start in UEFI mode or the
/// variables cannot be read.
pub struct Firmware {
    pub secure_boot_on: bool,
    pub db: SigDb,
    pub dbx: SigDb,
}

pub fn read_firmware() -> Result<Firmware, String> {
    if crate::pe::firmware_mode() != Some("UEFI") {
        return Err("this PC did not start in UEFI mode (no Secure Boot)".into());
    }
    let on = firmware_var("SecureBoot", EFI_GLOBAL)?.is_some_and(|v| v.first() == Some(&1));
    let db = firmware_var("db", SECURITY_DB)?.ok_or("this PC's firmware has no Secure Boot database (db)")?;
    // Nothing revoked yet is fine; a list that cannot be read is not.
    let dbx = firmware_var("dbx", SECURITY_DB)?.unwrap_or_default();
    let (db, dbx) = (parse_sigdb(&db), parse_sigdb(&dbx));
    Ok(Firmware { secure_boot_on: on, db, dbx })
}

// ---------------------------------------------------------------- verdict

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A db CA issued (or is) a certificate in the boot manager's chain.
    Trusted,
    /// Not signed by any CA in db: Secure Boot would refuse it.
    NotInDb,
    /// Its hash or a certificate of its chain is revoked in dbx.
    Revoked,
    /// No signature found.
    Unsigned,
}

pub struct Check {
    pub verdict: Verdict,
    /// CA that issued the boot manager's chain (CN), e.g. "Microsoft Windows Production PCA 2011".
    pub signer_ca: String,
    /// The Authenticode hash could not be checked against dbx (computed != stated).
    pub hash_unchecked: bool,
}

/// Checks boot manager `file` (bytes) against `fw`.
pub fn check(file: &[u8], fw: &Firmware) -> Check {
    let sigs: Vec<Signature> = pe_signatures(file).into_iter().filter_map(parse_pkcs7).collect();
    let Some(first) = sigs.first() else {
        return Check { verdict: Verdict::Unsigned, signer_ca: String::new(), hash_unchecked: true };
    };
    let in_db = |s: &&Signature| s.certs.iter().any(|c| fw.db.certs.iter().any(|d| d.der == c.der || d.subject == c.issuer));
    // Firmware starts a file when one of its signatures is trusted.
    let good = sigs.iter().find(in_db);
    let sig = good.unwrap_or(first);
    // The CA that issued the signing (leaf) certificate: the one that issued no other.
    let leaf = sig.certs.iter().find(|c| !sig.certs.iter().any(|o| o.issuer == c.subject && o.der != c.der)).or(sig.certs.first());
    let signer_ca = leaf.map(|c| Cert::cn(&c.issuer)).unwrap_or_default();
    let hash = authenticode_sha256(file);
    let hash_ok = hash.is_some() && sigs.iter().any(|s| s.digest == hash);
    let revoked = (hash_ok && fw.dbx.sha256.contains(&hash.unwrap())) || sigs.iter().flat_map(|s| &s.certs).any(|c| fw.dbx.certs.iter().any(|x| x.der == c.der));
    let trusted = good.is_some();
    let verdict = if revoked {
        Verdict::Revoked
    } else if trusted {
        Verdict::Trusted
    } else {
        Verdict::NotInDb
    };
    Check { verdict, signer_ca, hash_unchecked: !hash_ok }
}

/// A user line for boot manager `name` checked against this PC's firmware. Warnings start with
/// "WARNING".
pub fn describe(name: &str, file: &[u8], fw: &Firmware) -> String {
    let c = check(file, fw);
    let ca = if c.signer_ca.is_empty() { "an unknown CA".to_string() } else { format!("\"{}\"", c.signer_ca) };
    let off = if fw.secure_boot_on { "" } else { " (Secure Boot is off on this PC now, so it starts anyway)" };
    let mut s = match c.verdict {
        Verdict::Trusted => format!("Secure Boot: {name} is signed by {ca}, which this PC's firmware trusts: OK"),
        Verdict::NotInDb => format!(
            "WARNING: Secure Boot: {name} is signed by {ca}, which is not in this PC's firmware database (db): with Secure Boot on it will not start{off}. \
             Update the firmware's Secure Boot keys, or use boot files signed by a CA this PC trusts"
        ),
        Verdict::Revoked => format!(
            "WARNING: Secure Boot: {name} (signed by {ca}) is revoked in this PC's firmware (dbx): with Secure Boot on it will not start{off}. \
             Newer boot files are needed (\"Rebuild boot files\" from an updated Windows, or the 2023-signed boot manager)"
        ),
        Verdict::Unsigned => format!("WARNING: Secure Boot: {name} has no signature: with Secure Boot on it will not start{off}"),
    };
    if c.hash_unchecked && c.verdict != Verdict::Unsigned {
        s.push_str(" (its file hash could not be compared with the revocation list)");
    }
    s
}

/// The boot managers on the EFI system partition mounted at `root` (e.g. "E:\\"): one line
/// each, checked against this PC's firmware. Empty when this PC is not UEFI or has none.
pub fn check_esp(root: &std::path::Path) -> Vec<String> {
    let Ok(fw) = read_firmware() else { return Vec::new() };
    let mut v = Vec::new();
    for rel in ["EFI\\Microsoft\\Boot\\bootmgfw.efi", "EFI\\Boot\\bootx64.efi"] {
        if let Ok(b) = std::fs::read(root.join(rel)) {
            v.push(describe(&format!("\\{rel}"), &b, &fw));
        }
    }
    v
}

/// After a restore / clone onto disk `n`: the boot managers on its EFI system partition (read
/// through the volume path, no drive letter) checked against this PC's firmware.
pub fn check_disk(n: u32) -> Vec<String> {
    let Ok(d) = crate::disk::query_disk(n) else { return Vec::new() };
    let esp = d.partitions.iter().find(|p| p.type_guid.eq_ignore_ascii_case("C12A7328-F81F-11D2-BA4B-00A0C93EC93B") || p.mbr_type == 0xEF);
    let Some(vol) = esp.and_then(|p| crate::target::volume_at(n, p.offset)) else { return Vec::new() };
    check_esp(std::path::Path::new(&format!("{}\\", vol.trim_end_matches('\\'))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_lengths() {
        assert_eq!(der(&[0x30, 0x03, 1, 2, 3]).map(|x| x.2.len()), Some(3));
        let mut long = vec![0x04, 0x82, 0x01, 0x00];
        long.extend(vec![7u8; 256]);
        assert_eq!(der(&long).map(|x| (x.1, x.2.len())), Some((4, 256)));
        assert!(der(&[0x04, 0x05, 1]).is_none());
    }

    #[test]
    fn sigdb_lists() {
        let mut b = Vec::new();
        b.extend_from_slice(&EFI_CERT_SHA256);
        b.extend_from_slice(&(28u32 + 2 * 48).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&48u32.to_le_bytes());
        for i in 0..2u8 {
            b.extend_from_slice(&[0xAA; 16]);
            b.extend_from_slice(&[i; 32]);
        }
        let db = parse_sigdb(&b);
        assert_eq!(db.sha256, vec![[0u8; 32], [1u8; 32]]);
        assert!(db.certs.is_empty());
    }

    /// The boot managers this Windows ships: signed, chain parsed, stated digest equals the
    /// computed Authenticode hash. Skipped where the files are missing.
    #[test]
    fn windows_boot_managers_parse() {
        for (path, ca) in [
            (r"C:\Windows\Boot\EFI\bootmgfw.efi", "Microsoft Windows Production PCA 2011"),
            (r"C:\Windows\Boot\EFI_EX\bootmgfw_EX.efi", "Windows UEFI CA 2023"),
        ] {
            let Ok(b) = std::fs::read(path) else { continue };
            let sig = parse_pkcs7(pe_signatures(&b)[0]).expect("pkcs7");
            assert!(!sig.certs.is_empty(), "{path}");
            assert_eq!(authenticode_sha256(&b), sig.digest, "{path}");
            let fw = Firmware { secure_boot_on: true, db: SigDb::default(), dbx: SigDb::default() };
            let c = check(&b, &fw);
            assert_eq!(c.signer_ca, ca, "{path}");
            assert_eq!(c.verdict, Verdict::NotInDb);
            assert!(!c.hash_unchecked);
            // Revoked by hash.
            let fw = Firmware { secure_boot_on: true, db: SigDb::default(), dbx: SigDb { certs: Vec::new(), sha256: vec![sig.digest.unwrap()] } };
            assert_eq!(check(&b, &fw).verdict, Verdict::Revoked);
        }
    }

    /// A file signed by the 2011 and the 2023 CA: both signatures are read, and trust in either is enough.
    #[test]
    fn second_signature_counts() {
        let read = |p: &str| std::fs::read(p).ok();
        let (Some(a), Some(b)) = (read(r"C:\Windows\Boot\EFI\bootmgfw.efi"), read(r"C:\Windows\Boot\EFI_EX\bootmgfw_EX.efi")) else { return };
        let p = pe_layout(&a).unwrap();
        let mut file = a[..p.cert_off].to_vec();
        for s in [pe_signatures(&a)[0], pe_signatures(&b)[0]] {
            file.extend_from_slice(&(s.len() as u32 + 8).to_le_bytes());
            file.extend_from_slice(&[0, 2, 2, 0]);
            file.extend_from_slice(s);
            file.resize(file.len().next_multiple_of(8), 0);
        }
        let len = (file.len() - p.cert_off) as u32;
        file[p.secdir_at + 4..p.secdir_at + 8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(pe_signatures(&file).len(), 2);
        let certs = parse_pkcs7(pe_signatures(&b)[0]).unwrap().certs;
        let fw = Firmware { secure_boot_on: true, db: SigDb { certs, sha256: Vec::new() }, dbx: SigDb::default() };
        let c = check(&file, &fw);
        assert_eq!(c.verdict, Verdict::Trusted);
        assert_eq!(c.signer_ca, "Windows UEFI CA 2023");
        assert!(!c.hash_unchecked);
        assert_eq!(check(&a, &fw).verdict, Verdict::NotInDb);
    }
}
