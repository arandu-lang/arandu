//! Target CPU microarchitecture and ISA feature selection shared across AOT backends and CLI.

use std::collections::BTreeMap;

/// Normalized microarchitecture (`--cpu`) and ISA feature overrides (`--target-feature`).
///
/// The default (`cpu: None, features: []`) corresponds to `--cpu baseline` so
/// distributed binaries stay portable (SSE2 on x86_64, base NEON on aarch64).
/// Cranelift native-host toggle and `(flag_name, flag_value)` ISA overrides.
pub type CraneliftIsaPlan = (bool, Vec<(&'static str, &'static str)>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct TargetCpuConfig {
    /// `None` means `baseline`; `"native"` selects the host CPU; any other string
    /// selects an explicit CPU/ISA level (e.g. `"x86-64-v2"`, `"x86-64-v3"`, `"x86-64-v4"`).
    pub cpu: Option<String>,
    /// Ordered feature overrides (`+feat` or `-feat`), deduplicated by feature name.
    pub features: Vec<String>,
}

const X86_KNOWN_FEATURES: &[(&str, &str, Option<&str>)] = &[
    // (canonical_name, clang_flag_suffix, optional_cranelift_setting_name)
    ("sse3", "sse3", Some("has_sse3")),
    ("ssse3", "ssse3", Some("has_ssse3")),
    ("sse4.1", "sse4.1", Some("has_sse41")),
    ("sse4.2", "sse4.2", Some("has_sse42")),
    ("popcnt", "popcnt", Some("has_popcnt")),
    ("bmi1", "bmi", Some("has_bmi1")),
    ("bmi2", "bmi2", Some("has_bmi2")),
    ("lzcnt", "lzcnt", Some("has_lzcnt")),
    ("avx", "avx", Some("has_avx")),
    ("avx2", "avx2", Some("has_avx2")),
    ("fma", "fma", Some("has_fma")),
    ("avx512f", "avx512f", Some("has_avx512f")),
    ("avx512bw", "avx512bw", None),
    ("avx512vl", "avx512vl", Some("has_avx512vl")),
    ("avx512dq", "avx512dq", Some("has_avx512dq")),
];

const AARCH64_KNOWN_FEATURES: &[&str] = &[
    "neon", "fp16", "dotprod", "lse", "sve", "sve2", "crypto", "sha2", "crc", "pauth", "sb",
];

impl TargetCpuConfig {
    /// Parses CLI `--cpu` and `--target-feature` strings into a canonical [`TargetCpuConfig`].
    pub fn parse(cpu: Option<&str>, features_csv: Option<&str>) -> Result<Self, String> {
        let parsed_cpu = match cpu {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("--cpu requires a non-empty CPU or ISA level".to_owned());
                }
                if !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(format!(
                        "invalid --cpu value '{trimmed}': expected alphanumeric characters, '-' or '_'"
                    ));
                }
                if trimmed == "baseline" {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };

        let mut features = Vec::new();
        if let Some(csv) = features_csv {
            let trimmed_all = csv.trim();
            if trimmed_all.is_empty() {
                return Err(
                    "--target-feature requires a comma-separated list like +avx2,+fma".to_owned(),
                );
            }
            let mut order = Vec::<String>::new();
            let mut state = BTreeMap::<String, char>::new();
            for item in trimmed_all.split(',') {
                let token = item.trim();
                let mut chars = token.chars();
                let Some(sign) = chars.next().filter(|&c| c == '+' || c == '-') else {
                    return Err(format!(
                        "invalid --target-feature entry '{token}': must start with '+' or '-'"
                    ));
                };
                let name: String = chars.collect();
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
                {
                    return Err(format!(
                        "invalid feature name in --target-feature: '{token}'"
                    ));
                }
                if !state.contains_key(&name) {
                    order.push(name.clone());
                }
                state.insert(name, sign);
            }
            for name in order {
                if let Some(sign) = state.get(&name) {
                    features.push(format!("{sign}{name}"));
                }
            }
        }

        Ok(Self {
            cpu: parsed_cpu,
            features,
        })
    }

    /// Returns `true` when both CPU and feature overrides match the portable baseline.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.cpu.is_none() && self.features.is_empty()
    }

    /// Deterministic cache identity key for session and CGU fingerprinting.
    #[must_use]
    pub fn fingerprint_key(&self) -> String {
        let cpu_name = self.cpu.as_deref().unwrap_or("baseline");
        let feats = self.features.join(",");
        format!("cpu={cpu_name};features={feats}")
    }

    /// Translates this config into validated driver arguments for `clang` on `arch`.
    pub fn clang_args_for_host(&self, arch: &str) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        match arch {
            "x86_64" | "x86" => {
                if let Some(cpu) = &self.cpu {
                    args.push(format!("-march={cpu}"));
                }
                for entry in &self.features {
                    let (sign, name) = split_feature(entry)?;
                    let Some(&(_, clang_suffix, _)) =
                        X86_KNOWN_FEATURES.iter().find(|&&(k, _, _)| k == name)
                    else {
                        return Err(format!(
                            "unsupported x86 target feature '{entry}' (known: {})",
                            X86_KNOWN_FEATURES
                                .iter()
                                .map(|&(k, _, _)| k)
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    };
                    if sign == '+' {
                        args.push(format!("-m{clang_suffix}"));
                    } else {
                        args.push(format!("-mno-{clang_suffix}"));
                    }
                }
            }
            "aarch64" => {
                for entry in &self.features {
                    let (_, name) = split_feature(entry)?;
                    if !AARCH64_KNOWN_FEATURES.contains(&name) {
                        return Err(format!(
                            "unsupported aarch64 target feature '{entry}' (known: {})",
                            AARCH64_KNOWN_FEATURES.join(", ")
                        ));
                    }
                }
                if let Some(cpu) = &self.cpu {
                    if self.features.is_empty() {
                        args.push(format!("-mcpu={cpu}"));
                    } else {
                        args.push(format!("-mcpu={cpu}{}", self.features.concat()));
                    }
                } else if !self.features.is_empty() {
                    args.push(format!("-march=armv8-a{}", self.features.concat()));
                }
            }
            other => {
                if let Some(cpu) = &self.cpu {
                    args.push(format!("-mcpu={cpu}"));
                }
                if !self.features.is_empty() {
                    return Err(format!(
                        "--target-feature is not supported for host architecture '{other}'"
                    ));
                }
            }
        }
        Ok(args)
    }

    /// Cranelift native-host flag and explicit ISA key-value settings.
    pub fn cranelift_isa_flags(&self, arch: &str) -> Result<CraneliftIsaPlan, String> {
        let mut flags = Vec::new();
        let mut use_native = false;
        match arch {
            "x86_64" => {
                if let Some(cpu) = self.cpu.as_deref() {
                    match cpu {
                        "native" => use_native = true,
                        "x86-64-v2" => {
                            for name in [
                                "has_sse3",
                                "has_ssse3",
                                "has_sse41",
                                "has_sse42",
                                "has_popcnt",
                            ] {
                                flags.push((name, "true"));
                            }
                        }
                        "x86-64-v3" => {
                            for name in [
                                "has_sse3",
                                "has_ssse3",
                                "has_sse41",
                                "has_sse42",
                                "has_popcnt",
                                "has_avx",
                                "has_avx2",
                                "has_fma",
                                "has_bmi1",
                                "has_bmi2",
                                "has_lzcnt",
                            ] {
                                flags.push((name, "true"));
                            }
                        }
                        "x86-64-v4" => {
                            for name in [
                                "has_sse3",
                                "has_ssse3",
                                "has_sse41",
                                "has_sse42",
                                "has_popcnt",
                                "has_avx",
                                "has_avx2",
                                "has_fma",
                                "has_bmi1",
                                "has_bmi2",
                                "has_lzcnt",
                                "has_avx512f",
                                "has_avx512vl",
                                "has_avx512dq",
                            ] {
                                flags.push((name, "true"));
                            }
                        }
                        other => {
                            return Err(format!(
                                "Cranelift AOT does not recognize CPU preset '{other}' on x86_64 \
                                 (use baseline, native, x86-64-v2, x86-64-v3, or x86-64-v4; \
                                 use `-b llvm` for arbitrary `-march` names)"
                            ));
                        }
                    }
                }
                for entry in &self.features {
                    let (sign, name) = split_feature(entry)?;
                    let val = if sign == '+' { "true" } else { "false" };
                    let Some(&(_, _, clif_opt)) =
                        X86_KNOWN_FEATURES.iter().find(|&&(k, _, _)| k == name)
                    else {
                        return Err(format!("unsupported x86 target feature '{entry}'"));
                    };
                    let Some(clif_flag) = clif_opt else {
                        return Err(format!(
                            "Cranelift AOT does not expose setting for target feature '{entry}' \
                             (use `-b llvm` or `--cpu x86-64-v4`)"
                        ));
                    };
                    flags.push((clif_flag, val));
                }
            }
            "aarch64" => {
                if let Some(cpu) = self.cpu.as_deref() {
                    if cpu == "native" {
                        use_native = true;
                    } else {
                        return Err(format!(
                            "Cranelift AOT does not recognize CPU preset '{cpu}' on aarch64 \
                             (use baseline or native, or `-b llvm` for explicit `-mcpu` names)"
                        ));
                    }
                }
                for entry in &self.features {
                    let (sign, name) = split_feature(entry)?;
                    let val = if sign == '+' { "true" } else { "false" };
                    match name {
                        "neon" if sign == '+' => {}
                        "neon" => {
                            return Err(
                                "cannot disable baseline NEON (-neon) on aarch64".to_owned()
                            );
                        }
                        "lse" => flags.push(("has_lse", val)),
                        "pauth" => flags.push(("has_pauth", val)),
                        "fp16" => flags.push(("has_fp16", val)),
                        "sb" => flags.push(("has_sb", val)),
                        other => {
                            return Err(format!(
                                "Cranelift aarch64 backend does not expose flag '{other}' \
                                 (use `-b llvm` or `--cpu native`)"
                            ));
                        }
                    }
                }
            }
            other => {
                if !self.is_default() {
                    return Err(format!(
                        "--cpu / --target-feature is unsupported for Cranelift target '{other}'"
                    ));
                }
            }
        }
        Ok((use_native, flags))
    }
}

fn split_feature(entry: &str) -> Result<(char, &str), String> {
    let mut chars = entry.chars();
    let sign = chars
        .next()
        .filter(|&c| c == '+' || c == '-')
        .ok_or_else(|| format!("invalid feature entry '{entry}'"))?;
    Ok((sign, &entry[sign.len_utf8()..]))
}

#[cfg(test)]
mod tests {
    use super::TargetCpuConfig;

    #[test]
    fn parses_baseline_native_presets_and_feature_dedup() {
        let base = TargetCpuConfig::parse(Some("baseline"), None).unwrap();
        assert!(base.is_default());
        assert_eq!(base.fingerprint_key(), "cpu=baseline;features=");

        let custom = TargetCpuConfig::parse(Some("x86-64-v3"), Some("+avx2, +fma, -fma")).unwrap();
        assert_eq!(custom.cpu.as_deref(), Some("x86-64-v3"));
        assert_eq!(custom.features, vec!["+avx2", "-fma"]);
        assert_eq!(
            custom.fingerprint_key(),
            "cpu=x86-64-v3;features=+avx2,-fma"
        );
    }

    #[test]
    fn rejects_invalid_cpu_or_feature_syntax() {
        assert!(TargetCpuConfig::parse(Some(""), None).is_err());
        assert!(TargetCpuConfig::parse(Some("native -O0"), None).is_err());
        assert!(TargetCpuConfig::parse(None, Some("")).is_err());
        assert!(TargetCpuConfig::parse(None, Some("avx2")).is_err());
        assert!(TargetCpuConfig::parse(None, Some("+")).is_err());
    }

    #[test]
    fn builds_clang_and_cranelift_flags_for_x86_and_aarch64() {
        let x64 = TargetCpuConfig::parse(Some("x86-64-v3"), Some("+avx2,-bmi1")).unwrap();
        assert_eq!(
            x64.clang_args_for_host("x86_64").unwrap(),
            vec!["-march=x86-64-v3", "-mavx2", "-mno-bmi"]
        );
        let (use_native, clif) = x64.cranelift_isa_flags("x86_64").unwrap();
        assert!(!use_native);
        assert!(clif.contains(&("has_avx2", "true")));
        assert!(clif.contains(&("has_fma", "true")));
        assert!(clif.contains(&("has_bmi1", "false")));

        let native = TargetCpuConfig::parse(Some("native"), None).unwrap();
        assert_eq!(
            native.clang_args_for_host("x86_64").unwrap(),
            vec!["-march=native"]
        );
        assert_eq!(
            native.clang_args_for_host("aarch64").unwrap(),
            vec!["-mcpu=native"]
        );
        assert!(native.cranelift_isa_flags("x86_64").unwrap().0);
    }
}
