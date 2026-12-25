//! Captures that no folder has taken, for example because the drive is full.
//!
//! They stay in memory until they are saved or uploaded, or until the user lets go of them.
//! A recording has a file as well, in which the next start finds it.
//! None of them makes room for another one, so the interface tells how many there are.

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use sharer::{
    storage::capture_directory_or_default,
    upload::{UploadPayload, UploadTarget},
};

use super::{
    capture::capture_upload_options,
    desktop::Desktop,
    job::{FailureStage, Job, JobSource, UploadOptions},
    quitting::Quitting,
    settings,
    state::{Confirmation, ConfirmedAction, JobFile, Tone},
};

/// A capture that exists nowhere else.
pub(super) struct HeldCapture {
    pub payload: UploadPayload,
    /// The host that it was to go to when it was made. Without one it stays on this computer.
    host: Option<UploadTarget>,
}

impl HeldCapture {
    /// Whether another start of `ShareR` saves it just as well.
    pub fn can_wait(&self) -> bool {
        self.host.is_none() && self.payload.outlives_program()
    }
}

impl Desktop {
    /// Keep a capture that exists nowhere else.
    ///
    /// One that has failed again goes behind the others, so that it is not in their way.
    pub(super) fn hold(&mut self, capture: UploadPayload) {
        // Whoever has canceled the upload does not want another one.
        let host = self
            .capture_host
            .take()
            .filter(|_| !self.cancellation.is_cancelled());

        self.state.latest.is_held = true;
        self.state.held.push(JobFile {
            is_only_copy: !capture.outlives_program(),
            ..JobFile::of(&capture)
        });
        self.held.push(HeldCapture {
            payload: capture,
            host,
        });
    }

    /// Save or upload all of them once more, with the settings as they are now.
    ///
    /// This sends the oldest one. The others follow as long as nothing goes wrong.
    /// Whoever wants to quit does not wait for those that the next start saves just as well.
    pub(crate) fn retry_held(&mut self) {
        if !self.can_start_job() {
            return;
        }

        let is_quitting = self.pending.quit.is_some();
        let is_put_off = |capture: &HeldCapture| is_quitting && capture.can_wait();

        // They still have their turn if `ShareR` stays open after all.
        self.pending.left_behind = self.held.iter().any(is_put_off);

        let mut captures = self.held.iter().enumerate();
        let Some((index, capture)) = captures.find(|(_, capture)| !is_put_off(capture)) else {
            return;
        };

        match self.destination_of(capture) {
            Ok((upload, save_directory)) => {
                self.state.held.remove(index);

                let payload = self.held.remove(index).payload;
                // This is an older capture, and not the one that a start has asked for.
                let owed = self.pending.owed;

                self.send_capture(Job {
                    source: JobSource::Prepared {
                        payload,
                        // The failure that left it behind has already told.
                        warning: None,
                        save_directory,
                    },
                    upload,
                    remove_exif: self.config.privacy.remove_exif,
                    // The clipboard got it when it was taken.
                    copy_image: false,
                    cancellation: Arc::clone(&self.cancellation),
                });
                self.pending.owed = owed;
                self.pending.retries_held = self.state.work.is_busy();
            }

            Err(error) => self.fail(FailureStage::Settings, &format!("{error:#}")),
        }
    }

    /// The attempt with one of them has ended well. Returns whether the next one is on its way.
    ///
    /// Whoever cancels an upload or is asked something does not want the next one yet.
    pub(super) fn goes_on_with_held(&mut self) -> bool {
        let may_follow = std::mem::take(&mut self.pending.retries_held) || self.pending.left_behind;

        if may_follow && self.state.status.tone == Tone::Success {
            self.retry_held();
        }

        self.pending.retries_held
    }

    /// Save the recordings for which the last session had no time left.
    ///
    /// What `ShareR` was started for comes first.
    pub(super) fn take_up(&mut self, recordings: Vec<UploadPayload>) {
        for payload in recordings {
            self.state.held.push(JobFile::of(&payload));
            // Nobody waits for a link to it any more.
            self.held.push(HeldCapture {
                payload,
                host: None,
            });
        }

        self.pending.left_behind = true;
        self.turn_to_left_behind();
    }

    /// Save them now if they still wait for that and nothing else is going on.
    ///
    /// Nobody who wants to quit has to wait for them, because the next start finds them again.
    pub(super) fn turn_to_left_behind(&mut self) {
        let latest = &self.state.latest;
        let is_put_off = self.pending.quit.is_some()
            // The encoder is ready, and its dialog offers to record now.
            || self.state.encoder.is_some()
            // Nothing but the last attempt knows a chosen file that has not arrived.
            || latest.unsent.is_some();

        if !self.pending.left_behind || is_put_off {
            return;
        }

        // A new capture without a folder gets another attempt behind them, which tells more.
        // A question has already told that metadata cannot be removed.
        let failure = latest
            .ended
            .clone()
            .filter(|failure| !latest.is_held && failure.stage != FailureStage::Metadata);

        self.retry_held();
        self.interrupted = failure.filter(|_| self.pending.retries_held);
    }

    /// Try all of them once more, because no window opens in which somebody could ask.
    ///
    /// Returns whether an attempt is running. After it the window is tried again.
    pub(super) fn save_held_unseen(&mut self) -> bool {
        let count = self.held.len();
        let before = self.pending.saved_unseen.take();

        // After an attempt that has saved nothing, the user has to do something first.
        if count == 0 || before.is_some_and(|before| before <= count) {
            return false;
        }

        // Nobody sees the question, and it is over once the captures are saved.
        let question = self.state.confirmation.take();

        self.retry_held();

        if !self.state.work.is_busy() {
            return false;
        }

        if question.is_some_and(|question| {
            matches!(question.action, ConfirmedAction::DiscardCaptureAndQuit)
        }) {
            self.pending.quit = Some(Quitting::WhenDone);
        }

        self.pending.saved_unseen = Some(count);

        true
    }

    /// Ask before the captures are gone for good.
    pub(crate) fn ask_discard_held(&mut self) {
        let captures = self.state.held.iter();
        let names = captures
            .map(|capture| capture.name.clone())
            .collect::<Vec<_>>();

        self.ask_about_held(
            &names,
            ["Discard this capture?", "Discard these captures?"],
            "Discard",
            ConfirmedAction::DiscardCapture,
        );
    }

    /// The same question on the way out, about those that are gone with the program.
    pub(super) fn ask_discard_held_and_quit(&mut self) {
        let captures = self.state.held_in_memory();
        let names = captures
            .map(|capture| capture.name.clone())
            .collect::<Vec<_>>();

        self.ask_about_held(
            &names,
            ["Quit without this capture?", "Quit without these captures?"],
            "Discard and quit",
            ConfirmedAction::DiscardCaptureAndQuit,
        );
    }

    /// Give all of them up.
    pub(super) fn let_go(&mut self) {
        self.state.held.clear();

        for capture in self.held.drain(..) {
            capture.payload.discard();
        }
    }

    /// Give up what is gone with the program. The next start saves the recordings.
    pub(super) fn let_go_and_quit(&mut self) {
        self.state.held.retain(|capture| !capture.is_only_copy);
        self.held
            .retain(|capture| capture.payload.outlives_program());
        self.quit_when_done();
    }

    /// How to upload one of them, and the folder that it goes to.
    ///
    /// Settings that have changed since it was made can keep it here.
    /// They never send it to a host that nobody had in mind for it.
    fn destination_of(
        &self,
        capture: &HeldCapture,
    ) -> Result<(Option<UploadOptions>, Option<PathBuf>)> {
        let upload = match &capture.host {
            Some(host) => capture_upload_options(&self.config)?
                .filter(|options| options.uploader.is_same_host(host)),

            None => None,
        };
        let save_directory = if upload.is_some() {
            settings::configured_capture_directory(&self.config)?
        } else {
            // It needs a folder, also if new captures are only uploaded by now.
            Some(capture_directory_or_default(
                &self.config.capture_directory,
            )?)
        };

        Ok((upload, save_directory))
    }

    /// One question is about all of these. `title` is for a single one, and for several.
    fn ask_about_held(
        &mut self,
        names: &[String],
        title: [&'static str; 2],
        action_label: &'static str,
        action: ConfirmedAction,
    ) {
        let [title_of_one, title_of_all] = title;
        let (title, description, target) = match names {
            [] => return,

            [name] => (
                title_of_one,
                "No folder has taken it, so you cannot get it back.",
                name.clone(),
            ),

            names => (
                title_of_all,
                "No folder has taken them, so you cannot get them back.",
                format!("{} captures", names.len()),
            ),
        };

        self.ask(Confirmation {
            title,
            description: description.into(),
            target,
            action_label,
            action,
        });
    }
}

#[cfg(test)]
mod tests;
