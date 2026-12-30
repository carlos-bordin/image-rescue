import struct,sys
def u16(b,o):return struct.unpack_from('<H',b,o)[0]
def u32(b,o):return struct.unpack_from('<I',b,o)[0]
def u64(b,o):return struct.unpack_from('<Q',b,o)[0]
class Whole(Exception):pass
def fat(f,size):
    b=rd(f,0,512); bps=u16(b,11); spc=b[13]; rsv=u16(b,14); nf=b[16]; root=u16(b,17)
    if b[510:512]!=b'\x55\xaa' or bps not in(512,1024,2048,4096) or spc==0 or spc&(spc-1) or nf not in(1,2) or rsv==0: raise Whole('bpb')
    tot=u16(b,19) or u32(b,32); fsz=u16(b,22) or u32(b,36)
    rs=(root*32+bps-1)//bps; data=rsv+nf*fsz+rs; n=(tot-data)//spc
    if data>=tot or tot*bps>size: raise Whole('geometry')
    kind=12 if n<4085 else 16 if n<65525 else 32
    if (kind==32)!=(u16(b,22)==0): raise Whole('type')
    if fsz*bps*8//kind<n+2: raise Whole('fat too small')
    act=0
    if kind==32 and u16(b,40)&0x80: act=u16(b,40)&15
    if act>=nf: raise Whole('active fat')
    t=rd(f,(rsv+act*fsz)*bps,fsz*bps)
    if kind==32: ent=lambda c:u32(t,c*4)&0x0fffffff
    elif kind==16: ent=lambda c:u16(t,c*2)
    else: ent=lambda c:(u16(t,c*3//2)>>(4 if c&1 else 0))&0xfff
    if t[0]!=b[21]: raise Whole('media byte')
    if nf==2 and not(kind==32 and u16(b,40)&0x80):
        if rd(f,(rsv+fsz)*bps,fsz*bps)!=t: raise Whole('FAT copies differ')
    if kind>12:
        e1=u32(t,4) if kind==32 else u16(t,2)
        if not e1&(0x08000000 if kind==32 else 0x8000): raise Whole('dirty')
    if b[65 if kind==32 else 37]&1: raise Whole('dirty (boot sector flag)')
    cl=bps*spc
    return 'FAT%d'%kind,data*bps,cl,n,[ent(c)!=0 for c in range(2,n+2)]
def exfat(f,size):
    b=rd(f,0,512); bs=1<<b[108]; cs=bs<<b[109]; fo=u32(b,80)*bs; ho=u32(b,88)*bs; n=u32(b,92); root=u32(b,96); vf=u16(b,106)
    if not 9<=b[108]<=12 or b[108]+b[109]>25 or ho+n*cs>size or not 2<=root<n+2: raise Whole('geometry')
    if vf&1 or b[110]!=1: raise Whole('TexFAT')
    if vf&2: raise Whole('dirty')
    off=lambda c:ho+(c-2)*cs
    c=root; seen=0; bm=None
    while bm is None and 2<=c<n+2 and seen<=n:
        d=rd(f,off(c),cs)
        for o in range(0,cs,32):
            if d[o]==0:break
            if d[o]==0x81 and d[o+1]&1==0: bm=(u32(d,o+20),u64(d,o+24));break
        c=u32(rd(f,fo+c*4,4),0); seen+=1
    if not bm or bm[1]!=(n+7)//8: raise Whole('bitmap entry')
    c,left=bm; out=b''
    while left>0:
        if not 2<=c<n+2: raise Whole('bitmap chain')
        out+=rd(f,off(c),min(cs,left)); left-=cs; c=u32(rd(f,fo+c*4,4),0)
    used=[bool(out[i>>3]>>(i&7)&1) for i in range(n)]
    if not used[root-2] or not used[bm[0]-2]: raise Whole('bitmap does not cover itself')
    return 'exFAT',ho,cs,n,used
def ext(f,size):
    s=rd(f,1024,1024); inc=u32(s,96); ro=u32(s,100); com=u32(s,92)
    bs=1024<<u32(s,24); blocks=u32(s,4)|((u32(s,0x150)<<32) if inc&0x80 else 0); first=u32(s,20); bpg=u32(s,32); ipg=u32(s,40)
    isz=u16(s,88) if u32(s,76) else 128
    if inc&4: raise Whole('journal needs recovery')
    if not u16(s,58)&1: raise Whole('not clean')
    known=0x2|0x4|0x10|0x40|0x80|0x100|0x200|0x400|0x1000|0x2000|0x4000|0x8000|0x10000|0x20000
    if inc&~known or inc&(0x10|0x8) or ro&0x200: raise Whole('feature inc=%x ro=%x'%(inc,ro))
    if blocks*bs>size: raise Whole('geometry')
    ds=u16(s,254) if inc&0x80 else 32
    ng=(blocks-first+bpg-1)//bpg; gdb=(ng*ds+bs-1)//bs; res=u16(s,206)
    g=rd(f,(first+1)*bs,gdb*bs); used=[False]*blocks
    def mark(a,n):
        if a+n>blocks: raise Whole('metadata out of range')
        used[a:a+n]=[True]*n
    if first: mark(0,1)
    def pw(x,p):
        while x%p==0:x//=p
        return x==1
    free=0
    for i in range(ng):
        d=g[i*ds:i*ds+ds]; hi=(lambda o:u32(d,o)<<32) if ds>=64 else (lambda o:0)
        bb=u32(d,0)|hi(32); ib=u32(d,4)|hi(36); it=u32(d,8)|hi(40); fl=u16(d,18)
        base=first+i*bpg; cnt=min(bpg,blocks-base)
        mark(bb,1);mark(ib,1);mark(it,(ipg*isz+bs-1)//bs)
        if i==0 or not ro&1 or i==1 or pw(i,3) or pw(i,5) or pw(i,7) : mark(base,min(cnt,1+gdb+res))
        free+=u16(d,12)|((u16(d,44)<<16) if ds>=64 else 0)
        if fl&2: continue
        m=rd(f,bb*bs,bs)
        for k in range(cnt):
            if m[k>>3]>>(k&7)&1: used[base+k]=True
    return 'ext',0,bs,blocks,used
def rd(f,o,n):
    f.seek(o); r=f.read(n)
    if len(r)!=n: raise Whole('short read')
    return r
def detect(f,size):
    b=rd(f,0,2048)
    if b[3:11]==b'EXFAT   ': return exfat(f,size)
    if u16(b,1080)==0xEF53: return ext(f,size)
    if b[82:87]==b'FAT32' or b[54:57]==b'FAT': return fat(f,size)
    raise Whole('unknown')
if __name__=='__main__':
    src,dst=sys.argv[1:3]; f=open(src,'rb'); f.seek(0,2); size=f.tell()
    try: name,base,cl,n,used=detect(f,size)
    except Whole as e: print('WHOLE:',e); sys.exit(3)
    # everything outside the cluster area is kept; free clusters become 0xAA garbage
    o=open(dst,'wb'); f.seek(0); left=size
    while left: x=f.read(min(1<<20,left)); o.write(x); left-=len(x)
    i=0; tail=size-(base+n*cl)
    while i<n:
        if used[i]: i+=1; continue
        j=i
        while j<n and not used[j] and (j-i)*cl<(4<<20): j+=1
        o.seek(base+i*cl); o.write(b'\xAA'*((j-i)*cl)); i=j
    o.close(); print(name,'cluster',cl,'heap at',base,'used MiB %.1f of %.1f'%(sum(used)*cl/2**20,size/2**20),'tail',tail)
