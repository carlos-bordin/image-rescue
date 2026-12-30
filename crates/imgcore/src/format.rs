//! On-disk format primitives. See docs/FORMAT.md. All integers are little-endian.

use crate::error::{Error, Result};
use std::io::{Read, Write};

pub const MAGIC: [u8; 8] = *b"CIMG\r\n\x1a\0";
pub const HEADER_LEN: usize = 4096;
pub const SYNC: u32 = 0x474D_4943; // "CIMG" little-endian
pub const REC_HDR_LEN: usize = 16;
pub const FOOTER_PAYLOAD_LEN: usize = 160;
pub const FOOTER_TOTAL_LEN: usize = REC_HDR_LEN + FOOTER_PAYLOAD_LEN + 4;
pub const VERSION_MAJOR: u16 = 1;
pub const VERSION_MINOR: u16 = 0;
/// Must-understand feature bits this reader knows. None are defined in 1.0.
pub const KNOWN_FEATURES: u32 = 0;
pub const HASH_BLAKE3: u8 = 1;

pub const KIND_META: u8 = 1;
pub const KIND_PACK: u8 = 2;
pub const KIND_DISKMAP: u8 = 3;
pub const KIND_STREAM: u8 = 4;
pub const KIND_INDEX: u8 = 5;
pub const KIND_CHECKPOINT: u8 = 6;
pub const KIND_FOOTER: u8 = 7;

pub const PACK_HEAD_LEN: usize = 36;
pub const PACK_ENTRY_LEN: usize = 36; // 32-byte hash + u32 length

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Stored = 0,
    Zstd = 1,
}

impl Codec {
    pub fn from_u8(v: u8) -> Result<Codec> {
        match v {
            0 => Ok(Codec::Stored),
            1 => Ok(Codec::Zstd),
            _ => Err(Error::Unsupported(format!("codec id {v}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtentKind {
    Data = 0,
    Zero = 1,
    Unallocated = 2,
}

impl ExtentKind {
    pub fn from_u8(v: u8) -> Result<ExtentKind> {
        match v {
            0 => Ok(ExtentKind::Data),
            1 => Ok(ExtentKind::Zero),
            2 => Ok(ExtentKind::Unallocated),
            _ => Err(Error::Format(format!("extent kind {v}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
    pub kind: ExtentKind,
}

impl Extent {
    pub fn new(offset: u64, len: u64, kind: ExtentKind) -> Extent {
        Extent { offset, len, kind }
    }
    pub fn end(&self) -> u64 {
        self.offset + self.len
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

// ---------------------------------------------------------------- header

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub uuid: [u8; 16],
    pub created_unix: u64,
    pub sector_size: u32,
    pub disk_size: u64,
    pub hash_algo: u8,
    pub codec: u8,
    pub cdc_min: u32,
    pub cdc_avg: u32,
    pub cdc_max: u32,
    pub pack_kib: u32,
    pub features: u32,
    pub tool: String,
}

impl Header {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; HEADER_LEN];
        b[0..8].copy_from_slice(&MAGIC);
        b[8..10].copy_from_slice(&VERSION_MAJOR.to_le_bytes());
        b[10..12].copy_from_slice(&VERSION_MINOR.to_le_bytes());
        b[12..16].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
        b[16..32].copy_from_slice(&self.uuid);
        b[32..40].copy_from_slice(&self.created_unix.to_le_bytes());
        b[40..44].copy_from_slice(&self.sector_size.to_le_bytes());
        b[44..52].copy_from_slice(&self.disk_size.to_le_bytes());
        b[52] = self.hash_algo;
        b[53] = self.codec;
        b[56..60].copy_from_slice(&self.cdc_min.to_le_bytes());
        b[60..64].copy_from_slice(&self.cdc_avg.to_le_bytes());
        b[64..68].copy_from_slice(&self.cdc_max.to_le_bytes());
        b[68..72].copy_from_slice(&self.pack_kib.to_le_bytes());
        b[72..76].copy_from_slice(&self.features.to_le_bytes());
        let t = self.tool.as_bytes();
        let n = t.len().min(32);
        b[76..76 + n].copy_from_slice(&t[..n]);
        let crc = crc32fast::hash(&b[..HEADER_LEN - 4]);
        b[HEADER_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Header> {
        if b.len() < HEADER_LEN {
            return Err(Error::Format("file shorter than the 4096-byte header".into()));
        }
        if b[0..8] != MAGIC {
            return Err(Error::Format("bad magic, not a .cimg image".into()));
        }
        let crc = u32_at(b, HEADER_LEN - 4);
        if crc != crc32fast::hash(&b[..HEADER_LEN - 4]) {
            return Err(Error::Corrupt("header CRC mismatch".into()));
        }
        let major = u16_at(b, 8);
        if major > VERSION_MAJOR {
            return Err(Error::Unsupported(format!(
                "image format {}.{} needs a newer reader",
                major,
                u16_at(b, 10)
            )));
        }
        if u32_at(b, 12) as usize != HEADER_LEN {
            return Err(Error::Format("unexpected header length".into()));
        }
        let features = u32_at(b, 72);
        if features & !KNOWN_FEATURES != 0 {
            return Err(Error::Unsupported(format!(
                "must-understand feature bits {:#x}",
                features & !KNOWN_FEATURES
            )));
        }
        let tool_raw = &b[76..108];
        let end = tool_raw.iter().position(|&c| c == 0).unwrap_or(32);
        Ok(Header {
            uuid: b[16..32].try_into().unwrap(),
            created_unix: u64_at(b, 32),
            sector_size: u32_at(b, 40),
            disk_size: u64_at(b, 44),
            hash_algo: b[52],
            codec: b[53],
            cdc_min: u32_at(b, 56),
            cdc_avg: u32_at(b, 60),
            cdc_max: u32_at(b, 64),
            pack_kib: u32_at(b, 68),
            features,
            tool: String::from_utf8_lossy(&tool_raw[..end]).into_owned(),
        })
    }
}

// ---------------------------------------------------------------- varint

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn get_varint(b: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *b
            .get(*pos)
            .ok_or_else(|| Error::Format("truncated varint".into()))?;
        *pos += 1;
        if shift >= 64 {
            return Err(Error::Format("varint too long".into()));
        }
        v |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

// ---------------------------------------------------------------- footer

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Footer {
    pub meta_off: u64,
    pub diskmap_off: u64,
    pub stream_off: u64,
    pub index_off: u64,
    pub disk_size: u64,
    pub used_bytes: u64,
    pub unique_chunks: u64,
    pub ref_count: u64,
    pub file_hash: [u8; 32],
}

impl Footer {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; FOOTER_PAYLOAD_LEN];
        for (i, v) in [
            self.meta_off,
            self.diskmap_off,
            self.stream_off,
            self.index_off,
            self.disk_size,
            self.used_bytes,
            self.unique_chunks,
            self.ref_count,
        ]
        .iter()
        .enumerate()
        {
            b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        b[64..96].copy_from_slice(&self.file_hash);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Footer> {
        if b.len() != FOOTER_PAYLOAD_LEN {
            return Err(Error::Format("footer has wrong size".into()));
        }
        if b[96..].iter().any(|&x| x != 0) {
            return Err(Error::Unsupported("footer reserved bytes are not zero".into()));
        }
        Ok(Footer {
            meta_off: u64_at(b, 0),
            diskmap_off: u64_at(b, 8),
            stream_off: u64_at(b, 16),
            index_off: u64_at(b, 24),
            disk_size: u64_at(b, 32),
            used_bytes: u64_at(b, 40),
            unique_chunks: u64_at(b, 48),
            ref_count: u64_at(b, 56),
            file_hash: b[64..96].try_into().unwrap(),
        })
    }
}

// ---------------------------------------------------------------- pack

#[derive(Clone, Debug)]
pub struct PackHead {
    pub pack_id: u32,
    pub codec: Codec,
    pub first_chunk_id: u64,
    pub chunk_count: u32,
    pub uncompressed_len: u64,
    pub compressed_len: u64,
}

impl PackHead {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; PACK_HEAD_LEN];
        b[0..4].copy_from_slice(&self.pack_id.to_le_bytes());
        b[4] = self.codec as u8;
        b[8..16].copy_from_slice(&self.first_chunk_id.to_le_bytes());
        b[16..20].copy_from_slice(&self.chunk_count.to_le_bytes());
        b[20..28].copy_from_slice(&self.uncompressed_len.to_le_bytes());
        b[28..36].copy_from_slice(&self.compressed_len.to_le_bytes());
        b
    }
}

/// A decoded PACK record payload: head, chunk table, and the compressed bytes.
pub struct PackView<'a> {
    pub head: PackHead,
    pub table: Vec<([u8; 32], u32)>,
    pub compressed: &'a [u8],
}

pub fn decode_pack(payload: &[u8]) -> Result<PackView<'_>> {
    if payload.len() < PACK_HEAD_LEN {
        return Err(Error::Format("pack record too short".into()));
    }
    let head = PackHead {
        pack_id: u32_at(payload, 0),
        codec: Codec::from_u8(payload[4])?,
        first_chunk_id: u64_at(payload, 8),
        chunk_count: u32_at(payload, 16),
        uncompressed_len: u64_at(payload, 20),
        compressed_len: u64_at(payload, 28),
    };
    let table_len = (head.chunk_count as usize)
        .checked_mul(PACK_ENTRY_LEN)
        .ok_or_else(|| Error::Format("pack chunk count overflow".into()))?;
    let need = PACK_HEAD_LEN
        .checked_add(table_len)
        .and_then(|n| n.checked_add(head.compressed_len as usize))
        .ok_or_else(|| Error::Format("pack size overflow".into()))?;
    if need != payload.len() {
        return Err(Error::Format("pack record size does not match its header".into()));
    }
    let mut table = Vec::with_capacity(head.chunk_count as usize);
    let mut sum = 0u64;
    for i in 0..head.chunk_count as usize {
        let o = PACK_HEAD_LEN + i * PACK_ENTRY_LEN;
        let len = u32_at(payload, o + 32);
        sum += len as u64;
        table.push((payload[o..o + 32].try_into().unwrap(), len));
    }
    if sum != head.uncompressed_len {
        return Err(Error::Format("pack chunk lengths do not add up".into()));
    }
    Ok(PackView {
        head,
        table,
        compressed: &payload[PACK_HEAD_LEN + table_len..],
    })
}

// ---------------------------------------------------------------- records

pub struct Record {
    pub offset: u64,
    pub kind: u8,
    pub flags: u8,
    pub payload: Vec<u8>,
}

fn encode_rec_header(kind: u8, flags: u8, len: u64) -> [u8; REC_HDR_LEN] {
    let mut h = [0u8; REC_HDR_LEN];
    h[0..4].copy_from_slice(&SYNC.to_le_bytes());
    h[4] = kind;
    h[5] = flags;
    h[8..16].copy_from_slice(&len.to_le_bytes());
    h
}

/// Writes bytes, tracking the file position and a running BLAKE3 of everything written.
pub struct RecordWriter<W: Write> {
    inner: W,
    pub pos: u64,
    hasher: blake3::Hasher,
}

impl<W: Write> RecordWriter<W> {
    pub fn new(inner: W) -> Self {
        RecordWriter {
            inner,
            pos: 0,
            hasher: blake3::Hasher::new(),
        }
    }

    pub fn write_raw(&mut self, b: &[u8]) -> Result<()> {
        self.inner.write_all(b)?;
        self.hasher.update(b);
        self.pos += b.len() as u64;
        Ok(())
    }

    /// Writes one record; returns its file offset.
    pub fn write_record(&mut self, kind: u8, flags: u8, parts: &[&[u8]]) -> Result<u64> {
        let offset = self.pos;
        let len: u64 = parts.iter().map(|p| p.len() as u64).sum();
        let hdr = encode_rec_header(kind, flags, len);
        let mut crc = crc32fast::Hasher::new();
        crc.update(&hdr);
        self.write_raw(&hdr)?;
        for p in parts {
            crc.update(p);
            self.write_raw(p)?;
        }
        self.write_raw(&crc.finalize().to_le_bytes())?;
        Ok(offset)
    }

    /// BLAKE3 of everything written so far (does not consume the hasher).
    pub fn hash_so_far(&self) -> [u8; 32] {
        *self.hasher.finalize().as_bytes()
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()?;
        Ok(())
    }
}

/// The input ended early (`what`), or could not be read at all.
fn cut_short(e: std::io::Error, what: impl Fn() -> String) -> Error {
    if e.kind() == std::io::ErrorKind::UnexpectedEof { Error::Format(what()) } else { Error::Io(e) }
}

/// Reads records sequentially, tracking position and a running BLAKE3.
pub struct RecordReader<R: Read> {
    inner: R,
    pub pos: u64,
    hasher: blake3::Hasher,
    /// Set when the FOOTER record header is reached: hash of every byte before it.
    pub hash_before_footer: Option<[u8; 32]>,
    /// Bytes from the start of `inner` to its end: no record can be longer than that.
    limit: u64,
}

impl<R: Read> RecordReader<R> {
    pub fn new(inner: R) -> Self {
        RecordReader {
            inner,
            pos: 0,
            hasher: blake3::Hasher::new(),
            hash_before_footer: None,
            limit: 1 << 40,
        }
    }

    /// Total length of the input: a damaged record length beyond it is an error instead of a
    /// huge allocation.
    pub fn set_limit(&mut self, len: u64) {
        self.limit = len;
    }

    pub fn read_header_block(&mut self) -> Result<Vec<u8>> {
        let mut b = vec![0u8; HEADER_LEN];
        self.inner
            .read_exact(&mut b)
            .map_err(|e| cut_short(e, || "file shorter than the 4096-byte header".into()))?;
        self.hasher.update(&b);
        self.pos += HEADER_LEN as u64;
        Ok(b)
    }

    /// Passes over `n` bytes unchecked (`hash_before_footer` is of no use afterwards).
    pub fn skip(&mut self, n: u64) -> Result<()> {
        let got = std::io::copy(&mut self.inner.by_ref().take(n), &mut std::io::sink())?;
        if got != n {
            return Err(Error::Format("the file ends before its first pack".into()));
        }
        self.pos += n;
        Ok(())
    }

    /// Next record, or `None` at a clean end of file. A partial record is an error.
    pub fn next_record(&mut self) -> Result<Option<Record>> {
        let mut hdr = [0u8; REC_HDR_LEN];
        let mut got = 0;
        while got < REC_HDR_LEN {
            let n = self.inner.read(&mut hdr[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got == 0 {
            return Ok(None);
        }
        if got < REC_HDR_LEN {
            return Err(Error::Format("file ends inside a record header".into()));
        }
        let offset = self.pos;
        if u32_at(&hdr, 0) != SYNC {
            return Err(Error::Corrupt(format!("bad record sync at offset {offset}")));
        }
        let kind = hdr[4];
        let flags = hdr[5];
        let len = u64_at(&hdr, 8);
        if kind == KIND_FOOTER {
            self.hash_before_footer = Some(*self.hasher.finalize().as_bytes());
        }
        if len > self.limit.saturating_sub(offset) {
            return Err(Error::Corrupt(format!("the record at offset {offset} does not fit in the file")));
        }
        let ends = || format!("file ends inside the record at offset {offset}");
        // The length is not checked yet: a damaged one must not end the program.
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(len as usize)
            .map_err(|_| Error::Corrupt(format!("the record at offset {offset} has an impossible length ({len} bytes)")))?;
        if self.inner.by_ref().take(len).read_to_end(&mut payload)? as u64 != len {
            return Err(Error::Format(ends()));
        }
        let mut crc_bytes = [0u8; 4];
        self.inner.read_exact(&mut crc_bytes).map_err(|e| cut_short(e, ends))?;
        let mut crc = crc32fast::Hasher::new();
        crc.update(&hdr);
        crc.update(&payload);
        if crc.finalize() != u32::from_le_bytes(crc_bytes) {
            return Err(Error::Corrupt(format!("record CRC mismatch at offset {offset}")));
        }
        if kind != KIND_FOOTER {
            self.hasher.update(&hdr);
            self.hasher.update(&payload);
            self.hasher.update(&crc_bytes);
        }
        self.pos += (REC_HDR_LEN + payload.len() + 4) as u64;
        Ok(Some(Record {
            offset,
            kind,
            flags,
            payload,
        }))
    }
}

// ---------------------------------------------------------------- diskmap / stream / index codecs

pub fn encode_diskmap(extents: &[Extent]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + extents.len() * 17);
    b.extend_from_slice(&(extents.len() as u32).to_le_bytes());
    for e in extents {
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&e.len.to_le_bytes());
        b.push(e.kind as u8);
    }
    b
}

pub fn decode_diskmap(b: &[u8]) -> Result<Vec<Extent>> {
    if b.len() < 4 {
        return Err(Error::Format("diskmap too short".into()));
    }
    let n = u32_at(b, 0) as usize;
    if b.len() != 4 + n * 17 {
        return Err(Error::Format("diskmap size does not match its count".into()));
    }
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let o = 4 + i * 17;
        v.push(Extent {
            offset: u64_at(b, o),
            len: u64_at(b, o + 8),
            kind: ExtentKind::from_u8(b[o + 16])?,
        });
    }
    Ok(v)
}

pub fn encode_stream(refs: &[u64]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + refs.len() * 3);
    b.extend_from_slice(&(refs.len() as u64).to_le_bytes());
    for &r in refs {
        put_varint(&mut b, r);
    }
    b
}

pub fn decode_stream(b: &[u8]) -> Result<Vec<u64>> {
    if b.len() < 8 {
        return Err(Error::Format("stream record too short".into()));
    }
    let n = u64_at(b, 0) as usize;
    let mut pos = 8;
    let mut v = Vec::with_capacity(n.min(b.len()));
    for _ in 0..n {
        v.push(get_varint(b, &mut pos)?);
    }
    if pos != b.len() {
        return Err(Error::Format("stream record has trailing bytes".into()));
    }
    Ok(v)
}

#[derive(Clone, Debug)]
pub struct PackDirEntry {
    pub pack_id: u32,
    pub file_offset: u64,
    pub first_chunk_id: u64,
    pub chunk_count: u32,
    pub uncompressed_len: u64,
}

#[derive(Clone, Debug, Default)]
pub struct IndexData {
    pub packs: Vec<PackDirEntry>,
    /// Length of every unique chunk, in chunk id order.
    pub chunk_lens: Vec<u32>,
}

pub fn encode_index(packs: &[PackDirEntry], chunk_lens: &[u32]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(packs.len() as u32).to_le_bytes());
    for p in packs {
        b.extend_from_slice(&p.pack_id.to_le_bytes());
        b.extend_from_slice(&p.file_offset.to_le_bytes());
        b.extend_from_slice(&p.first_chunk_id.to_le_bytes());
        b.extend_from_slice(&p.chunk_count.to_le_bytes());
        b.extend_from_slice(&p.uncompressed_len.to_le_bytes());
    }
    for &l in chunk_lens {
        put_varint(&mut b, l as u64);
    }
    b
}

pub fn decode_index(b: &[u8], unique_chunks: u64) -> Result<IndexData> {
    if b.len() < 4 {
        return Err(Error::Format("index record too short".into()));
    }
    let n = u32_at(b, 0) as usize;
    let mut pos = 4;
    let mut packs = Vec::with_capacity(n.min(b.len() / 32));
    for _ in 0..n {
        if pos + 32 > b.len() {
            return Err(Error::Format("index pack directory truncated".into()));
        }
        packs.push(PackDirEntry {
            pack_id: u32_at(b, pos),
            file_offset: u64_at(b, pos + 4),
            first_chunk_id: u64_at(b, pos + 12),
            chunk_count: u32_at(b, pos + 20),
            uncompressed_len: u64_at(b, pos + 24),
        });
        pos += 32;
    }
    let mut chunk_lens = Vec::with_capacity((unique_chunks as usize).min(b.len()));
    for _ in 0..unique_chunks {
        chunk_lens.push(u32::try_from(get_varint(b, &mut pos)?).map_err(|_| Error::Format("impossible chunk length in the index".into()))?);
    }
    if pos != b.len() {
        return Err(Error::Format("index record has trailing bytes".into()));
    }
    Ok(IndexData { packs, chunk_lens })
}
