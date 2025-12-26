# Design Document - minimal-os

## Overview

A minimal bare-metal x86 operating system demonstrating direct hardware access and bootloader integration.

## MVP Functional Requirements

- [x] FR-1: Multiboot-compliant boot header recognized by GRUB
- [x] FR-2: Successful transition from bootloader to kernel_main
- [x] FR-3: Direct VGA text buffer write at 0xB8000
- [x] FR-4: Display visible text on screen at boot
- [ ] FR-5: Build produces bootable ISO image

## Non-Functional Requirements

- NFR-1: No dynamic memory allocation
- NFR-2: No standard library runtime dependencies
- NFR-3: Freestanding C++ compilation (-ffreestanding)

## Memory Map

| Address    | Description                |
|------------|----------------------------|
| 0x00100000 | Kernel load address (1MB)  |
| 0x000B8000 | VGA text buffer            |

## Build Artifacts

- `boot.o` - Assembled bootloader
- `kernel.o` - Compiled kernel
- `image/boot/kern` - Linked kernel binary
- `kern.iso` - Bootable ISO (via grub-mkrescue)
