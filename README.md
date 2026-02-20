# minimal-os

A minimal Linux-based operating system for Raspberry Pi. Boots directly into a custom Rust init binary — no libc, no shell, no userspace — just a single async init process providing console access and network telemetry.

## Architecture

- **Boot**: Raspberry Pi firmware (bootcode.bin, start.elf) loads the Linux kernel
- **Kernel**: Stock kernel8.img from raspberrypi/firmware (aarch64)
- **Init**: Custom Rust binary using Embassy async executor, runs as PID 1
- **Root filesystem**: initrd (CPIO) containing only `/init`
- **Networking**: Raw Linux syscalls, TCP servers for command and telemetry
- **Console**: Direct serial/tty console with interactive prompt
- **No libc**: All system interaction via raw aarch64 Linux syscalls

## Features

- Interactive console with command interface
- TCP command server (port 5555) - send commands remotely
- TCP telemetry server (port 5556) - query system status
- System telemetry: uptime, memory, CPU load, temperature
- Minimal footprint (single static binary, ~100KB)

## Prerequisites

- Rust toolchain with `aarch64-unknown-linux-gnu` target
- `aarch64-linux-gnu-gcc` (cross-linker)
- `cpio` and `gzip` (initrd creation)
- `curl` (firmware download)
- `mtools` (optional, for SD card image)
- `qemu-system-aarch64` (optional, for testing)

### Setup

Install prerequisites on Ubuntu/Debian:

```bash
sudo apt update
sudo apt install -y gcc-aarch64-linux-gnu cpio gzip curl mtools qemu-system-aarch64
```

Add the Rust cross-compilation target:

```bash
rustup target add aarch64-unknown-linux-gnu
```

## Building

Build the complete SD card image:

```bash
make all
```

Or build individual components:

```bash
# Download Raspberry Pi firmware files
make firmware

# Build the Rust init binary
make init

# Package init into a compressed initrd
make initrd

# Create the bootable SD card image
make image
```

## Running

### QEMU (testing)

Boot the OS in QEMU for testing without hardware:

```bash
make qemu
```

This launches `qemu-system-aarch64` with the kernel and initrd, emulating a Raspberry Pi machine with networking enabled.

### Raspberry Pi (real hardware)

Write the SD card image to a microSD card:

```bash
sudo dd if=build/sdcard.img of=/dev/sdX bs=4M status=progress conv=fsync
```

Replace `/dev/sdX` with your actual SD card device. Insert the card into your Raspberry Pi and power on.

## Network Usage

### Command Server

Connect to the command server on TCP port 5555:

```bash
echo "status" | nc <pi-ip-address> 5555
```

Or use an interactive session:

```bash
nc <pi-ip-address> 5555
```

Available commands: `help`, `status`, `uptime`, `version`, `reboot`, `poweroff`

### Telemetry Server

Connect to the telemetry server on TCP port 5556 to receive a snapshot of current system telemetry:

```bash
nc <pi-ip-address> 5556
```

The server sends the current telemetry data and closes the connection.

## Console Commands

| Command | Description |
|---------|-------------|
| `help` | List available commands |
| `status` | Display system telemetry |
| `uptime` | Show system uptime |
| `version` | Show OS version |
| `reboot` | Reboot the system |
| `poweroff` | Shut down the system |
| `echo <..>` | Echo back arguments |

## Project Structure

```
minimal-os/
├── Makefile              # Build system
├── README.md             # This file
├── design.md             # Design document
├── boot/
│   ├── config.txt        # Raspberry Pi boot configuration
│   └── cmdline.txt       # Kernel command line parameters
├── init/                 # Rust init binary
│   ├── Cargo.toml        # Rust package manifest
│   ├── .cargo/
│   │   └── config.toml   # Cross-compilation settings
│   └── src/
│       ├── main.rs       # Entry point, Embassy executor
│       ├── syscall.rs    # Raw aarch64 Linux syscall wrappers
│       ├── console.rs    # Console task (tty I/O)
│       ├── net.rs        # Networking (TCP servers)
│       ├── telemetry.rs  # System telemetry collection
│       └── command.rs    # Command parsing and dispatch
├── build/                # Build output (generated)
│   ├── initrd.img        # Compressed CPIO initrd
│   ├── boot/             # Boot partition contents
│   └── sdcard.img        # SD card image
└── firmware/             # RPi firmware (downloaded)
```

## Design

minimal-os uses the Embassy async executor to run multiple concurrent tasks within a single `no_std` Rust binary. All kernel interaction is performed through raw aarch64 Linux syscalls (`svc #0`) with no libc or standard library dependency. The init binary is statically compiled and linked with no dynamic dependencies, producing a small self-contained executable that the kernel launches directly as PID 1. See [design.md](design.md) for the full design document.
