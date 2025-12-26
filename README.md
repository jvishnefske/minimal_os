# minimal-os

A bare-metal x86 operating system kernel that boots via GRUB and writes directly to VGA text memory. Demonstrates the minimal viable path from bootloader to kernel execution in C++.

## Quick Start

```bash
make build
make iso
qemu-system-i386 -cdrom kern.iso
```

## Requirements

- NASM assembler
- GCC cross-compiler (or native with freestanding flags)
- GRUB (grub-mkrescue for ISO creation)
- QEMU (for testing)

## Architecture

- `boot.asm` - Multiboot-compliant bootloader entry point
- `main.cc` - Kernel main with VGA text output
- `linker.ld` - Memory layout (kernel loaded at 1MB)
- `image/boot/grub.cfg` - GRUB menu configuration
