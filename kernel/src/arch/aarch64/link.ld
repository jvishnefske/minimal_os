/* minimal_os, aarch64 (QEMU virt).
 *
 * The kernel is a flat Linux-style Image: QEMU's -kernel loads it at the
 * start of RAM + 0x80000 and enters `_start` at EL1 with the MMU off and the
 * device tree address in x0. Everything is linked in the upper half of the
 * address space, where physical memory is mapped at PHYS_OFFSET; the boot
 * code is position independent until it has turned the MMU on.
 */
ENTRY(_start)

PHYS_OFFSET = 0xffff000000000000;

SECTIONS
{
    . = PHYS_OFFSET + 0x40080000;
    __kernel_start = .;
    .text : { KEEP(*(.head.text)) *(.text .text.*) }
    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.*) *(.data.rel.ro .data.rel.ro.*) *(.got .got.*) }
    . = ALIGN(4096);
    .data : { *(.data .data.*) . = ALIGN(8); }
    .bss (NOLOAD) :
    {
        __bss_start = .;
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }
    . = ALIGN(4096);
    __kernel_end = .;
    __image_size = __kernel_end - __kernel_start;

    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.GNU-stack) }
}
