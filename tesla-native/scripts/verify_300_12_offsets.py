#!/usr/bin/env python3
"""Offline audit of Tesla INFOZ 2026.26.300.12 GNU Build IDs against RootFS SquashFS dump."""

import struct
import subprocess
import sys

EXPECTED = {
    "usr/tesla/UI/lib/libQtCarGUI.so.1.0.0": "0147f4ffc29fd026a514be5731fd1538eccc12e4",
    "usr/tesla/UI/lib/libQtCarUIFramework.so.1.0.0": "59308955e11b64e2b641d7768ef6b83e52dbbd03",
    "usr/lib/libQtCore.so.4.8.7": "1891d29cc9aa122792d193171e69eab2ee0be90b",
    "lib/libc.so.6": "9c60f27eedd997c4e28965b4d5ca8da954acf093",
}


def read_elf_build_id(head: bytes) -> str:
    if head[:4] != b"\x7fELF":
        raise ValueError("not an ELF binary")
    e_phoff = struct.unpack_from("<Q", head, 0x20)[0]
    e_phentsize, e_phnum = struct.unpack_from("<HH", head, 0x36)
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, _, p_offset, _, _, p_filesz = struct.unpack_from("<IIQQQQ", head, off)
        if p_type == 4 and p_offset + p_filesz <= len(head):
            pos = p_offset
            end = p_offset + p_filesz
            while pos + 12 <= end:
                namesz, descsz, ntype = struct.unpack_from("<III", head, pos)
                pos += 12
                name = head[pos : pos + namesz]
                pos += (namesz + 3) & ~3
                desc = head[pos : pos + descsz]
                pos += (descsz + 3) & ~3
                if ntype == 3 and name.rstrip(b"\x00") == b"GNU":
                    return desc.hex()
    raise ValueError("NT_GNU_BUILD_ID not found")


def main() -> int:
    if len(sys.argv) != 2:
        print(f"Usage: {sys.argv[0]} /path/to/nvme0n1p2.img", file=sys.stderr)
        return 2
    img = sys.argv[1]
    for rel_path, expected_id in EXPECTED.items():
        proc = subprocess.Popen(
            ["7z", "e", "-so", img, rel_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        assert proc.stdout is not None
        head = proc.stdout.read(65536)
        proc.terminate()
        actual_id = read_elf_build_id(head)
        if actual_id != expected_id:
            print(f"FAIL {rel_path}: expected {expected_id}, got {actual_id}", file=sys.stderr)
            return 1
        print(f"OK   {rel_path} -> {actual_id}")
    print("PASS: all 4 firmware 2026.26.300.12 Build IDs match profile")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
