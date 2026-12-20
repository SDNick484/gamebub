#!/usr/bin/env python3
"""THROWAWAY SPIKE: build a UF2 for the Wi-Fi heap spike.

generate_firmware_uf2.py needs a system-data directory (FPGA bitstreams and
friends) that is not in this repository. This wrapper reuses its UF2 builder
and takes the system_data partition image verbatim from an official release
UF2 instead, so the three spike variants differ only in the app image.

Run from firmware/handheld:

    python3 spike_uf2.py --firmware <elf> --system-data-from <release.uf2> \
        --hw-revision 4 --output <out.uf2>

Without --system-data-from the UF2 carries only the app image and leaves the
system_data partition on the device untouched.
"""

import argparse
import struct
import subprocess
import tempfile
from pathlib import Path

from generate_firmware_uf2 import (
    UF2_EXT_COMMIT,
    UF2_EXT_DEVICE_TYPE,
    UF2_FAMILY_ESP32S3,
    PartitionTable,
    Uf2Builder,
)


def read_uf2_range(path: Path, start: int, size: int) -> bytes:
    """Reassemble the flash contents of [start, start + size) from a UF2 file."""
    data = path.read_bytes()
    if len(data) % 512 != 0:
        raise SystemExit(f"{path}: not a UF2 file")
    image = bytearray(b"\xff" * size)
    found = 0
    for i in range(0, len(data), 512):
        block = data[i : i + 512]
        magic0, magic1, _flags, address, length = struct.unpack("<5I", block[:20])
        if magic0 != Uf2Builder.MAGIC_START_0 or magic1 != Uf2Builder.MAGIC_START_1:
            raise SystemExit(f"{path}: bad UF2 block at {i}")
        if start <= address and address + length <= start + size:
            image[address - start : address - start + length] = block[32 : 32 + length]
            found += length
    if found != size:
        raise SystemExit(f"{path}: has {found} of {size} bytes for the partition")
    return bytes(image)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--firmware", type=Path, required=True, help="firmware ELF")
    parser.add_argument("--system-data-from", type=Path, help="official release UF2")
    parser.add_argument("--hw-revision", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    with open("partitions.csv") as f:
        partitions = PartitionTable(f)
    app_partition = partitions.find("factory")
    data_partition = partitions.find("system_data")
    if app_partition is None or data_partition is None:
        raise SystemExit("partitions.csv: missing factory or system_data")

    commit_hash = subprocess.check_output(["git", "rev-parse", "HEAD"]).strip()
    bundle = Uf2Builder()
    bundle.family_id = UF2_FAMILY_ESP32S3
    # little endian: [variant, minor, major, product]
    bundle.add_extension_tag(
        UF2_EXT_DEVICE_TYPE, b"bub!" + bytes([0, 0, args.hw_revision, 1])
    )
    bundle.add_extension_tag(UF2_EXT_COMMIT, commit_hash)

    with tempfile.TemporaryDirectory() as tmp:
        app_bin = Path(tmp) / "app.bin"
        subprocess.run(
            [
                "espflash",
                "save-image",
                "--chip",
                "esp32s3",
                str(args.firmware),
                str(app_bin),
            ],
            check=True,
        )
        firmware = app_bin.read_bytes()
    if len(firmware) > app_partition.size:
        raise SystemExit("firmware overflows partition")
    bundle.add_flash_segment(app_partition.offset, firmware)

    if args.system_data_from:
        bundle.add_flash_segment(
            data_partition.offset,
            read_uf2_range(
                args.system_data_from, data_partition.offset, data_partition.size
            ),
        )

    args.output.write_bytes(bundle.build())
    print(
        f"{args.output}: app {len(firmware)} bytes "
        f"({100 * len(firmware) / app_partition.size:.1f}% of factory), "
        f"system_data {'from ' + str(args.system_data_from) if args.system_data_from else 'not included'}"
    )


if __name__ == "__main__":
    main()
