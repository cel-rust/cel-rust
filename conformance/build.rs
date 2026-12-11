use std::path::{Path, PathBuf};

use cargo_toml::Manifest;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("CARGO_FEATURE_SKIP_VERSION_CHECK").is_some() {
        return Ok(());
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest_path = manifest_dir.join("Cargo.toml");
    let manifest = Manifest::from_path(&manifest_path)?;
    let generate = manifest
        .package()
        .metadata
        .as_ref()
        .ok_or("Missing [package.metadata] in Cargo.toml")?
        .get("generate")
        .ok_or("Missing [package.metadata.generate] in Cargo.toml")?;
    let cel_spec_version = generate
        .get("cel_spec_version")
        .ok_or("Missing cel_spec_version in [package.metadata.generate]")?
        .as_str()
        .ok_or("cel_spec_version must be a string")?;
    let cel_conformance_version = generate
        .get("cel_conformance_version")
        .ok_or("Missing cel_conformance_version in [package.metadata.generate]")?
        .as_str()
        .ok_or("cel_conformance_version must be a string")?;
    let generated_version = manifest_dir.join("src").join("gen").join("version.rs");
    println!("cargo:rerun-if-changed={}", generated_version.display());
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    ensure_generated_version(
        &generated_version,
        &[
            ("CEL_SPEC_VERSION", cel_spec_version),
            ("CEL_CONFORMANCE_VERSION", cel_conformance_version),
        ],
    )?;
    Ok(())
}

fn ensure_generated_version(
    path: &Path,
    expected: &[(&str, &str)],
) -> Result<(), Box<dyn std::error::Error>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "Missing {}. Run `cargo run -p conformance --features skip-version-check --bin generate`.",
                path.display()
            )
            .into())
        }
        Err(err) => return Err(err.into()),
    };
    for (name, version) in expected {
        let prefix = format!("// {name}: ");
        let actual = content
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()));
        if actual == Some(*version) {
            continue;
        }

        let found = actual.unwrap_or("<missing>");
        return Err(format!(
            "{name} mismatch in {}: expected {}, found {}. Run `cargo run -p conformance --features skip-version-check --bin generate`.",
            path.display(),
            version,
            found
        )
        .into());
    }
    Ok(())
}
