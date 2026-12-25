//! Captures that no folder has taken, for example because the drive is full.
//!
//! They stay in memory until they are saved or uploaded, or until the user lets go of them.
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
    settings,
    state::{Confirmation, ConfirmedAction, JobFile, Tone},
};

/// A capture that exists nowhere else.
pub(super) struct HeldCapture {
    pub payload: UploadPayload,
    /// The host that it was to go to when it was made. Without one it stays on this computer.
    host: Option<UploadTarget>,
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
        self.state.held.push(JobFile::of(&capture));
        self.held.push(HeldCapture {
            payload: capture,
            host,
        });
    }

    /// Save or upload all of them once more, with the settings as they are now.
    ///
    /// This sends the oldest one. The others follow as long as nothing goes wrong.
    pub(crate) fn retry_held(&mut self) {
        if !self.can_start_job() {
            return;
        }

        let Some(capture) = self.held.first() else {
            return;
        };

        match self.destination_of(capture) {
            Ok((upload, save_directory)) => {
                self.state.held.remove(0);

                let payload = self.held.remove(0).payload;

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
                self.pending.retries_held = self.state.work.is_busy();
            }

            Err(error) => self.fail(FailureStage::Settings, &format!("{error:#}")),
        }
    }

    /// The attempt with one of them has ended well. Returns whether the next one is on its way.
    ///
    /// Whoever cancels an upload or is asked something does not want the next one yet.
    pub(super) fn goes_on_with_held(&mut self) -> bool {
        if std::mem::take(&mut self.pending.retries_held) && self.state.status.tone == Tone::Success
        {
            self.retry_held();
        }

        self.pending.retries_held
    }

    /// Ask before the captures are gone for good.
    pub(crate) fn ask_discard_held(&mut self) {
        self.ask_about_held(
            ["Discard this capture?", "Discard these captures?"],
            "Discard",
            ConfirmedAction::DiscardCapture,
        );
    }

    /// The same question on the way out.
    pub(super) fn ask_discard_held_and_quit(&mut self) {
        self.ask_about_held(
            ["Quit without this capture?", "Quit without these captures?"],
            "Discard and quit",
            ConfirmedAction::DiscardCaptureAndQuit,
        );
    }

    /// Give all of them up.
    pub(super) fn let_go(&mut self) {
        self.state.held.clear();
        self.held.clear();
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

    /// One question is about all of them. `title` is for a single one, and for several.
    fn ask_about_held(
        &mut self,
        title: [&'static str; 2],
        action_label: &'static str,
        action: ConfirmedAction,
    ) {
        let [title_of_one, title_of_all] = title;
        let (title, description, target) = match self.state.held.as_slice() {
            [] => return,

            [capture] => (
                title_of_one,
                "No folder has taken it, so it is only in memory.",
                capture.name.clone(),
            ),

            captures => (
                title_of_all,
                "No folder has taken them, so they are only in memory.",
                format!("{} captures", captures.len()),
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
