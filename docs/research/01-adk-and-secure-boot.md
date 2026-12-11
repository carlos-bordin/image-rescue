# Research 01 - ADK version and Secure Boot signing

Date: 2026-12-11. Source: web search of Microsoft Learn / Support, Lenovo Press, Microsoft Q&A. Not yet tested on real hardware.

## Findings

1. **2023-signed WinPE media**: `MakeWinPEMedia /ISO <WinPE_amd64 dir> <out.iso> /bootex` produces media whose boot manager is signed with the Windows UEFI CA 2023. Requires ADK 10.1.26100.2454 (Dec 2024) or later. Without `/bootex` the media is signed with the 2011 CA.
2. **Which to use depends on the target firmware's revocation state** (KB5025885): machines that applied the PCA 2011 boot manager revocation will not boot 2011-signed media with Secure Boot on; firmware that still trusts only the 2011 CA needs 2011-signed media. Many admins carry both.
3. **x86 WinPE**: the last add-on with 32-bit WinPE is the Windows 10 version 2004 add-on (10.1.19041.1). Windows 11 ADK add-ons (22H2 onward) have no x86. Confirms the decision to drop x86.
4. **Older ADKs** (10.1.25398.1 and earlier, Win10 2004) need the April 9, 2024 security updates applied to the WinPE image.
5. Manual alternative: copy `bootmgr_EX.efi` (from `Windows\Boot\EFI_EX`) to `Media\bootmgr.efi` and `bootmgfw_EX.efi` to `Media\EFI\Boot\bootx64.efi`.
6. Verification: signature of `\EFI\Microsoft\Boot\bootmgfw.efi` should name "Windows UEFI CA 2023".

## Decisions derived

- Use the **Windows 11 ADK (10.1.26100.x, current) + WinPE add-on**, x64 only. The x86/old-CPU reason for choosing the Windows 10 ADK no longer applies (targets are Haswell and Coffee Lake; both have SSE4.2/POPCNT).
- The ISO builder emits **two variants**: `-2011` (default `MakeWinPEMedia`) and `-2023` (`/bootex`), and the GUI says which to use and when. Test both on Gen2 VM with Secure Boot, M920s and OptiPlex 7020.
- Apply current cumulative update to the WinPE image where feasible.
- Pre-restore db/dbx check (design section 6) stays.

## Still open

- Does moving the recovery partition need WinRE re-registration? (`reagentc` behavior) - to verify in a VM.
- Real behavior of the 2023 media on the OptiPlex 7020 firmware - needs hardware test.

Sources (from web search; summaries not yet cross-checked against the full pages):
- Microsoft Learn, WinPE: Mount and Customize: https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/winpe-mount-and-customize?view=windows-11
- Microsoft Support, Updating Windows bootable media to use the PCA2023 signed boot manager: https://support.microsoft.com/en-us/topic/updating-windows-bootable-media-to-use-the-pca2023-signed-boot-manager-d4064779-0e4e-43ac-b2ce-24f434fcfa0f
- Lenovo Press LP2353, Updating Windows Boot Manager and WinPE with the Windows UEFI CA 2023 Certificate: https://lenovopress.lenovo.com/lp2353-updating-windows-boot-manager-and-winpe-windows-uefi-ca-2023-certificate
- Microsoft Learn, Support for the Windows ADK (Configuration Manager): https://learn.microsoft.com/en-us/intune/configmgr/core/plan-design/configs/support-for-windows-adk
- Microsoft Q&A, WinPE install missing x86 folder: https://learn.microsoft.com/en-us/answers/questions/5610073/winpe-install-missing-x86-folder
