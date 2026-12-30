// read-only: queue-depth test on one big existing file, unbuffered
use std::os::windows::fs::*;use std::sync::atomic::*;use std::time::Instant;
fn main(){let a:Vec<String>=std::env::args().collect();let len=std::fs::metadata(&a[1]).unwrap().len();
 let run=|qd:usize,bs:usize,stride:usize,base:u64,total:u64|{let n=(total/bs as u64) as usize;let nx=AtomicUsize::new(0);let t=Instant::now();std::thread::scope(|s|{for _ in 0..qd{s.spawn(||{let f=std::fs::OpenOptions::new().read(true).custom_flags(0x2000_0000).open(&a[1]).unwrap();let mut v=vec![0u8;bs+4096];let o=v.as_ptr().align_offset(4096);loop{let i=nx.fetch_add(1,Ordering::Relaxed);if i>=n{return}let off=base+(i*stride) as u64;if off+bs as u64>len{return}f.seek_read(&mut v[o..o+bs],off).unwrap();}});}});total as f64/1e6/t.elapsed().as_secs_f64()};
 println!("{} MiB",len>>20);
 for(bs,st,tot,nm)in[(1<<20,1<<20,2u64<<30,"1 MiB, sequential"),(4<<20,4<<20,2u64<<30,"4 MiB, sequential"),(64<<10,192<<10,256u64<<20,"64 KiB pieces, 128 KiB gaps"),(16<<10,80<<10,96u64<<20,"16 KiB pieces, 64 KiB gaps")]{print!("{nm:>28}:");for(k,q)in[1usize,2,4,8,16,32].into_iter().enumerate(){let span=tot/bs as u64*st as u64;let base=if len>span{((len-span)/7*k as u64)/4096*4096}else{0};print!("  QD{q} {:.0}",run(q,bs,st,base,tot.min(len/st as u64*bs as u64)))}println!(" MB/s")}
 // gap merging: read through 64 KiB gaps in 1 MiB requests; useful = 16/80
 println!("16K/64K gaps read through with 1 MiB requests QD8: useful {:.0} MB/s",run(8,1<<20,1<<20,0,(1u64<<30).min(len))*16./80.);}
