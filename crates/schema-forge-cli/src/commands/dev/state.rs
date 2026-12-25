//! Private files `schemaforge dev` keeps in the project's `.schemaforge/dev`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::error::CliError;

/// Letters and digits that are not mistaken for one another. The length
/// divides 256, so mapping random bytes onto it is unbiased.
const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";

pub fn random_secret(length: usize) -> Result<String, CliError> {
    let mut bytes = vec![0u8; length];
    getrandom::fill(&mut bytes)
        .map_err(|error| CliError::Other(format!("no random source is available: {error}")))?;
    Ok(bytes
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % ALPHABET.len()]))
        .collect())
}

/// Create one directory only this user can enter. Fails if it exists.
pub fn create_private_dir(path: &Path) -> Result<(), CliError> {
    #[allow(unused_mut)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| CliError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Create or replace a file only this user can read.
pub fn write_private_file(path: &Path, content: &str) -> Result<(), CliError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| writeln!(file, "{content}"))
        .map_err(|source| CliError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// Create `<project>/.schemaforge/dev`, with git ignoring everything in it.
pub fn project_state_dir(project: &Path) -> Result<PathBuf, CliError> {
    let root = project.join(".schemaforge");
    if !root.is_dir() {
        create_private_dir(&root)?;
    }
    let ignore = root.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n").map_err(|source| CliError::Io {
            path: ignore,
            source,
        })?;
    }
    let state = root.join("dev");
    if !state.is_dir() {
        create_private_dir(&state)?;
    }
    Ok(state)
}

/// Return this project's admin password, creating one on first use.
pub fn admin_password(state: &Path) -> Result<String, CliError> {
    let path = state.join("admin-password");
    if let Ok(existing) = fs::read_to_string(&path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return Ok(existing.to_string());
        }
    }
    let secret = random_secret(12)?;
    let password = format!("{}-{}-{}", &secret[..4], &secret[4..8], &secret[8..]);
    write_private_file(&path, &password)?;
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_stable_private_and_ignored_by_git() {
        let project = tempfile::tempdir().unwrap();
        let state = project_state_dir(project.path()).unwrap();
        let password = admin_password(&state).unwrap();
        assert_eq!(password.len(), 14);
        let again = project_state_dir(project.path()).unwrap();
        assert_eq!(password, admin_password(&again).unwrap());
        assert_eq!(
            fs::read_to_string(project.path().join(".schemaforge/.gitignore")).unwrap(),
            "*\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(state.join("admin-password"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn secrets_differ() {
        assert_ne!(random_secret(12).unwrap(), random_secret(12).unwrap());
    }
}
