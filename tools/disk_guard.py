"""Claude Code PreToolUse hook: blocks commands that can erase or change a disk.

The only way to such a command is tools/vdisk.ps1, which works on throwaway virtual disks only.
Reads the tool call as JSON on stdin. Exit 0 = go on, exit 2 = blocked (also on any error here).
Scripts named in a command are read and checked too, including the scripts those name.
Test: python tools/disk_guard.py --self-test
"""
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VDISK = os.path.normcase(os.path.join(ROOT, "tools", "vdisk.ps1"))

BLOCKED = [
    (r"allow-physical", "writing to physical disks"),
    (r"\bdiskpart\b", "diskpart"),
    (r"\b(initialize|clear|set|reset|update)-disk\b", "changing a disk"),
    (r"\b(new|remove|resize|set)-partition\b", "changing partitions"),
    (r"\b(format|new|set|initialize|optimize|repair)-volume\b", "formatting or changing a volume"),
    (r"\b(new|remove|set|add|reset|repair|clear|initialize|resize)-(storagepool|virtualdisk|physicaldisk|storagetier)\b", "Storage Spaces"),
    (r"physicaldrive", "raw access to a disk"),
    (r"\\\\[.?]\\+(harddisk|volume|globalroot|[a-z]:)", "raw access to a volume"),
    (r"\bformat(\.com)?[\"']?\s+(/\S+\s+)*[\"']?(\$\S+|[a-z]):", "format"),
    (r"\bmkfs|\b(wipefs|sgdisk|gdisk|fdisk|parted|blkdiscard|hdparm)\b", "disk tools"),
    (r"\bof=[\"']?/dev/|/dev/(sd[a-z]|nvme|disk)", "raw access to a disk"),
    (r"\bwsl(\.exe)?\b.*--(mount|unmount)\b", "attaching a disk to WSL"),
    (r"\b(bcdboot|bcdedit|bootsect|bootrec|manage-bde)\b", "changing boot files or BitLocker"),
    (r"\bcipher(\.exe)?\s+/w", "wiping free space"),
    (r"\b(chkdsk|chkntfs)\b[^\n|;&]*\s/[frxbc]\b", "chkdsk with changes"),
    (r"\bvssadmin(\.exe)?\s+(delete|resize|add)\b", "changing shadow storage"),
    (r"\bcimg(\.exe)?\b[^\n]*\b(restore-disk|clone|wim-apply|usb-write|boot-repair|prepare-hw|save-drivers)\b", "Image Rescue commands that write to a disk"),
    (r"\b(rm|rmdir|del|erase|rd|ri|remove-item)\b[^\n;|&]*[\s\"'](/(mnt/)?[a-z]/?|[a-z]:[\\/]?)\*?[\"']?(\s|$|[;|&])", "deleting a whole drive"),
    (r"\s/(mir|purge)\b", "robocopy that deletes files"),
    (r"-e(nc|ncodedcommand)\s+[A-Za-z0-9+/=]{16,}", "an encoded command that cannot be checked"),
]
BLOCKED = [(re.compile(p, re.I), why) for p, why in BLOCKED]

SCRIPT = re.compile(r"""[^\s"'`;|&()<>=,]+\.(?:ps1|psm1|py|sh|bat|cmd)\b|"[^"\n]+\.(?:ps1|psm1|py|sh|bat|cmd)"|'[^'\n]+\.(?:ps1|psm1|py|sh|bat|cmd)'""", re.I)
# The guard's own files: a change needs the user's approval.
OWN = re.compile(r"disk_guard\.py|vdisk\.ps1|\.claude[\\/]+settings", re.I)
WRITES = re.compile(r">|\b(sed\s+-i|rm|mv|cp|tee|del|move|copy|truncate|git\s+(checkout|restore|reset|stash|clean)|set-content|add-content|out-file|remove-item|move-item|copy-item|rename-item)\b|open\(", re.I)


def path_of(name, base):
    name = name.strip("\"'").replace("$PSScriptRoot", base)
    m = re.match(r"^/([a-z])/(.*)", name, re.I)
    if m:
        name = m.group(1) + ":/" + m.group(2)
    return os.path.normpath(os.path.join(base, os.path.expandvars(name)))


def find(text, base, depth=0, seen=None):
    """Why `text` is blocked, or None."""
    seen = set() if seen is None else seen
    for rx, why in BLOCKED:
        m = rx.search(text)
        if m:
            return f"{why} ({m.group(0).strip()[:60]})"
    if depth > 4:
        return "scripts that call each other too deeply to check"
    for name in SCRIPT.findall(text):
        p = path_of(name, base)
        key = os.path.normcase(p)
        if key in seen or key == VDISK or key == os.path.normcase(os.path.abspath(__file__)):
            continue
        seen.add(key)
        if os.path.isfile(p):
            with open(p, encoding="utf-8", errors="replace") as f:
                r = find(f.read(), os.path.dirname(p), depth + 1, seen)
            if r:
                return f"{r} in {name}"
    return None


def decide(call):
    """("ok" | "ask" | "deny", reason)"""
    tool, inp = call.get("tool_name", ""), call.get("tool_input", {})
    if tool in ("Write", "Edit", "NotebookEdit"):
        p = inp.get("file_path") or inp.get("notebook_path") or ""
        return ("ask", "this changes the disk guard itself") if OWN.search(p) else ("ok", "")
    text = inp.get("command", "")
    r = find(text, call.get("cwd") or ROOT)
    if r:
        return "deny", r
    if OWN.search(text) and WRITES.search(re.sub(r"\d?>\s*(&\d|/dev/null|\$null)", "", text)):
        return "ask", "this may change the disk guard itself"
    return "ok", ""


def self_test():
    import tempfile
    d = tempfile.mkdtemp()
    with open(os.path.join(d, "bad.ps1"), "w") as f:
        f.write("$n = 2\nInitialize-Disk -Number $n\n")
    with open(os.path.join(d, "outer.sh"), "w") as f:
        f.write("powershell -File bad.ps1\n")
    deny = [
        "Clear-Disk -Number 2 -RemoveData", "echo x | diskpart", "Format-Volume -DriveLetter E", "format E: /q", "format.com /y E:",
        "cimg clone 4 5 --yes", "target/release/cimg.exe restore-disk a.cimg 5 --yes", "x --allow-physical", "cimg usb-write a.iso 3",
        "dd if=a of=/dev/sdb", "rm -rf /e/", "Remove-Item E:\\ -Recurse", "Remove-Item 'E:\\*' -Recurse", "robocopy a E:\\ /MIR",
        "python -c \"open(r'\\\\.\\PhysicalDrive2','wb')\"", "vssadmin delete shadows /all", "powershell -File bad.ps1", "bash outer.sh",
        "chkdsk E: /f", "powershell -enc SQBuAGkAdABpAGEAbABpAHoAZQA=",
        "powershell -File tools/vdisk.ps1 status; Clear-Disk -Number 2",
    ]
    ok = [
        "cargo test --release", "git clone https://example.com/x", "git status", "rm -f C:/Users/a/tmp/x.txt", "rm -rf target/debug",
        "cimg.exe verify a.cimg", "cimg.exe disks", "powershell -File tools/vdisk.ps1 status", "chkdsk E:", "cargo fmt", "vssadmin list writers",
        "git log --format=%H", "ls /e/", "python tools/disk_guard.py --self-test 2>&1",
    ]
    bad = [c for c in deny if decide({"tool_name": "Bash", "tool_input": {"command": c}, "cwd": d})[0] != "deny"]
    bad += [c for c in ok if decide({"tool_name": "Bash", "tool_input": {"command": c}, "cwd": ROOT})[0] != "ok"]
    ask = [
        {"tool_name": "Edit", "tool_input": {"file_path": ROOT + "\\tools\\vdisk.ps1"}},
        {"tool_name": "Write", "tool_input": {"file_path": ROOT + "\\.claude\\settings.json"}},
        {"tool_name": "Bash", "tool_input": {"command": "sed -i s/a/b/ tools/disk_guard.py"}},
        {"tool_name": "Bash", "tool_input": {"command": "rm .claude/settings.json"}},
    ]
    bad += [str(c) for c in ask if decide(c)[0] != "ask"]
    print("WRONG:\n  " + "\n  ".join(bad) if bad else f"self-test ok ({len(deny)} blocked, {len(ok)} allowed, {len(ask)} ask)")
    return 1 if bad else 0


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        sys.exit(self_test())
    try:
        what, why = decide(json.load(sys.stdin))
    except Exception as e:  # never let a call through unchecked
        what, why = "deny", f"the guard could not check this call: {e!r}"
    if what == "deny":
        print(f"BLOCKED by tools/disk_guard.py: {why}. Use tools/vdisk.ps1 (virtual disks only). Do not work around this.", file=sys.stderr)
        sys.exit(2)
    if what == "ask":
        print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "ask", "permissionDecisionReason": why}}))
    sys.exit(0)
