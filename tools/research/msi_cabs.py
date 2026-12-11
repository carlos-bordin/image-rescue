"""Static extraction of embedded cabinet streams from an MSI (OLE/CFB). Reads only; executes nothing."""
import struct, sys, os

ALPHA = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz._"

def decode_name(raw):
    out = []
    for ch in raw:
        c = ord(ch)
        if 0x3800 <= c < 0x4800:
            v = c - 0x3800
            out.append(ALPHA[v & 0x3F]); out.append(ALPHA[(v >> 6) & 0x3F])
        elif 0x4800 <= c < 0x4840:
            out.append(ALPHA[c - 0x4800])
        elif c == 0x4840:
            out.append("<TBL>")
        else:
            out.append(ch)
    return "".join(out)

class CFB:
    def __init__(self, path):
        self.f = open(path, "rb")
        h = self.f.read(512)
        assert h[:8] == bytes.fromhex("D0CF11E0A1B11AE1")
        sh = struct.unpack("<H", h[30:32])[0]; self.ss = 1 << sh
        msh = struct.unpack("<H", h[32:34])[0]; self.mss = 1 << msh
        self.nfat, self.dir_start = struct.unpack("<II", h[44:52])
        self.cutoff = struct.unpack("<I", h[56:60])[0]
        self.minifat_start, self.nminifat = struct.unpack("<II", h[60:68])
        self.difat_start, self.ndifat = struct.unpack("<II", h[68:76])
        difat = list(struct.unpack("<109I", h[76:512]))
        sec = self.difat_start
        for _ in range(self.ndifat):
            d = self.sector(sec); vals = struct.unpack("<%dI" % (self.ss // 4), d)
            difat += vals[:-1]; sec = vals[-1]
        fat = []
        for s in difat:
            if s >= 0xFFFFFFFA: continue
            fat += struct.unpack("<%dI" % (self.ss // 4), self.sector(s))
        self.fat = fat
        self.dirdata = self.chain(self.dir_start)
        self.entries = []
        for i in range(len(self.dirdata) // 128):
            e = self.dirdata[i*128:(i+1)*128]
            nl = struct.unpack("<H", e[64:66])[0]
            name = e[:max(nl-2, 0)].decode("utf-16-le", "replace")
            typ = e[66]
            start = struct.unpack("<I", e[116:120])[0]
            size = struct.unpack("<Q", e[120:128])[0]
            self.entries.append((name, typ, start, size))
        self.ministream = self.chain(self.entries[0][2])[: self.entries[0][3]]
        self.minifat = []
        if self.minifat_start < 0xFFFFFFFA:
            md = self.chain(self.minifat_start)
            self.minifat = list(struct.unpack("<%dI" % (len(md)//4), md))
    def sector(self, n):
        self.f.seek(max(512, self.ss) + n * self.ss); return self.f.read(self.ss)
    def chain(self, start):
        out = bytearray(); s = start; seen = 0
        while s < 0xFFFFFFFA:
            out += self.sector(s); s = self.fat[s]; seen += 1
            if seen > 10_000_000: raise RuntimeError("loop")
        return bytes(out)
    def stream_to(self, entry, dest):
        name, typ, start, size = entry
        if size < self.cutoff:
            out = bytearray(); s = start
            while s < 0xFFFFFFFA:
                out += self.ministream[s*self.mss:(s+1)*self.mss]; s = self.minifat[s]
            open(dest, "wb").write(bytes(out[:size]))
        else:
            with open(dest, "wb") as w:
                s = start; left = size
                while s < 0xFFFFFFFA and left > 0:
                    d = self.sector(s); w.write(d[:left]); left -= self.ss; s = self.fat[s]

if __name__ == "__main__":
    msi, outdir = sys.argv[1], sys.argv[2]
    os.makedirs(outdir, exist_ok=False)
    c = CFB(msi)
    print("entries:", len(c.entries))
    for e in c.entries:
        n = decode_name(e[0])
        if e[1] == 2 and (n.lower().endswith(".cab") or n.startswith("<TBL>") is False and e[3] > 5_000_000):
            dest = os.path.join(outdir, n.replace("<TBL>", "") )
            print("extract", n, e[3]); c.stream_to(e, dest)
