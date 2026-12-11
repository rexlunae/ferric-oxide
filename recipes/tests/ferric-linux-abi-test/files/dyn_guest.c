/*
 * Minimal freestanding PIE Linux ELF64 executable with `PT_INTERP` pointing to
 * `/usr/lib/ferric-linux-abi-interp`. Entered by the interpreter at `AT_ENTRY`
 * with the original Linux initial stack intact, and exits with status 88.
 */

#include <stdint.h>

#if defined(__x86_64__)
#define NR_EXIT_GROUP 231

static __attribute__((noreturn)) void exit_group(long code) {
    register long rax __asm__("rax") = NR_EXIT_GROUP;
    register long rdi __asm__("rdi") = code;
    __asm__ volatile("syscall" : : "r"(rax), "r"(rdi) : "rcx", "r11", "memory");
    for (;;) {}
}
#elif defined(__aarch64__)
#define NR_EXIT_GROUP 94

static __attribute__((noreturn)) void exit_group(long code) {
    register long x8 __asm__("x8") = NR_EXIT_GROUP;
    register long x0 __asm__("x0") = code;
    __asm__ volatile("svc #0" : : "r"(x8), "r"(x0) : "memory");
    for (;;) {}
}
#else
#error "Unsupported architecture"
#endif

__attribute__((visibility("hidden"), used)) void dyn_main(uint64_t *sp) {
    if (sp[0] < 1) {
        exit_group(87);
    }
    exit_group(88);
}

#if defined(__x86_64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "movq %rsp, %rdi\n"
        "andq $-16, %rsp\n"
        "call dyn_main\n"
        "ud2\n"
    );
}
#elif defined(__aarch64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "mov x0, sp\n"
        "bl dyn_main\n"
        "brk #0\n"
    );
}
#endif
