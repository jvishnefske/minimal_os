# minimal-os Raspberry Pi Build System
FIRMWARE_REPO = https://github.com/raspberrypi/firmware
FIRMWARE_BRANCH = master
FIRMWARE_DIR = firmware
BUILD_DIR = build
BOOT_DIR = $(BUILD_DIR)/boot
INIT_DIR = init
TARGET = aarch64-unknown-linux-gnu
INIT_BIN = $(INIT_DIR)/target/$(TARGET)/release/minimal-os-init

# Firmware files needed from the boot directory
FIRMWARE_FILES = \
    bootcode.bin \
    start.elf \
    start4.elf \
    fixup.dat \
    fixup4.dat \
    kernel8.img \
    bcm2710-rpi-3-b.dtb \
    bcm2710-rpi-3-b-plus.dtb \
    bcm2711-rpi-4-b.dtb \
    LICENCE.broadcom

.PHONY: all clean firmware init initrd image qemu

all: image

# Download RPi firmware boot files individually via raw GitHub URLs
firmware:
	@mkdir -p $(FIRMWARE_DIR)
	@echo "Downloading Raspberry Pi firmware boot files..."
	@for f in $(FIRMWARE_FILES); do \
		if [ ! -f $(FIRMWARE_DIR)/$$f ]; then \
			echo "  Fetching $$f..."; \
			curl -sL -o $(FIRMWARE_DIR)/$$f \
				"https://github.com/raspberrypi/firmware/raw/$(FIRMWARE_BRANCH)/boot/$$f" || \
				echo "  Warning: failed to fetch $$f"; \
		fi; \
	done
	@echo "Firmware download complete."

# Also fetch overlays (just the common ones)
firmware-overlays: firmware
	@mkdir -p $(FIRMWARE_DIR)/overlays
	@for f in disable-bt.dtbo miniuart-bt.dtbo; do \
		if [ ! -f $(FIRMWARE_DIR)/overlays/$$f ]; then \
			echo "  Fetching overlays/$$f..."; \
			curl -sL -o $(FIRMWARE_DIR)/overlays/$$f \
				"https://github.com/raspberrypi/firmware/raw/$(FIRMWARE_BRANCH)/boot/overlays/$$f" || true; \
		fi; \
	done

# Cross-compile the init binary
init:
	cd $(INIT_DIR) && cargo build --release

# Create initrd (CPIO archive containing just /init)
initrd: init
	@mkdir -p $(BUILD_DIR)
	@rm -rf $(BUILD_DIR)/initrd-root
	@mkdir -p $(BUILD_DIR)/initrd-root/dev
	@mkdir -p $(BUILD_DIR)/initrd-root/proc
	@mkdir -p $(BUILD_DIR)/initrd-root/sys
	@cp $(INIT_BIN) $(BUILD_DIR)/initrd-root/init
	@echo "Creating initrd.img..."
	@cd $(BUILD_DIR)/initrd-root && \
		find . | cpio -o -H newc 2>/dev/null | gzip > ../initrd.img
	@echo "initrd.img created ($(shell wc -c < $(BUILD_DIR)/initrd.img 2>/dev/null || echo '?') bytes)"

# Assemble the boot directory with all files
boot-files: firmware initrd
	@mkdir -p $(BOOT_DIR)
	@echo "Assembling boot files..."
	@for f in $(FIRMWARE_FILES); do \
		[ -f $(FIRMWARE_DIR)/$$f ] && cp $(FIRMWARE_DIR)/$$f $(BOOT_DIR)/; \
	done
	@cp boot/config.txt $(BOOT_DIR)/
	@cp boot/cmdline.txt $(BOOT_DIR)/
	@cp $(BUILD_DIR)/initrd.img $(BOOT_DIR)/
	@echo "Boot files assembled in $(BOOT_DIR)/"

# Create SD card image (FAT32 boot partition)
image: boot-files
	@echo "Creating SD card image..."
	@dd if=/dev/zero of=$(BUILD_DIR)/sdcard.img bs=1M count=128 status=none
	@printf 'o\nn\np\n1\n2048\n\nt\nc\na\nw\n' | fdisk $(BUILD_DIR)/sdcard.img >/dev/null 2>&1 || true
	@# Use mtools to copy files without requiring root/mount
	@OFFSET=$$(( 2048 * 512 )); \
	SECTORS=$$(( $$(stat -c%s $(BUILD_DIR)/sdcard.img) / 512 - 2048 )); \
	mformat -i $(BUILD_DIR)/sdcard.img@@$$OFFSET -F -v BOOT :: && \
	for f in $(BOOT_DIR)/*; do \
		mcopy -i $(BUILD_DIR)/sdcard.img@@$$OFFSET $$f :: 2>/dev/null; \
	done
	@echo "SD card image created: $(BUILD_DIR)/sdcard.img"
	@echo "Write to SD card with: sudo dd if=$(BUILD_DIR)/sdcard.img of=/dev/sdX bs=4M status=progress"

# Run in QEMU for testing (uses virt machine since raspi3b support varies)
qemu: initrd firmware
	qemu-system-aarch64 \
		-M virt \
		-cpu cortex-a72 \
		-m 1G \
		-kernel $(FIRMWARE_DIR)/kernel8.img \
		-initrd $(BUILD_DIR)/initrd.img \
		-append "rdinit=/init console=ttyAMA0" \
		-nographic \
		-serial mon:stdio \
		-netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=tcp::5556-:5556 \
		-device virtio-net-device,netdev=net0

# Clean build artifacts
clean:
	rm -rf $(BUILD_DIR)
	cd $(INIT_DIR) && cargo clean

# Deep clean including firmware cache
distclean: clean
	rm -rf $(FIRMWARE_DIR)

# Show help
help:
	@echo "minimal-os Raspberry Pi Build System"
	@echo ""
	@echo "Targets:"
	@echo "  all          - Build complete SD card image (default)"
	@echo "  firmware     - Download Raspberry Pi firmware boot files"
	@echo "  init         - Cross-compile the init binary"
	@echo "  initrd       - Create initrd.img with the init binary"
	@echo "  boot-files   - Assemble complete boot directory"
	@echo "  image        - Create SD card image"
	@echo "  qemu         - Run in QEMU for testing"
	@echo "  clean        - Remove build artifacts"
	@echo "  distclean    - Remove everything including firmware cache"
	@echo ""
	@echo "Prerequisites:"
	@echo "  - Rust with aarch64-unknown-linux-gnu target"
	@echo "  - aarch64-linux-gnu-gcc (cross-compiler for linking)"
	@echo "  - cpio, gzip (for initrd)"
	@echo "  - mtools (for SD card image, optional)"
	@echo "  - curl (for firmware download)"
	@echo "  - qemu-system-aarch64 (for testing, optional)"
