import struct,sys
p=sys.argv[1]
f=open(p,'rb'); h=f.read(208)
magic=h[:8]; cb,ver,flags,csz=struct.unpack('<IIII',h[8:24])
img=struct.unpack('<I',h[44:48])[0]; part,tot=struct.unpack('<HH',h[40:44])
def rh(b):
    sz=int.from_bytes(b[:7],'little'); fl=b[7]; off,orig=struct.unpack('<QQ',b[8:24]); return sz,fl,off,orig
xml=rh(h[72:96]); boot=rh(h[96:120])
print('magic',magic,'hdrsize',cb,'version',hex(ver),'flags',hex(flags),'chunk',csz,'images',img,'bootIndex',struct.unpack('<I',h[120:124])[0])
names={0x20000:'XPRESS',0x40000:'LZX',0x80000:'LZMS'}
print('compression:',[n for k,n in names.items() if flags&k], 'readonly' if flags&2 else '')
f.seek(xml[2]); x=f.read(xml[0]).decode('utf-16-le','replace')
print(x[:3500])
