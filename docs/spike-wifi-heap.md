# Spike: heap headroom with Wi-Fi and TLS next to the UI

Throwaway spike on branch `spike/wifi-heap`. It answers one question: how much
internal RAM is left on the handheld while Wi-Fi and a TLS connection run next
to the Slint UI. It is not a feature and is not meant to be merged or
upstreamed.

Everything is behind the Cargo feature `wifi-spike`. With the feature off, the
firmware image has the same section sizes as before the branch (see
[Binary sizes](#binary-sizes)).

## What it does

With `wifi-spike` on:

1. At boot, and again at the start of every cycle, one `SPIKE sys` line reports
   chip model and revision, flash size, the package eFuses for in-package flash
   and PSRAM, whether a PSRAM heap exists, total internal heap, free heap, and
   the largest free internal block. A `SPIKE tls` line reports the mbedTLS
   buffer settings the image was built with.
2. A dedicated thread (`wifi_spike`, 16 KB stack, not the worker) waits 15 s
   after the UI is created, reads `wifi-spike.json`, then loops:
   - snapshot `idle`
   - start Wi-Fi (STA), connect, wait for DHCP: snapshot `wifi-up`
   - GET each URL, discard the body through a 4 KB buffer: snapshot `after <url>`
   - stop Wi-Fi, `esp_wifi_deinit`, destroy the netif: snapshot `wifi-down`
   - sleep 30 s

Every failure is logged and the loop carries on. A failed connect produces a
`wifi-fail` snapshot in place of `wifi-up`.

Source: `firmware/handheld/src/wifi_spike.rs`.

## Build

Toolchain: `espup` (xtensa Rust 1.93.0.0, the version CI uses), `ldproxy`, and
`espflash`. The first build downloads ESP-IDF v5.4.3 and its tools into
`~/.espressif` (about 4.3 GB).

```sh
espup install --std --targets esp32s3 --toolchain-version 1.93.0.0
. ~/export-esp.sh
cd firmware/handheld
```

Three variants:

```sh
# 1. baseline (feature off)
cargo build --features=rev4 --release

# 2. wifi-spike, stock mbedTLS (16 KB in + 4 KB out record buffers, held for the session)
cargo build --features=rev4,wifi-spike --release

# 3. wifi-spike with mbedTLS trimmed for RAM
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.wifi-spike-tls-trim" \
    cargo build --features=rev4,wifi-spike --release
```

All three share one `target` directory, so copy
`target/xtensa-esp32s3-espidf/release/handheld` somewhere after each build.
Changing `ESP_IDF_SDKCONFIG_DEFAULTS` rebuilds ESP-IDF (about a minute).

The trimmed variant is an sdkconfig fragment and not a Cargo feature, because
a feature cannot change the ESP-IDF configuration.
`sdkconfig.wifi-spike-tls-trim` sets:

| Option | Stock | Trimmed |
|---|---|---|
| `CONFIG_MBEDTLS_DYNAMIC_BUFFER` | off | on |
| `CONFIG_MBEDTLS_DYNAMIC_FREE_CONFIG_DATA` | n/a | on |
| `CONFIG_MBEDTLS_DYNAMIC_FREE_CA_CERT` | n/a | on |
| `CONFIG_MBEDTLS_SSL_IN_CONTENT_LEN` | 16384 | 16384 |
| `CONFIG_MBEDTLS_SSL_OUT_CONTENT_LEN` | 4096 | 2048 |

IN stays at 16384 on purpose. A server that does not negotiate
`max_fragment_length` may send full 16 KB records, and a smaller IN buffer
fails on those. The `SPIKE tls` log line shows which settings an image has.

### Certificate bundle

`https://` URLs are verified against the ESP-IDF certificate bundle
(`esp_crt_bundle_attach`). No sdkconfig change was needed: the workaround for
esp-idf issue 7631 in `sdkconfig.defaults` is commented out, so the bundle
(full list) is already enabled, and it is generated without error on v5.4.3.
Issue 7631 was a bundle generation failure with python `cryptography` 35 on
ESP-IDF 4.3 and is fixed upstream. The bundle costs flash only when something
references it, which is why the baseline image does not grow.

## UF2 images

`generate_firmware_uf2.py` needs a system-data directory (FPGA bitstreams)
that is not in the repository. `spike_uf2.py` reuses its UF2 builder and takes
the `system_data` partition verbatim from the official v1.1.0 release UF2, so
the three images differ only in the app.

```sh
cd firmware/handheld
curl -LO https://github.com/elipsitz/gamebub/releases/download/v1.1.0/gamebub-rev4_v1.1.0.uf2
python3 spike_uf2.py --firmware <elf> --system-data-from gamebub-rev4_v1.1.0.uf2 \
    --hw-revision 4 --output <name>.uf2
```

## Flash

These steps are read from the DFU source (`firmware/handheld-dfu`), not tried
on hardware in this spike.

1. Enter DFU mode, either way:
   - power off, hold Volume Down, and power on, or
   - with the device running and plugged in:
     `python3 scripts/usb_tool.py reboot --dfu` (needs `pyusb`).
2. A USB drive labelled `GAME BUB` appears. Copy one UF2 onto it.
3. The device reboots by itself when the last block is written.

The UF2s write the `factory` and `system_data` partitions only. Settings in
`nvs` are kept. To go back, flash `gamebub-rev4_v1.1.0.uf2` the same way.

One side effect: the settings partition is labelled `nvs`, which is also
ESP-IDF's default NVS partition, so the first Wi-Fi start stores the radio's
PHY calibration data there (namespace `phy`, about 2 KB). It is harmless and
stays after going back to stock firmware. Wi-Fi credentials are not stored.

## wifi-spike.json

Put this on the SD card at `/system/wifi-spike.json` (the firmware sees it as
`/sdcard/system/wifi-spike.json`):

```json
{
  "ssid": "example-network",
  "password": "example-passphrase",
  "urls": [
    "http://example.com/",
    "https://example.com/"
  ]
}
```

- `password` may be empty or absent for an open network.
- If the file is missing, the spike logs that once and does nothing.
- The password is never logged. The SSID and the URLs are logged verbatim, so
  do not put tokens or credentials in a URL.
- The file lives on the SD card only. Do not commit it.
- Use one `http://` and one `https://` URL against the same host to see what
  TLS alone costs. GET redirects are followed (the esp-idf-svc default), so an
  `http://` URL that redirects to `https://` measures TLS after all. Check
  that the plain URL answers 200 by itself.

## Capture logs

Logs go out over the USB CDC console. On Linux it shows up as `/dev/ttyACM0`
(USB ID `1209:b010`); your user needs to be in the group that owns it
(`dialout` or `uucp`).

```sh
# everything, with a copy on disk
stty -F /dev/ttyACM0 raw -echo
cat /dev/ttyACM0 | tee spike-$(date +%H%M).log

# only the spike lines
grep SPIKE spike-*.log
```

The console keeps only about 1 KB while no host is attached, so open the port
before or shortly after power-on. The `SPIKE sys` line repeats every cycle for
that reason.

### Snapshot format

One line per snapshot:

```
SPIKE cycle=3 snap="after https://example.com/" free=… min_ever=… min_step=… largest_int=… free_int=… stack_hwm=… status=200 bytes=1256 ms=840
```

| Field | Meaning |
|---|---|
| `free` | `esp_get_free_heap_size()` |
| `min_ever` | `esp_get_minimum_free_heap_size()`, the low-water mark since boot |
| `min_step` | low-water mark since the previous snapshot (`-1` on the very first one) |
| `largest_int` | `heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL)` |
| `free_int` | `heap_caps_get_free_size(MALLOC_CAP_INTERNAL)` |
| `stack_hwm` | bytes of the spike thread's 16 KB stack never used so far |
| `status`, `bytes`, `ms` | HTTP steps: status code (0 on failure), body bytes read, elapsed ms |
| `ms`, `ip`, `rssi`, `channel` | `wifi-up`: time to get an address, and the link |
| `err` | present when the step failed |

How to read them:

- `min_step` is the number that matters. It catches the peak inside a step,
  for example the TLS handshake, which `free` at the end of the step misses.
  `min_ever` never recovers, so it cannot separate one screen from the next.
- `largest_int` matters as much as `free`: a TLS IN buffer is one 16 KB
  allocation and fails on a fragmented heap even when `free` looks fine.
- `after <url>` is taken while the connection (and TLS session) is still
  open. It is closed right after, so the next snapshot shows the heap without it.
- The spike's own constant cost is in every snapshot: 16 KB thread stack plus
  the 4 KB body buffer.
- Cycle 1 `idle` is the only snapshot from before the system event loop and
  the lwIP task exist. ESP-IDF never tears those down, so `idle` from cycle 2
  on is lower. The difference between cycle 1 `idle` and a later `wifi-down`
  is what a real implementation would hold permanently after first use.

## Results

Fill in from the logs. Stay on each screen for at least two full cycles (a
cycle is about 30 s plus connect and request time) and use the second one.
Each cell: `free / min_step / largest_int` in bytes.

`SPIKE sys` (copy one line from each variant):

| | chip, rev | flash_bytes | efuse_psram_cap | psram_detected | internal_total |
|---|---|---|---|---|---|
| wifi-spike | | | | | |
| wifi-spike + trimmed TLS | | | | | |

### Variant: wifi-spike (stock mbedTLS)

| Screen | idle | wifi-up | after http:// | after https:// | wifi-down |
|---|---|---|---|---|---|
| Main menu, cycle 1 | | | | | |
| Main menu | | | | | |
| Cores file browser, full list | | | | | |
| Settings | | | | | |
| Running core | | | | | |

### Variant: wifi-spike + trimmed TLS

| Screen | idle | wifi-up | after http:// | after https:// | wifi-down |
|---|---|---|---|---|---|
| Main menu, cycle 1 | | | | | |
| Main menu | | | | | |
| Cores file browser, full list | | | | | |
| Settings | | | | | |
| Running core | | | | | |

### HTTP timing and stack

| Variant | https status | bytes | ms | lowest stack_hwm |
|---|---|---|---|---|
| wifi-spike | | | | |
| wifi-spike + trimmed TLS | | | | |

### Baseline (feature off)

The baseline image logs no snapshots. Flash it to compare how the UI feels:

| Check | baseline | wifi-spike | trimmed TLS |
|---|---|---|---|
| UI stalls or dropped frames while a cycle runs | n/a | | |
| Audio glitches in a running core while a cycle runs | n/a | | |
| Any reset or brownout during `wifi-up` on battery | n/a | | |

## Binary sizes

Release builds for rev4, built from commit `df9f2b2e`. Size is the app image
that `espflash save-image` produces, against the 5 MB (5,242,880 byte)
`factory` partition in `partitions.csv`.

| Variant | App image (bytes) | Of `factory` | Free in `factory` | Over baseline |
|---|---|---|---|---|
| baseline (feature off) | 2,131,888 | 40.7% | 3,110,992 | |
| wifi-spike | 2,827,696 | 53.9% | 2,415,184 | +695,808 |
| wifi-spike + trimmed TLS | 2,830,816 | 54.0% | 2,412,064 | +698,928 |

The baseline matches the official v1.1.0 app image in size (2,134,016 bytes
there after padding to 4 KB). Its `.iram0.text`, `.dram0.data`, `.dram0.bss`,
`.flash.text`, and `.flash.rodata` section sizes are identical to a build of
the commit before this branch.

### Static RAM, known before flashing

Linking Wi-Fi, lwIP, and mbedTLS takes internal RAM away from the heap even
while the radio is off. From the ELF section sizes:

| Section | baseline | wifi-spike | Difference |
|---|---|---|---|
| `.iram0.text` (code held in RAM) | 73,579 | 99,351 | +25,772 |
| `.dram0.data` | 24,344 | 32,300 | +7,956 |
| `.dram0.bss` | 30,304 | 45,008 | +14,704 |
| Total | | | about +48 KB |

The trimmed TLS variant has the same RAM sections as wifi-spike. About 26 KB
of this is `CONFIG_ESP_WIFI_IRAM_OPT` and `CONFIG_ESP_WIFI_RX_IRAM_OPT`, which
can be turned off at a cost in throughput. The spike leaves them on.
