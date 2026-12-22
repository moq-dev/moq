"""The 188-byte MPEG-TS primitives the graders and generators in this directory share (H.222.0)."""

SIZE = 188
SYNC = 0x47
NULL = 0x1FFF
# The 33-bit PTS/DTS and PCR base wrap here, about 26.5 h in.
STAMP_WRAP = 1 << 33
# The full PCR (base * 300 + extension), in 27 MHz ticks, wraps here.
PCR_WRAP = STAMP_WRAP * 300


def packets(data):
    """`data` split into its packets, refusing anything but whole, synced 188-byte packets."""
    if len(data) % SIZE or any(data[at] != SYNC for at in range(0, len(data), SIZE)):
        raise ValueError("expected aligned 188-byte TS packets")
    return [data[at : at + SIZE] for at in range(0, len(data), SIZE)]


def read(path):
    """The packets of the file at `path` (see `packets`)."""
    with open(path, "rb") as f:
        return packets(f.read())


def pid(pkt):
    return (pkt[1] & 0x1F) << 8 | pkt[2]


def pusi(pkt):
    """Whether a PES or section starts in this packet."""
    return bool(pkt[1] & 0x40)


def payload_offset(pkt):
    """The packet's first payload byte, or None when it carries none."""
    control = pkt[3] >> 4 & 3
    if not control & 1:
        return None
    at = 5 + pkt[4] if control & 2 else 4
    return at if at < SIZE else None


def payload(pkt):
    """The packet's payload, empty when it carries none."""
    at = payload_offset(pkt)
    return b"" if at is None else pkt[at:]


def adaptation(pkt):
    """The packet's adaptation field after its length byte, empty when it has none."""
    if not pkt[3] & 0x20 or not pkt[4]:
        return b""
    return pkt[5 : 5 + pkt[4]]


def pcr(pkt):
    """The packet's PCR in 27 MHz ticks, or None. A field shorter than a PCR holds none, whatever
    its flag says."""
    field = adaptation(pkt)
    if len(field) < 7 or not field[0] & 0x10:
        return None
    base = int.from_bytes(field[1:5], "big") << 1 | field[5] >> 7
    return base * 300 + ((field[5] & 1) << 8 | field[6])


def pcr_field(ticks):
    """The six bytes of a PCR (or OPCR) at `ticks` 27 MHz ticks, wrapped to 42 bits."""
    base, ext = divmod(ticks % PCR_WRAP, 300)
    return (base << 15 | 0x7E00 | ext).to_bytes(6, "big")


def timestamp(field):
    """A 33-bit PTS/DTS from its 5-byte PES encoding."""
    return (field[0] >> 1 & 7) << 30 | field[1] << 22 | (field[2] >> 1) << 15 | field[3] << 7 | field[4] >> 1


def timestamp_field(prefix, ticks):
    """The 5-byte PES encoding of a PTS/DTS at `ticks`, wrapped to 33 bits, under its 4-bit prefix."""
    ticks %= STAMP_WRAP
    return bytes(
        [
            prefix << 4 | (ticks >> 29 & 0x0E) | 1,
            ticks >> 22 & 0xFF,
            (ticks >> 14 & 0xFE) | 1,
            ticks >> 7 & 0xFF,
            (ticks << 1 & 0xFE) | 1,
        ]
    )


def delta(a, b):
    """a - b on the 33-bit timestamp circle."""
    return (a - b + STAMP_WRAP // 2) % STAMP_WRAP - STAMP_WRAP // 2


def pes_times(pkt):
    """(PTS, DTS) of a PES whose whole header starts in this packet, each None when absent, or None
    when no such PES starts here. DTS is None unless the PES carries one."""
    at = payload_offset(pkt)
    if at is None or not pusi(pkt) or pkt[at : at + 3] != b"\0\0\1" or at + 9 > SIZE:
        return None
    flags = pkt[at + 7] >> 6
    pts = timestamp(pkt[at + 9 : at + 14]) if flags & 2 and at + 14 <= SIZE else None
    dts = timestamp(pkt[at + 14 : at + 19]) if flags == 3 and at + 19 <= SIZE else None
    return pts, dts


def section(pkt):
    """The bytes from the PSI section this packet starts, past its pointer field, or None."""
    body = payload(pkt)
    if not pusi(pkt) or not body or 1 + body[0] >= len(body):
        return None
    return body[1 + body[0] :]


def single_section(pkt):
    """The PSI section this packet starts and holds whole, or None."""
    body = section(pkt)
    if body is None or len(body) < 3:
        return None
    length = 3 + ((body[1] & 0x0F) << 8 | body[2])
    return body[:length] if length <= len(body) else None


def _crc_table():
    table = []
    for byte in range(256):
        crc = byte << 24
        for _ in range(8):
            crc = (crc << 1) ^ 0x04C11DB7 if crc & 0x80000000 else crc << 1
        table.append(crc & 0xFFFFFFFF)
    return table


_CRC_TABLE = _crc_table()


def crc32_mpeg(data):
    """The PSI section CRC (ISO 13818-1 Annex A): 0 over a whole section, its CRC included."""
    crc = 0xFFFFFFFF
    for byte in data:
        crc = ((crc << 8) & 0xFFFFFFFF) ^ _CRC_TABLE[(crc >> 24) ^ byte]
    return crc


def long_section(table_id, extension, body, version=0, number=0, last=0):
    """A long-form PSI section around `body`, its CRC included."""
    length = len(body) + 9
    head = bytes([table_id, 0xB0 | length >> 8, length & 0xFF])
    head += extension.to_bytes(2, "big") + bytes([0xC1 | (version & 31) << 1, number, last])
    return head + body + crc32_mpeg(head + body).to_bytes(4, "big")


def version(section):
    """A long-form section's version_number."""
    return section[5] >> 1 & 31


def pat(section):
    """{program_number: PMT PID} of a PAT section, the NIT's program 0 left out."""
    end = 3 + ((section[1] & 0x0F) << 8 | section[2]) - 4
    out = {}
    for at in range(8, end, 4):
        number = section[at] << 8 | section[at + 1]
        if number:
            out[number] = (section[at + 2] & 0x1F) << 8 | section[at + 3]
    return out


def pmt(section):
    """(PCR PID, [(stream_type, elementary PID, ES_info descriptors)]) of a PMT section."""
    end = 3 + ((section[1] & 0x0F) << 8 | section[2]) - 4
    pcr_pid = (section[8] & 0x1F) << 8 | section[9]
    at = 12 + ((section[10] & 0x0F) << 8 | section[11])
    streams = []
    while at + 5 <= end:
        info = (section[at + 3] & 0x0F) << 8 | section[at + 4]
        streams.append(
            (section[at], (section[at + 1] & 0x1F) << 8 | section[at + 2], bytes(section[at + 5 : at + 5 + info]))
        )
        at += 5 + info
    return pcr_pid, streams
