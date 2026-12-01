use crate::format::CodeStr;
use log::trace;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env,
    fs::{create_dir_all, read_to_string},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;

#[cfg(unix)]
use std::fs::File;

// What we want to remember about an individual image
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    // The ID of the parent image, if it exists
    pub parent_id: Option<String>,

    // The amount of time that has passed between the UNIX epoch and the moment the image was most
    // recently used, accurate to within the granularity defined in [ref:last_used_granularity]
    pub last_used_since_epoch: Duration,
}

// The program state
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    // Map from image ID to `Image`
    pub images: HashMap<String, Image>,
}

// Where the program state is persisted on disk
fn path() -> Option<PathBuf> {
    // [tag:state_path_has_parent]
    dirs::data_local_dir()
        .or_else(|| {
            // In the `mcr.microsoft.com/windows/nanoserver` Docker image, `dirs::data_local_dir()`
            // returns `None` (see https://github.com/dirs-dev/dirs-rs/issues/34 for details). So we
            // fall back to the value of the `LOCALAPPDATA` environment variable in that case.
            env::var("LOCALAPPDATA").ok().map(Into::into)
        })
        .map(|path| path.join("docuum/state.yml"))
}

// Return the state in which the program starts, if no state was loaded from disk.
pub fn initial() -> State {
    State {
        images: HashMap::new(),
    }
}

// Load the program state from disk.
pub fn load() -> io::Result<State> {
    // Check if we have a path.
    if let Some(path) = path() {
        // Log what we are trying to do in case an error occurs.
        trace!(
            "Attempting to load the state from {}\u{2026}",
            path.code_str(),
        );

        // Read the YAML from disk.
        let yaml = read_to_string(path)?;

        // Deserialize the YAML.
        yaml_serde::from_str(&yaml).map_err(io::Error::other)
    } else {
        // Fail if we don't have a path.
        Err(io::Error::other("Unable to locate data directory."))
    }
}

// Save the program state to disk atomically.
pub fn save(state: &State) -> io::Result<()> {
    // Check if we have a path.
    if let Some(path) = path() {
        // Log what we're trying to do in case an error occurs.
        trace!("Persisting the state to {}\u{2026}", path.code_str());

        // The `unwrap` is safe because serialization should never fail.
        let payload = yaml_serde::to_string(state).unwrap();

        // List the state file's directory followed by its ancestors, where an empty path refers to
        // the working directory. The `unwrap` is safe due to [ref:state_path_has_parent].
        let directories: Vec<&Path> = path
            .parent()
            .unwrap()
            .ancestors()
            .map(|directory| {
                if directory.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    directory
                }
            })
            .collect();

        // Count the directories that don't exist yet. Creating each one adds an entry to the
        // directory above it.
        #[cfg(unix)]
        let missing = directories
            .iter()
            .take_while(|directory| !directory.exists())
            .count();

        // Create the missing directories, then durably write a temporary file and rename it over
        // the state file.
        create_dir_all(directories[0])?;
        let mut temp_file = NamedTempFile::new_in(directories[0])?;
        temp_file.write_all(payload.as_bytes())?;
        temp_file.as_file().sync_all()?;
        temp_file.persist(&path)?;

        // Sync the state file's directory, which the rename changed, and each directory that
        // gained an entry, so they survive a power loss. Windows can't open a directory with
        // `File::open`, so this only happens on Unix.
        #[cfg(unix)]
        for directory in directories.iter().take(missing + 1) {
            File::open(directory)?.sync_all()?;
        }
    } else {
        // Fail if we don't have a path.
        return Err(io::Error::other("Unable to locate data directory."));
    }

    Ok(())
}
