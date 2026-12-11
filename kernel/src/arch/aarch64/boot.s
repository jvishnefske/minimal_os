/* Linux arm64 Image header, then the entry code: EL1, MMU off, x0 = device
 * tree. Builds the boot page tables, turns the MMU on and calls
 * aarch64_start at its link address. */

    .section .head.text, "ax"
    .global _start
_start:
    b primary_entry
    .long 0
    .quad 0x80000               /* text_offset */
    .quad __image_size
    .quad 0x2                   /* flags: little endian, 4 KiB pages */
    .quad 0
    .quad 0
    .quad 0
    .ascii "ARM\x64"
    .long 0

primary_entry:
    msr daifset, #0xf
    msr spsel, #1
    mov x20, x0

    adrp x1, __bss_start
    add x1, x1, :lo12:__bss_start
    adrp x2, __bss_end
    add x2, x2, :lo12:__bss_end
1:  cmp x1, x2
    b.hs 2f
    str xzr, [x1], #8
    b 1b
2:
    /* one level-0 table for both halves of the address space: entry 0
       points to a level-1 table of 1 GiB blocks covering the first 4 GiB.
       Through TTBR0 that is the identity mapping this code runs on; through
       TTBR1 it is the linear mapping at PHYS_OFFSET. */
    adrp x1, boot_l0
    add x1, x1, :lo12:boot_l0
    adrp x2, boot_l1
    add x2, x2, :lo12:boot_l1
    orr x3, x2, #3
    str x3, [x1]
    /* 0..1 GiB: devices (attribute 1), never executable */
    mov x3, #0x405
    movk x3, #0x60, lsl #48
    str x3, [x2]
    /* 1..4 GiB: RAM (attribute 0), inner shareable, not executable at EL0 */
    mov x4, #1
3:  lsl x3, x4, #30
    mov x5, #0x701
    orr x3, x3, x5
    orr x3, x3, #(1 << 54)
    str x3, [x2, x4, lsl #3]
    add x4, x4, #1
    cmp x4, #4
    b.ne 3b

    msr ttbr0_el1, x1
    msr ttbr1_el1, x1
    ldr x3, =0x04ff             /* MAIR: 0 = normal write-back, 1 = device nGnRE */
    msr mair_el1, x3
    /* TCR: 48-bit VA in both halves, 4 KiB granule, write-back caches,
       inner shareable, 40-bit physical addresses */
    ldr x3, =0x2b5103510
    msr tcr_el1, x3
    mov x3, #(3 << 20)          /* CPACR: FP/SIMD available at EL0 and EL1 */
    msr cpacr_el1, x3
    mov x3, #2                  /* CNTKCTL: EL0 may read the virtual counter */
    msr cntkctl_el1, x3
    isb
    tlbi vmalle1
    dsb nsh
    isb
    /* SCTLR: MMU, caches, SP alignment checks, EL0 may use DC ZVA, CTR_EL0
       and cache maintenance (as on Linux) */
    ldr x3, =0x34d0d81d
    msr sctlr_el1, x3
    isb

    ldr x3, =__kernel_stack_top
    mov sp, x3
    ldr x3, =vectors
    msr vbar_el1, x3
    mov x0, x20
    mov x29, xzr
    mov x30, xzr
    ldr x3, =aarch64_start
    br x3
    .ltorg

    .section .bss.boot, "aw", %nobits
    .balign 4096
boot_l0:
    .fill 4096, 1, 0
boot_l1:
    .fill 4096, 1, 0
    .fill 65536, 1, 0
    .global __kernel_stack_top
__kernel_stack_top:
