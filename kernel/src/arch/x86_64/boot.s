/* PVH entry: 32-bit protected mode, paging off, %ebx = hvm_start_info.
 * Builds the boot page tables, enters long mode and calls x86_start. */

    .section .note.pvh, "a", @note
    .balign 4
    .long 4                 /* namesz */
    .long 8                 /* descsz */
    .long 18                /* XEN_ELFNOTE_PHYS32_ENTRY */
    .asciz "Xen"
    .quad pvh_start

    .section .boot.text, "ax"
    .code32
    .global pvh_start
pvh_start:
    cli
    cld
    movl $boot_stack_top, %esp
    movl %ebx, %esi

    /* four page directories: 2 MiB pages covering the first 4 GiB */
    movl $boot_pd, %edi
    xorl %ecx, %ecx
1:  movl %ecx, %eax
    shll $21, %eax
    orl $0x83, %eax         /* present, writable, 2 MiB page */
    movl %eax, (%edi,%ecx,8)
    movl %ecx, %eax
    shrl $11, %eax
    movl %eax, 4(%edi,%ecx,8)
    incl %ecx
    cmpl $2048, %ecx
    jne 1b

    /* low PDPT: the four directories */
    movl $boot_pdpt_lo, %edi
    movl $boot_pd + 3, %eax
    movl %eax, 0(%edi)
    addl $0x1000, %eax
    movl %eax, 8(%edi)
    addl $0x1000, %eax
    movl %eax, 16(%edi)
    addl $0x1000, %eax
    movl %eax, 24(%edi)

    /* high PDPT: the top 2 GiB map physical 0..2 GiB (the kernel image) */
    movl $boot_pdpt_hi, %edi
    movl $boot_pd + 3, %eax
    movl %eax, 4080(%edi)
    addl $0x1000, %eax
    movl %eax, 4088(%edi)

    /* PML4: identity (boot only), the linear mapping at 0xffff8000_00000000,
       and the kernel at 0xffffffff_80000000 */
    movl $boot_pml4, %edi
    movl $boot_pdpt_lo + 3, %eax
    movl %eax, 0(%edi)
    movl %eax, 2048(%edi)
    movl $boot_pdpt_hi + 3, %eax
    movl %eax, 4088(%edi)
    movl %edi, %cr3

    movl %cr4, %eax
    orl $0x620, %eax        /* PAE, OSFXSR, OSXMMEXCPT */
    movl %eax, %cr4
    movl $0xc0000080, %ecx  /* EFER */
    rdmsr
    orl $0x901, %eax        /* SCE, LME, NXE */
    wrmsr
    movl %cr0, %eax
    andl $0xfffffffb, %eax  /* clear EM */
    orl $0x80010002, %eax   /* PG, WP, MP */
    movl %eax, %cr0

    lgdt boot_gdt_ptr
    ljmp $0x08, $long_mode

    .code64
long_mode:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    xorl %eax, %eax
    movw %ax, %fs
    movw %ax, %gs
    movabsq $__kernel_stack_top, %rsp
    /* clear .bss */
    movabsq $__bss_start, %rdi
    movabsq $__bss_end, %rcx
    subq %rdi, %rcx
    xorl %eax, %eax
    rep stosb
    movl %esi, %edi
    xorl %ebp, %ebp
    movabsq $x86_start, %rax
    callq *%rax
2:  hlt
    jmp 2b

    .section .boot.data, "aw"
    .balign 16
boot_gdt:
    .quad 0
    .quad 0x00af9a000000ffff    /* 0x08: 64-bit code */
    .quad 0x00cf92000000ffff    /* 0x10: data */
boot_gdt_ptr:
    .word . - boot_gdt - 1
    .long boot_gdt
    .balign 4096
    .global boot_pml4
boot_pml4:
    .fill 4096, 1, 0
boot_pdpt_lo:
    .fill 4096, 1, 0
boot_pdpt_hi:
    .fill 4096, 1, 0
boot_pd:
    .fill 4 * 4096, 1, 0
    .fill 4096, 1, 0
boot_stack_top:

    .section .bss.stack, "aw", @nobits
    .balign 16
    .fill 65536, 1, 0
    .global __kernel_stack_top
__kernel_stack_top:
    .fill 16384, 1, 0
    .global __interrupt_stack_top
__interrupt_stack_top:
