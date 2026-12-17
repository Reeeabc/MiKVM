"""Embed assets/app.manifest as RT_MANIFEST into a PE exe without windres.

Usage: python embed_manifest.py <manifest.xml> <input.exe> <output.exe>

The manifest bytes are placed in a new .rsrc section with a minimal resource
directory tree: type RT_MANIFEST(24) / name 1 / language 0x409.
"""
import struct
import sys


def align(value, alignment):
    return (value + alignment - 1) // alignment * alignment


def u16(data, off):
    return struct.unpack_from('<H', data, off)[0]


def u32(data, off):
    return struct.unpack_from('<I', data, off)[0]


def pack16(value):
    return struct.pack('<H', value)


def pack32(value):
    return struct.pack('<I', value)


def main():
    manifest_path, src_path, dst_path = sys.argv[1:4]
    manifest = open(manifest_path, 'rb').read()
    pe = bytearray(open(src_path, 'rb').read())

    e_lfanew = u32(pe, 0x3C)
    assert pe[e_lfanew:e_lfanew + 4] == b'PE\0\0', 'not a PE file'
    coff = e_lfanew + 4
    num_sections = u16(pe, coff + 2)
    opt_size = u16(pe, coff + 16)
    opt = coff + 20
    magic = u16(pe, opt)
    is_pe32plus = magic == 0x20B
    section_align = u32(pe, opt + 32)
    file_align = u32(pe, opt + 36)
    size_of_image = u32(pe, opt + 56)
    size_of_headers = u32(pe, opt + 60)
    dd_offset = opt + (112 if is_pe32plus else 96)

    # Resource directory: 3 levels (type / name / language) + data entry.
    # Layout: DIRECTORY(16) x3 + ENTRY(8) x3 + DATA_ENTRY(16) + manifest bytes
    header_size = 16 * 3 + 8 * 3 + 16
    rsrc_size = header_size + len(manifest)
    rsrc_va = align(size_of_image, section_align)
    rsrc_raw = align(len(pe), file_align)

    directory = bytearray()
    directory += struct.pack('<IIHHHH', 0, 0, 0, 0, 1, 0)              # root: 1 type entry
    directory += struct.pack('<IIHHHH', 0, 0, 0, 0, 1, 0)              # type: 1 name entry
    directory += struct.pack('<IIHHHH', 0, 0, 0, 0, 1, 0)              # name: 1 lang entry
    directory += struct.pack('<II', (16 * 3) | 0x80000000, 16 * 2)     # root -> type RT_MANIFEST
    directory += struct.pack('<II', 1 | 0x80000000, 16 * 3)            # type -> name 1
    directory += struct.pack('<II', 0x409, header_size)                # name -> lang 0x409
    directory += struct.pack('<IIII', rsrc_va + header_size, len(manifest), 0, 0)
    assert len(directory) == header_size
    rsrc_blob = bytes(directory) + manifest

    # Append a new .rsrc section.
    pe.extend(b'\0' * (rsrc_raw - len(pe)))
    pe.extend(rsrc_blob)
    pe.extend(b'\0' * (align(rsrc_raw + rsrc_size, file_align) - (rsrc_raw + rsrc_size)))

    # Write section header.
    sec_header_off = opt + opt_size
    sh = bytearray(40)
    sh[0:8] = b'.rsrc\0\0\0'
    struct.pack_into('<II', sh, 8, rsrc_size, rsrc_va)
    struct.pack_into('<II', sh, 16, align(rsrc_size, file_align), rsrc_raw)
    struct.pack_into('<I', sh, 36, 0x40000040)  # INITIALIZED_DATA | MEM_READ
    pe[sec_header_off + num_sections * 40: sec_header_off + (num_sections + 1) * 40] = sh

    # Update COFF / OPT header fields.
    struct.pack_into('<H', pe, coff + 2, num_sections + 1)
    struct.pack_into('<I', pe, opt + 56, align(rsrc_va + rsrc_size, section_align))
    struct.pack_into('<I', pe, dd_offset + 2 * 8, rsrc_va)
    struct.pack_into('<I', pe, dd_offset + 2 * 8 + 4, rsrc_size)

    open(dst_path, 'wb').write(pe)
    print(f'embedded manifest: {len(manifest)} bytes, rsrc RVA=0x{rsrc_va:X}, size={rsrc_size}, out={dst_path}')


if __name__ == '__main__':
    main()
