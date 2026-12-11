param([string]$Exe,[string]$OutDir)
# Data-only extraction of PE resources (LOAD_LIBRARY_AS_DATAFILE). Nothing in the target is executed.
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class ResX {
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern IntPtr LoadLibraryEx(string f, IntPtr h, uint fl);
  [DllImport("kernel32.dll")] public static extern bool FreeLibrary(IntPtr h);
  public delegate bool EnumNameProc(IntPtr m, IntPtr type, IntPtr name, IntPtr p);
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool EnumResourceNames(IntPtr m, string type, EnumNameProc cb, IntPtr p);
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern IntPtr FindResource(IntPtr m, IntPtr name, string type);
  [DllImport("kernel32.dll", SetLastError=true)] public static extern IntPtr LoadResource(IntPtr m, IntPtr r);
  [DllImport("kernel32.dll", SetLastError=true)] public static extern IntPtr LockResource(IntPtr h);
  [DllImport("kernel32.dll", SetLastError=true)] public static extern uint SizeofResource(IntPtr m, IntPtr r);
  public static List<string> Names(IntPtr m, string type) {
    var l = new List<string>();
    EnumNameProc cb = (mm, t, n, p) => {
      if (((long)n >> 16) == 0) l.Add("#" + ((long)n).ToString()); else l.Add(Marshal.PtrToStringUni(n));
      return true; };
    EnumResourceNames(m, type, cb, IntPtr.Zero);
    return l;
  }
  public static byte[] Get(IntPtr m, string type, string name) {
    IntPtr np = name.StartsWith("#") ? (IntPtr)long.Parse(name.Substring(1)) : Marshal.StringToHGlobalUni(name);
    IntPtr r = FindResource(m, np, type); if (r == IntPtr.Zero) return null;
    uint sz = SizeofResource(m, r); IntPtr h = LoadResource(m, r); IntPtr p = LockResource(h);
    byte[] b = new byte[sz]; Marshal.Copy(p, b, 0, (int)sz); return b;
  }
}
"@
New-Item -ItemType Directory -Path $OutDir -ErrorAction Stop | Out-Null
$h = [ResX]::LoadLibraryEx($Exe, [IntPtr]::Zero, 0x2)  # LOAD_LIBRARY_AS_DATAFILE
if ($h -eq [IntPtr]::Zero) { throw "LoadLibraryEx failed" }
foreach ($t in 'MSI','EXE','PSMOUNTER','DAT','RTF') {
  foreach ($n in [ResX]::Names($h,$t)) {
    $b = [ResX]::Get($h,$t,$n)
    if ($b) {
      $safe = ($n -replace '[^A-Za-z0-9_\.-]','_')
      $f = Join-Path $OutDir ("{0}_{1}.bin" -f $t,$safe)
      [IO.File]::WriteAllBytes($f,$b)
      "{0,-10} {1,-30} {2,12} bytes  magic={3}" -f $t,$n,$b.Length,(($b[0..7]|ForEach-Object{$_.ToString('X2')}) -join '')
    }
  }
}
[ResX]::FreeLibrary($h) | Out-Null
