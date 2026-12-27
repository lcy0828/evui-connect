#!/usr/bin/env python3
"""
Strict offline ELF `.dynsym` verifier for `libEvuiQtCarView.so` against Tesla INFOZ `2026.26.300.12` binaries.

Checks:
1. `libEvuiQtCarView.so` exports ONLY `LoadPlugin` and `evui_qtcar_register_apps_dir` (zero symbol pollution in QtCar).
2. Every undefined dynamic symbol (`SHN_UNDEF`, `STB_GLOBAL`) required by `libEvuiQtCarView.so` is exported by
   `QtCar`'s host libraries (`libQtCarGUI.so.1.0.0`, `libQtCarUIFramework.so.1.0.0`, `libQtCore.so.4.8.7`,
   `libc.so.6`, `libstdc++.so.6`).
"""
import struct
import sys
from pathlib import Path


def parse_dynsym(elf_path: Path):
    data = elf_path.read_bytes()
    if data[:4] != b"\x7fELF" or data[4] != 2:
        raise RuntimeError(f"{elf_path} is not ELF64")
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    shdrs = [
        struct.unpack_from("<IIQQQQIIQQ", data, e_shoff + i * e_shentsize)
        for i in range(e_shnum)
    ]
    shstr_s = shdrs[e_shstrndx]
    shstr = data[shstr_s[4] : shstr_s[4] + shstr_s[5]]

    dynsym = dynstr = None
    for s in shdrs:
        end = shstr.find(b"\x00", s[0])
        name = shstr[s[0]:end].decode("utf-8", "ignore")
        if name == ".dynsym":
            dynsym = s
        elif name == ".dynstr":
            dynstr = data[s[4] : s[4] + s[5]]

    defined = set()
    undefined_global = set()
    if dynsym and dynstr:
        off, size, entsize = dynsym[4], dynsym[5], dynsym[9]
        for i in range(size // entsize):
            st_name, st_info, _, st_shndx, _, _ = struct.unpack_from(
                "<IBBHQQ", data, off + i * entsize
            )
            if st_name == 0:
                continue
            end = dynstr.find(b"\x00", st_name)
            sym = dynstr[st_name:end].decode("utf-8", "ignore")
            bind = st_info >> 4
            if st_shndx != 0:
                defined.add(sym)
            elif bind == 1:  # STB_GLOBAL (non-weak)
                undefined_global.add(sym)
    return defined, undefined_global


def main() -> int:
    if len(sys.argv) < 3:
        print(f"Usage: {sys.argv[0]} <libEvuiQtCarView.so> <host_so_1> [<host_so_2> ...]", file=sys.stderr)
        return 2

    plugin_path = Path(sys.argv[1])
    host_paths = [Path(p) for p in sys.argv[2:]]

    plugin_def, plugin_undef = parse_dynsym(plugin_path)
    allowed_exports = {"LoadPlugin", "evui_qtcar_register_apps_dir", "_fini", "_init"}
    unexpected_exports = sorted(s for s in plugin_def if s not in allowed_exports and not s.startswith("__bss") and s not in {"_edata", "_end"})
    if unexpected_exports:
        print(f"FAIL: unexpected exported symbols in {plugin_path.name}: {unexpected_exports}", file=sys.stderr)
        return 1

    if not {"LoadPlugin", "evui_qtcar_register_apps_dir"}.issubset(plugin_def):
        print(f"FAIL: missing required plugin entry exports in {plugin_path.name}: {plugin_def}", file=sys.stderr)
        return 1

    host_exports = set()
    for hp in host_paths:
        defs, _ = parse_dynsym(hp)
        host_exports |= defs

    missing = sorted(s for s in plugin_undef if s not in host_exports)
    if missing:
        print(f"FAIL: {len(missing)} unresolved symbols against Tesla 2026.26.300.12 RootFS:", file=sys.stderr)
        for m in missing:
            print(f"  - {m}", file=sys.stderr)
        return 1

    print(
        f"PASS: {plugin_path.name} exports {sorted(plugin_def & {'LoadPlugin', 'evui_qtcar_register_apps_dir'})} "
        f"and all {len(plugin_undef)} required host C++/Qt4/QtCar/glibc symbols matched 2026.26.300.12 RootFS 100%."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
