//! Cached runtime CPU ISA feature detection for `@TargetFeature` dispatch.

use std::sync::atomic::{AtomicU64, Ordering};

const INIT_BIT: u64 = 1u64 << 63;
static CPU_FEATURE_CACHE: AtomicU64 = AtomicU64::new(0);

#[cfg(target_arch = "x86_64")]
fn detect_features() -> u64 {
    let mut mask = INIT_BIT;
    if std::arch::is_x86_feature_detected!("sse4.1") {
        mask |= 1u64 << 1;
    }
    if std::arch::is_x86_feature_detected!("sse4.2") {
        mask |= 1u64 << 2;
    }
    if std::arch::is_x86_feature_detected!("popcnt") {
        mask |= 1u64 << 3;
    }
    if std::arch::is_x86_feature_detected!("avx") {
        mask |= 1u64 << 4;
    }
    if std::arch::is_x86_feature_detected!("avx2") {
        mask |= 1u64 << 5;
    }
    if std::arch::is_x86_feature_detected!("fma") {
        mask |= 1u64 << 6;
    }
    if std::arch::is_x86_feature_detected!("bmi1") {
        mask |= 1u64 << 7;
    }
    if std::arch::is_x86_feature_detected!("bmi2") {
        mask |= 1u64 << 8;
    }
    if std::arch::is_x86_feature_detected!("f16c") {
        mask |= 1u64 << 9;
    }
    if std::arch::is_x86_feature_detected!("avx512f") {
        mask |= 1u64 << 10;
    }
    mask
}

#[cfg(target_arch = "aarch64")]
fn detect_features() -> u64 {
    let mut mask = INIT_BIT | (1u64 << 16);
    if std::arch::is_aarch64_feature_detected!("fp16") {
        mask |= 1u64 << 17;
    }
    if std::arch::is_aarch64_feature_detected!("dotprod") {
        mask |= 1u64 << 18;
    }
    if std::arch::is_aarch64_feature_detected!("aes") {
        mask |= 1u64 << 19;
    }
    if std::arch::is_aarch64_feature_detected!("sha2") {
        mask |= 1u64 << 20;
    }
    mask
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn detect_features() -> u64 {
    INIT_BIT
}

/// Returns whether the host CPU supports the feature identified by `tag`.
///
/// Tag numbering matches `arandu_base::target_features::runtime_tags` and
/// `std.core.cpu.Feature`. Unknown tags return `false`.
#[unsafe(no_mangle)]
pub extern "C" fn ar_rt_cpu_has_feature(tag: u32) -> bool {
    if tag == 0 || tag >= 63 {
        return false;
    }
    let mut mask = CPU_FEATURE_CACHE.load(Ordering::Relaxed);
    if mask == 0 {
        mask = detect_features();
        CPU_FEATURE_CACHE.store(mask, Ordering::Relaxed);
    }
    (mask & (1u64 << tag)) != 0
}
