use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;
use vug::starlark::{identifier, lowercase_hex, read_beneath, relative, sha256};

use crate::declaration::{Visibility, check, output_name, set};
use crate::naming::model;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Package {
    schema_version: u32,
    name: String,
    license: String,
    upstream: Upstream,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Upstream {
    homepage: Option<String>,
    sources: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u32,
    version: String,
    build: Build,
    source: Option<Source>,
    #[serde(default)]
    dependencies: Dependencies,
    #[serde(default)]
    patches: Vec<Patch>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Build {
    NixOutput {
        nix_system: String,
        nixpkgs_rev: String,
        nix_attribute: Vec<String>,
        outputs: Vec<String>,
    },
    Overlay {
        visibility: Visibility,
        reason: Reason,
        recipe: Recipe,
        overlay: String,
        nix_system: String,
        nixpkgs_rev: String,
        nix_attribute: Vec<String>,
        outputs: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Reason {
    FastLane,
    Missing,
    Patch,
    Private,
    UpstreamBinary,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Recipe {
    UnpackElf,
    NixPackage,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Source {
    url: String,
    #[serde(default)]
    rev: Option<String>,
    sha256: String,
}

#[derive(Default, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Dependencies {
    #[serde(default)]
    build: Vec<String>,
    #[serde(default)]
    run: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    file: String,
    sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub packages: usize,
    pub versions: usize,
    pub errors: Vec<String>,
    pub evaluated: std::collections::BTreeMap<PathBuf, serde_json::Value>,
}

pub fn source_url(value: &str) -> Option<Url> {
    // Only RFC 3986 characters: no controls, whitespace, quotes, or braces, so a
    // URL can never close or interpolate (`${`) a Nix string.
    let rfc3986 = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&b));
    let escapes = value
        .split('%')
        .skip(1)
        .all(|rest| rest.len() >= 2 && rest.as_bytes()[..2].iter().all(u8::is_ascii_hexdigit));
    if !rfc3986 || !escapes {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let safe = url.host().is_some()
        && (url.username().is_empty() || (url.scheme() == "git+ssh" && url.username() == "git"))
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
        && !["%2e", "%2f", "%5c", "%25", "%00"]
            .iter()
            .any(|s| value.to_ascii_lowercase().contains(s));
    (safe && matches!(url.scheme(), "https" | "git+ssh")).then_some(url)
}

fn matches_prefix(value: &Url, prefix: &Url) -> bool {
    value.scheme() == prefix.scheme()
        && value.host() == prefix.host()
        && value.port() == prefix.port()
        && value.username() == prefix.username()
        && (value.path() == prefix.path()
            || value
                .path()
                .strip_prefix(prefix.path().trim_end_matches('/'))
                .is_some_and(|p| p.starts_with('/')))
}

fn read_package(root: &Path, package: &Path) -> Result<Package, String> {
    let path = package.join("package.star");
    let name = package
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or("invalid package directory")?;
    check(
        model::valid_name(name) && Path::new(&model::package_dir(name)) == package,
        || "package directory does not match its canonical shard/name".into(),
    )?;
    let evaluated = crate::evaluate::record(root, package, &path, "PACKAGE")?;
    let mut metadata: Package =
        serde_json::from_value(evaluated.value).map_err(|e| e.to_string())?;
    check(
        metadata.schema_version == 1
            && metadata.name == name
            && !metadata.license.is_empty()
            && !metadata.upstream.sources.is_empty()
            && metadata
                .upstream
                .sources
                .iter()
                .all(|s| source_url(s).is_some())
            && metadata
                .upstream
                .homepage
                .as_ref()
                .is_none_or(|s| source_url(s).is_some_and(|url| url.scheme() == "https")),
        || "invalid package metadata".into(),
    )?;
    set(&mut metadata.upstream.sources, "upstream.sources")?;
    Ok(metadata)
}

fn read_record(
    root: &Path,
    package: &Path,
    path: &Path,
    metadata: &Package,
    private_ok: bool,
) -> Result<Record, String> {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("invalid version filename")?;
    check(
        model::valid_version(name) && path == Path::new(&model::version_path(&metadata.name, name)),
        || "invalid version filename".into(),
    )?;
    let evaluated = crate::evaluate::record(root, package, path, "RECORD")?;
    let mut record: Record = serde_json::from_value(evaluated.value).map_err(|e| e.to_string())?;
    check(record.schema_version == 1 && record.version == name, || {
        "version/schema does not match record path".into()
    })?;
    let (system, rev, attribute, outputs) = match &mut record.build {
        Build::NixOutput {
            nix_system,
            nixpkgs_rev,
            nix_attribute,
            outputs,
        } => {
            check(
                record.source.is_none()
                    && record.patches.is_empty()
                    && record.dependencies.build.is_empty()
                    && record.dependencies.run.is_empty(),
                || "nix-output records cannot declare source, patches or dependencies".into(),
            )?;
            (nix_system, nixpkgs_rev, nix_attribute, outputs)
        }
        Build::Overlay {
            visibility,
            reason,
            overlay,
            nix_system,
            nixpkgs_rev,
            nix_attribute,
            outputs,
            ..
        } => {
            let source = record
                .source
                .as_ref()
                .ok_or("overlay must declare a fixed source")?;
            let url = source_url(&source.url).ok_or("invalid source URL")?;
            check(
                (private_ok || (*visibility == Visibility::Public && *reason != Reason::Private))
                    && identifier(overlay),
                || "public registry cannot contain private records or invalid overlay IDs".into(),
            )?;
            check(
                lowercase_hex(&source.sha256, 64)
                    && match (url.scheme(), source.rev.as_deref()) {
                        ("https", None) => true,
                        ("git+ssh", Some(rev)) => lowercase_hex(rev, 40),
                        _ => false,
                    },
                || "invalid fixed source".into(),
            )?;
            check(
                metadata
                    .upstream
                    .sources
                    .iter()
                    .filter_map(|base| source_url(base))
                    .any(|base| matches_prefix(&url, &base)),
                || "source URL outside declared upstream prefixes".into(),
            )?;
            (nix_system, nixpkgs_rev, nix_attribute, outputs)
        }
    };
    check(
        system == "x86_64-linux"
            && lowercase_hex(rev, 40)
            && !attribute.is_empty()
            && attribute.iter().all(|s| !s.is_empty())
            && !outputs.is_empty()
            && outputs.iter().all(|name| output_name(name)),
        || "invalid Nix attribute, revision or output".into(),
    )?;
    set(outputs, "outputs")?;
    for list in [&mut record.dependencies.build, &mut record.dependencies.run] {
        check(
            list.iter()
                .all(|name| model::valid_name(name) && name != &metadata.name),
            || "invalid package dependency".into(),
        )?;
        set(list, "dependencies")?;
    }
    let mut seen = BTreeSet::new();
    for patch in &record.patches {
        check(
            relative(&patch.file)
                && !patch.file.contains('/')
                && lowercase_hex(&patch.sha256, 64)
                && seen.insert(&patch.file),
            || "invalid or duplicate patch input".into(),
        )?;
        let bytes = read_beneath(
            root,
            &package.join("patches").join(&patch.file),
            16 * 1024 * 1024,
        )?;
        check(sha256(&bytes) == patch.sha256, || {
            format!("patch digest mismatch: {}", patch.file)
        })?;
    }
    Ok(record)
}

fn entries(path: &Path) -> Result<Vec<fs::DirEntry>, String> {
    check(fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()), || {
        format!("expected directory: {}", path.display())
    })?;
    let mut result = fs::read_dir(path)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    result.sort_by_key(|e| e.file_name());
    Ok(result)
}

fn scan(root: &Path, report: &mut Report) -> Result<(), String> {
    let mut overlays = BTreeSet::new();
    let mut dependencies = Vec::new();
    for shard in entries(&root.join("packages"))? {
        for package in entries(&shard.path())? {
            let absolute = package.path();
            let package = absolute.strip_prefix(root).map_err(|e| e.to_string())?;
            let metadata = match read_package(root, package) {
                Ok(metadata) => metadata,
                Err(e) => {
                    report
                        .errors
                        .push(format!("{}/package.star: {e}", package.display()));
                    continue;
                }
            };
            report.packages += 1;
            report.evaluated.insert(
                package.join("package.star"),
                serde_json::to_value(&metadata).map_err(|e| e.to_string())?,
            );
            let version_dir = package.join("versions");
            for file in entries(&root.join(&version_dir))? {
                let path = version_dir.join(file.file_name());
                if !path.extension().is_some_and(|e| e == "star") {
                    report
                        .errors
                        .push(format!("{}: expected .star record", path.display()));
                    continue;
                }
                match read_record(root, package, &path, &metadata, false) {
                    Ok(record) => {
                        report.versions += 1;
                        report.evaluated.insert(
                            path.clone(),
                            serde_json::to_value(&record).map_err(|e| e.to_string())?,
                        );
                        if matches!(record.build, Build::Overlay { .. }) {
                            overlays.insert(metadata.name.clone());
                        }
                        dependencies.extend(
                            record
                                .dependencies
                                .build
                                .into_iter()
                                .chain(record.dependencies.run)
                                .map(|dep| (path.clone(), dep)),
                        );
                    }
                    Err(e) => report.errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
    }
    for (path, dep) in dependencies {
        if !overlays.contains(&dep) {
            report.errors.push(format!(
                "{}: unknown overlay dependency {dep}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// The validated record `name`@`version` of an overlay registry checkout,
/// with the absolute path of each declared patch.
pub fn overlay_record(
    root: &Path,
    name: &str,
    version: &str,
    private_ok: bool,
) -> Result<(serde_json::Value, Vec<(PathBuf, String)>), String> {
    check(
        model::valid_name(name) && model::valid_version(version),
        || "invalid overlay record name or version".into(),
    )?;
    let path = PathBuf::from(model::version_path(name, version));
    let package = path
        .parent()
        .and_then(Path::parent)
        .ok_or("invalid record path")?
        .to_owned();
    let metadata = read_package(root, &package)?;
    let record = read_record(root, &package, &path, &metadata, private_ok)?;
    let patches = record
        .patches
        .iter()
        .map(|p| {
            (
                root.join(&package).join("patches").join(&p.file),
                p.sha256.clone(),
            )
        })
        .collect();
    Ok((
        serde_json::to_value(&record).map_err(|e| e.to_string())?,
        patches,
    ))
}

pub fn check_tree(root: &Path) -> Report {
    let mut report = Report {
        packages: 0,
        versions: 0,
        errors: Vec::new(),
        evaluated: Default::default(),
    };
    if let Err(error) = scan(root, &mut report) {
        report.errors.push(error);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::source_url;

    #[test]
    fn source_urls_admit_only_plain_rfc3986_characters() {
        for good in [
            "https://example.com/owner/repo/archive/v1.0.tar.gz",
            "git+ssh://git@example.com/owner/repo",
        ] {
            assert!(source_url(good).is_some(), "{good}");
        }
        for bad in [
            "https://example.com/a%",
            "https://example.com/a%0",
            "https://example.com/a%gg/b",
            "https://example.com/${builtins.readFile /etc/passwd}",
            "https://example.com/a${x}",
            "https://example.com/a\"+b",
            "https://example.com/a b",
            "https://example.com/a\tb",
            "https://example.com/a\u{7f}",
            "https://example.com/caf\u{e9}",
            "https://example.com/a\\b",
            "https://example.com/a`b",
            "https://example.com/a{b}",
            "https://example.com/a|b",
            "https://example.com/a<b>",
            "https://example.com/a?b",
            "https://example.com/%2e%2e/a",
        ] {
            assert!(source_url(bad).is_none(), "{bad:?}");
        }
    }
}
