#!/usr/bin/env python3
import os
import sys

zig = os.environ.get("ZIG") or os.path.expanduser("~/.local/share/hc-tui-zig-0.16.0/zig")
args = sys.argv[1:]

# Collect -L search directories.
lib_dirs = []
i = 0
while i < len(args):
    a = args[i]
    if a == "-L" and i + 1 < len(args):
        lib_dirs.append(args[i + 1])
        i += 2
        continue
    elif a.startswith("-L") and len(a) > 2:
        lib_dirs.append(a[2:])
    i += 1

def find_archive(name):
    for d in lib_dirs:
        for cand in (f"lib{name}.a", f"{name}.lib"):
            p = os.path.join(d, cand)
            if os.path.isfile(p):
                return p
    return None

out = [zig, "cc", "-target", "x86_64-windows-gnu"]
i = 0
while i < len(args):
    a = args[i]
    if a == "-l:libpthread.a":
        out.append("-lpthread")
        i += 1
        continue
    if a == "-l" and i + 1 < len(args):
        name = args[i + 1]
        if name == "msvcrt":
            i += 2
            continue
        p = find_archive(name)
        if p:
            out.append(p)
        else:
            out.extend(["-l", name])
        i += 2
        continue
    if a.startswith("-l") and len(a) > 2 and not a.startswith("-l:"):
        name = a[2:]
        if name == "msvcrt":
            i += 1
            continue
        p = find_archive(name)
        if p:
            out.append(p)
            i += 1
            continue
    out.append(a)
    i += 1

os.execv(zig, out)
