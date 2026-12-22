use std::fs;
use std::path::{Path, PathBuf};

pub fn prepare(root: &Path, version: Option<String>) -> i32 {
    let Some(version) = version else {
        eprintln!("prepare-release: error: usage: prepare-release X.Y.Z[-rc.N]");
        return 2;
    };
    if let Err(error) = validate_version(&version) {
        eprintln!("prepare-release: error: {error}");
        return 2;
    }
    match prepare_workspace(root, &version) {
        Ok(components) => {
            println!(
                "prepare-release: ok (version={version}, {components} component manifests; run cargo check --workspace --locked)"
            );
            0
        }
        Err(error) => {
            eprintln!("prepare-release: error: {error}");
            1
        }
    }
}

pub fn check(root: &Path, explicit_tag: Option<String>) -> i32 {
    let environment_tag = github_tag();
    match validate(root, explicit_tag.as_deref().or(environment_tag.as_deref())) {
        Ok(summary) => {
            println!(
                "check-release-contract: ok (version={}, {} component manifests{})",
                summary.version,
                summary.components,
                summary
                    .tag
                    .as_deref()
                    .map_or_else(String::new, |tag| format!(", tag={tag}"))
            );
            0
        }
        Err(error) => {
            eprintln!("check-release-contract: error: {error}");
            1
        }
    }
}

struct Summary {
    version: String,
    components: usize,
    tag: Option<String>,
}

fn validate(root: &Path, tag: Option<&str>) -> Result<Summary, String> {
    let canonical_path = root.join("crates/arandu_cli/Cargo.toml");
    let canonical = cargo_package_version(&canonical_path)?;
    validate_version(&canonical)?;

    let mut manifests = Vec::new();
    collect_cargo_manifests(&root.join("crates"), &mut manifests)?;
    manifests.extend([
        root.join("arandu_fuzz/Cargo.toml"),
        root.join("xtask/Cargo.toml"),
    ]);
    manifests.sort();
    manifests.dedup();

    for manifest in &manifests {
        let version = cargo_package_version(manifest)?;
        if version != canonical {
            return Err(format!(
                "{} has version {version}, expected {canonical}",
                display_relative(root, manifest)
            ));
        }
    }

    let extension = root.join("editors/vscode/package.json");
    let extension_version = json_string_field(&extension, "version")?;
    if extension_version != canonical {
        return Err(format!(
            "{} has version {extension_version}, expected {canonical}",
            display_relative(root, &extension)
        ));
    }

    let extension_lock = root.join("editors/vscode/package-lock.json");
    let lock_version = json_string_field(&extension_lock, "version")?;
    if lock_version != canonical {
        return Err(format!(
            "{} has version {lock_version}, expected {canonical}",
            display_relative(root, &extension_lock)
        ));
    }

    let normalized_tag = tag.map(str::to_owned);
    if let Some(tag) = tag {
        let Some(tag_version) = tag.strip_prefix('v') else {
            return Err(format!("release tag must start with `v`: {tag}"));
        };
        validate_version(tag_version)?;
        if tag_version != canonical {
            return Err(format!(
                "tag {tag} implies version {tag_version}, expected {canonical}"
            ));
        }
    }

    let mut project_manifests = Vec::new();
    let projects_dir = root.join("tests/projects");
    if projects_dir.is_dir() {
        collect_named_files(&projects_dir, "arandu.toml", &mut project_manifests)?;
        project_manifests.sort();
        project_manifests.dedup();
    }
    for manifest in &project_manifests {
        if let Some(range) = project_toolchain_range(manifest)? {
            if !toolchain_range_matches(&range, &canonical)? {
                return Err(format!(
                    "{} requires Arandu \"{range}\", which does not match {canonical}",
                    display_relative(root, manifest)
                ));
            }
        }
    }

    Ok(Summary {
        version: canonical,
        components: manifests.len() + 1,
        tag: normalized_tag,
    })
}

fn prepare_workspace(root: &Path, version: &str) -> Result<usize, String> {
    let canonical_path = root.join("crates/arandu_cli/Cargo.toml");
    let previous = cargo_package_version(&canonical_path)?;

    let mut manifests = Vec::new();
    collect_cargo_manifests(&root.join("crates"), &mut manifests)?;
    manifests.extend([
        root.join("arandu_fuzz/Cargo.toml"),
        root.join("xtask/Cargo.toml"),
    ]);
    manifests.sort();
    manifests.dedup();

    let mut project_manifests = Vec::new();
    let projects_dir = root.join("tests/projects");
    if projects_dir.is_dir() {
        collect_named_files(&projects_dir, "arandu.toml", &mut project_manifests)?;
        project_manifests.sort();
        project_manifests.dedup();
    }

    let report = root.join(format!("docs/releases/{version}.md"));
    let mut touched = manifests.clone();
    touched.extend(project_manifests.iter().cloned());
    touched.extend([
        root.join("editors/vscode/package.json"),
        root.join("editors/vscode/package-lock.json"),
        root.join("docs/diagnostics/SPEC.md"),
        root.join("editors/vscode/CHANGELOG.md"),
        root.join("Cargo.lock"),
        root.join("arandu_fuzz/Cargo.lock"),
        report.clone(),
    ]);
    let originals: Vec<_> = touched
        .iter()
        .map(|path| (path.clone(), fs::read(path).ok()))
        .collect();

    let result = (|| {
        for manifest in &manifests {
            replace_package_version(manifest, version)?;
        }
        replace_json_version(
            &root.join("editors/vscode/package.json"),
            &previous,
            version,
            1,
        )?;
        replace_package_lock_version(
            &root.join("editors/vscode/package-lock.json"),
            &previous,
            version,
        )?;
        replace_literal(
            &root.join("docs/diagnostics/SPEC.md"),
            &format!("compiler_version: arandu {previous}"),
            &format!("compiler_version: arandu {version}"),
            1,
        )?;
        update_changelog(&root.join("editors/vscode/CHANGELOG.md"), version)?;
        update_workspace_lock(root, &manifests, version)?;
        update_project_toolchain_ranges(&project_manifests, version)?;
        create_release_report(&report, version)?;
        Ok(())
    })();

    if let Err(error) = result {
        for (path, original) in originals {
            match original {
                Some(bytes) => {
                    let _ = fs::write(path, bytes);
                }
                None => {
                    let _ = fs::remove_file(path);
                }
            }
        }
        return Err(error);
    }

    Ok(manifests.len() + 1)
}

fn create_release_report(path: &Path, version: &str) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    let tag = format!("v{version}");
    let report = format!(
        "# Arandu {version} — relatório de promoção\n\n\
**Estado:** preparação; nenhuma tag foi criada.\n\
**Canal:** release candidate pública do SDK Arandu v0.1.\n\n\
O PR de preparação deve ser mergeado e ficar integralmente verde antes da tag.\n\
Depois, execute na `main` atualizada:\n\n\
```bash\n\
git switch main\n\
git pull --ff-only origin main\n\
cargo run --locked -p xtask -- check-release-contract {tag}\n\
git tag -a {tag} -m \"Arandu {version}\"\n\
git push origin {tag}\n\
```\n\n\
Releases publicadas são imutáveis; uma tag sem GitHub Release publicada só\n\
pode ser movida com confirmação explícita caso o workflow falhe antes de\n\
publicar artefatos. O workflow exige o S0 verde do PR mergeado e executa\n\
somente as provas exclusivas de empacotamento, publicação e instalação pública.\n\n\
## Evidência exigida\n\n\
- [ ] Contrato tag ↔ componentes verde.\n\
- [ ] Commit alcançável pela `main` e PR associado com `S0 / Gate` verde.\n\
- [ ] Packages Linux x86-64, macOS ARM64 e Windows x86-64 instalados.\n\
- [ ] Checksums, manifest e provenance verificados.\n\
- [ ] Archives públicos baixados, instalados e aprovados no corpus.\n\
- [ ] Artifact `rc-evidence-{tag}` preservado.\n\
- [ ] Nenhum bloqueador conhecido permanece aberto.\n\n\
## Resultado\n\n\
- Tag: `{tag}`\n\
- Commit: pendente\n\
- Workflow: pendente\n\
- Release imutável: pendente\n\
- Linux x86-64: pendente\n\
- macOS ARM64: pendente\n\
- Windows x86-64: pendente\n\
- Bloqueadores: pendente\n"
    );
    write_text(path, &report)
}

fn replace_package_version(path: &Path, version: &str) -> Result<(), String> {
    let text = read_text(path)?;
    let mut in_package = false;
    let mut replaced = false;
    let mut output = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
        }
        if in_package && !replaced && trimmed.starts_with("version") {
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            output.push_str(&format!("version = \"{version}\"{ending}"));
            replaced = true;
        } else {
            output.push_str(line);
        }
    }
    if !replaced {
        return Err(format!("missing [package] version in {}", path.display()));
    }
    write_text(path, &output)
}

fn replace_json_version(
    path: &Path,
    previous: &str,
    version: &str,
    expected: usize,
) -> Result<(), String> {
    replace_literal(
        path,
        &format!("\"version\": \"{previous}\""),
        &format!("\"version\": \"{version}\""),
        expected,
    )
}

fn replace_package_lock_version(path: &Path, previous: &str, version: &str) -> Result<(), String> {
    let text = read_text(path)?;
    let from = format!("\"version\": \"{previous}\"");
    let to = format!("\"version\": \"{version}\"");
    let mut output = String::with_capacity(text.len());
    let mut depth = 0i32;
    let mut in_packages = false;
    let mut in_root_package = false;
    let mut updated = 0usize;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let line_depth = depth;
        if line_depth == 1 && trimmed.starts_with("\"packages\": {") {
            in_packages = true;
        } else if in_packages && line_depth == 2 && trimmed.starts_with("\"\": {") {
            in_root_package = true;
        }

        let is_target_scope =
            line_depth == 1 || (in_packages && in_root_package && line_depth == 3);
        if is_target_scope && trimmed.starts_with(&from) {
            output.push_str(&line.replacen(&from, &to, 1));
            updated += 1;
        } else {
            output.push_str(line);
        }

        for ch in trimmed.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth < 3 {
                        in_root_package = false;
                    }
                    if depth < 2 {
                        in_packages = false;
                    }
                }
                _ => {}
            }
        }
    }

    if updated != 2 {
        return Err(format!(
            "{} updated {updated} root package-lock version fields for {from:?}, expected 2",
            path.display()
        ));
    }
    write_text(path, &output)
}

fn replace_literal(path: &Path, from: &str, to: &str, expected: usize) -> Result<(), String> {
    let text = read_text(path)?;
    let count = text.matches(from).count();
    if count != expected {
        return Err(format!(
            "{} contains {count} copies of {from:?}, expected {expected}",
            path.display()
        ));
    }
    write_text(path, &text.replace(from, to))
}

fn update_changelog(path: &Path, version: &str) -> Result<(), String> {
    let text = read_text(path)?;
    let heading = format!("## {version}");
    if text.lines().any(|line| line.trim() == heading) {
        return Ok(());
    }
    let Some(first_break) = text.find('\n') else {
        return Err(format!("malformed changelog: {}", path.display()));
    };
    let mut output = String::with_capacity(text.len() + heading.len() + 48);
    output.push_str(&text[..=first_break]);
    output.push('\n');
    output.push_str(&heading);
    output.push_str("\n\n- Release candidate promotion preparation.\n");
    output.push_str(&text[first_break + 1..]);
    write_text(path, &output)
}

/// Rewrites the Arandu package versions of the workspace lockfile and of the
/// fuzz lockfile, which `arandu_fuzz` keeps outside the workspace.
fn update_workspace_lock(root: &Path, manifests: &[PathBuf], version: &str) -> Result<(), String> {
    let mut names = Vec::with_capacity(manifests.len());
    for manifest in manifests {
        names.push(cargo_package_name(manifest)?);
    }
    let workspace = update_lock_versions(&root.join("Cargo.lock"), &names, version)?;
    let expected = names
        .iter()
        .filter(|name| name.as_str() != "arandu_fuzz")
        .count();
    if workspace != expected {
        return Err(format!(
            "Cargo.lock updated {workspace} workspace packages, expected {expected}"
        ));
    }
    if update_lock_versions(&root.join("arandu_fuzz/Cargo.lock"), &names, version)? == 0 {
        return Err("arandu_fuzz/Cargo.lock lists no Arandu package".to_owned());
    }
    Ok(())
}

/// Sets `version` on every package of the lockfile at `path` named in
/// `names`, returning how many it updated.
fn update_lock_versions(path: &Path, names: &[String], version: &str) -> Result<usize, String> {
    let text = read_text(path)?;
    let mut output = String::with_capacity(text.len());
    let mut current_name: Option<String> = None;
    let mut updated = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            current_name = None;
        } else if let Some(name) = trimmed
            .strip_prefix("name = \"")
            .and_then(|v| v.strip_suffix('"'))
        {
            current_name = Some(name.to_owned());
        }
        if trimmed.starts_with("version = \"")
            && current_name
                .as_ref()
                .is_some_and(|name| names.contains(name))
        {
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            output.push_str(&format!("version = \"{version}\"{ending}"));
            updated += 1;
        } else {
            output.push_str(line);
        }
    }
    write_text(path, &output)?;
    Ok(updated)
}

fn cargo_package_name(path: &Path) -> Result<String, String> {
    let text = read_text(path)?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some(value) = line.strip_prefix("name").and_then(parse_assignment_string) {
                return Ok(value.to_owned());
            }
        }
    }
    Err(format!("missing [package] name in {}", path.display()))
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn github_tag() -> Option<String> {
    if std::env::var("GITHUB_REF_TYPE").as_deref() == Ok("tag") {
        return std::env::var("GITHUB_REF_NAME").ok();
    }
    None
}

fn collect_cargo_manifests(dir: &Path, output: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_named_files(dir, "Cargo.toml", output)
}

fn collect_named_files(
    dir: &Path,
    filename: &str,
    output: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let mut entries = fs::read_dir(dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot enumerate {}: {error}", dir.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_named_files(&path, filename, output)?;
        } else if path.file_name().is_some_and(|name| name == filename) {
            output.push(path);
        }
    }
    Ok(())
}

fn project_toolchain_range(path: &Path) -> Result<Option<String>, String> {
    let text = read_text(path)?;
    let mut in_toolchain = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_toolchain = trimmed == "[toolchain]";
            continue;
        }
        if in_toolchain {
            if let Some(value) = trimmed
                .strip_prefix("arandu")
                .and_then(parse_assignment_string)
            {
                return Ok(Some(value.to_owned()));
            }
        }
    }
    Ok(None)
}

fn update_project_toolchain_ranges(manifests: &[PathBuf], version: &str) -> Result<(), String> {
    let new_range = minor_toolchain_range(version)?;
    for manifest in manifests {
        let Some(current) = project_toolchain_range(manifest)? else {
            continue;
        };
        if toolchain_range_matches(&current, version)? {
            continue;
        }
        let text = read_text(manifest)?;
        let mut in_toolchain = false;
        let mut replaced = false;
        let mut output = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_toolchain = trimmed == "[toolchain]";
            }
            if in_toolchain
                && !replaced
                && trimmed
                    .strip_prefix("arandu")
                    .and_then(parse_assignment_string)
                    .is_some()
            {
                let ending = if line.ends_with("\r\n") {
                    "\r\n"
                } else if line.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                output.push_str(&format!("arandu = \"{new_range}\"{ending}"));
                replaced = true;
            } else {
                output.push_str(line);
            }
        }
        if replaced {
            write_text(manifest, &output)?;
        }
    }
    Ok(())
}

fn minor_toolchain_range(version: &str) -> Result<String, String> {
    let parsed = parse_semver(version)?;
    Ok(format!(
        ">={}.{}.0, <{}.{}.0",
        parsed.major,
        parsed.minor,
        parsed.major,
        parsed.minor + 1
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver(version: &str) -> Result<SemVer, String> {
    validate_version(version)?;
    let (core, prerelease) = version
        .split_once('-')
        .map_or((version, None), |(core, pre)| (core, Some(pre.to_owned())));
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid major version: {version}"))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid minor version: {version}"))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid patch version: {version}"))?;
    Ok(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn cmp_semver(a: &SemVer, b: &SemVer) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)) {
        Ordering::Equal => match (&a.prerelease, &b.prerelease) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(pa), Some(pb)) => {
                let mut ia = pa.split('.');
                let mut ib = pb.split('.');
                loop {
                    match (ia.next(), ib.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, Some(_)) => return Ordering::Less,
                        (Some(_), None) => return Ordering::Greater,
                        (Some(xa), Some(xb)) if xa == xb => continue,
                        (Some(xa), Some(xb)) => {
                            let na = xa.parse::<u64>();
                            let nb = xb.parse::<u64>();
                            return match (na, nb) {
                                (Ok(va), Ok(vb)) => va.cmp(&vb),
                                (Ok(_), Err(_)) => Ordering::Less,
                                (Err(_), Ok(_)) => Ordering::Greater,
                                (Err(_), Err(_)) => xa.cmp(xb),
                            };
                        }
                    }
                }
            }
        },
        other => other,
    }
}

fn toolchain_range_matches(range: &str, version: &str) -> Result<bool, String> {
    let target = parse_semver(version)?;
    for clause in range.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let (op, bound_str) = if let Some(rest) = clause.strip_prefix(">=") {
            (">=", rest.trim())
        } else if let Some(rest) = clause.strip_prefix("<=") {
            ("<=", rest.trim())
        } else if let Some(rest) = clause.strip_prefix('>') {
            (">", rest.trim())
        } else if let Some(rest) = clause.strip_prefix('<') {
            ("<", rest.trim())
        } else if let Some(rest) = clause.strip_prefix('=') {
            ("=", rest.trim())
        } else {
            ("=", clause)
        };
        let bound = parse_semver(bound_str)
            .map_err(|_| format!("unsupported toolchain constraint `{clause}` in `{range}`"))?;
        let ord = cmp_semver(&target, &bound);
        let ok = match op {
            ">=" => ord.is_ge(),
            "<=" => ord.is_le(),
            ">" => ord.is_gt(),
            "<" => ord.is_lt(),
            "=" => ord.is_eq(),
            _ => unreachable!(),
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn cargo_package_version(path: &Path) -> Result<String, String> {
    let text = read_text(path)?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some(value) = line
                .strip_prefix("version")
                .and_then(parse_assignment_string)
            {
                return Ok(value.to_owned());
            }
        }
    }
    Err(format!("missing [package] version in {}", path.display()))
}

fn parse_assignment_string(value: &str) -> Option<&str> {
    let value = value.trim_start().strip_prefix('=')?.trim();
    value.strip_prefix('"')?.strip_suffix('"')
}

fn json_string_field(path: &Path, field: &str) -> Result<String, String> {
    let text = read_text(path)?;
    let prefix = format!("\"{field}\"");
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix(&prefix).and_then(parse_json_string_value) {
            return Ok(value.to_owned());
        }
    }
    Err(format!(
        "missing JSON string field {field:?} in {}",
        path.display()
    ))
}

fn parse_json_string_value(value: &str) -> Option<&str> {
    let value = value.trim_start().strip_prefix(':')?.trim();
    value
        .strip_suffix(',')
        .unwrap_or(value)
        .strip_prefix('"')?
        .strip_suffix('"')
}

fn validate_version(version: &str) -> Result<(), String> {
    let (core, prerelease) = version
        .split_once('-')
        .map_or((version, None), |(core, pre)| (core, Some(pre)));
    let parts: Vec<_> = core.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|part| {
            part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return Err(format!("version is not canonical SemVer: {version}"));
    }
    if prerelease.is_some_and(|pre| {
        pre.is_empty()
            || pre.split('.').any(|identifier| {
                let numeric = identifier.bytes().all(|byte| byte.is_ascii_digit());
                identifier.is_empty()
                    || (numeric && identifier.len() > 1 && identifier.starts_with('0'))
                    || !identifier
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
    }) {
        return Err(format!("invalid SemVer prerelease: {version}"));
    }
    Ok(())
}

fn read_text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn display_relative<'a>(root: &'a Path, path: &'a Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        minor_toolchain_range, replace_package_lock_version, toolchain_range_matches,
        update_project_toolchain_ranges, validate_version,
    };

    #[test]
    fn accepts_release_and_rc_versions() {
        for version in ["0.0.1", "0.1.0-rc.1", "1.2.3-beta.2"] {
            assert!(validate_version(version).is_ok(), "{version}");
        }
    }

    #[test]
    fn rejects_noncanonical_versions() {
        for version in [
            "v0.1.0",
            "0.1",
            "00.1.0",
            "0.1.0-",
            "0.1.0-rc!",
            "0.1.0-rc.01",
        ] {
            assert!(validate_version(version).is_err(), "{version}");
        }
    }

    #[test]
    fn checks_toolchain_ranges_against_versions() {
        assert!(toolchain_range_matches(">=0.4.0, <0.5.0", "0.4.0").unwrap());
        assert!(toolchain_range_matches(">=0.4.0, <0.5.0", "0.4.1").unwrap());
        assert!(!toolchain_range_matches(">=0.3.0, <0.4.0", "0.4.0").unwrap());
        assert!(!toolchain_range_matches(">=0.4.0, <0.5.0", "0.5.0").unwrap());
        assert!(!toolchain_range_matches(">=0.4.0, <0.5.0", "0.4.0-rc.1").unwrap());
        assert_eq!(minor_toolchain_range("0.4.1").unwrap(), ">=0.4.0, <0.5.0");
        assert_eq!(minor_toolchain_range("0.5.0").unwrap(), ">=0.5.0, <0.6.0");
    }

    #[test]
    fn updates_only_incompatible_project_toolchain_ranges() {
        let dir = std::env::temp_dir().join(format!(
            "arandu-release-contract-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("stale.toml");
        let fresh = dir.join("fresh.toml");
        std::fs::write(
            &stale,
            "[package]\nname = \"a\"\n\n[toolchain]\narandu = \">=0.3.0, <0.4.0\"\n",
        )
        .unwrap();
        std::fs::write(
            &fresh,
            "[package]\nname = \"b\"\n\n[toolchain]\narandu = \">=0.4.0, <0.6.0\"\n",
        )
        .unwrap();

        update_project_toolchain_ranges(&[stale.clone(), fresh.clone()], "0.4.1").unwrap();

        assert!(std::fs::read_to_string(&stale)
            .unwrap()
            .contains("arandu = \">=0.4.0, <0.5.0\""));
        assert!(std::fs::read_to_string(&fresh)
            .unwrap()
            .contains("arandu = \">=0.4.0, <0.6.0\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_only_root_entries_in_package_lock() {
        let dir = std::env::temp_dir().join(format!(
            "arandu-release-contract-lock-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("package-lock.json");
        std::fs::write(
            &lock,
            "{\n    \"name\": \"arandu-lang\",\n    \"version\": \"0.4.0\",\n    \"packages\": {\n        \"\": {\n            \"name\": \"arandu-lang\",\n            \"version\": \"0.4.0\"\n        },\n        \"node_modules/type-check\": {\n            \"version\": \"0.4.0\"\n        }\n    }\n}\n",
        )
        .unwrap();

        replace_package_lock_version(&lock, "0.4.0", "0.4.1").unwrap();
        let text = std::fs::read_to_string(&lock).unwrap();
        assert_eq!(text.matches("\"version\": \"0.4.1\"").count(), 2);
        assert_eq!(text.matches("\"version\": \"0.4.0\"").count(), 1);
        assert!(text.contains("\"node_modules/type-check\": {\n            \"version\": \"0.4.0\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
