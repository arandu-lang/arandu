//! Canonical target CPU feature vocabulary shared across CLI, typeck, codegen, and backends.

/// Target architecture family owning a CPU feature flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetFeatureArch {
    X86_64,
    Aarch64,
}

impl TargetFeatureArch {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    #[must_use]
    pub fn from_triple_arch(arch: &str) -> Option<Self> {
        match arch {
            "x86_64" => Some(Self::X86_64),
            "aarch64" | "arm64" => Some(Self::Aarch64),
            _ => None,
        }
    }
}

/// Metadata describing one canonical hardware ISA feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetFeatureSpec {
    pub canonical: &'static str,
    pub arch: TargetFeatureArch,
    pub llvm_name: &'static str,
    pub clang_flag: &'static str,
    pub cranelift_setting: Option<&'static str>,
    /// Stable runtime bit position queried via `ar_rt_cpu_has_feature(tag)`.
    /// `0` means no dedicated runtime query variant is exposed in `std.core.cpu.Feature`.
    pub runtime_tag: u32,
}

/// Canonical table of supported CPU features.
///
/// Runtime tags `1..=10` are reserved for x86-64 and `16..=20` for AArch64 so
/// tags never collide across architectures and fit inside a single `AtomicU64`.
pub const TARGET_FEATURES: &[TargetFeatureSpec] = &[
    // x86-64 features
    TargetFeatureSpec {
        canonical: "sse3",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "sse3",
        clang_flag: "sse3",
        cranelift_setting: Some("has_sse3"),
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "ssse3",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "ssse3",
        clang_flag: "ssse3",
        cranelift_setting: Some("has_ssse3"),
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "sse4.1",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "sse4.1",
        clang_flag: "sse4.1",
        cranelift_setting: Some("has_sse41"),
        runtime_tag: 1,
    },
    TargetFeatureSpec {
        canonical: "sse4.2",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "sse4.2",
        clang_flag: "sse4.2",
        cranelift_setting: Some("has_sse42"),
        runtime_tag: 2,
    },
    TargetFeatureSpec {
        canonical: "popcnt",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "popcnt",
        clang_flag: "popcnt",
        cranelift_setting: Some("has_popcnt"),
        runtime_tag: 3,
    },
    TargetFeatureSpec {
        canonical: "bmi1",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "bmi",
        clang_flag: "bmi",
        cranelift_setting: Some("has_bmi1"),
        runtime_tag: 7,
    },
    TargetFeatureSpec {
        canonical: "bmi2",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "bmi2",
        clang_flag: "bmi2",
        cranelift_setting: Some("has_bmi2"),
        runtime_tag: 8,
    },
    TargetFeatureSpec {
        canonical: "lzcnt",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "lzcnt",
        clang_flag: "lzcnt",
        cranelift_setting: Some("has_lzcnt"),
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "movbe",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "movbe",
        clang_flag: "movbe",
        cranelift_setting: None,
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "avx",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx",
        clang_flag: "avx",
        cranelift_setting: Some("has_avx"),
        runtime_tag: 4,
    },
    TargetFeatureSpec {
        canonical: "avx2",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx2",
        clang_flag: "avx2",
        cranelift_setting: Some("has_avx2"),
        runtime_tag: 5,
    },
    TargetFeatureSpec {
        canonical: "fma",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "fma",
        clang_flag: "fma",
        cranelift_setting: Some("has_fma"),
        runtime_tag: 6,
    },
    TargetFeatureSpec {
        canonical: "f16c",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "f16c",
        clang_flag: "f16c",
        cranelift_setting: None,
        runtime_tag: 9,
    },
    TargetFeatureSpec {
        canonical: "avx512f",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx512f",
        clang_flag: "avx512f",
        cranelift_setting: Some("has_avx512f"),
        runtime_tag: 10,
    },
    TargetFeatureSpec {
        canonical: "avx512bw",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx512bw",
        clang_flag: "avx512bw",
        cranelift_setting: None,
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "avx512vl",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx512vl",
        clang_flag: "avx512vl",
        cranelift_setting: Some("has_avx512vl"),
        runtime_tag: 0,
    },
    TargetFeatureSpec {
        canonical: "avx512dq",
        arch: TargetFeatureArch::X86_64,
        llvm_name: "avx512dq",
        clang_flag: "avx512dq",
        cranelift_setting: Some("has_avx512dq"),
        runtime_tag: 0,
    },
    // AArch64 features
    TargetFeatureSpec {
        canonical: "neon",
        arch: TargetFeatureArch::Aarch64,
        llvm_name: "neon",
        clang_flag: "neon",
        cranelift_setting: None,
        runtime_tag: 16,
    },
    TargetFeatureSpec {
        canonical: "fp16",
        arch: TargetFeatureArch::Aarch64,
        llvm_name: "fullfp16",
        clang_flag: "fp16",
        cranelift_setting: None,
        runtime_tag: 17,
    },
    TargetFeatureSpec {
        canonical: "dotprod",
        arch: TargetFeatureArch::Aarch64,
        llvm_name: "dotprod",
        clang_flag: "dotprod",
        cranelift_setting: None,
        runtime_tag: 18,
    },
    TargetFeatureSpec {
        canonical: "neon-aes",
        arch: TargetFeatureArch::Aarch64,
        llvm_name: "aes",
        clang_flag: "aes",
        cranelift_setting: None,
        runtime_tag: 19,
    },
    TargetFeatureSpec {
        canonical: "sha2",
        arch: TargetFeatureArch::Aarch64,
        llvm_name: "sha2",
        clang_flag: "sha2",
        cranelift_setting: None,
        runtime_tag: 20,
    },
];

/// Looks up a canonical feature name for `@TargetFeature("...")` validation.
#[must_use]
pub fn lookup_target_feature(name: &str) -> Option<&'static TargetFeatureSpec> {
    TARGET_FEATURES.iter().find(|spec| spec.canonical == name)
}

/// Looks up a feature for a specific architecture (used by CLI `--target-feature`).
#[must_use]
pub fn lookup_target_feature_for_arch(
    arch: TargetFeatureArch,
    name: &str,
) -> Option<&'static TargetFeatureSpec> {
    let lookup_name = if arch == TargetFeatureArch::Aarch64 && name == "aes" {
        "neon-aes"
    } else {
        name
    };
    TARGET_FEATURES
        .iter()
        .find(|spec| spec.arch == arch && spec.canonical == lookup_name)
}

/// Runtime bit tags matching `std.core.cpu.Feature` and `ar_rt_cpu_has_feature`.
pub mod runtime_tags {
    pub const SSE41: u32 = 1;
    pub const SSE42: u32 = 2;
    pub const POPCNT: u32 = 3;
    pub const AVX: u32 = 4;
    pub const AVX2: u32 = 5;
    pub const FMA: u32 = 6;
    pub const BMI1: u32 = 7;
    pub const BMI2: u32 = 8;
    pub const F16C: u32 = 9;
    pub const AVX512F: u32 = 10;
    pub const NEON: u32 = 16;
    pub const NEON_FP16: u32 = 17;
    pub const NEON_DOTPROD: u32 = 18;
    pub const NEON_AES: u32 = 19;
    pub const NEON_SHA2: u32 = 20;
}
