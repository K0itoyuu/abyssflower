"""Encode the checked-in D8 fixtures as ART CompactDex 001 for offline tests.

The original code and class-data regions have enough room for their compact
encodings. Keep padding between items so data offsets can use one translation.
This fixture writer expects the D8 layout produced by regenerate.py.
"""
from pathlib import Path
from struct import pack, pack_into, unpack_from
from zlib import adler32


def uleb(n):
    result = bytearray()
    while n >= 128:
        result.append(128 | (n & 127))
        n >>= 7
    result.append(n)
    return result


def compact(dex):
    def word(pos):
        return unpack_from('<I', dex, pos)[0]

    data_start = word(108)
    main = bytearray(dex[:112] + bytes(24) + dex[112:data_start])
    main[:8] = b'cdex001\0'
    pack_into('<II', main, 32, len(main), 136)
    data = bytearray(bytes(4) + dex[data_start:])
    debug = [0] * word(88)

    def relative(off):
        return off - data_start + 4 if off else 0

    def fix(pos):
        buf, at = (main, pos + 24) if pos < data_start else (data, relative(pos))
        pack_into('<I', buf, at, relative(word(pos)))

    def code(pos, idx):
        regs, ins, outs, tries, info, count = unpack_from('<4HII', dex, pos)
        debug[idx] = relative(info)
        assert max(regs - ins, ins, outs, tries) < 16 and count < 2048
        fields = ((regs - ins) << 12) | (ins << 8) | (outs << 4) | tries
        # Reuse the original instruction stream and its aligned catch table.
        at = relative(pos) + 12
        data[at - 12:at] = bytes(12)
        pack_into('<HH', data, at, fields, count << 5)
        return at

    def members(start):
        pos = start

        def read():
            nonlocal pos
            n = shift = 0
            while True:
                byte = dex[pos]
                pos += 1
                n |= (byte & 127) << shift
                if byte < 128:
                    return n
                shift += 7

        sf, inf, dm, vm = (read() for _ in range(4))
        for _ in range((sf + inf) * 2):
            read()
        encoded = bytearray(dex[start:pos])
        for count in (dm, vm):
            idx = 0
            for _ in range(count):
                diff, flags, off = read(), read(), read()
                idx += diff
                encoded += uleb(diff) + uleb(flags) + uleb(code(off, idx) if off else 0)
        assert len(encoded) <= pos - start
        data[relative(start):relative(pos)] = encoded.ljust(pos - start, b'\0')

    for field in range(60, 104, 8):
        if word(field):
            pack_into('<I', main, field, word(field) + 24)
    for n in range(word(56)):
        fix(word(60) + 4 * n)
    for n in range(word(72)):
        fix(word(76) + 12 * n + 8)
    for n in range(word(96)):
        pos = word(100) + 32 * n
        for delta in (12, 20, 24, 28):
            fix(pos + delta)
        if word(pos + 24):
            members(word(pos + 24))

    mapping = word(52)
    pack_into('<I', main, 52, relative(mapping))
    entries = []
    for n in range(word(mapping)):
        kind, size, pos = unpack_from('<III', dex, mapping + 4 + 12 * n)
        if kind == 7:
            for i in range(size):
                fix(pos + i * 4)
        elif kind in (0x1002, 0x1003):
            cursor = pos
            for _ in range(size):
                for i in range(word(cursor)):
                    fix(cursor + 4 + 4 * i)
                cursor += 4 + 4 * word(cursor)
        elif kind == 0x2006:
            cursor = pos
            for _ in range(size):
                fix(cursor)
                pairs = sum(unpack_from('<III', dex, cursor + 4))
                for i in range(pairs):
                    fix(cursor + 20 + 8 * i)
                cursor += 16 + 8 * pairs
        addr = pos + 24 if 0 < kind <= 8 else relative(pos)
        entries.append((kind, size, addr + 12 if kind == 0x2001 else addr))
    for n, entry in enumerate(sorted(entries, key=lambda x: x[2])):
        pack_into('<III', data, relative(mapping) + 4 + 12 * n, *entry)

    begin = len(data)
    base = min(filter(bool, debug), default=0xffffffff)
    index = []
    for n in range(0, len(debug), 16):
        block = debug[n:n + 16]
        index.append(len(data) - begin)
        data += pack('>H', sum(1 << i for i, off in enumerate(block) if off))
        prev = base
        for off in filter(bool, block):
            data += uleb((off - prev) & 0xffffffff)
            prev = off
    data += bytes(-len(data) % 4)
    table = len(data) - begin
    for off in index:
        data += pack('<I', off)
    pack_into('<I', main, 8, 0)
    pack_into('<8I', main, 104, 0, 0, int(dex[4:7]) >= 37, begin, table, base, 4, len(data))
    checksum = adler32(main[:136])
    for chunk in (main[136:], data):
        checksum = (checksum * 31 ^ adler32(chunk)) & 0xffffffff
    pack_into('<I', main, 8, checksum)
    pack_into('<II', main, 104, len(data), len(main))
    return main + data


def regenerate():
    here = Path(__file__).resolve().parent
    for name in ('flow', 'data', 'lambda'):
        (here / (name + '.cdex')).write_bytes(compact((here / (name + '.dex')).read_bytes()))


if __name__ == '__main__':
    regenerate()
