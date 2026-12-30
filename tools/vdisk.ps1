# Test helper: erases, partitions, formats and restores onto throwaway VHDX files.
# Works on throwaway VHDX files in one fixed folder and on nothing else.
#
# Before every change it proves again that the target is ours:
#   1. no disk is attached except the internal ones listed below and virtual disks;
#   2. the disk is taken from the VHDX file, never from a number given by the caller;
#   3. Windows says it is a file-backed virtual disk, backed by exactly that file, of that size.
# Partitioning uses the disk object found this way, not its number, so renumbering cannot redirect it.
#
# vdisk.ps1 create  -Name a.vhdx -SizeGB 4 [-Style GPT|MBR]
# vdisk.ps1 part    -Name a.vhdx -Fs NTFS|FAT32|exFAT -SizeMB 1000
# vdisk.ps1 restore -Name a.vhdx -Image x.cimg [-Extra --skip-verify,...]
# vdisk.ps1 clone   -Name a.vhdx -Source b.vhdx
# vdisk.ps1 attach | detach | delete | status  -Name a.vhdx
param(
    [Parameter(Mandatory, Position = 0)][ValidateSet('create', 'part', 'restore', 'clone', 'attach', 'detach', 'delete', 'status')][string]$Action,
    [string]$Name, [string]$Source, [string]$Image,
    [ValidateRange(1, 64)][int]$SizeGB = 4, [ValidateRange(16, 65536)][int]$SizeMB = 1000,
    [ValidateSet('GPT', 'MBR')][string]$Style = 'GPT', [ValidateSet('NTFS', 'FAT32', 'exFAT')][string]$Fs = 'NTFS',
    [ValidateSet('--skip-verify', '--no-readback', '--no-vss', '--zero-unallocated')][string[]]$Extra = @()
)
$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'
$folder = Join-Path $env:LOCALAPPDATA 'Temp\image-rescue-vdisk'
$cimg = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release\cimg.exe'
# This PC's internal disks. They are never targets; anything else that is not virtual stops everything.
$internal = 'KINGSTON SA400S37480G', 'WY3-NVME-1TB'

function Get-FilePath([string]$n) {
    if ($n -notmatch '^[A-Za-z0-9-]+\.vhdx$') { throw "REFUSED: '$n' is not a plain .vhdx file name" }
    Join-Path $folder $n
}

function Assert-NoOtherDisks {
    $all = @(Get-CimInstance Win32_DiskDrive -OperationTimeoutSec 20)
    if (-not $all) { throw 'REFUSED: the attached disks could not be listed' }
    foreach ($d in $all) {
        if ($internal -notcontains "$($d.Model)".Trim() -and $d.PNPDeviceID -notlike 'SCSI\DISK&VEN_MSFT&PROD_VIRTUAL_DISK\*') {
            throw "REFUSED: '$($d.Model)' is connected. Unplug external drives first"
        }
    }
}

# The disk object of one of our attached VHDX files, checked right now.
function Get-OwnDisk([string]$n) {
    Assert-NoOtherDisks
    $path = Get-FilePath $n
    $v = Get-VHD -Path $path
    if (-not $v.Attached -or $null -eq $v.DiskNumber) { throw "REFUSED: $n is not attached" }
    $d = Get-Disk -Number $v.DiskNumber
    if ($d.BusType -ne 'File Backed Virtual') { throw "REFUSED: disk $($d.Number) is not virtual ($($d.BusType))" }
    if ($d.Location -ne $path) { throw "REFUSED: disk $($d.Number) does not belong to $path ($($d.Location))" }
    if ($d.Size -ne $v.Size) { throw "REFUSED: disk $($d.Number) has another size than $n" }
    if ($d.IsBoot -or $d.IsSystem) { throw "REFUSED: disk $($d.Number) is a Windows system disk" }
    $d
}

function Invoke-Cimg([string[]]$a) {
    $ErrorActionPreference = 'Continue'
    & $cimg @a 2>&1 | ForEach-Object { ("$_" -split "`r")[-1] } | Where-Object { $_.Trim() }
    if ($LASTEXITCODE -eq 2) { 'finished, but look at the warnings (exit code 2)' }
    elseif ($LASTEXITCODE) { "cimg failed, exit code $LASTEXITCODE"; exit $LASTEXITCODE }
}

switch ($Action) {
    'create' {
        Assert-NoOtherDisks
        New-Item -ItemType Directory -Force $folder | Out-Null
        $p = Get-FilePath $Name
        if (Test-Path $p) { throw "REFUSED: $p already exists" }
        New-VHD -Path $p -SizeBytes ($SizeGB * 1GB) -Dynamic | Out-Null
        Mount-VHD -Path $p
        Initialize-Disk -InputObject (Get-OwnDisk $Name) -PartitionStyle $Style
        "created $Name, disk $((Get-OwnDisk $Name).Number)"
    }
    'part' {
        $part = New-Partition -InputObject (Get-OwnDisk $Name) -Size ($SizeMB * 1MB) -AssignDriveLetter
        if ($part.DiskPath -ne (Get-OwnDisk $Name).Path) { throw 'REFUSED: the new partition is on another disk' }
        Format-Volume -Partition $part -FileSystem $Fs -NewFileSystemLabel "T$Fs" -Confirm:$false | Out-Null
        "$Fs on $($part.DriveLetter):"
    }
    'restore' {
        $img = (Resolve-Path -LiteralPath $Image).Path
        # cimg refuses every disk that is not virtual by itself as well.
        Invoke-Cimg (@('restore-disk', $img, "$((Get-OwnDisk $Name).Number)", '--yes') + $Extra)
    }
    'clone' {
        if ($Source -eq $Name) { throw 'REFUSED: source and target are the same' }
        $from = (Get-OwnDisk $Source).Number
        Invoke-Cimg (@('clone', "$from", "$((Get-OwnDisk $Name).Number)", '--yes') + $Extra)
    }
    'attach' { Mount-VHD -Path (Get-FilePath $Name); "attached $Name, disk $((Get-OwnDisk $Name).Number)" }
    'detach' { Dismount-VHD -Path (Get-FilePath $Name); "detached $Name" }
    'delete' {
        $p = Get-FilePath $Name
        if ((Get-VHD -Path $p).Attached) { throw "REFUSED: $Name is attached" }
        Remove-Item -LiteralPath $p; "deleted $Name"
    }
    'status' {
        Assert-NoOtherDisks
        'only internal and virtual disks are connected'
        if ($Name) { $d = Get-OwnDisk $Name; "$Name is disk $($d.Number), $($d.BusType), $($d.Location)" }
    }
}
