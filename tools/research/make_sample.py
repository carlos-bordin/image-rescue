"""Builds a flat sample file from real Windows files (read-only on the source), 4 KiB aligned,
to benchmark the codec on realistic used-disk content. Usage: make_sample.py OUT TARGET_GIB ROOT..."""
import os, sys
out, gib = sys.argv[1], float(sys.argv[2])
roots = sys.argv[3:]
limit = int(gib * (1 << 30))
written = 0
nfiles = 0
with open(out, "wb") as w:
    for root in roots:
        for dp, dn, fn in os.walk(root):
            dn.sort()
            for name in sorted(fn):
                p = os.path.join(dp, name)
                try:
                    if os.path.islink(p):
                        continue
                    sz = os.path.getsize(p)
                    if sz == 0 or sz > (512 << 20):
                        continue
                    with open(p, "rb") as f:
                        data = f.read()
                except OSError:
                    continue
                w.write(data)
                pad = (-len(data)) % 4096
                if pad:
                    w.write(b"\0" * pad)
                written += len(data) + pad
                nfiles += 1
                if written >= limit:
                    print("files", nfiles, "bytes", written)
                    sys.exit(0)
print("files", nfiles, "bytes", written)
