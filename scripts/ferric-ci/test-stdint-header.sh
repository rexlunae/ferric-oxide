#!/usr/bin/env bash
# Exercise relibc's <stdint.h> constant and limit macros under GCC and Clang
# (including Clang < 20, which defines __*INT*_C_SUFFIX__ rather than __*INT*_C).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/include/bits"
cp "$root/crates/relibc/include/stdint.h" "$work/include/stdint.h"
cat > "$work/include/bits/uint32-t.h" <<'EOF'
#ifndef _RELIBC_BITS_UINT32_T_H
#define _RELIBC_BITS_UINT32_T_H
typedef __UINT32_TYPE__ uint32_t;
#endif
EOF
cat > "$work/include/bits/intptr-t.h" <<'EOF'
#ifndef _RELIBC_BITS_INTPTR_T_H
#define _RELIBC_BITS_INTPTR_T_H
typedef __INTPTR_TYPE__ intptr_t;
#endif
EOF

cat > "$work/test_stdint.c" <<'EOF'
#include <stdint.h>

#if INT8_C(1) != 1 || INT16_C(2) != 2 || INT32_C(3) != 3 || INT64_C(4) != 4
# error "signed constant macros failed in #if"
#endif
#if UINT8_C(1) != 1 || UINT16_C(2) != 2 || UINT32_C(3) != 3 || UINT64_C(4) != 4
# error "unsigned constant macros failed in #if"
#endif
#if INTMAX_C(5) != 5 || UINTMAX_C(6) != 6
# error "intmax constant macros failed in #if"
#endif
#if SIG_ATOMIC_MIN > SIG_ATOMIC_MAX
# error "SIG_ATOMIC bounds inverted"
#endif
#if WCHAR_MIN > WCHAR_MAX
# error "WCHAR bounds inverted"
#endif
#if WINT_MIN > WINT_MAX
# error "WINT bounds inverted"
#endif

#define SAMPLE 42

uint64_t check_constants(void) {
    int8_t i8 = INT8_C(7);
    int16_t i16 = INT16_C(8);
    int32_t i32 = INT32_C(9);
    int64_t i64 = INT64_C(10);
    uint8_t u8 = UINT8_C(11);
    uint16_t u16 = UINT16_C(12);
    uint32_t u32 = UINT32_C(10000000);
    uint64_t u64 = UINT64_C(0x123456789abcdef0) + UINT64_C(SAMPLE);
    intmax_t im = INTMAX_C(13);
    uintmax_t um = UINTMAX_C(14);
    int64_t limits = (int64_t)SIG_ATOMIC_MIN + (int64_t)WCHAR_MIN + (int64_t)WINT_MIN;
    return (uint64_t)i8 + (uint64_t)i16 + (uint64_t)i32 + (uint64_t)i64
        + u8 + u16 + u32 + u64 + (uint64_t)im + um + (uint64_t)limits;
}
EOF

cc_bin="${CC:-cc}"
# Normal mode (uses compiler's default predefined macros).
"$cc_bin" -std=c11 -Wall -Wextra -Wpedantic -Werror -nostdinc -I "$work/include" \
    -c "$work/test_stdint.c" -o "$work/test_default.o"

# Clang < 20 simulation: undefine GCC's __*INT*_C(c) and __*_MIN__ macros when
# the compiler exposes Clang's __*INT*_C_SUFFIX__ fallbacks.
if "$cc_bin" -dM -E - < /dev/null | grep -q '__UINT64_C_SUFFIX__'; then
    "$cc_bin" -std=c11 -Wall -Wextra -Wpedantic -Werror -nostdinc -I "$work/include" \
        -U__INT8_C -U__INT16_C -U__INT32_C -U__INT64_C \
        -U__UINT8_C -U__UINT16_C -U__UINT32_C -U__UINT64_C \
        -U__INTMAX_C -U__UINTMAX_C \
        -U__SIG_ATOMIC_MIN__ -U__WCHAR_MIN__ -U__WINT_MIN__ \
        -c "$work/test_stdint.c" -o "$work/test_clang_suffix.o"
fi

printf 'stdint header regression tests passed\n'
