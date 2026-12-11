"""Load commands and UUIDs for thin ARM64 Mach-O qualification fixtures."""

import struct


class ContractError(ValueError):
    pass


def require(condition, contract):
    if not condition:
        raise ContractError(contract)


def unpack(fmt, data, offset):
    require(0 <= offset <= len(data) - struct.calcsize(fmt), "structure bounds")
    return struct.unpack_from(fmt, data, offset)


def load_commands(data, expected_type):
    magic, cpu, _, kind, commands, size, _, _ = unpack("<8I", data, 0)
    require(magic == 0xFEEDFACF and cpu == 0x0100000C and kind == expected_type, "thin ARM64 Mach-O type")
    end = 32 + size
    require(end <= len(data), "load command envelope")
    offset = 32
    for _ in range(commands):
        command, command_size = unpack("<2I", data, offset)
        require(command_size >= 8 and offset + command_size <= end, "load command bounds")
        yield command, command_size, offset
        offset += command_size
    require(offset == end, "load command size total")


def image_uuid(path, kind):
    data = path.read_bytes()
    offsets = []
    for command, size, offset in load_commands(data, kind):
        if command == 0x1B:  # LC_UUID
            require(size == 24, "LC_UUID size")
            offsets.append(offset + 8)
    require(len(offsets) == 1, "unique LC_UUID")
    pos = offsets[0]
    return data[pos:pos + 16], pos
