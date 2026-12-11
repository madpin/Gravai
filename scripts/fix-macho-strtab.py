"""Realign the string table of a Mach-O dylib that Apple's ld left misaligned.

Apple's ld (Xcode 27) sometimes places the LINKEDIT string table at an offset
that is not 8-byte aligned; macOS 27.2's dyld then refuses the file
("mis-aligned LINKEDIT string pool"). This pads the table to the next 8-byte
boundary and re-signs the file ad hoc. Files that are already aligned are not
touched. Used by scripts/rustc-wrapper.sh for proc-macro dylibs.

Usage: python3 -I fix-macho-strtab.py <dylib>
"""

import struct
import subprocess
import sys

MH_MAGIC_64 = 0xFEEDFACF
LC_SEGMENT_64 = 0x19
LC_SYMTAB = 0x2
LC_CODE_SIGNATURE = 0x1D
PAGE = 0x4000

# Load commands whose (offset, size) pairs point into LINKEDIT, with the byte
# position of the offset field inside the command.
LINKEDIT_DATA_CMDS = {
    0x1E,  # LC_SEGMENT_SPLIT_INFO
    0x26,  # LC_FUNCTION_STARTS
    0x29,  # LC_DATA_IN_CODE
    0x2B,  # LC_DYLIB_CODE_SIGN_DRS
    0x2E,  # LC_LINKER_OPTIMIZATION_HINT
    0x80000033,  # LC_DYLD_EXPORTS_TRIE
    0x80000034,  # LC_DYLD_CHAINED_FIXUPS
}


def load_commands(data):
    ncmds = struct.unpack_from("<I", data, 16)[0]
    off = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, off)
        yield cmd, off
        off += size


def fix(path):
    with open(path, "rb") as f:
        data = bytearray(f.read())
    if struct.unpack_from("<I", data, 0)[0] != MH_MAGIC_64:
        return "not a 64-bit Mach-O"
    symtab = next((o for c, o in load_commands(data) if c == LC_SYMTAB), None)
    if symtab is None:
        return "no symbol table"
    if struct.unpack_from("<I", data, symtab + 16)[0] % 8 == 0:
        return "aligned"

    # Drop the signature first so the string table ends LINKEDIT.
    if any(c == LC_CODE_SIGNATURE for c, _ in load_commands(data)):
        subprocess.run(["codesign", "--remove-signature", path], check=True)
        with open(path, "rb") as f:
            data = bytearray(f.read())

    linkedit = None
    for cmd, off in load_commands(data):
        if cmd == LC_SEGMENT_64 and data[off + 8 : off + 24].rstrip(b"\0") == b"__LINKEDIT":
            linkedit = off
        elif cmd == LC_SYMTAB:
            symtab = off
    if linkedit is None:
        return "no __LINKEDIT"

    stroff, strsize = struct.unpack_from("<II", data, symtab + 16)
    # Everything else in LINKEDIT must come before the string table, or
    # shifting it would leave dangling offsets. Bail out rather than guess.
    symoff = struct.unpack_from("<I", data, symtab + 8)[0]
    others = [symoff]
    for cmd, off in load_commands(data):
        if cmd in LINKEDIT_DATA_CMDS:
            others.append(struct.unpack_from("<I", data, off + 8)[0])
        elif cmd == 0xB:  # LC_DYSYMTAB: indirect symbol table offset
            others.append(struct.unpack_from("<I", data, off + 56)[0])
    if any(o > stroff for o in others):
        return "string table is not last in LINKEDIT; left as is"

    pad = 8 - stroff % 8
    data[stroff:stroff] = b"\0" * pad
    struct.pack_into("<I", data, symtab + 16, stroff + pad)
    vmsize, fileoff, filesize = struct.unpack_from("<QQQ", data, linkedit + 32)
    filesize += pad
    vmsize = max(vmsize, (filesize + PAGE - 1) // PAGE * PAGE)
    struct.pack_into("<QQQ", data, linkedit + 32, vmsize, fileoff, filesize)
    with open(path, "wb") as f:
        f.write(data)
    subprocess.run(["codesign", "-s", "-", "-f", path], check=True, capture_output=True)
    return f"realigned string table (+{pad} bytes)"


if __name__ == "__main__":
    result = fix(sys.argv[1])
    if result.startswith("realigned") or "left as is" in result:
        print(f"fix-macho-strtab: {sys.argv[1]}: {result}", file=sys.stderr)
