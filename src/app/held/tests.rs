use std::{path::PathBuf, sync::Arc, time::Instant};

use sharer::{
    config::AppConfig,
    history::HistoryEntry,
    upload::{UploadCancellation, UploadPayload, UploaderKind},
};

use crate::app::{
    desktop::{DesktopEvent, Effect},
    job::{FailureStage, JobResult, JobSource, ProcessedUpload},
    result::SAVED,
    state::{Failure, Work},
    tests::support::{Fixture, UNSAVED, custom_upload, prepared_capture, processed},
};

const NONE: [&str; 0] = [];
const HOST: &str = "https://private.example/upload";

/// The drive is full, and the worker gives the capture back.
fn refuse(fixture: &mut Fixture, name: &str) {
    give_back(fixture, name, FailureStage::Save);
}

/// Nothing has taken the capture. `stage` is where the worker has given up.
fn give_back(fixture: &mut Fixture, name: &str, stage: FailureStage) {
    let capture = UploadPayload::from_bytes(
        name.as_bytes().to_vec(),
        name.to_owned(),
        "image/png".to_owned(),
    );

    fixture.desktop.handle(
        DesktopEvent::Job(JobResult::Error {
            failure: Failure::new(stage, "This drive is full"),
            payload: Some(Box::new(capture)),
        }),
        Instant::now(),
    );
}

fn with_held_captures(names: &[&str]) -> Fixture {
    let mut fixture = Fixture::new();

    for name in names {
        refuse(&mut fixture, name);
    }

    assert_eq!(held(&fixture), names);
    fixture.effects();

    fixture
}

fn with_held_capture() -> Fixture {
    with_held_captures(&["capture.png"])
}

/// The names of the captures in memory. The bytes of each of them belong to its name.
fn held(fixture: &Fixture) -> Vec<&str> {
    let names = fixture.desktop.state.held.iter();
    let names = names.map(|file| file.name.as_str()).collect::<Vec<_>>();
    let captures = fixture.desktop.held.iter();

    assert_eq!(
        captures
            .map(|file| file.payload.filename.as_str())
            .collect::<Vec<_>>(),
        names
    );

    names
}

/// The capture that the worker has got, and that is not in memory twice.
fn sent(fixture: &Fixture) -> UploadPayload {
    match fixture.jobs.try_recv().unwrap().source {
        // The user knows by now what went wrong before.
        JobSource::Prepared {
            payload,
            warning: None,
            ..
        } => payload,
        source => panic!("the capture is there already, and not {source:?}"),
    }
}

/// New captures go to the host of this test.
fn use_host(config: &mut AppConfig) {
    config.uploader_kind = UploaderKind::Custom;
    config.uploader_url = HOST.to_owned();
    config.behavior.auto_upload_captures = true;
}

/// Neither that host nor any folder has taken this capture.
fn refuse_upload(fixture: &mut Fixture, name: &str) {
    send_to_host(fixture);
    refuse(fixture, name);
}

/// A capture is on its way to that host.
fn send_to_host(fixture: &mut Fixture) {
    let folder = fixture.directory.path().to_owned();

    fixture.desktop.send_capture(prepared_capture(
        &folder,
        custom_upload(HOST.to_owned()),
        Arc::new(UploadCancellation::new()),
    ));
    fixture.jobs.try_recv().unwrap();
}

/// The host and the folder that the worker has got for the next capture.
fn destination(fixture: &Fixture) -> (Option<String>, Option<PathBuf>) {
    let job = fixture.jobs.try_recv().unwrap();
    let JobSource::Prepared { save_directory, .. } = job.source else {
        panic!("the capture is there already");
    };

    (
        job.upload.map(|options| options.uploader.custom_url),
        save_directory,
    )
}

fn asked(fixture: &Fixture) -> Option<[&str; 3]> {
    let question = fixture.desktop.state.confirmation.as_ref()?;

    Some([question.title, &question.description, &question.target])
}

#[test]
fn a_capture_without_a_folder_is_saved_with_the_second_attempt() {
    let mut fixture = with_held_capture();

    fixture.desktop.retry_held();
    assert_eq!(fixture.desktop.state.work, Work::Saving);
    assert_eq!(held(&fixture), NONE);

    let JobSource::Prepared {
        mut payload,
        // The user knows by now what went wrong before.
        warning: None,
        save_directory,
    } = fixture.jobs.try_recv().unwrap().source
    else {
        panic!("the capture is there already");
    };
    let path = payload
        .save_generated_copy(&save_directory.unwrap())
        .unwrap();

    assert_eq!(std::fs::read(path).unwrap(), b"capture.png");
}

#[test]
fn a_capture_that_was_to_stay_here_is_not_uploaded_by_the_second_attempt() {
    let mut fixture = with_held_capture();
    let folder = PathBuf::from(&fixture.desktop.config.capture_directory);

    use_host(&mut fixture.desktop.config);
    fixture.desktop.retry_held();
    assert_eq!(destination(&fixture), (None, Some(folder.clone())));

    // It keeps that when it fails again, and it needs a folder in any case.
    refuse(&mut fixture, "capture.png");
    fixture.desktop.config.behavior.save_captures = false;
    fixture.desktop.retry_held();
    assert_eq!(destination(&fixture), (None, Some(folder)));
}

#[test]
fn a_second_attempt_uploads_only_what_still_goes_to_the_same_host() {
    type Change = fn(&mut AppConfig);

    let changes: [(Change, bool); 4] = [
        (|_| {}, true),
        // Another key is why the second attempt can work.
        (
            |config| {
                config.upload_header_name = "Authorization".to_owned();
                config.upload_header_value = "Bearer example".to_owned();
                config.upload_header_endpoint = Some(HOST.to_owned());
            },
            true,
        ),
        (|config| config.behavior.auto_upload_captures = false, false),
        (|config| config.uploader_kind = UploaderKind::Uguu, false),
    ];

    for (index, (change, is_uploaded)) in changes.into_iter().enumerate() {
        let mut fixture = Fixture::with_config(use_host);
        let folder = PathBuf::from(&fixture.desktop.config.capture_directory);

        refuse_upload(&mut fixture, "capture.png");
        change(&mut fixture.desktop.config);
        fixture.desktop.retry_held();
        assert_eq!(
            destination(&fixture),
            (is_uploaded.then(|| HOST.to_owned()), Some(folder)),
            "change {index}"
        );
    }
}

#[test]
fn a_capture_whose_upload_was_canceled_is_only_saved_by_the_second_attempt() {
    for stage in [
        FailureStage::UploadCancelled,
        // The host has everything already, and nobody waits for its answer any more.
        FailureStage::UploadUnanswered,
    ] {
        let mut fixture = Fixture::with_config(use_host);
        let folder = PathBuf::from(&fixture.desktop.config.capture_directory);

        send_to_host(&mut fixture);
        fixture.begin_sending("capture.png", None);
        fixture.desktop.cancel_upload();
        give_back(&mut fixture, "capture.png", stage);
        fixture.desktop.retry_held();
        assert_eq!(destination(&fixture), (None, Some(folder)), "{stage:?}");
    }
}

#[test]
fn every_capture_goes_where_it_was_to_go_when_it_was_made() {
    let mut fixture = with_held_capture();

    use_host(&mut fixture.desktop.config);
    refuse_upload(&mut fixture, "second.png");
    fixture.desktop.retry_held();
    assert_eq!(destination(&fixture).0, None);
    fixture.finish_job(processed(HistoryEntry::default()));
    assert_eq!(destination(&fixture).0.as_deref(), Some(HOST));
}

#[test]
fn another_capture_does_not_replace_the_one_without_a_folder() {
    let mut fixture = with_held_capture();

    fixture.finish_job(processed(HistoryEntry::default()));
    assert_eq!(held(&fixture), ["capture.png"]);
    assert!(fixture.jobs.try_recv().is_err(), "nobody has asked for it");

    refuse(&mut fixture, "second.png");
    assert_eq!(held(&fixture), ["capture.png", "second.png"]);
}

#[test]
fn a_second_attempt_saves_every_capture_and_tells_it_once() {
    let mut fixture = with_held_captures(&["first.png", "second.png", "third.png"]);

    fixture.desktop.retry_held();

    for (name, rest) in [
        ("first.png", &["second.png", "third.png"][..]),
        ("second.png", &["third.png"]),
        ("third.png", &[]),
    ] {
        assert_eq!(sent(&fixture).filename, name);
        assert_eq!(held(&fixture), rest);
        assert_eq!(fixture.desktop.state.work, Work::Saving);
        assert!(fixture.effects().is_empty());
        fixture.finish_job(processed(HistoryEntry::default()));
    }

    assert_eq!(fixture.desktop.state.work, Work::Idle);
    assert_eq!(fixture.desktop.state.status.headline, SAVED);
    assert!(matches!(fixture.effects()[..], [Effect::ShowSlip]));

    // The next capture has nothing to do with them.
    refuse(&mut fixture, "fourth.png");
    fixture.finish_job(processed(HistoryEntry::default()));
    assert!(fixture.jobs.try_recv().is_err());
}

#[test]
fn a_second_attempt_stops_where_something_goes_wrong() {
    let names = ["first.png", "second.png"];
    let mut fixture = with_held_captures(&names);

    // The one that has failed again is not in the way of the other one.
    fixture.desktop.retry_held();
    let capture = sent(&fixture);

    refuse(&mut fixture, &capture.filename);
    assert!(fixture.jobs.try_recv().is_err());
    assert_eq!(held(&fixture), ["second.png", "first.png"]);

    // A result that somebody has to read stays where it is.
    fixture.desktop.retry_held();
    assert_eq!(sent(&fixture).filename, "second.png");
    fixture.finish_job(ProcessedUpload {
        history_warning: Some(UNSAVED.to_owned()),
        ..processed(HistoryEntry::default())
    });
    assert!(fixture.jobs.try_recv().is_err());
    assert_eq!(held(&fixture), ["first.png"]);

    // Whoever cancels an upload does not want the next one.
    let mut fixture = with_held_captures(&names);

    fixture.desktop.retry_held();
    sent(&fixture);
    fixture.finish_job(ProcessedUpload {
        upload_failure: Some(Failure::new(FailureStage::UploadCancelled, "Canceled")),
        ..processed(HistoryEntry::default())
    });
    assert!(fixture.jobs.try_recv().is_err());
    assert_eq!(held(&fixture), ["second.png"]);
}

#[test]
fn quitting_waits_for_every_capture_that_is_tried_again() {
    let mut fixture = with_held_captures(&["first.png", "second.png"]);

    fixture.desktop.retry_held();
    fixture.desktop.quit_requested();

    for name in ["first.png", "second.png"] {
        assert_eq!(sent(&fixture).filename, name);
        assert!(fixture.effects().is_empty());
        fixture.finish_job(processed(HistoryEntry::default()));
    }

    assert_eq!(asked(&fixture), None);
    assert!(matches!(fixture.effects()[..], [Effect::Quit]));
}

#[test]
fn a_capture_without_a_folder_is_only_given_up_on_purpose() {
    let mut fixture = with_held_capture();

    fixture.desktop.ask_discard_held();
    fixture.desktop.answer_confirmation(false);
    assert_eq!(held(&fixture), ["capture.png"]);

    fixture.desktop.ask_discard_held();
    fixture.desktop.answer_confirmation(true);
    assert_eq!(held(&fixture), NONE);

    fixture.desktop.retry_held();
    assert!(fixture.jobs.try_recv().is_err());
}

#[test]
fn quitting_asks_about_every_capture_without_a_folder() {
    for (names, question) in [
        (
            &["capture.png"][..],
            [
                "Quit without this capture?",
                "No folder has taken it, so it is only in memory.",
                "capture.png",
            ],
        ),
        (
            &["first.png", "second.png"],
            [
                "Quit without these captures?",
                "No folder has taken them, so they are only in memory.",
                "2 captures",
            ],
        ),
    ] {
        let mut fixture = with_held_captures(names);

        fixture.desktop.quit_requested();
        assert!(matches!(fixture.effects()[..], [Effect::ShowWindow]));
        assert_eq!(asked(&fixture), Some(question));

        fixture.desktop.answer_confirmation(true);
        assert!(matches!(fixture.effects()[..], [Effect::Quit]));
        assert_eq!(held(&fixture), NONE);
    }
}
