// second full image that copies compressed packs of the first one
use std::collections::{HashMap,HashSet};use std::time::Instant;use std::sync::{Mutex,atomic::*};
fn comp(ps:&[Vec<u8>],lv:i32)->Vec<usize>{let n=AtomicUsize::new(0);let o=Mutex::new(vec![0;ps.len()]);std::thread::scope(|s|{for _ in 0..6{s.spawn(||loop{let i=n.fetch_add(1,Ordering::Relaxed);if i>=ps.len(){return}let mut z=zstd::bulk::Compressor::new(lv).unwrap();z.set_parameter(zstd::zstd_safe::CParameter::WindowLog(27)).unwrap();let l=z.compress(&ps[i]).unwrap().len();o.lock().unwrap()[i]=l;});}});o.into_inner().unwrap()}
fn build(d:&[u8],c:&[(usize,usize,[u8;32])])->(Vec<Vec<u8>>,Vec<Vec<([u8;32],usize)>>){let(mut p,mut t)=(vec![],vec![]);let(mut a,mut b)=(vec![],vec![]);for r in c{a.extend_from_slice(&d[r.0..r.1]);b.push((r.2,r.1-r.0));if a.len()>=4<<20{p.push(std::mem::take(&mut a));t.push(std::mem::take(&mut b))}}if !a.is_empty(){p.push(a);t.push(b)}(p,t)}
fn cut(d:&[u8])->Vec<(usize,usize,[u8;32])>{let mut s=HashSet::new();fastcdc::v2020::FastCDC::new(d,32<<10,128<<10,512<<10).filter_map(|c|{let r=(c.offset,c.offset+c.length);let h=*blake3::hash(&d[r.0..r.1]).as_bytes();s.insert(h).then_some((r.0,r.1,h))}).collect()}
fn main(){let a:Vec<String>=std::env::args().collect();let lv:i32=a[1].parse().unwrap();let mut d=std::fs::read(&a[2]).unwrap();let o=std::fs::read(&a[3]).unwrap();let mb=|x:usize|x as f64/1048576.;
 let(p,t)=build(&d,&cut(&d));let z=comp(&p,lv);
 for pct in [1usize,5,15]{let mut e=d.clone();let mut x=7919u64;let mut ch=0;while ch<d.len()*pct/100{x=x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);let l=(4096usize<<((x>>40)%9)).min(1<<20);let p=((x>>8) as usize%(d.len()-l))/4096*4096;let q=((x>>20) as usize%(o.len()-l))/4096*4096;e[p..p+l].copy_from_slice(&o[q..q+l]);ch+=l}
 let t0=Instant::now();let c=cut(&e);let tc=t0.elapsed().as_secs_f64();let need:HashMap<[u8;32],usize>=c.iter().map(|r|(r.2,r.1-r.0)).collect();
 let(fp,_)=build(&e,&c);let t0=Instant::now();let full:usize=comp(&fp,lv).iter().sum();let tf=t0.elapsed().as_secs_f64();
 for min in [50usize,75]{let mut have=HashSet::new();let mut cp=0;let mut n=0;for i in 0..p.len(){let live:usize=t[i].iter().filter(|k|need.contains_key(&k.0)&&!have.contains(&k.0)).map(|k|k.1).sum();if live*100>=p[i].len()*min{cp+=z[i];n+=1;for k in &t[i]{have.insert(k.0);}}}
 let rest:Vec<_>=c.iter().filter(|r|!have.contains(&r.2)).cloned().collect();let(rp,_)=build(&e,&rest);let t0=Instant::now();let r:usize=comp(&rp,lv).iter().sum();
 println!("{pct}% changed, keep packs >= {min}% live: copied {n}/{} packs, size {:.1} vs fresh {:.1} MiB ({:+.1}%), compress {:.1}s vs {:.1}s (chunk+hash {:.2}s)",p.len(),mb(cp+r),mb(full),((cp+r) as f64/full as f64-1.)*100.,t0.elapsed().as_secs_f64(),tf,tc);}}
 d.clear();}
