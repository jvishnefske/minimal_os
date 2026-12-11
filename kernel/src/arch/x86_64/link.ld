/* minimal_os, x86_64.
 *
 * QEMU's -kernel loads the PT_LOAD segments at their physical addresses and,
 * because of the PVH note, enters `pvh_start` in 32-bit protected mode. The
 * boot code (.boot) is linked where it is loaded; everything else is linked
 * in the top 2 GiB of the address space (the "kernel" code model) and loaded
 * right after the boot code.
 */
ENTRY(pvh_start)

KERNEL_VMA = 0xffffffff80000000;

PHDRS
{
    boot PT_LOAD FLAGS(7);
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    note PT_NOTE FLAGS(4);
}

SECTIONS
{
    . = 0x100000;
    __kernel_phys_start = .;

    .note.pvh : { KEEP(*(.note.pvh)) } :boot :note
    .boot : { KEEP(*(.boot.text)) KEEP(*(.boot.data)) } :boot

    . = ALIGN(4096);
    . += KERNEL_VMA;

    .text : AT(ADDR(.text) - KERNEL_VMA) { *(.text .text.*) } :text
    . = ALIGN(4096);
    .rodata : AT(ADDR(.rodata) - KERNEL_VMA) { *(.rodata .rodata.*) *(.data.rel.ro .data.rel.ro.*) *(.got .got.*) } :rodata
    . = ALIGN(4096);
    .data : AT(ADDR(.data) - KERNEL_VMA) { *(.data .data.*) } :data
    .bss : AT(ADDR(.bss) - KERNEL_VMA)
    {
        __bss_start = .;
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    } :data
    . = ALIGN(4096);
    __kernel_phys_end = . - KERNEL_VMA;

    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.GNU-stack) }
}
