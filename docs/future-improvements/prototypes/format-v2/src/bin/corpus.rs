// corpus <out> <maxMiB> <seed> <dirs...>: whole directories in pseudo-random order, files 4 KiB aligned. Manifest: offset len
use std::{fs,io::{Write,Read},path::*};
fn main(){let a:Vec<String>=std::env::args().collect();let max:u64=a[2].parse::<u64>().unwrap()<<20;let seed=&a[3];
 let mut dirs=vec![];let mut st:Vec<PathBuf>=a[4..].iter().map(PathBuf::from).collect();
 while let Some(d)=st.pop(){if let Ok(r)=fs::read_dir(&d){for e in r.flatten(){if let Ok(t)=e.file_type(){if t.is_dir()&&!t.is_symlink(){st.push(e.path())}}}}dirs.push(d);if dirs.len()>60000{break}}
 dirs.sort_by_key(|d|*blake3::hash(format!("{seed}{}",d.display()).as_bytes()).as_bytes());
 let mut o=std::io::BufWriter::with_capacity(4<<20,fs::File::create(&a[1]).unwrap());let mut m=String::new();let mut pos=0u64;let mut n=0;
 'x:for d in dirs{let mut fs_:Vec<_>=match fs::read_dir(&d){Ok(r)=>r.flatten().filter(|e|e.file_type().map(|t|t.is_file()).unwrap_or(false)).map(|e|e.path()).collect(),_=>continue};fs_.sort();
  let mut taken=0u64;
  for f in fs_{let l=fs::metadata(&f).map(|m|m.len()).unwrap_or(0);if l==0||l>(96<<20){continue}if taken+l>(64<<20){break}
   let mut b=Vec::new();if fs::File::open(&f).and_then(|mut h|h.read_to_end(&mut b)).is_err(){continue}
   m+=&format!("{pos} {}\n",b.len());let p=(b.len()+4095)/4096*4096;b.resize(p,0);o.write_all(&b).unwrap();pos+=p as u64;taken+=p as u64;n+=1;if pos>=max{break 'x}}}
 o.flush().unwrap();fs::write(format!("{}.txt",a[1]),m).unwrap();println!("{} files {} MiB",n,pos>>20);}
