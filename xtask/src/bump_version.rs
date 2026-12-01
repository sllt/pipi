use std::path::PathBuf;

use cargo_metadata::semver::Version;

use crate::{errors::Result, versions};

pub struct BumpVersion {
    pub base_dir: PathBuf,
    pub version: Version,
}

impl BumpVersion {
    /// Bump all Pipi crate and CLI version declarations to `self.version`.
    ///
    /// # Errors
    /// Returns an error when any target file is missing or cannot be updated.
    pub fn run(&self) -> Result<()> {
        versions::bump_files(&self.base_dir, &self.version.to_string())
    }
}
