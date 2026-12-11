/*
 * Minimal freestanding ELF64 dynamic linker (`PT_INTERP`) for verifying
 * Ferric Oxide's Linux ABI `PT_INTERP` + auxiliary vector (`AT_BASE`,
 * `AT_PHDR`, `AT_PHNUM`, `AT_ENTRY`, `AT_PAGESZ`) handoff on x86_64 and aarch64.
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

__attribute__((visibility("hidden"), used)) uint64_t interp_resolve_entry(uint64_t *sp) {
    uint64_t argc = sp[0];
    if (argc < 1) {
        exit_group(91);
    }
    uint64_t *p = sp + 1 + argc + 1; /* skip argv + NULL */
    while (*p != 0) {
        p++; /* skip envp */
    }
    p++; /* skip envp NULL -> start of auxv */

    uint64_t at_phdr = 0;
    uint64_t at_phnum = 0;
    uint64_t at_pagesz = 0;
    uint64_t at_base = 0;
    uint64_t at_entry = 0;

    while (p[0] != 0) {
        switch (p[0]) {
            case 3: /* AT_PHDR */
                at_phdr = p[1];
                break;
            case 5: /* AT_PHNUM */
                at_phnum = p[1];
                break;
            case 6: /* AT_PAGESZ */
                at_pagesz = p[1];
                break;
            case 7: /* AT_BASE */
                at_base = p[1];
                break;
            case 9: /* AT_ENTRY */
                at_entry = p[1];
                break;
            default:
                break;
        }
        p += 2;
    }

    if (at_base == 0) {
        exit_group(92);
    }
    if (at_entry == 0) {
        exit_group(93);
    }
    if (at_phdr == 0 || at_phnum == 0) {
        exit_group(94);
    }
    if (at_pagesz != 4096) {
        exit_group(95);
    }
    return at_entry;
}

#if defined(__x86_64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "movq %rsp, %rbx\n"
        "movq %rsp, %rdi\n"
        "andq $-16, %rsp\n"
        "call interp_resolve_entry\n"
        "movq %rbx, %rsp\n"
        "jmp *%rax\n"
    );
}
#elif defined(__aarch64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "mov x19, sp\n"
        "mov x0, sp\n"
        "bl interp_resolve_entry\n"
        "mov sp, x19\n"
        "br x0\n"
    );
}
#endif
