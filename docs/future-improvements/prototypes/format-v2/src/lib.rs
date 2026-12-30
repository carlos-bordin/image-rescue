use windows_sys::Win32::System::Threading::*;use windows_sys::Win32::Foundation::FILETIME;
pub fn cpu()->f64{unsafe{let z=||FILETIME{dwLowDateTime:0,dwHighDateTime:0};let(mut a,mut b,mut k,mut u)=(z(),z(),z(),z());GetThreadTimes(GetCurrentThread(),&mut a,&mut b,&mut k,&mut u);let f=|t:FILETIME|((t.dwHighDateTime as u64)<<32|t.dwLowDateTime as u64) as f64/1e7;f(k)+f(u)}}
/// Unique chunks (dedup) packed as our writer does: Vec<(data, chunk lens)>
pub fn packs(path:&str,pack:usize)->(Vec<(Vec<u8>,Vec<u32>)>,u64){let f=std::io::BufReader::with_capacity(4<<20,std::fs::File::open(path).unwrap());
 let mut seen=std::collections::HashSet::new();let mut out=vec![];let mut d=vec![];let mut l=vec![];let mut t=0u64;
 for c in fastcdc::v2020::StreamCDC::new(f,32<<10,128<<10,512<<10){let c=c.unwrap();t+=c.data.len() as u64;if seen.insert(*blake3::hash(&c.data).as_bytes()){d.extend_from_slice(&c.data);l.push(c.data.len() as u32);if d.len()>=pack{out.push((std::mem::take(&mut d),std::mem::take(&mut l)))}}}
 if d.len()>pack/2{out.push((d,l))}(out,t)}
