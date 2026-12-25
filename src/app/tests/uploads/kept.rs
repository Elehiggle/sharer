//! Captures that cannot be saved or sent as asked. None of them may be lost.

use std::path::{Path, PathBuf};

use sharer::presentation::by_system;

use super::*;
use crate::{
    app::{
        job::JobFailure,
        state::{RefusedFolder, Tone},
    },
    ui::words::from_home,
};

const CAPTURE: [u8; 3] = [1, 2, 3];
const LINK: &str = r#"{"data":{"originalName":"capture.png","size":3,"link":"https://public.example/capture","deleteLink":"","expiresAt":""}}"#;

/// A capture that is only uploaded, or saved as well.
fn capture(folder: Option<&Path>, upload: Option<&str>) -> Job {
    Job {
        source: JobSource::Prepared {
            payload: UploadPayload::from_bytes(
                CAPTURE.to_vec(),
                "capture.png".to_owned(),
                "image/png".to_owned(),
            ),
            warning: None,
            save_directory: folder.map(Path::to_owned),
        },
        upload: upload.map(|endpoint| custom_upload(endpoint.to_owned())),
        remove_exif: false,
        copy_image: false,
        cancellation: Arc::new(UploadCancellation::new()),
    }
}

/// What the worker makes of it, with the folders that it may fall back to.
fn work(job: Job, refuges: &[PathBuf]) -> std::result::Result<ProcessedUpload, JobFailure> {
    process_job_with_history(
        job,
        &Arc::new(UploadProgress::new()),
        JobCallbacks {
            refuges,
            ..callbacks(|_: &mut HistoryEntry, _: Option<&HistoryEntry>| None)
        },
    )
}

/// A path that no folder can have, because a file is there already.
fn unusable(directory: &Path) -> PathBuf {
    let path = directory.join("a file");

    std::fs::write(&path, b"").unwrap();
    path
}

fn assert_kept_in(result: &ProcessedUpload, folder: &Path) {
    let path = result.local_copy.as_deref().unwrap();

    assert!(path.starts_with(folder), "{}", path.display());
    assert_eq!(std::fs::read(path).unwrap(), CAPTURE);
    assert_eq!(Path::new(&result.entry.local_path), path);
}

#[test]
fn a_capture_that_does_not_reach_its_host_is_kept_on_this_computer() {
    let directory = tempfile::tempdir().unwrap();
    let refuge = directory.path().join("captures");
    let (endpoint, server) = fake_upload_server("500 Internal Server Error", "sorry");
    let result = work(
        capture(None, Some(&endpoint)),
        std::slice::from_ref(&refuge),
    )
    .unwrap();

    server.join().unwrap();
    assert_kept_in(&result, &refuge);
    assert!(result.was_rescued);

    let mut fixture = Fixture::new();

    finish_upload(&mut fixture.desktop, result);
    let latest = &fixture.desktop.state.latest;

    assert_eq!(
        latest.outcome.headline,
        by_system(
            "Saved on this Mac, upload failed",
            "Saved on this PC, upload failed"
        )
    );
    let failure = latest.receipt.upload_failure.as_ref().unwrap();

    assert!(failure.details.as_ref().unwrap().contains("500"));
    assert!(latest.receipt.is_rescued);
}

/// Until then it lies in the profile, so that the next start would find it.
#[test]
fn a_recording_that_is_only_uploaded_stays_on_this_computer_until_the_host_has_it() {
    for (status, body, names) in [
        ("200 OK", LINK, &[][..]),
        ("500 Internal Server Error", "sorry", &["recording.webp"]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a1b2c3.recording.webp");
        let refuge = directory.path().join("captures");
        let (endpoint, server) = fake_upload_server(status, body);
        let mut job = capture(None, Some(&endpoint));

        std::fs::write(&path, CAPTURE).unwrap();
        job.source = JobSource::Prepared {
            payload: UploadPayload::from_recording(&path, "recording.webp".to_owned()).unwrap(),
            warning: None,
            save_directory: None,
        };
        let result = work(job, std::slice::from_ref(&refuge)).unwrap();

        server.join().unwrap();
        assert!(!path.exists());
        assert_eq!(
            result.local_copy.as_deref().and_then(Path::file_name),
            names.first().map(std::ffi::OsStr::new)
        );
    }
}

#[test]
fn a_canceled_upload_keeps_the_capture_as_well() {
    let directory = tempfile::tempdir().unwrap();
    let refuge = directory.path().join("captures");
    let job = capture(None, Some("http://127.0.0.1:9/"));

    job.cancellation.cancel();
    let result = work(job, std::slice::from_ref(&refuge)).unwrap();

    assert_kept_in(&result, &refuge);
    assert_eq!(
        result.upload_failure.unwrap().stage,
        FailureStage::UploadCancelled
    );
}

#[test]
fn a_capture_that_reaches_its_host_is_not_saved_against_the_will_of_the_user() {
    let directory = tempfile::tempdir().unwrap();
    let refuge = directory.path().join("captures");
    let (endpoint, server) = fake_upload_server("200 OK", LINK);
    let result = work(
        capture(None, Some(&endpoint)),
        std::slice::from_ref(&refuge),
    )
    .unwrap();

    server.join().unwrap();
    assert_eq!(result.entry.link, "https://public.example/capture");
    assert_eq!(result.local_copy, None);
    assert!(!refuge.exists());
}

#[test]
fn a_folder_that_takes_no_file_is_replaced_by_the_next_one() {
    let directory = tempfile::tempdir().unwrap();
    let chosen = unusable(directory.path());
    let refuge = directory.path().join("captures");
    let result = work(
        capture(Some(&chosen), None),
        &[chosen.clone(), refuge.clone()],
    )
    .unwrap();

    assert_kept_in(&result, &refuge);
    assert_eq!(
        result.refused_folder,
        Some(RefusedFolder {
            path: chosen.display().to_string(),
            reason: "this path leads to a file".to_owned(),
        })
    );
    assert!(result.upload_failure.is_none());

    // Both places are named, so that nobody has to look for the file.
    let mut fixture = Fixture::new();
    let month = result.local_copy.clone().unwrap();

    fixture.finish_job(result);
    let status = &fixture.desktop.state.status;

    assert_eq!(status.tone, Tone::Caution);
    assert!(
        status.detail.ends_with(&format!(
            "Not saved in {}: this path leads to a file. Saved in {} instead",
            from_home(&chosen),
            from_home(month.parent().unwrap())
        )),
        "{}",
        status.detail
    );
}

#[test]
fn a_capture_that_no_folder_takes_comes_back() {
    let directory = tempfile::tempdir().unwrap();
    let chosen = unusable(directory.path());
    let (endpoint, server) = fake_upload_server("500 Internal Server Error", "sorry");

    for (job, stage) in [
        (capture(Some(&chosen), None), FailureStage::Save),
        (
            capture(Some(&chosen), Some(&endpoint)),
            FailureStage::Upload,
        ),
    ] {
        let failure = work(job, std::slice::from_ref(&chosen)).unwrap_err();

        assert_eq!(failure.failure.stage, stage);
        assert!(failure.failure.reason.contains("this path leads to a file"));

        // It can be saved as if nothing had happened.
        let mut capture = *failure.payload.unwrap();
        let path = capture.save_generated_copy(directory.path()).unwrap();

        assert_eq!(std::fs::read(path).unwrap(), CAPTURE);
    }

    server.join().unwrap();
}

#[test]
fn files_that_exist_already_are_not_copied() {
    let directory = tempfile::tempdir().unwrap();
    let refuge = directory.path().join("captures");
    let file = directory.path().join("notes.txt");

    std::fs::write(&file, b"notes").unwrap();
    let (endpoint, server) = fake_upload_server("500 Internal Server Error", "sorry");
    let failure = work(
        Job {
            source: JobSource::File(file),
            ..capture(None, Some(&endpoint))
        },
        std::slice::from_ref(&refuge),
    )
    .unwrap_err();

    server.join().unwrap();
    assert!(failure.payload.is_none());
    assert!(!refuge.exists());
}

#[cfg(feature = "driver")]
#[test]
fn a_new_capture_is_on_the_clipboard_until_its_link_is() {
    use sharer::clipboard::stand_in;

    use crate::app::state::Copied;

    stand_in::install();
    let directory = tempfile::tempdir().unwrap();
    let copied = |upload: Option<&str>, copy_link| {
        let mut job = capture(Some(directory.path()), upload);

        job.copy_image = true;

        if let Some(upload) = &mut job.upload {
            upload.copy_link = copy_link;
        }

        work(job, &[]).unwrap()
    };
    let saved = copied(None, false);

    assert_eq!(saved.copied, Some(Copied::Image));
    assert_eq!(stand_in::read().as_deref(), Some(stand_in::IMAGE));

    let mut fixture = Fixture::new();

    finish_upload(&mut fixture.desktop, saved);
    let status = &fixture.desktop.state.status;

    assert_eq!(status.detail, "Image copied to clipboard");
    assert_eq!(status.tone, Tone::Success);

    for (copy_link, expected) in [(true, Copied::Link), (false, Copied::Image)] {
        let (endpoint, server) = fake_upload_server("200 OK", LINK);

        assert_eq!(copied(Some(&endpoint), copy_link).copied, Some(expected));
        server.join().unwrap();
    }
}

/// The user already has such a file, and may have something else on the clipboard.
#[cfg(feature = "driver")]
#[test]
fn a_file_that_is_uploaded_leaves_the_clipboard_alone() {
    use sharer::clipboard::stand_in;

    stand_in::install();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("invoice.png");

    std::fs::write(&path, CAPTURE).unwrap();
    let (endpoint, server) = fake_upload_server("200 OK", LINK);
    let result = work(
        Job {
            source: JobSource::File(path),
            copy_image: true,
            ..capture(None, Some(&endpoint))
        },
        &[],
    )
    .unwrap();

    server.join().unwrap();
    assert_eq!(result.copied, None);
    assert_eq!(stand_in::read(), None);
}
