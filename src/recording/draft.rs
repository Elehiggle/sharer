//! Recordings that no folder of captures has yet, in a folder of their own.
//!
//! They have names there, so that a finished one outlives a session that ends too early.

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use cap_std::{ambient_authority, fs::Dir};
use sharer::{
    storage::{create_profile_directory, local_data_directory},
    upload::UploadPayload,
};
use tempfile::TempPath;

/// What follows the first dot in the name of a recording that is not finished.
///
/// The name of the finished one stands there otherwise.
const UNFINISHED: &str = "part";

pub(crate) fn folder() -> Result<PathBuf> {
    Ok(local_data_directory()?.join("Unsaved"))
}

/// Create the file for a new recording. It goes away if that is never finished.
pub(super) fn create(folder: &Path) -> Result<(File, Option<TempPath>)> {
    let draft = create_profile_directory(folder).and_then(|()| {
        tempfile::Builder::new()
            .prefix("")
            .suffix(&format!(".{UNFINISHED}"))
            .tempfile_in(folder)
    });

    match draft {
        Ok(draft) => {
            let (file, path) = draft.into_parts();

            Ok((file, Some(path)))
        }

        // Without a name it is only lost if the session ends before it is saved.
        Err(_) => tempfile::tempfile()
            .map(|file| (file, None))
            .context("failed to create a temporary recording file"),
    }
}

/// Let the next start find a finished recording, should this one end too early.
pub(super) fn finish(draft: TempPath, filename: String) -> Result<UploadPayload> {
    let finished = draft.with_extension(&filename);

    draft.persist(&finished)?;

    UploadPayload::from_recording(&finished, filename)
}

/// Take up the finished recordings of a session that ended too early.
///
/// Unfinished ones are removed, so nothing may be recording yet.
pub(crate) fn recover(folder: &Path) -> Vec<UploadPayload> {
    let opened = Dir::open_ambient_dir(folder, ambient_authority());
    let Ok(files) = opened.and_then(|opened| opened.entries()) else {
        return Vec::new();
    };

    files
        .flatten()
        .filter_map(|file| {
            let name = file.file_name().into_string().ok()?;
            let (_, filename) = name.split_once('.')?;

            if filename == UNFINISHED {
                let _ = file.remove_file();

                return None;
            }

            // The system puts files of its own into folders that somebody looks at.
            Path::new(filename).extension()?;

            UploadPayload::from_recording(&folder.join(&name), filename.to_owned()).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests;
