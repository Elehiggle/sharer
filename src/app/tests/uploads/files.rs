//! What is known about the file of an upload while it travels.

use super::*;
use crate::app::{
    history::LocalFileAction,
    state::{JobFile, Latest, Receipt},
    tests::support::{entry_count, processed},
};

const PREVIOUS_LINK: &str = "https://public.example/previous";

/// What the worker reports about a new capture before it sends it.
fn saved_capture(fixture: &Fixture) -> JobResult {
    let entry = local_history_capture(fixture.directory.path(), &fixture.open_storage());

    JobResult::FileReady {
        file: JobFile {
            name: entry.filename.clone(),
            size_bytes: entry.size_bytes,
            ..JobFile::default()
        },
        saved: Some(Box::new(entry)),
    }
}

/// Do the job that the interface has sent, as the worker does it, with the real history.
fn work_off(fixture: &mut Fixture) {
    let storage = fixture.open_storage();
    let result = process_job_with_history(
        receive_job(&fixture.jobs, false).unwrap(),
        &Arc::new(UploadProgress::new()),
        JobCallbacks {
            refuges: &[],
            persist_history: |entry: &mut HistoryEntry, original: Option<&HistoryEntry>| {
                if let Some(original) = original {
                    storage.complete_history_upload(original, entry).unwrap();
                } else {
                    entry.id = storage.insert_history(entry).unwrap();
                }

                None
            },
            capture_complete: || {},
            file_ready: |_, _| {},
        },
    )
    .unwrap();

    finish_upload(&mut fixture.desktop, result);
    fixture.desktop.wait_for_history();
}

#[test]
fn a_record_whose_link_has_ended_gets_a_second_one_only_with_a_new_link() {
    let (refused, refusing) = fake_upload_server("503 Service Unavailable", "try later");
    let (accepted, accepting) = fake_upload_server(
        "200 OK",
        r#"{"data":{"originalName":"capture.png","size":3,"link":"https://public.example/new","deleteLink":"","expiresAt":""}}"#,
    );
    let mut fixture = Fixture::with_config(|config| use_custom_uploader(config, refused));
    let storage = fixture.open_storage();
    let mut ended = local_history_capture(fixture.directory.path(), &storage);

    storage.remove_history(ended.id).unwrap();
    ended.link = PREVIOUS_LINK.to_owned();
    ended.uploaded_at = 1;
    ended.expires_at = "3 hours (host policy)".to_owned();
    ended.id = storage.insert_history(&ended).unwrap();

    // Once from the history, and once from the capture page.
    show_history(&mut fixture.desktop);
    let token = row(&fixture.desktop, &ended).token;

    fixture.desktop.upload(CaptureTarget::Row(token));
    work_off(&mut fixture);
    refusing.join().unwrap();

    let state = &fixture.desktop.state;

    assert_eq!(
        state.status.headline,
        result_status(false, Some(FailureStage::Upload))
    );
    assert_eq!(state.latest.receipt.link, PREVIOUS_LINK);
    assert!(state.failed_uploads.contains_key(&ended.id));
    assert_eq!(storage.history_page(0, 25).unwrap(), [ended.clone()]);

    use_custom_uploader(&mut fixture.desktop.config, accepted);
    fixture.desktop.upload(CaptureTarget::Latest);
    work_off(&mut fixture);
    accepting.join().unwrap();

    let records = storage.history_page(0, 25).unwrap();
    let state = &fixture.desktop.state;

    assert_eq!(state.latest.receipt.link, "https://public.example/new");
    assert!(state.failed_uploads.is_empty());
    assert_eq!(records.len(), 2);
    assert!(
        records.contains(&ended),
        "the first link keeps its record, with the way to delete it"
    );
}

fn show_previous_result(desktop: &mut Desktop) {
    desktop.state.latest = Latest {
        receipt: Receipt {
            link: PREVIOUS_LINK.to_owned(),
            ..Receipt::default()
        },
        ..Latest::default()
    };
}

#[test]
fn a_new_capture_is_in_the_history_before_it_travels() {
    let directory = tempfile::tempdir().unwrap();
    let storage = PlatformStorage::open_in(directory.path()).unwrap();
    let (endpoint, server) = fake_upload_server(
        "200 OK",
        r#"{"data":{"originalName":"capture.png","size":3,"link":"https://public.example/capture","deleteLink":"https://delete.example/fake-capability","expiresAt":"soon"}}"#,
    );
    let progress = Arc::new(UploadProgress::new());
    let announced = RefCell::new(None);
    let result = process_job_with_history(
        prepared_capture(
            directory.path(),
            custom_upload(endpoint),
            Arc::new(UploadCancellation::new()),
        ),
        &progress,
        JobCallbacks {
            refuges: &[],
            persist_history: |entry: &mut HistoryEntry, original: Option<&HistoryEntry>| {
                if let Some(original) = original {
                    storage.complete_history_upload(original, entry).unwrap();
                } else {
                    entry.id = storage.insert_history(entry).unwrap();
                }

                None
            },
            capture_complete: || {},
            file_ready: |file: JobFile, saved: Option<HistoryEntry>| {
                let saved = saved.unwrap();

                assert!(!progress.is_active(), "nothing was sent yet");
                assert_eq!((file.name.as_str(), file.size_bytes), ("capture.png", 3));
                assert_eq!(
                    storage.history_entry(saved.id).unwrap().as_ref(),
                    Some(&saved)
                );
                assert!(Path::new(&saved.local_path).is_file());
                *announced.borrow_mut() = Some(saved);
            },
        },
    )
    .unwrap();

    server.join().unwrap();
    let announced = announced.into_inner().unwrap();

    assert_eq!(result.entry.id, announced.id);
    assert_eq!(result.entry.local_path, announced.local_path);
    assert_eq!(result.entry.link, "https://public.example/capture");
    assert_eq!(entry_count(&storage), 1);
}

#[test]
fn a_new_capture_can_be_used_while_it_travels() {
    let mut fixture = Fixture::with_config(|config| {
        use_custom_uploader(config, "https://uploads.example.test/upload".to_owned());
        config.behavior.auto_upload_captures = true;
    });

    show_previous_result(&mut fixture.desktop);
    queued_capture(&mut fixture, false);
    assert_eq!(fixture.desktop.state.work, Work::Saving);
    assert_eq!(fixture.desktop.state.latest.receipt.link, PREVIOUS_LINK);

    let saved = saved_capture(&fixture);

    finish_job(&mut fixture.desktop, saved);
    let state = &fixture.desktop.state;

    assert!(state.work.is_uploading());
    assert_eq!(state.job_file.as_ref().unwrap().name, "capture.png");
    assert!(state.latest.is_source && state.latest.ended.is_none());
    assert_eq!(state.latest.receipt.link, "");
    assert!(state.latest.receipt.history_saved);

    fixture.desktop.opener = |_| Ok(());
    fixture
        .desktop
        .run_file_action(CaptureTarget::Latest, LocalFileAction::Open);
    fixture.wait_for_opening();
    assert!(!fixture.desktop.state.notice.take().unwrap().failed);

    // The upload fails, and the capture stays with the reason.
    let entry = fixture.open_storage().history_page(0, 1).unwrap().remove(0);
    let failure = Failure::new(FailureStage::Upload, "no answer");

    finish_upload(
        &mut fixture.desktop,
        ProcessedUpload {
            upload_failure: Some(failure.clone()),
            ..processed(entry.clone())
        },
    );
    let state = &fixture.desktop.state;

    assert_eq!(state.latest.receipt.local_path, entry.local_path);
    assert_eq!(state.latest.receipt.upload_failure, Some(failure));
    assert_eq!(state.job_file, None);
}

#[test]
fn a_file_that_disappears_while_it_travels_is_not_offered_afterwards() {
    for is_deleted in [false, true] {
        let mut fixture = Fixture::new();
        let storage = fixture.open_storage();
        let original = local_history_capture(fixture.directory.path(), &storage);

        finish_job(
            &mut fixture.desktop,
            JobResult::FileReady {
                file: JobFile::default(),
                saved: Some(Box::new(original.clone())),
            },
        );
        take_away(&original.local_path);

        // It was deleted with another record of the same file.
        if is_deleted {
            storage.forget_deleted_file(&original.local_path).unwrap();
        }

        let mut uploaded = HistoryEntry {
            id: 0,
            link: PREVIOUS_LINK.to_owned(),
            ..original.clone()
        };

        storage
            .complete_history_upload(&original, &mut uploaded)
            .unwrap();
        finish_upload(&mut fixture.desktop, without_lost_copy(processed(uploaded)));
        let state = &fixture.desktop.state;
        let record = storage.history_page(0, 2).unwrap();

        assert_eq!(state.latest.receipt.link, PREVIOUS_LINK);
        assert_eq!(state.latest.receipt.local_path, "");
        assert_eq!(*state.status, state.latest.outcome);
        assert_eq!(
            state.status.detail,
            "Link ready to copy. The file no longer exists"
        );
        assert_eq!(record.len(), 1, "it is still the same record");
        assert_eq!(record[0].link, PREVIOUS_LINK);
        assert_eq!(record[0].local_path, original.local_path);
    }
}

#[test]
fn an_upload_has_a_name_as_soon_as_somebody_knows_it() {
    let mut fixture = Fixture::with_config(|config| {
        use_custom_uploader(config, "https://uploads.example.test/upload".to_owned());
    });
    let name = |fixture: &Fixture| {
        let file = fixture.desktop.state.job_file.as_ref();

        file.map(|file| (file.name.clone(), file.size_bytes))
    };

    fixture.desktop.upload_file(PathBuf::from("notes.txt"));
    assert_eq!(name(&fixture), Some(("notes.txt".to_owned(), 0)));
    finish_job(&mut fixture.desktop, cancelled_upload());
    assert_eq!(name(&fixture), None);

    show_previous_result(&mut fixture.desktop);
    fixture.desktop.upload_clipboard();
    assert_eq!(name(&fixture), None);
    finish_job(
        &mut fixture.desktop,
        JobResult::FileReady {
            file: JobFile {
                name: "clipboard.png".to_owned(),
                size_bytes: 7,
                ..JobFile::default()
            },
            saved: None,
        },
    );
    assert_eq!(name(&fixture), Some(("clipboard.png".to_owned(), 7)));
    assert_eq!(
        fixture.desktop.state.latest.receipt.link, PREVIOUS_LINK,
        "a file that stays where it is replaces no result"
    );
}

#[test]
fn a_result_leaves_the_answer_of_another_page_alone() {
    let mut fixture = Fixture::new();

    fixture
        .desktop
        .notify(NoticeArea::History, "Could not open the file", true);
    let entry = local_history_capture(fixture.directory.path(), &fixture.open_storage());

    fixture.finish_job(processed(entry));

    assert!(fixture.desktop.state.notice.is_some());
}
