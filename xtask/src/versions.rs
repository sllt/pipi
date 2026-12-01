use std::{
    env::{self, current_dir},
    path::Path,
};

use duct::cmd;
use regex::Regex;

use crate::{
    ci::{cargo_clippy, cargo_fmt},
    errors::{Error, Result},
};

fn bump_version_in_file(
    file_path: &Path,
    version_regex: &str,
    replacement_version: &str,
    once: bool,
) -> Result<()> {
    if !file_path.exists() {
        return Err(Error::Message(format!(
            "version bump target not found: {}",
            file_path.display()
        )));
    }

    println!("bumping in {}", file_path.display());
    let file_content = std::fs::read_to_string(file_path)?;

    let re = Regex::new(version_regex).expect("Invalid regex");
    if !re.is_match(&file_content) {
        return Err(Error::Message(format!(
            "cannot match version pattern `{version_regex}` in {}",
            file_path.display()
        )));
    }
    let new_content = if once {
        re.replace(&file_content, replacement_version)
    } else {
        re.replace_all(&file_content, replacement_version)
    };

    std::fs::write(file_path, new_content.as_ref())?;
    Ok(())
}

/// Updates all Pipi workspace & CLI package version declarations in `base_dir` to `version`.
///
/// # Errors
///
/// Returns an error if any required manifest or source file is missing or its version pattern
/// does not match.
pub fn bump_files(base_dir: &Path, version: &str) -> Result<()> {
    let version_replacement = format!(r#"version = "{version}""#);

    bump_version_in_file(
        &base_dir.join("Cargo.toml"),
        r#"(?m)^version\s*=\s*"[^"]+"$"#,
        &version_replacement,
        true,
    )?;

    bump_version_in_file(
        &base_dir.join("pipi-gen/Cargo.toml"),
        r#"(?m)^version\s*=\s*"[^"]+"$"#,
        &version_replacement,
        true,
    )?;

    let pipi_gen_dep = format!(r#"pipi-gen = {{ version = "{version}","#);
    bump_version_in_file(
        &base_dir.join("Cargo.toml"),
        r"(?m)^pipi-gen [^,]*,",
        &pipi_gen_dep,
        false,
    )?;

    bump_version_in_file(
        &base_dir.join("pipi-new/Cargo.toml"),
        r#"(?m)^version\s*=\s*"[^"]+"$"#,
        &version_replacement,
        true,
    )?;

    let const_version_replacement = format!(r#"pub const PIPI_VERSION: &str = "{version}";"#);
    bump_version_in_file(
        &base_dir.join("pipi-new/src/lib.rs"),
        r#"(?m)^pub const PIPI_VERSION: &str = "[^"]+";$"#,
        &const_version_replacement,
        true,
    )?;

    let cli_lock_path = base_dir.join("pipi-new/Cargo.lock");
    if cli_lock_path.exists() {
        let lock_replacement = format!(r#"${{1}}"{version}""#);
        bump_version_in_file(
            &cli_lock_path,
            r#"(?m)^(name = "pipi-cli"\r?\nversion = )"[^"]+"$"#,
            &lock_replacement,
            true,
        )?;
    }

    Ok(())
}

/// Runs `pipi-new` checks (unless `skip_tests` is true) and bumps all package versions to `version`.
///
/// # Errors
///
/// Returns an error if checks fail or any version file cannot be updated.
pub fn bump_version(version: &str, skip_tests: bool) -> Result<()> {
    let base_dir = current_dir()?;

    if !skip_tests {
        let new_path = base_dir.join("pipi-new");
        cargo_fmt(&new_path)?;
        cargo_clippy(&new_path)?;
        if env::var("PIPI_DEV_MODE_PATH").is_err() {
            let pipi_path = base_dir.to_string_lossy().to_string();
            println!("setting PIPI_DEV_MODE_PATH to `{pipi_path}`");
            env::set_var("PIPI_DEV_MODE_PATH", pipi_path);

            println!("setting CARGO_SHARED_PATH");
            env::set_var("CARGO_SHARED_PATH", "/tmp/cargo-shared-path");
        }

        cmd("cargo", ["test", "--", "--test-threads", "1"].as_slice())
            .dir(&new_path)
            .run()?;
        env::remove_var("CARGO_SHARED_PATH");
    }

    bump_files(&base_dir, version)?;

    println!(
        "
    PUBLISHING (strict dependency order)

    1. $ cargo publish -p pipi-gen
    2. $ cargo publish -p pipi-rs
    3. $ cargo publish --manifest-path pipi-new/Cargo.toml
    "
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::bump_files;

    #[test]
    fn bumps_all_four_pipi_version_locations() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("pipi-xtask-bump-test-{nanos}"));
        fs::create_dir_all(root.join("pipi-gen")).unwrap();
        fs::create_dir_all(root.join("pipi-new/src")).unwrap();

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"pipi-rs\"\nversion = \"0.1.1\"\n\n[dependencies]\npipi-gen = { version = \"0.1.1\", path = \"./pipi-gen\" }\n",
        )
        .unwrap();
        fs::write(
            root.join("pipi-gen/Cargo.toml"),
            "[package]\nname = \"pipi-gen\"\nversion = \"0.1.1\"\n",
        )
        .unwrap();
        fs::write(
            root.join("pipi-new/Cargo.toml"),
            "[package]\nname = \"pipi-cli\"\nversion = \"0.1.1\"\n",
        )
        .unwrap();
        fs::write(
            root.join("pipi-new/src/lib.rs"),
            "pub const PIPI_VERSION: &str = \"0.1.1\";\n",
        )
        .unwrap();
        fs::write(
            root.join("pipi-new/Cargo.lock"),
            "[[package]]\nname = \"pipi-cli\"\nversion = \"0.1.1\"\n",
        )
        .unwrap();

        bump_files(&root, "0.2.0").expect("bump_files should succeed");

        let root_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(root_toml.contains("version = \"0.2.0\""));
        assert!(root_toml.contains("pipi-gen = { version = \"0.2.0\", path = \"./pipi-gen\" }"));

        let gen_toml = fs::read_to_string(root.join("pipi-gen/Cargo.toml")).unwrap();
        assert!(gen_toml.contains("version = \"0.2.0\""));

        let cli_toml = fs::read_to_string(root.join("pipi-new/Cargo.toml")).unwrap();
        assert!(cli_toml.contains("version = \"0.2.0\""));

        let cli_lib = fs::read_to_string(root.join("pipi-new/src/lib.rs")).unwrap();
        assert!(cli_lib.contains("pub const PIPI_VERSION: &str = \"0.2.0\";"));

        let cli_lock = fs::read_to_string(root.join("pipi-new/Cargo.lock")).unwrap();
        assert!(cli_lock.contains("name = \"pipi-cli\"\nversion = \"0.2.0\""));

        let _ = fs::remove_dir_all(&root);
    }
}
