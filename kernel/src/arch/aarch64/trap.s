/* Entering and leaving user mode on aarch64.
 *
 * The frame layout is mos_core::arch::Aarch64Frame: 38 quadwords (indices
 * in mos_core::arch::a64), then v0..v31, FPCR and FPSR at offset 304.
 *
 * enter_user(frame) pushes the kernel's callee-saved registers and the frame
 * pointer, loads the user state and erets. SP_EL1 keeps pointing at that
 * save area, so the next exception from EL0 finds the frame pointer on its
 * stack, stores the user state back and returns from enter_user.
 *
 * The kernel itself runs with interrupts masked: it never takes one.
 */
    .arch armv8-a+fp+simd
    .text

    .global enter_user
enter_user:
    stp x29, x30, [sp, #-112]!
    stp x19, x20, [sp, #16]
    stp x21, x22, [sp, #32]
    stp x23, x24, [sp, #48]
    stp x25, x26, [sp, #64]
    stp x27, x28, [sp, #80]
    str x0, [sp, #96]
    ldr x1, [x0, #248]
    msr sp_el0, x1
    ldr x1, [x0, #256]
    msr elr_el1, x1
    ldr x1, [x0, #264]
    msr spsr_el1, x1
    ldr x1, [x0, #272]
    msr tpidr_el0, x1
    add x1, x0, #304
    ldp q0, q1, [x1, #0]
    ldp q2, q3, [x1, #32]
    ldp q4, q5, [x1, #64]
    ldp q6, q7, [x1, #96]
    ldp q8, q9, [x1, #128]
    ldp q10, q11, [x1, #160]
    ldp q12, q13, [x1, #192]
    ldp q14, q15, [x1, #224]
    ldp q16, q17, [x1, #256]
    ldp q18, q19, [x1, #288]
    ldp q20, q21, [x1, #320]
    ldp q22, q23, [x1, #352]
    ldp q24, q25, [x1, #384]
    ldp q26, q27, [x1, #416]
    ldp q28, q29, [x1, #448]
    ldp q30, q31, [x1, #480]
    ldr x2, [x1, #512]
    msr fpcr, x2
    ldr x2, [x1, #520]
    msr fpsr, x2
    ldp x2, x3, [x0, #16]
    ldp x4, x5, [x0, #32]
    ldp x6, x7, [x0, #48]
    ldp x8, x9, [x0, #64]
    ldp x10, x11, [x0, #80]
    ldp x12, x13, [x0, #96]
    ldp x14, x15, [x0, #112]
    ldp x16, x17, [x0, #128]
    ldp x18, x19, [x0, #144]
    ldp x20, x21, [x0, #160]
    ldp x22, x23, [x0, #176]
    ldp x24, x25, [x0, #192]
    ldp x26, x27, [x0, #208]
    ldp x28, x29, [x0, #224]
    ldr x30, [x0, #240]
    ldp x0, x1, [x0]
    eret

    .macro el0_entry kind
    sub sp, sp, #16
    stp x0, x1, [sp]
    ldr x0, [sp, #112]
    stp x2, x3, [x0, #16]
    stp x4, x5, [x0, #32]
    stp x6, x7, [x0, #48]
    stp x8, x9, [x0, #64]
    stp x10, x11, [x0, #80]
    stp x12, x13, [x0, #96]
    stp x14, x15, [x0, #112]
    stp x16, x17, [x0, #128]
    stp x18, x19, [x0, #144]
    stp x20, x21, [x0, #160]
    stp x22, x23, [x0, #176]
    stp x24, x25, [x0, #192]
    stp x26, x27, [x0, #208]
    stp x28, x29, [x0, #224]
    str x30, [x0, #240]
    ldp x2, x3, [sp]
    stp x2, x3, [x0]
    add sp, sp, #16
    mov x1, #\kind
    b el0_common
    .endm

el0_common:
    str x1, [x0, #296]
    mrs x1, sp_el0
    str x1, [x0, #248]
    mrs x1, elr_el1
    str x1, [x0, #256]
    mrs x1, spsr_el1
    str x1, [x0, #264]
    mrs x1, tpidr_el0
    str x1, [x0, #272]
    mrs x1, esr_el1
    str x1, [x0, #280]
    mrs x1, far_el1
    str x1, [x0, #288]
    add x1, x0, #304
    stp q0, q1, [x1, #0]
    stp q2, q3, [x1, #32]
    stp q4, q5, [x1, #64]
    stp q6, q7, [x1, #96]
    stp q8, q9, [x1, #128]
    stp q10, q11, [x1, #160]
    stp q12, q13, [x1, #192]
    stp q14, q15, [x1, #224]
    stp q16, q17, [x1, #256]
    stp q18, q19, [x1, #288]
    stp q20, q21, [x1, #320]
    stp q22, q23, [x1, #352]
    stp q24, q25, [x1, #384]
    stp q26, q27, [x1, #416]
    stp q28, q29, [x1, #448]
    stp q30, q31, [x1, #480]
    mrs x2, fpcr
    str x2, [x1, #512]
    mrs x2, fpsr
    str x2, [x1, #520]
    ldp x19, x20, [sp, #16]
    ldp x21, x22, [sp, #32]
    ldp x23, x24, [sp, #48]
    ldp x25, x26, [sp, #64]
    ldp x27, x28, [sp, #80]
    ldp x29, x30, [sp], #112
    ret

/* An exception taken in the kernel, or one of a kind that cannot come from
 * a 64-bit EL0: a kernel bug. */
kernel_trap:
    mrs x0, esr_el1
    mrs x1, elr_el1
    mrs x2, far_el1
    bl kernel_fault
1:  wfi
    b 1b

    .macro vector target
    .balign 128
    b \target
    .endm

    .balign 2048
    .global vectors
vectors:
    /* current EL, SP_EL0 */
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
    /* current EL, SP_ELx */
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
    /* lower EL, AArch64: synchronous, IRQ, FIQ, SError */
    .balign 128
    el0_entry 0
    .balign 128
    el0_entry 1
    vector kernel_trap
    vector kernel_trap
    /* lower EL, AArch32 */
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
    vector kernel_trap
