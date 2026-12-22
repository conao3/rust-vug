use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;
use vug::starlark::{lowercase_hex, read_beneath, relative, sha256};

use crate::declaration::{Visibility, check, output_name, set};
use crate::evaluate::record as evaluate_record;
use crate::naming::model;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    schema_version: u32,
    name: String,
    license: String,
    pub visibility: Visibility,
    reason: Reason,
    pub recipe: String,
    pub nix_system: String,
    pub nix_attribute: Vec<String>,
    pub outputs: Vec<String>,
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
pub struct Record {
    schema_version: u32,
    pub version: String,
    pub nixpkgs_rev: String,
    pub source: Source,
    #[serde(default)]
    dependencies: Dependencies,
    #[serde(default)]
    patches: Vec<Patch>,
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
#[serde(deny_unknown_fields)]
pub struct Source {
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

fn recipe_file(recipe: &str) -> bool {
    let Some(file) = recipe
        .strip_prefix("recipes/")
        .filter(|file| file.ends_with(".nix"))
    else {
        return false;
    };
    file.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+._-".contains(&b))
}

fn read_package(
    root: &Path,
    package: &Path,
    private_ok: bool,
) -> Result<(Package, Option<Vec<u8>>), String> {
    let path = package.join("package.star");
    let name = package
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or("invalid package directory")?;
    check(
        model::valid_name(name) && Path::new(&model::package_dir(name)) == package,
        || "package directory does not match its canonical shard/name".into(),
    )?;
    let evaluated = evaluate_record(root, package, &path, "PACKAGE")?;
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
    check(
        private_ok
            || (metadata.visibility == Visibility::Public && metadata.reason != Reason::Private),
        || "public registry cannot contain private packages".into(),
    )?;
    check(
        metadata.nix_system == "x86_64-linux"
            && !metadata.nix_attribute.is_empty()
            && metadata.nix_attribute.iter().all(|s| !s.is_empty())
            && !metadata.outputs.is_empty()
            && metadata.outputs.iter().all(|name| output_name(name)),
        || "invalid Nix system, attribute or outputs".into(),
    )?;
    set(&mut metadata.outputs, "outputs")?;
    let recipe = match metadata.recipe.as_str() {
        "nix-package" => None,
        "unpack-elf" if metadata.outputs == ["out"] => None,
        "unpack-elf" => return Err("unpack-elf requires exactly the out output".into()),
        recipe if recipe_file(recipe) => Some(read_beneath(root, Path::new(recipe), 1024 * 1024)?),
        _ => return Err("invalid package recipe".into()),
    };
    Ok((metadata, recipe))
}

fn read_record(
    root: &Path,
    package: &Path,
    path: &Path,
    metadata: &Package,
) -> Result<Record, String> {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("invalid version filename")?;
    check(
        model::valid_version(name) && path == Path::new(&model::version_path(&metadata.name, name)),
        || "invalid version filename".into(),
    )?;
    let evaluated = evaluate_record(root, package, path, "RECORD")?;
    let mut record: Record = serde_json::from_value(evaluated.value).map_err(|e| e.to_string())?;
    check(record.schema_version == 1 && record.version == name, || {
        "version/schema does not match record path".into()
    })?;
    check(lowercase_hex(&record.nixpkgs_rev, 40), || {
        "invalid nixpkgs revision".into()
    })?;
    let source = &record.source;
    let url = source_url(&source.url).ok_or("invalid source URL")?;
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
    let packages_dir = root.join("packages");
    if root.is_dir()
        && fs::symlink_metadata(&packages_dir)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let mut packages = BTreeSet::new();
    let mut dependencies = Vec::new();
    for shard in entries(&packages_dir)? {
        let shard_path = shard.path();
        let shard_entries = match entries(&shard_path) {
            Ok(items) => items,
            Err(e) => {
                let rel = shard_path.strip_prefix(root).unwrap_or(&shard_path);
                report.errors.push(format!("{}: {e}", rel.display()));
                continue;
            }
        };
        for package in shard_entries {
            let absolute = package.path();
            let package = absolute.strip_prefix(root).map_err(|e| e.to_string())?;
            if !fs::symlink_metadata(&absolute).is_ok_and(|m| m.is_dir()) {
                report
                    .errors
                    .push(format!("{}: expected package directory", package.display()));
                continue;
            }
            let metadata = match read_package(root, package, false) {
                Ok((metadata, _)) => metadata,
                Err(e) => {
                    report
                        .errors
                        .push(format!("{}/package.star: {e}", package.display()));
                    continue;
                }
            };
            packages.insert(metadata.name.clone());
            report.packages += 1;
            report.evaluated.insert(
                package.join("package.star"),
                serde_json::to_value(&metadata).map_err(|e| e.to_string())?,
            );
            let version_dir = package.join("versions");
            let version_entries = match entries(&root.join(&version_dir)) {
                Ok(items) => items,
                Err(e) => {
                    report
                        .errors
                        .push(format!("{}: {e}", version_dir.display()));
                    continue;
                }
            };
            for file in version_entries {
                let path = version_dir.join(file.file_name());
                if !path.extension().is_some_and(|e| e == "star") {
                    report
                        .errors
                        .push(format!("{}: expected .star record", path.display()));
                    continue;
                }
                match read_record(root, package, &path, &metadata) {
                    Ok(record) => {
                        report.versions += 1;
                        report.evaluated.insert(
                            path.clone(),
                            serde_json::to_value(&record).map_err(|e| e.to_string())?,
                        );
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
        if !packages.contains(&dep) {
            report.errors.push(format!(
                "{}: unknown package dependency {dep}",
                path.display()
            ));
        }
    }
    Ok(())
}

pub struct OverlayRecord {
    pub package: Package,
    pub record: Record,
    pub recipe: Option<(PathBuf, String)>,
    pub patches: Vec<(PathBuf, String)>,
}

/// Read a validated overlay and the pinned paths of its custom recipe and patches.
pub fn overlay_record(
    root: &Path,
    name: &str,
    version: &str,
    private_ok: bool,
) -> Result<OverlayRecord, String> {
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
    let (metadata, recipe) = read_package(root, &package, private_ok)?;
    let record = read_record(root, &package, &path, &metadata)?;
    for dep in record
        .dependencies
        .build
        .iter()
        .chain(&record.dependencies.run)
    {
        read_package(root, Path::new(&model::package_dir(dep)), private_ok)
            .map_err(|e| format!("invalid package dependency {dep}: {e}"))?;
    }
    let recipe = recipe.map(|bytes| (root.join(&metadata.recipe), sha256(&bytes)));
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
    Ok(OverlayRecord {
        package: metadata,
        record,
        recipe,
        patches,
    })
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
    use super::*;
    use serde_json::json;

    fn metadata(name: &str, recipe: &str) -> serde_json::Value {
        json!({
            "schema_version": 1, "name": name, "license": "MIT",
            "visibility": "public", "reason": "upstream-binary", "recipe": recipe,
            "nix_system": "x86_64-linux", "nix_attribute": [name], "outputs": ["out"],
            "upstream": {"sources": ["https://example.org/releases"]},
        })
    }

    fn write_package(root: &Path, package: &serde_json::Value) -> PathBuf {
        let path = root.join(model::package_dir(package["name"].as_str().unwrap()));
        fs::create_dir_all(path.join("versions")).unwrap();
        fs::write(path.join("package.star"), format!("PACKAGE = {package}\n")).unwrap();
        path
    }

    fn write_version(package: &Path, record: &serde_json::Value) {
        fs::write(
            package.join("versions/1.star"),
            format!("RECORD = {record}\n"),
        )
        .unwrap();
    }

    fn version() -> serde_json::Value {
        json!({
            "schema_version": 1, "version": "1",
            "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
            "source": {"url": "https://example.org/releases/demo-1.deb", "sha256": "a".repeat(64)},
        })
    }

    #[test]
    fn custom_recipes_must_be_regular_files_under_the_recipe_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("recipes")).unwrap();
        let recipe_path = root.join("recipes/demo.nix");
        let recipe = b"{ pkgs, prev, patches, src, version }: prev";
        let package = write_package(root, &metadata("demo", "recipes/demo.nix"));
        write_version(&package, &version());

        assert!(!check_tree(root).errors.is_empty());
        fs::write(&recipe_path, recipe).unwrap();
        assert!(check_tree(root).errors.is_empty());
        assert_eq!(
            overlay_record(root, "demo", "1", false).unwrap().recipe,
            Some((recipe_path.clone(), sha256(recipe)))
        );

        fs::rename(&recipe_path, root.join("target.nix")).unwrap();
        std::os::unix::fs::symlink("../target.nix", &recipe_path).unwrap();
        assert!(!check_tree(root).errors.is_empty());
        for recipe in [
            "recipes/../target.nix",
            "recipes/sub/demo.nix",
            "recipes/demo..nix",
        ] {
            write_package(root, &metadata("demo", recipe));
            assert!(check_tree(root).errors[0].contains("invalid package recipe"));
        }
    }

    #[test]
    fn records_require_declared_dependencies_and_a_public_package_for_check_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut meta = metadata("demo", "unpack-elf");
        let package = write_package(root, &meta);
        let mut record = version();
        record["dependencies"] = json!({"run": ["helper"]});
        write_version(&package, &record);
        assert!(check_tree(root).errors[0].contains("unknown package dependency helper"));
        assert!(overlay_record(root, "demo", "1", false).is_err());

        write_package(root, &metadata("helper", "nix-package"));
        assert!(check_tree(root).errors.is_empty());
        assert!(overlay_record(root, "demo", "1", false).is_ok());

        for (visibility, reason) in [("public", "private"), ("private", "fast-lane")] {
            meta["visibility"] = json!(visibility);
            meta["reason"] = json!(reason);
            write_package(root, &meta);
            assert!(
                check_tree(root).errors[0]
                    .contains("public registry cannot contain private packages")
            );
            assert!(overlay_record(root, "demo", "1", false).is_err());
            assert!(overlay_record(root, "demo", "1", true).is_ok());
        }
    }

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

    #[test]
    fn scan_records_unexpected_entries_and_missing_versions_without_aborting_tree_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let good = write_package(root, &metadata("zeta", "nix-package"));
        write_version(&good, &version());

        // Add an unexpected file directly under `packages/`, a file under a shard,
        // and a package directory missing its `versions/` subdirectory.
        fs::write(root.join("packages/README.txt"), "stray\n").unwrap();
        fs::create_dir_all(root.join("packages/ab")).unwrap();
        fs::write(root.join("packages/ab/not-a-dir"), "stray\n").unwrap();
        let no_versions = write_package(root, &metadata("alpha", "nix-package"));
        fs::remove_dir_all(no_versions.join("versions")).unwrap();

        let report = check_tree(root);
        assert_eq!(report.packages, 2);
        assert_eq!(report.versions, 1);
        assert_eq!(report.errors.len(), 3, "{:?}", report.errors);
        assert!(
            report
                .evaluated
                .contains_key(Path::new("packages/ze/zeta/versions/1.star"))
        );
    }
}
