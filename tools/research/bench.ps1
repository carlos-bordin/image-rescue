param([string]$Sample,[string]$OutDir,[string[]]$Runs)
# Each run: "name|args". Reports wall time, peak working set, image size, ratio.
$exe = "C:\projects\image_cloning_software\target\release\cimg.exe"
$srcLen = (Get-Item $Sample).Length
"{0,-26} {1,9} {2,10} {3,8} {4,9} {5,9}" -f 'run','image MiB','ratio','time s','MB/s','peakRAM MiB'
foreach ($r in $Runs) {
  $name,$a = $r.Split('|',2)
  $out = Join-Path $OutDir "$name.cimg"
  if (Test-Path $out) { Remove-Item $out -Force }
  $argv = @('create',('"{0}"' -f $Sample),('"{0}"' -f $out),'--no-verify') + ($a -split '\s+' | Where-Object { $_ })
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process -FilePath $exe -ArgumentList $argv -PassThru -NoNewWindow -RedirectStandardOutput "$OutDir\$name.log" -RedirectStandardError "$OutDir\$name.err"
  $peak = 0
  while (-not $p.HasExited) { try { $p.Refresh(); if ($p.PeakWorkingSet64 -gt $peak) { $peak = $p.PeakWorkingSet64 } } catch {}; Start-Sleep -Milliseconds 200 }
  $p.WaitForExit()
  $sw.Stop()
  if (-not ((Test-Path $out) -and ((Get-Content "$OutDir\$name.log" -Raw) -match 'ratio'))) { "{0,-26} FAILED: {1}" -f $name, ((Get-Content "$OutDir\$name.err" -Raw) -replace "`r|`n",' ') ; continue }
  $len = (Get-Item $out).Length
  "{0,-26} {1,9:N0} {2,9:N2}x {3,8:N1} {4,9:N1} {5,9:N0}" -f $name, ($len/1MB), ($srcLen/$len), $sw.Elapsed.TotalSeconds, ($srcLen/1MB/$sw.Elapsed.TotalSeconds), ($peak/1MB)
}
