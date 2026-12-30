use std::collections::BTreeSet;
const P:u64=4096;
struct D{bad:BTreeSet<u64>,n:u64,pos:u64,t:f64,terr:f64,errs:u64,got:u64,log:Vec<(f64,u64,u64)>}
impl D{fn read(&mut self,s:u64,l:u64)->bool{if s!=self.pos{self.t+=0.010}let b=self.bad.range(s..s+l).next().is_some();if b{self.t+=self.terr;self.errs+=1;self.pos=u64::MAX;false}else{self.t+=(l*P) as f64/150e6;self.pos=s+l;self.got+=l;if self.log.last().map_or(true,|x|self.got-x.2>256){self.log.push((self.t,self.errs,self.got))}true}}}
const B:u64=256;
fn bisect(d:&mut D,s:u64,l:u64){if d.read(s,l)||l==1{return}let h=(l/2).max(1);bisect(d,s,h);bisect(d,s+h,l-h)}
fn linear(d:&mut D,s:u64,l:u64){if d.read(s,l){return}for i in s..s+l{d.read(i,1);}}
fn rescue(d:&mut D){let n=d.n;let nb=n/B; // block states: 0 untried 1 ok 2 failed
 let mut st=vec![0u8;nb as usize];
 let mut skip=1u64;let mut i=0;while i<nb{if d.read(i*B,B){st[i as usize]=1;skip=1;i+=1}else{st[i as usize]=2;i+=1+skip;skip=(skip*2).min(1024)}}
 // backwards over the skipped parts, leave each gap at its first error
 let mut i=nb as i64-1;while i>=0{if st[i as usize]!=0{i-=1;continue}if d.read(i as u64*B,B){st[i as usize]=1;i-=1}else{st[i as usize]=2;i-=1;while i>=0&&st[i as usize]==0{i-=1}}}
 // trim failed blocks from good edges
 let mut left=vec![];for i in 0..nb{if st[i as usize]!=2{continue}let(mut a,mut b)=(i*B,i*B+B);if i>0&&st[i as usize-1]==1{while a<b{let k=d.read(a,1);a+=1;if !k{break}}}if i+1<nb&&st[i as usize+1]==1{while b>a{let k=d.read(b-1,1);b-=1;if !k{break}}}if a<b{left.push((a,b))}}
 // sweep the rest of the gaps
 for i in 0..nb{if st[i as usize]==0&&!d.read(i*B,B){left.push((i*B,i*B+B))}}
 for(a,b)in left{for x in a..b{d.read(x,1);}}}
fn main(){let gib=100u64;let n=gib<<18;let mut r=0x9E3779B97F4A7C15u64;let mut rnd=move|m:u64|{r^=r<<13;r^=r>>7;r^=r<<17;r%m};
 let mut sc:Vec<(&str,BTreeSet<u64>)>=vec![];
 sc.push(("20 single bad sectors",(0..20).map(|_|rnd(n)).collect()));
 let mut b=BTreeSet::new();for _ in 0..5{let s=rnd(n-6000);for i in 0..5120{if rnd(100)<20{b.insert(s+i);}}}sc.push(("5 damaged areas of 20 MiB, 20% bad",b));
 let mut b=BTreeSet::new();let mut s=n/3;while s<n/3+(4<<18){for i in 0..2560{b.insert(s+i);}s+=25600}sc.push(("weak head: 10 of every 100 MiB unreadable, over 4 GiB",b));
 for(name,bad)in sc{println!("## {name} ({} bad 4K sectors, {:.1} MiB)",bad.len(),bad.len() as f64/256.);let good=n-bad.len() as u64;
  for(sn,f)in [("inline bisect",0),("inline 1 MiB then 4K",1),("good areas first",2)]{let mut d=D{bad:bad.clone(),n,pos:0,t:0.,terr:3.0,errs:0,got:0,log:vec![]};
   match f{0=>{for i in 0..n/B{bisect(&mut d,i*B,B)}},1=>{for i in 0..n/B{linear(&mut d,i*B,B)}},_=>rescue(&mut d)};assert_eq!(d.got,good,"{sn}");
   let at=|q:f64|{let g=(good as f64*q) as u64;let x=d.log.iter().find(|x|x.2>=g).copied().unwrap_or((d.t,d.errs,d.got));format!("{:.1} h / {} errors",x.0/3600.,x.1)};
   let after=|e:u64|d.log.iter().filter(|x|x.1<=e).map(|x|x.2).max().unwrap_or(0) as f64/good as f64*100.;
   println!("  {sn:22} all: {:6.1} h, {:6} failed reads | 99% of good data: {} | saved if disk dies after 100 failures: {:.1}%",d.t/3600.,d.errs,at(0.99),after(100));}}}
