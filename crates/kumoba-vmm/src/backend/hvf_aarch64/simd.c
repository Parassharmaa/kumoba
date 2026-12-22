// SPDX-License-Identifier: Apache-2.0
#include <Hypervisor/Hypervisor.h>
#include <stdint.h>
#include <string.h>

_Static_assert(sizeof(hv_simd_fp_uchar16_t) == 16, "unexpected HVF SIMD width");

// Apple's hv_vcpu_set_simd_fp_reg takes an ext_vector_type passed in v0, which
// differs from Rust's u128 ABI on aarch64-apple-darwin. Keep the vector ABI inside C.
hv_return_t kumoba_hvf_set_q(hv_vcpu_t cpu, uint32_t reg, const uint8_t *bytes) {
    hv_simd_fp_uchar16_t value;
    memcpy(&value, bytes, sizeof(value));
    return hv_vcpu_set_simd_fp_reg(cpu, (hv_simd_fp_reg_t)reg, value);
}

hv_return_t kumoba_hvf_get_q(hv_vcpu_t cpu, uint32_t reg, uint8_t *bytes) {
    hv_simd_fp_uchar16_t value;
    hv_return_t ret = hv_vcpu_get_simd_fp_reg(cpu, (hv_simd_fp_reg_t)reg, &value);
    if (ret == HV_SUCCESS) {
        memcpy(bytes, &value, sizeof(value));
    }
    return ret;
}
