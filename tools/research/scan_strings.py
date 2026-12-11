"""Read-only keyword scan (ASCII + UTF-16LE) of a binary. Prints counts and a few distinct hits per keyword."""
import re, sys, collections
path = sys.argv[1]
terms = sys.argv[2:]
data = open(path, "rb").read()
for t in terms:
    res = collections.OrderedDict()
    for enc, pat in (("a", re.compile(re.escape(t.encode()), re.I)),
                     ("w", re.compile(re.escape(t.encode("utf-16-le")), re.I))):
        for m in pat.finditer(data):
            s = max(0, m.start() - 40); e = min(len(data), m.end() + 60)
            chunk = data[s:e]
            txt = chunk.decode("utf-16-le", "ignore") if enc == "w" else chunk.decode("latin-1")
            txt = re.sub(r"[^\x20-\x7e]", ".", txt)
            res.setdefault((enc, txt), 0); res[(enc, txt)] += 1
    total = sum(res.values())
    print("== %-28s hits=%d distinct=%d" % (t, total, len(res)))
    for (enc, txt), n in list(res.items())[:3]:
        print("     [%s] %s" % (enc, txt))
