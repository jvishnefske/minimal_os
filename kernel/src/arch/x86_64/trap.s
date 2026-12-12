/* Entering and leaving user mode on x86_64.
 *
 * The frame layout is mos_core::arch::X86Frame: 22 quadwords (indices in
 * mos_core::arch::x86), then the 512-byte FXSAVE area at offset 176.
 *
 * enter_user(frame) saves the kernel's callee-saved registers, loads the
 * user state and irets. The next trap from user mode (syscall, exception or
 * interrupt) stores the user state back into the same frame and returns
 * from enter_user.
 */
    .text
    .code64

    .global enter_user
enter_user:
    pushq %rbp
    pushq %rbx
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, KERNEL_RSP(%rip)
    movq %rdi, CUR_FRAME(%rip)
    /* FS base (the thread pointer) */
    movl $0xc0000100, %ecx
    movq 144(%rdi), %rax
    movq %rax, %rdx
    shrq $32, %rdx
    wrmsr
    fxrstor64 176(%rdi)
    /* iret frame: ss, rsp, rflags, cs, rip */
    pushq $0x23
    pushq 136(%rdi)
    pushq 128(%rdi)
    pushq $0x2b
    pushq 120(%rdi)
    movq 0(%rdi), %rax
    movq 8(%rdi), %rbx
    movq 16(%rdi), %rcx
    movq 24(%rdi), %rdx
    movq 32(%rdi), %rsi
    movq 48(%rdi), %rbp
    movq 56(%rdi), %r8
    movq 64(%rdi), %r9
    movq 72(%rdi), %r10
    movq 80(%rdi), %r11
    movq 88(%rdi), %r12
    movq 96(%rdi), %r13
    movq 104(%rdi), %r14
    movq 112(%rdi), %r15
    movq 40(%rdi), %rdi
    iretq

/* The `syscall` instruction lands here: rcx = user rip, r11 = user rflags,
 * still on the user stack, interrupts masked by SFMASK. */
    .global syscall_entry
syscall_entry:
    movq %rsp, SCRATCH_RSP(%rip)
    movq CUR_FRAME(%rip), %rsp
    movq %rax, 0(%rsp)
    movq %rbx, 8(%rsp)
    movq %rcx, 16(%rsp)
    movq %rdx, 24(%rsp)
    movq %rsi, 32(%rsp)
    movq %rdi, 40(%rsp)
    movq %rbp, 48(%rsp)
    movq %r8, 56(%rsp)
    movq %r9, 64(%rsp)
    movq %r10, 72(%rsp)
    movq %r11, 80(%rsp)
    movq %r12, 88(%rsp)
    movq %r13, 96(%rsp)
    movq %r14, 104(%rsp)
    movq %r15, 112(%rsp)
    movq %rcx, 120(%rsp)
    movq %r11, 128(%rsp)
    movq SCRATCH_RSP(%rip), %rax
    movq %rax, 136(%rsp)
    movq $0x100, 152(%rsp)
    fxsave64 176(%rsp)
    jmp back_to_kernel

/* Exceptions and interrupts. The CPU pushed ss, rsp, rflags, cs, rip (and
 * for some vectors an error code); the stub pushed a zero error code where
 * the CPU did not, then the vector number. */
isr_common:
    testb $3, 24(%rsp)
    jz kernel_trap
    pushq %rax
    movq CUR_FRAME(%rip), %rax
    movq %rbx, 8(%rax)
    movq %rcx, 16(%rax)
    movq %rdx, 24(%rax)
    movq %rsi, 32(%rax)
    movq %rdi, 40(%rax)
    movq %rbp, 48(%rax)
    movq %r8, 56(%rax)
    movq %r9, 64(%rax)
    movq %r10, 72(%rax)
    movq %r11, 80(%rax)
    movq %r12, 88(%rax)
    movq %r13, 96(%rax)
    movq %r14, 104(%rax)
    movq %r15, 112(%rax)
    popq %rbx
    movq %rbx, 0(%rax)          /* user rax */
    popq %rbx
    movq %rbx, 152(%rax)        /* vector */
    popq %rbx
    movq %rbx, 160(%rax)        /* error code */
    popq %rbx
    movq %rbx, 120(%rax)        /* rip */
    popq %rbx                   /* cs */
    popq %rbx
    movq %rbx, 128(%rax)        /* rflags */
    popq %rbx
    movq %rbx, 136(%rax)        /* rsp */
    movq %cr2, %rbx
    movq %rbx, 168(%rax)
    fxsave64 176(%rax)
back_to_kernel:
    movq KERNEL_RSP(%rip), %rsp
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbx
    popq %rbp
    ret

/* A trap while in the kernel. Interrupts are only enabled in the idle loop
 * (`sti; hlt`): record which 8259 line it was (vectors 32 to 47, one bit
 * each in IRQ_PENDING) and return; the idle loop's caller dispatches and
 * ends it. Anything else is a kernel bug: an exception, or a vector no
 * device of this machine can raise. */
kernel_trap:
    cmpq $32, (%rsp)
    jb 1f
    cmpq $48, (%rsp)
    jae 1f
    pushq %rcx
    movq 8(%rsp), %rcx
    subl $32, %ecx
    btsl %ecx, IRQ_PENDING(%rip)
    popq %rcx
    addq $16, %rsp
    iretq
1:  movq (%rsp), %rdi
    movq 8(%rsp), %rsi
    movq 16(%rsp), %rdx
    movq %cr2, %rcx
    andq $-16, %rsp
    call kernel_fault
2:  hlt
    jmp 2b

/* 256 stubs of 16 bytes each: stub N is at isr_stubs + 16 * N. */
    .balign 16
    .global isr_stubs
isr_stubs:
    .set vec, 0
    .rept 256
    .balign 16
    .if (vec == 8) || ((vec >= 10) && (vec <= 14)) || (vec == 17) || (vec == 21) || (vec == 29) || (vec == 30)
    .else
    pushq $0
    .endif
    pushq $vec
    jmp isr_common
    .set vec, vec + 1
    .endr
