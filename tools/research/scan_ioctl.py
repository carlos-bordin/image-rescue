"""Read-only: count x64 'mov reg, imm32' loads of well-known IOCTL/FSCTL codes in a PE. Static hint only (false positives possible)."""
import sys, re, struct
data = open(sys.argv[1], "rb").read()
codes = {
 "FSCTL_GET_NTFS_VOLUME_DATA": 0x00090064,
 "FSCTL_GET_VOLUME_BITMAP": 0x0009006F,
 "FSCTL_LOCK_VOLUME": 0x00090018,
 "FSCTL_UNLOCK_VOLUME": 0x0009001C,
 "FSCTL_DISMOUNT_VOLUME": 0x00090020,
 "FSCTL_ALLOW_EXTENDED_DASD_IO": 0x00090083,
 "FSCTL_GET_RETRIEVAL_POINTERS": 0x00090073,
 "FSCTL_SET_SPARSE": 0x000900C4,
 "FSCTL_QUERY_FILE_REGIONS": 0x00090284,
 "FSCTL_GET_NTFS_FILE_RECORD": 0x00090068,
 "FSCTL_READ_USN_JOURNAL": 0x000900BB,
 "IOCTL_DISK_GET_DRIVE_LAYOUT_EX": 0x00070050,
 "IOCTL_DISK_SET_DRIVE_LAYOUT_EX": 0x0007C054,
 "IOCTL_DISK_CREATE_DISK": 0x0007C058,
 "IOCTL_DISK_UPDATE_PROPERTIES": 0x00070140,
 "IOCTL_DISK_GET_LENGTH_INFO": 0x0007405C,
 "IOCTL_DISK_GET_DRIVE_GEOMETRY_EX": 0x000700A0,
 "IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS": 0x00560000,
 "IOCTL_STORAGE_QUERY_PROPERTY": 0x002D1400,
 "IOCTL_DISK_DELETE_DRIVE_LAYOUT": 0x0007C100,
 "IOCTL_DISK_IS_WRITABLE": 0x00070024,
 "IOCTL_DISK_VERIFY": 0x00070014,
}
for name, c in codes.items():
    needle = struct.pack("<I", c)
    n = 0; pos = 0
    while True:
        i = data.find(needle, pos)
        if i < 0: break
        # preceding opcode: B8-BF (mov r32,imm32) or 41 B8-BF (mov r8d-r15d,imm32) or C7 (mov r/m32, imm32)
        if i >= 1 and (0xB8 <= data[i-1] <= 0xBF):
            n += 1
        pos = i + 1
    print("%-40s 0x%08X  mov-imm hits: %d" % (name, c, n))
