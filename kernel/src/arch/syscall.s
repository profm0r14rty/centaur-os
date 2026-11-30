// System-call entry and exit, entered via the LSTAR MSR.
//
// On entry (SYSCALL executed from ring 3) the CPU has already:
//   - saved the user RIP into RCX and the user RFLAGS into R11;
//   - loaded RIP from LSTAR and masked RFLAGS with SFMASK (IF/DF/TF/AC clear);
//   - left RSP pointing at the user stack (SYSCALL does not switch stacks).
//
// Register/stack contract on entry:
//   RAX = syscall number; RDI RSI RDX R10 R8 R9 = arguments 0..5;
//   RCX = user return RIP (clobbered); R11 = user RFLAGS (clobbered).
//
// The entry swaps to the kernel GS (PerCpu), stashes the user RSP, switches to
// the current thread's kernel stack, and builds the same TrapFrame the interrupt
// path uses so `syscall_dispatch` sees a uniform layout. On return the user
// context is restored and we leave with SYSRET when RCX is canonical in the low
// half, otherwise IRETQ (this guards the classic non-canonical-SYSRET bug).
//
// TrapFrame byte offsets (centaur_cpu::TrapFrame): rax=112 rip=136 rflags=152
// rsp=160. PerCpu byte offsets (kernel/src/percpu.rs): user_rsp=32
// kernel_stack=40. The frame is 22 x 8 = 176 bytes, a multiple of 16, so the
// call into Rust is correctly aligned given a page-aligned kernel stack top.

.equ SYSCALL_VECTOR, 0x100
.equ USER_RSP_OFF, 32
.equ KERNEL_STACK_OFF, 40
.equ FRAME_R15, 0
.equ FRAME_R14, 8
.equ FRAME_R13, 16
.equ FRAME_R12, 24
.equ FRAME_R11, 32
.equ FRAME_R10, 40
.equ FRAME_R9, 48
.equ FRAME_R8, 56
.equ FRAME_RDI, 64
.equ FRAME_RSI, 72
.equ FRAME_RBP, 80
.equ FRAME_RDX, 88
.equ FRAME_RCX, 96
.equ FRAME_RBX, 104
.equ FRAME_RAX, 112
.equ FRAME_RIP, 136
.equ FRAME_RFLAGS, 152
.equ FRAME_RSP, 160

.section .text
.global syscall_entry

syscall_entry:
    // GS already points at the kernel PerCpu record in ring 3 (userland has no
    // GS TLS and supervisor pages are not user-accessible). Keeping one GS base
    // removes the swapgs/iret window in which an NMI would see the wrong base.
    mov qword ptr gs:[USER_RSP_OFF], rsp        // stash the user RSP
    mov rsp, qword ptr gs:[KERNEL_STACK_OFF]    // switch to the kernel stack

    // Build the TrapFrame (highest address first, matching the interrupt path).
    push 0x1B                                   // ss = user data (0x18 | 3)
    push qword ptr gs:[USER_RSP_OFF]            // rsp = user stack pointer
    push r11                                    // rflags = user RFLAGS
    push 0x23                                   // cs = user code (0x20 | 3)
    push rcx                                    // rip = user return RIP
    push 0                                      // error
    push SYSCALL_VECTOR                         // vector (informational)
    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    mov rdi, rsp        // frame pointer
    call syscall_dispatch

syscall_return:
    mov rbp, rsp
    mov rcx, [rbp + FRAME_RIP]      // user RIP -> RCX (for SYSRET)
    mov r11, [rbp + FRAME_RFLAGS]   // user RFLAGS -> R11 (for SYSRET)
    mov rax, [rbp + FRAME_RAX]      // result -> RAX
    // SYSRET is only valid when RCX is canonical in the low half.
    mov rdx, rcx
    shr rdx, 47
    jnz .Lsyscall_iretq

    // Restore every user register except RAX/RCX/R11 (the ABI's result and
    // architecturally clobbered values). RBX/RBP/R12-R15 are callee-saved, so
    // forgetting them corrupts ordinary user code after its first syscall.
    // RSP is restored before RBP so the frame stays addressable; no stack
    // access happens after RSP changes.
    mov rbx, [rbp + FRAME_RBX]
    mov rdx, [rbp + FRAME_RDX]
    mov rsi, [rbp + FRAME_RSI]
    mov rdi, [rbp + FRAME_RDI]
    mov r8, [rbp + FRAME_R8]
    mov r9, [rbp + FRAME_R9]
    mov r10, [rbp + FRAME_R10]
    mov r12, [rbp + FRAME_R12]
    mov r13, [rbp + FRAME_R13]
    mov r14, [rbp + FRAME_R14]
    mov r15, [rbp + FRAME_R15]
    mov rsp, [rbp + FRAME_RSP]      // restore the user RSP
    mov rbp, [rbp + FRAME_RBP]
    sysretq

.Lsyscall_iretq:
    mov rsp, rbp
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16                     // skip vector + error
    iretq

.section .note.GNU-stack,"",@progbits
