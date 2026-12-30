P=$1; W=$(mktemp -d) && cd "$W" || exit 1
apt-get download dosfstools exfatprogs >/dev/null 2>&1; for d in *.deb; do dpkg -x $d x; done; modprobe exfat
export PATH=$W/x/usr/sbin:$PATH; which mkfs.fat mkfs.exfat
t(){ ( n=$1; sz=$2; shift 2; mkdir "$W/$n" && cd "$W/$n" && mkdir m || exit 1; truncate -s $sz a.img; "$@" a.img >/dev/null 2>&1 || { echo "$n mkfs FAILED"; exit; }
 mount -o loop a.img m || { echo "$n mount FAILED"; exit; }
 for i in $(seq 1 40); do mkdir -p m/d$((i%5)); head -c $((i*${K:-17000})) /dev/urandom > m/d$((i%5))/f$i; done
 for i in 3 9 14 22 31; do rm m/d$((i%5))/f$i; done; head -c ${F:-900000} /dev/urandom > m/frag; sync
 cp a.img live.img; (cd m; find . -type f -exec sha256sum {} + | sort) > h1; umount m
 echo "-- $n"; python3 -I $P/used.py live.img l.img | sed 's/^/ while mounted: /'
 python3 -I $P/used.py a.img b.img || exit
 case $n in FAT*) fsck.fat -n b.img >o; r=$?;; exFAT*) fsck.exfat -n b.img >o; r=$?;; *) e2fsck -fn b.img >o 2>&1; r=$?;; esac; echo " fsck exit $r: $(tail -1 o)"
 mount -o loop,ro b.img m; (cd m; find . -type f -exec sha256sum {} + | sort) > h2; umount m; cmp h1 h2 && echo " files identical: $(wc -l < h2)" ) > "$W/$1.log" 2>&1; }
(K=3000 F=100000 t FAT12 8M mkfs.fat -F12) & t FAT16 64M mkfs.fat -F16 & t FAT32 128M mkfs.fat -F32 & t FAT32-4Kn 512M mkfs.fat -F32 -S4096 & wait
cat *.log; cd /; rm -rf "$W"
