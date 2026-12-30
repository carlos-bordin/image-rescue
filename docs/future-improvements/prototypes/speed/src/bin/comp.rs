// comp <threads> <maxMiB> <cfg,cfg> <samples...>  cfg: L18[n=fresh ctx][l=ldm][x=e8][m<MiB>=pack][w=dict..]
use std::sync::{Mutex,atomic::*};use zstd::zstd_safe::*;
fn main(){let a:Vec<String>=std::env::args().collect();let th:usize=a[1].parse().unwrap();let max=a[2].parse::<usize>().unwrap()<<20;
for f in &a[4..]{let mut d=std::fs::read(f).unwrap();d.truncate(max);let ch=spd::chunks(&d);let mut base=0f64;println!("== {f}");
for c in a[3].split(','){let num=|k:char,df:usize|c.find(k).map(|i|c[i+1..].chars().take_while(|x|x.is_ascii_digit()).collect::<String>().parse().unwrap()).unwrap_or(df);
 let lv=num('L',3) as i32;let ps=spd::pack(&d,&ch,num('m',4)<<20);let raw:usize=ps.iter().map(|p|p.len()).sum();let(fresh,ldm,x)=(c.contains('n'),c.contains('l'),c.contains('x'));
 let mk=||{let mut z=CCtx::create();z.set_parameter(CParameter::CompressionLevel(lv)).unwrap();z.set_parameter(CParameter::WindowLog(if lv>=17{27}else{25})).unwrap();if ldm{z.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();}z};
 let nx=AtomicUsize::new(0);let r=Mutex::new((0usize,0f64,0f64));let t=std::time::Instant::now();
 std::thread::scope(|s|{for _ in 0..th{s.spawn(||{let mut z=mk();let mut o=Vec::new();loop{let i=nx.fetch_add(1,Ordering::Relaxed);if i>=ps.len(){return}let t0=spd::cpu();let tmp;let src=if x{let mut b=ps[i].clone();spd::e8(&mut b,true);tmp=b;&tmp}else{&ps[i]};if fresh{z=mk();o=Vec::new()}o.clear();o.reserve(compress_bound(src.len()));z.compress2(&mut o,src).unwrap();let t1=spd::cpu();
 let mut dc=DCtx::create();dc.set_parameter(DParameter::WindowLogMax(27)).unwrap();let mut b=Vec::with_capacity(src.len());dc.decompress(&mut b,&o).unwrap();if x{spd::e8(&mut b,false)}let t2=spd::cpu();assert!(b==ps[i]);let mut g=r.lock().unwrap();g.0+=o.len().min(src.len());g.1+=t1-t0;g.2+=t2-t1}});}});
 let g=r.lock().unwrap();if base==0.{base=g.0 as f64}println!("{c:>10} {:8.2} MiB {:+6.2}%  enc {:7.1} MB/s/core  dec {:5.0}  wall {:.1}s",g.0 as f64/1048576.,(g.0 as f64/base-1.)*100.,raw as f64/1e6/g.1,raw as f64/1e6/g.2,t.elapsed().as_secs_f64());}}}
