// Plain C++ stand-ins, with the ARM semantics, for the NEON intrinsics that
// src/nnue.cpp uses. With PETIR_NEON_MOCK defined and this folder first on
// the include path, an x64 build compiles nnue.cpp's NEON code against these,
// so that code can be checked (datagen --datagen-selfcheck) without an ARM
// machine. Tests only: real ARM builds use the compiler's <arm_neon.h>.
#pragma once
#include <cstdint>

struct int16x8_t { std::int16_t lane[8]; };
struct int16x4_t { std::int16_t lane[4]; };
struct int32x4_t { std::int32_t lane[4]; };

// Lane arithmetic wraps, as the instructions do.
inline std::int16_t wrap16(std::int32_t value) { return static_cast<std::int16_t>(static_cast<std::uint16_t>(value)); }
inline std::int32_t wrap32(std::int64_t value) { return static_cast<std::int32_t>(static_cast<std::uint32_t>(value)); }

inline int16x8_t vld1q_s16(const std::int16_t* values) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = values[lane];
    return result;
}
inline void vst1q_s16(std::int16_t* values, int16x8_t vector) {
    for (int lane = 0; lane < 8; ++lane) values[lane] = vector.lane[lane];
}
inline int16x8_t vdupq_n_s16(std::int16_t value) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = value;
    return result;
}
inline int32x4_t vdupq_n_s32(std::int32_t value) {
    int32x4_t result;
    for (int lane = 0; lane < 4; ++lane) result.lane[lane] = value;
    return result;
}
inline int16x8_t vaddq_s16(int16x8_t left, int16x8_t right) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = wrap16(left.lane[lane] + right.lane[lane]);
    return result;
}
inline int32x4_t vaddq_s32(int32x4_t left, int32x4_t right) {
    int32x4_t result;
    for (int lane = 0; lane < 4; ++lane) result.lane[lane] = wrap32(std::int64_t(left.lane[lane]) + right.lane[lane]);
    return result;
}
inline int16x8_t vsubq_s16(int16x8_t left, int16x8_t right) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = wrap16(left.lane[lane] - right.lane[lane]);
    return result;
}
inline int16x8_t vminq_s16(int16x8_t left, int16x8_t right) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = left.lane[lane] < right.lane[lane] ? left.lane[lane] : right.lane[lane];
    return result;
}
inline int16x8_t vmaxq_s16(int16x8_t left, int16x8_t right) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = left.lane[lane] > right.lane[lane] ? left.lane[lane] : right.lane[lane];
    return result;
}
// Low 16 bits of each product.
inline int16x8_t vmulq_s16(int16x8_t left, int16x8_t right) {
    int16x8_t result;
    for (int lane = 0; lane < 8; ++lane) result.lane[lane] = wrap16(std::int32_t(left.lane[lane]) * right.lane[lane]);
    return result;
}
// Lanes 0..3.
inline int16x4_t vget_low_s16(int16x8_t vector) {
    int16x4_t result;
    for (int lane = 0; lane < 4; ++lane) result.lane[lane] = vector.lane[lane];
    return result;
}
// sum + left * right, widened to 32 bits, lane by lane.
inline int32x4_t vmlal_s16(int32x4_t sum, int16x4_t left, int16x4_t right) {
    int32x4_t result;
    for (int lane = 0; lane < 4; ++lane) result.lane[lane] = wrap32(std::int64_t(sum.lane[lane]) + std::int32_t(left.lane[lane]) * right.lane[lane]);
    return result;
}
// The same with lanes 4..7 of left and right.
inline int32x4_t vmlal_high_s16(int32x4_t sum, int16x8_t left, int16x8_t right) {
    int32x4_t result;
    for (int lane = 0; lane < 4; ++lane) result.lane[lane] = wrap32(std::int64_t(sum.lane[lane]) + std::int32_t(left.lane[4 + lane]) * right.lane[4 + lane]);
    return result;
}
// Sum of the four lanes as a 64-bit value.
inline std::int64_t vaddlvq_s32(int32x4_t vector) {
    std::int64_t total = 0;
    for (int lane = 0; lane < 4; ++lane) total += vector.lane[lane];
    return total;
}
