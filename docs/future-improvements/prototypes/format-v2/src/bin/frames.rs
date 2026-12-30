// frames <level> <threads> <packs per corpus> <configs,comma> <corpus...>   config: s64 = solid, f4 = 4 MiB frames, k512 = 512 KiB frames, p8f1 = 1 MiB frames with the pack's first 8 MiB as prefix
use std::sync::{Mutex,atomic::*};use zstd::zstd_safe::*;
fn cut(l:&[u32],from:usize,t:usize)->Vec<(usize,usize)>{let mut v=vec![];let mut at=0;let mut s=from;for &x in l{at+=x as usize;if at<=from{continue}if at-s>=t{v.push((s,at));s=at}}if s<at{v.push((s,at))}v}
fn cctx(level:i32,wl:u32,ldm:bool)->CCtx<'static>{let mut c=CCtx::create();c.set_parameter(CParameter::CompressionLevel(level)).unwrap();c.set_parameter(CParameter::WindowLog(wl)).unwrap();if ldm{c.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();}c}
fn main(){let a:Vec<String>=std::env::args().collect();let level:i32=a[1].parse().unwrap();let th:usize=a[2].parse().unwrap();let n:usize=a[3].parse().unwrap();let cfg:Vec<&str>=a[4].split(',').collect();
 let wl=if level>=17{27}else if level>=9{25}else if level>=3{24}else{20};
 for co in &a[5..]{let(mut ps,tot)=v2::packs(co,64<<20);let avail=ps.len();ps.truncate(n);
 let raw:usize=ps.iter().map(|p|p.0.len()).sum();
 let res:Vec<Mutex<[f64;5]>>=cfg.iter().map(|_|Mutex::new([0.;5])).collect();let next=AtomicUsize::new(0);
 std::thread::scope(|s|{for _ in 0..th{s.spawn(||loop{let i=next.fetch_add(1,Ordering::Relaxed);if i>=cfg.len()*ps.len(){return}let (ci,pi)=(i%cfg.len(),i/cfg.len());let c=cfg[ci];let(d,l)=&ps[pi];
  let (pre,fr)=if c=="s64"{(0,vec![(0,d.len())])}else if let Some(r)=c.strip_prefix('p'){let(x,y)=r.split_once('f').unwrap();let p=x.parse::<usize>().unwrap()<<20;let v0=cut(l,0,p);let e=v0[0].1;let mut v=vec![(0,e)];v.extend(cut(l,e,y.parse::<usize>().unwrap()<<20));(e,v)}else if let Some(k)=c.strip_prefix('k'){(0,cut(l,0,k.parse::<usize>().unwrap()<<10))}else{(0,cut(l,0,c[1..].parse::<usize>().unwrap()<<20))};
  let mx=fr.iter().map(|f|f.1-f.0).max().unwrap();let need=(usize::BITS-(mx+pre).leading_zeros()) as u32;let w=wl.min(need.max(20));let ldm=level>=9&&(mx+pre)>(8<<20);
  let mut cc=cctx(level,w,ldm);let t0=v2::cpu();let mut out=vec![];
  for(k,f)in fr.iter().enumerate(){let src=&d[f.0..f.1];let mut b=Vec::with_capacity(compress_bound(src.len()));if pre>0&&k>0{cc.ref_prefix(&d[..pre]).unwrap();}cc.compress2(&mut b,src).unwrap();if b.len()>=src.len(){b.clear();b.extend_from_slice(src);b.push(0)}out.push(b)}
  let t1=v2::cpu();let mut dc=DCtx::create();dc.set_parameter(DParameter::WindowLogMax(27)).unwrap();let mut buf=vec![];
  let t1b=v2::cpu();for(k,f)in fr.iter().enumerate(){buf.clear();buf.reserve(f.1-f.0);if out[k].len()==f.1-f.0+1{continue}if pre>0&&k>0{dc.ref_prefix(&d[..pre]).unwrap();}dc.decompress(&mut buf,&out[k]).unwrap();assert!(buf==d[f.0..f.1]);}
  let t2=v2::cpu();let mut r=res[ci].lock().unwrap();r[0]+=out.iter().map(|b|b.len()).sum::<usize>() as f64;r[1]+=t1-t0;r[2]+=t2-t1b;r[3]+=fr.len() as f64;r[4]=r[4].max(cc.sizeof() as f64);});}});
 let base=res[0].lock().unwrap()[0];println!("== {} L{level}: {} MiB in, {} packs of {avail}, corpus {} MiB",co.rsplit('/').next().unwrap(),raw>>20,ps.len(),tot>>20);
 for(c,r)in cfg.iter().zip(&res){let r=r.lock().unwrap();println!("{c:>7} size {:8.1} MiB  {:+6.2}% vs {}  ratio {:.3}  enc {:6.1} MB/s/core  dec {:5.0} MB/s  frames {:4}  ctx {:4.0} MiB",r[0]/1048576.,(r[0]/base-1.)*100.,cfg[0],raw as f64/r[0],raw as f64/1e6/r[1],raw as f64/1e6/r[2],r[3],r[4]/1048576.);}}}
