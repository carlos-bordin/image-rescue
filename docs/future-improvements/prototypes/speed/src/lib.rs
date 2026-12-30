use windows_sys::Win32::System::Threading::*;use windows_sys::Win32::Foundation::FILETIME;
pub fn cpu()->f64{unsafe{let z=||FILETIME{dwLowDateTime:0,dwHighDateTime:0};let(mut a,mut b,mut k,mut u)=(z(),z(),z(),z());GetThreadTimes(GetCurrentThread(),&mut a,&mut b,&mut k,&mut u);let f=|t:FILETIME|((t.dwHighDateTime as u64)<<32|t.dwLowDateTime as u64) as f64/1e7;f(k)+f(u)}}
pub fn chunks(d:&[u8])->Vec<(usize,usize)>{let mut seen=std::collections::HashSet::new();fastcdc::v2020::FastCDC::new(d,32<<10,128<<10,512<<10).filter_map(|c|{let r=(c.offset,c.offset+c.length);seen.insert(*blake3::hash(&d[r.0..r.1]).as_bytes()).then_some(r)}).collect()}
pub fn pack(d:&[u8],c:&[(usize,usize)],size:usize)->Vec<Vec<u8>>{let mut o=vec![];let mut p=Vec::with_capacity(size+(512<<10));for r in c{p.extend_from_slice(&d[r.0..r.1]);if p.len()>=size{o.push(std::mem::replace(&mut p,Vec::with_capacity(size+(512<<10))))}}if !p.is_empty(){o.push(p)}o}
/// x86 E8/E9 relative->absolute within one buffer (reversible, LZMA-SDK-like idea, simple variant)
pub fn e8(b:&mut [u8],enc:bool){let n=b.len() as i64;let mut i=0usize;while i+5<=b.len(){if b[i]&0xFE==0xE8{let v=i32::from_le_bytes(b[i+1..i+5].try_into().unwrap()) as i64;let p=i as i64;
 // same trick as WIM/LZX: map valid relative targets to absolute, keep it a bijection
 if enc{if v>=-p&&v<n-p{let a=v+p;b[i+1..i+5].copy_from_slice(&(a as i32).to_le_bytes());}else if v>=n-p&&v<n{b[i+1..i+5].copy_from_slice(&((v-n) as i32).to_le_bytes());}}
 else{if v>=0&&v<n{b[i+1..i+5].copy_from_slice(&((v-p) as i32).to_le_bytes());}else if v<0&&v>=-p{b[i+1..i+5].copy_from_slice(&((v+n) as i32).to_le_bytes());}}
 i+=5}else{i+=1}}}
