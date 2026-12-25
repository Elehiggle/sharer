use std::{fs, io::Write as _, path::Path};

use super::{create, finish, recover};

const FRAMES: &[u8] = b"frames";

fn names_in(folder: &Path) -> Vec<String> {
    let mut names = fs::read_dir(folder)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();

    names.sort();
    names
}

/// Write a recording, and let the program end without another word.
fn leave_behind(folder: &Path, filename: &str) {
    let (mut file, draft) = create(folder).unwrap();

    file.write_all(FRAMES).unwrap();
    drop(finish(draft.unwrap(), filename.to_owned()).unwrap());
}

#[test]
fn only_finished_recordings_are_taken_up() {
    let profile = tempfile::tempdir().unwrap();
    let folder = profile.path().join("Unsaved");

    leave_behind(&folder, "report-2.0-recording.webp");
    leave_behind(&folder, "report-2.0-recording.webp");
    let (unfinished, draft) = create(&folder).unwrap();

    drop(unfinished);
    std::mem::forget(draft);
    fs::write(folder.join(".DS_Store"), "").unwrap();
    assert_eq!(names_in(&folder).len(), 4);

    let found = recover(&folder);

    assert_eq!(found.len(), 2);

    for recording in found {
        assert_eq!(recording.filename, "report-2.0-recording.webp");
        assert_eq!(recording.len(), FRAMES.len() as u64);
        recording.discard();
    }

    assert_eq!(names_in(&folder), [".DS_Store"]);
}

#[test]
fn a_recording_that_is_never_finished_goes_away() {
    let folder = tempfile::tempdir().unwrap();
    let (file, draft) = create(folder.path()).unwrap();

    assert_eq!(names_in(folder.path()).len(), 1);
    drop((file, draft));
    assert_eq!(names_in(folder.path()), [""; 0]);
}

#[test]
fn a_profile_that_takes_no_file_is_no_reason_not_to_record() {
    let profile = tempfile::tempdir().unwrap();
    let folder = profile.path().join("Unsaved");

    fs::write(&folder, "").unwrap();
    let (mut file, draft) = create(&folder).unwrap();

    file.write_all(FRAMES).unwrap();
    assert!(draft.is_none());
    assert!(recover(&folder).is_empty());
}

#[cfg(unix)]
#[test]
fn a_recording_in_the_profile_can_only_be_read_by_its_owner() {
    use std::os::unix::fs::PermissionsExt as _;

    let profile = tempfile::tempdir().unwrap();
    let folder = profile.path().join("Unsaved");

    leave_behind(&folder, "recording.webp");
    let modes = [folder.clone(), folder.join(&names_in(&folder)[0])]
        .map(|path| fs::metadata(path).unwrap().permissions().mode() & 0o777);

    assert_eq!(modes, [0o700, 0o600]);
}
