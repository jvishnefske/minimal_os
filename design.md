# Design Document - minimal-os

## Overview

A minimal Linux-based operating system for Raspberry Pi that boots directly into a custom Rust init binary. The system provides command and telemetry interfaces over the network and a local console — with no other userspace binaries, no shell, and no libc.

## Architecture

### Boot Sequence

1. Raspberry Pi SoC ROM loads `bootcode.bin` from SD card FAT32 partition
2. `bootcode.bin` loads GPU firmware (`start.elf` / `start4.elf`)
3. GPU firmware reads `config.txt`, loads `kernel8.img` (Linux) and `initrd.img`
4. Linux kernel boots, mounts initrd as root filesystem
5. Kernel executes `/init` (our custom binary) as PID 1
6. Init mounts /proc, /sys, /dev
7. Init configures network interface
8. Init starts Embassy executor with async tasks:
   - Console task (interactive prompt on tty)
   - Command server task (TCP port 5555)
   - Telemetry server task (TCP port 5556)

### Components

| Component | Description |
|-----------|------------|
| RPi Firmware | bootcode.bin, start.elf from raspberrypi/firmware |
| Linux Kernel | kernel8.img (aarch64) from raspberrypi/firmware |
| Init Binary | Custom Rust, no_std, no libc, Embassy executor |
| initrd | CPIO archive containing /init and empty /dev, /proc, /sys |

### Memory & Resource Budget

- Init binary: ~100-200 KB (static, stripped)
- initrd: ~100-200 KB (compressed)
- Runtime RAM: ~4 MB (stack + buffers)
- Kernel: uses remaining RAM

### Syscall Interface

All interaction with the Linux kernel is via direct aarch64 syscalls (svc #0).
No libc, no vDSO, no dynamic linking.

Key syscalls used:
- read/write - console and network I/O
- openat/close - file operations
- socket/bind/listen/accept - TCP networking
- mount - filesystem mounting
- sysinfo - system telemetry
- clock_gettime - timing
- ioctl - network interface configuration
- reboot - system restart/shutdown

### Network Protocol

Command server (TCP 5555):
- Text-based request/response protocol
- Client sends command + newline
- Server responds with output + closes connection

Telemetry server (TCP 5556):
- Connect to receive current telemetry snapshot
- Server sends formatted telemetry + closes connection

## Functional Requirements

- [x] FR-1: Boot on Raspberry Pi 3/4 from SD card
- [x] FR-2: Custom init binary as PID 1 (no libc)
- [x] FR-3: Interactive console interface
- [x] FR-4: TCP command server
- [x] FR-5: TCP telemetry server
- [x] FR-6: System telemetry collection (uptime, memory, load, temperature)
- [x] FR-7: Build system produces SD card image

## Non-Functional Requirements

- NFR-1: No dynamic memory allocation (stack-only buffers)
- NFR-2: No standard library or libc dependency
- NFR-3: Single static binary (no shared libraries)
- NFR-4: Async execution via Embassy
- NFR-5: Cross-compiled for aarch64 from any host

## Target Hardware

- Raspberry Pi 3 Model B/B+ (BCM2710, aarch64)
- Raspberry Pi 4 Model B (BCM2711, aarch64)
- Raspberry Pi 5 (BCM2712, aarch64) - untested

## Build Artifacts

- `build/initrd.img` - Compressed CPIO initrd
- `build/boot/` - Complete boot partition contents
- `build/sdcard.img` - Ready-to-flash SD card image
