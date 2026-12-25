//! Region selection for screenshots and recordings.
//!
//! This module decides when a selection may start, and what a selected rectangle means.
//! A screenshot is cut out of the desktop as it was then, and only a recording looks at it again.
//! The overlay windows belong to the interface.

use std::{
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use gpui_kit::{App, RenderImage, Task};
#[cfg(target_os = "macos")]
use sharer::upload::UploadPayload;
use sharer::{
    capture::{
        self, Canceled, CaptureColorMode, CapturedScreen, FrozenLight, NormalizedRegion,
        RegionPixels,
    },
    config::{CaptureNameMode, CaptureNamingConfig, CaptureResolution, RecordingFormat},
    presentation::by_system,
    validate_recording_fps, validate_recording_gib, validate_recording_seconds,
};

use super::{
    capture::{WORKER_STOPPED, capture_upload_options, color_mode},
    desktop::{Desktop, Effect},
    fault::{FAULT, contained},
    job::{FailureStage, Job, JobSource, UploadOptions},
    landing::Cut,
    settings,
    state::{RecordingWork, SelectionPurpose, ShortcutSlot, Status, Tone, WindowPresence, Work},
};
use crate::{
    tray::TrayAction,
    ui::{
        picture::render_image,
        selection::{Decision, Selection},
    },
};

pub(super) const DISPLAY_GONE: &str = "the selected display is no longer available";

/// Validated options that stay fixed while the user drags a rectangle.
#[derive(Clone, Debug)]
pub(crate) struct RegionRequest {
    pub purpose: SelectionPurpose,
    pub color_mode: CaptureColorMode,
    pub capture_resolution: CaptureResolution,
    pub naming: CaptureNamingConfig,
    pub save_directory: Option<PathBuf>,
    /// The window was on screen and has to come back afterwards.
    pub restore_window: bool,
    upload: Option<UploadOptions>,
    recording: RecordingLimits,
    remove_exif: bool,
    copy_image: bool,
}

#[derive(Clone, Copy, Debug)]
struct RecordingLimits {
    frames_per_second: u32,
    max_seconds: u32,
    max_gib: u32,
    format: RecordingFormat,
    shows_pointer: bool,
}

/// A frozen desktop to select from, with the name a capture of it will get.
#[derive(Debug)]
pub(crate) struct RegionSources {
    /// The displays without their pixels, which are in `images` and `lights`.
    pub screens: Vec<CapturedScreen>,
    /// What the overlays show. A screenshot is cut out of it.
    pub images: Vec<Arc<RenderImage>>,
    /// What the overlay of an HDR display cannot show.
    pub lights: Vec<Option<FrozenLight>>,
    pub filename_stem: String,
}

impl RegionRequest {
    /// Freeze every display. Blocks, so this belongs on a background thread.
    pub(crate) fn capture_sources(&self) -> Result<RegionSources> {
        let screens = capture::freeze_displays()?;
        let filename_stem = crate::naming::screenshot_stem(&self.naming)?;

        Ok(self.prepare(screens, filename_stem))
    }

    /// Cut the chosen region out of the frozen desktop, on a background thread.
    ///
    /// `window` is where the content of the hidden window begins. The picture flies there.
    /// Whoever opens the window during a recording sees the picture, also much later.
    pub(crate) fn cut_out(
        &self,
        selection: &Selection,
        decision: Decision,
        lights: Vec<Option<FrozenLight>>,
        window: Option<(i32, i32)>,
        cx: &App,
    ) -> Option<Task<Result<CutOut>>> {
        let Decision::Chosen { screen, region } = decision else {
            return None;
        };

        let found = (|| {
            let image = selection.picture(screen, cx).context(DISPLAY_GONE)?;
            let display = selection.screens().get(screen).context(DISPLAY_GONE)?;

            Ok((
                image,
                display.part(region)?,
                display.desktop_region(region)?,
            ))
        })();
        let (image, part, place) = match found {
            Ok(found) => found,
            Err(error) => return Some(Task::ready(Err(error))),
        };
        let color_mode = self.color_mode;
        let is_seen = self.restore_window || self.purpose == SelectionPurpose::Recording;
        let work = move || {
            // The light of the other displays is released before anything new is made.
            let light = lights.into_iter().nth(screen).flatten();
            let shown = image.as_bytes(0).context(DISPLAY_GONE)?;
            let pixels = RegionPixels::cut(part, shown, light, color_mode)?;

            drop(image);
            let landing = is_seen.then(|| Cut::new(pixels.picture(), place, window));

            Ok(CutOut { pixels, landing })
        };

        Some(answered(cx, work))
    }

    /// Let the selection tool of macOS take the picture. Blocks until the user has decided.
    ///
    /// The space bar changes there from a region to a window.
    /// A window comes without its shadow, as on the other systems.
    /// Its surroundings would be black wherever a host or a program ignores transparency.
    ///
    /// Returns `None` when the selection was canceled.
    #[cfg(target_os = "macos")]
    pub(crate) fn capture_natively(&self) -> Result<Option<UploadPayload>> {
        let filename_stem = crate::naming::screenshot_stem(&self.naming)?;
        let directory = tempfile::Builder::new()
            .prefix("sharer-capture-")
            .tempdir()
            .context("failed to create a temporary capture directory")?;
        let path = directory.path().join("capture.png");
        let output = std::process::Command::new("/usr/sbin/screencapture")
            .args(["-i", "-o", "-x", "-t", "png"])
            .arg(&path)
            .output()
            .context("failed to launch the macOS capture tool")?;

        if path.is_file() {
            let mut payload = UploadPayload::from_generated_path(&path)
                .context("failed to read the screenshot produced by macOS")?;

            anyhow::ensure!(!payload.is_empty(), "macOS produced an empty screenshot");
            payload.filename = capture::named_capture_filename(&filename_stem, &payload.filename);

            return Ok(Some(payload));
        }

        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        anyhow::ensure!(message.is_empty(), "macOS capture failed: {message}");

        Ok(None)
    }

    /// Turn the selected rectangle into a job for the worker.
    ///
    /// A screenshot is its `cut_out`. A recording begins from here on, also without one.
    pub(crate) fn choose(
        &self,
        screen: &CapturedScreen,
        region: NormalizedRegion,
        filename_stem: &str,
        cut_out: Option<Result<CutOut>>,
    ) -> Result<RegionChoice> {
        let filename_stem = if self.naming.mode == CaptureNameMode::ActiveWindow
            && let Some(title) = screen.window_title_for_region(region)
        {
            crate::naming::window_title_stem(title)
        } else {
            filename_stem.to_owned()
        };
        let (target, landing) = match self.purpose {
            SelectionPurpose::Screenshot => {
                let CutOut { pixels, landing } = cut_out.context(DISPLAY_GONE)??;

                (RegionTarget::Screenshot(pixels), landing)
            }

            SelectionPurpose::Recording => (
                RegionTarget::Recording(screen.desktop_region(region)?),
                cut_out
                    .and_then(Result::ok)
                    .and_then(|cut_out| cut_out.landing),
            ),
        };

        Ok(RegionChoice {
            filename_stem,
            target,
            landing,
        })
    }

    /// Hand every pixel to the overlay that shows it, so that nothing is held twice.
    fn prepare(&self, mut screens: Vec<CapturedScreen>, filename_stem: String) -> RegionSources {
        let is_screenshot = self.purpose == SelectionPurpose::Screenshot;
        let lights = screens
            .iter_mut()
            // A recording films the desktop later, so the light of this moment is of no use.
            .map(|screen| screen.take_light().filter(|_| is_screenshot))
            .collect();
        let images = screens
            .iter_mut()
            .map(|screen| render_image(screen.take_preview()))
            .collect();

        RegionSources {
            screens,
            images,
            lights,
            filename_stem,
        }
    }
}

/// The chosen part of the frozen desktop. Everything else of it can be released.
#[derive(Debug)]
pub(crate) struct CutOut {
    /// What the worker turns into the file of a screenshot.
    pub(super) pixels: RegionPixels,
    /// What the window shows until the file is there. Nothing without a window.
    pub(super) landing: Option<Cut>,
}

/// A selection that a shortcut has ended, outside of its overlays.
#[derive(Clone, Copy, Debug)]
pub(super) struct Withdrawal {
    /// The capture that somebody wants instead.
    next: Option<TrayAction>,
    /// The window still has to come back after that capture.
    is_window_owed: bool,
}

/// The confirmed rectangle.
#[derive(Debug)]
pub(crate) struct RegionChoice {
    filename_stem: String,
    target: RegionTarget,
    landing: Option<Cut>,
}

impl RegionChoice {
    /// The region, if it is for a recording.
    pub(super) const fn recorded(&self) -> Option<capture::DesktopRegion> {
        match &self.target {
            RegionTarget::Screenshot(_) => None,
            RegionTarget::Recording(region) => Some(*region),
        }
    }
}

/// Why nothing can be recorded where [`Abilities::records`](super::state::Abilities) is off.
pub(crate) const NO_RECORDING: &str = "Recording needs an X11 session on this desktop";

#[derive(Debug)]
enum RegionTarget {
    Screenshot(RegionPixels),
    Recording(capture::DesktopRegion),
}

impl Desktop {
    /// Let the user drag a rectangle and capture it.
    pub(crate) fn capture_region(&mut self) {
        if self.can_start_job() && self.may_see_screen() {
            self.select_region(SelectionPurpose::Screenshot);
        }
    }

    /// Start a recording, or stop the running one.
    pub(crate) fn toggle_recording(&mut self) {
        if let Some(stop) = self.recording_stop.take() {
            // A worker that has just stopped by itself reports the result on its own.
            let _ = stop.send(());

            self.finish_recording();

            return;
        }

        if !self.can_start_job() || !self.may_see_screen() {
            return;
        }

        if !self.state.abilities.records {
            self.fail(FailureStage::Capture, NO_RECORDING);

            return;
        }

        if self.config.recording_format == RecordingFormat::Mp4
            && crate::recording::ffmpeg::find().is_none()
        {
            self.offer_encoder();

            return;
        }

        self.select_region(SelectionPurpose::Recording);
    }

    /// No more frames are taken. What happens to the file was decided when it started.
    pub(super) fn finish_recording(&mut self) {
        let Work::Recording(recording) = self.state.work else {
            return;
        };

        self.withdraw_wait();
        self.pending.recorded = Some(recording.started.elapsed().min(recording.limit));
        self.state.work = Work::Encoding;

        if !self.shows_latest() {
            // Whoever opens the window from now on sees the file itself.
            self.give_up_landing();
        }

        self.tell(Status::new(
            Tone::Working,
            "Finishing recording…",
            if recording.uploads {
                "ShareR then uploads it."
            } else {
                by_system(
                    "ShareR then saves it on this Mac.",
                    "ShareR then saves it on this PC.",
                )
            },
        ));
    }

    /// The shortcut of a selection also ends it, and another capture takes its place.
    pub(super) fn withdraw_selection(&mut self, action: TrayAction) {
        let Work::Selecting(purpose) = self.state.work else {
            return;
        };
        let own = match purpose {
            SelectionPurpose::Screenshot => TrayAction::Region,
            SelectionPurpose::Recording => TrayAction::Recording,
        };
        let is_capture = matches!(
            action,
            TrayAction::Region | TrayAction::Recording | TrayAction::Screenshot
        );

        if is_capture {
            self.withdraw_for((action != own).then_some(action));
        }
    }

    /// End a running selection, because nobody waits for its picture any more.
    pub(super) fn leave_selection(&mut self) {
        self.withdraw_for(None);
    }

    /// Whether a shortcut has ended the selection while its overlays were not there.
    pub(crate) const fn is_selection_withdrawn(&self) -> bool {
        self.withdrawal.is_some()
    }

    /// The user left the overlay without choosing anything.
    pub(crate) fn region_cancelled(&mut self, request: &RegionRequest) {
        self.state.work = Work::Idle;

        if self.pending.quit.take().is_some() {
            self.withdrawal = None;

            return self.quit_unless_drafting();
        }

        if let Some(next) = self
            .withdrawal
            .take()
            .and_then(|withdrawal| withdrawal.next)
        {
            self.withdrawal = Some(Withdrawal {
                next: None,
                is_window_owed: request.restore_window,
            });
            self.run(next);
            self.withdrawal = None;

            if !self.state.work.is_busy() {
                self.restore_window(request);
            }

            return;
        }

        self.capture_canceled("Region selection canceled");
        self.restore_window(request);
    }

    /// Somebody decided against a capture, so there is nothing to report but that.
    pub(super) fn capture_canceled(&mut self, what: &'static str) {
        if self.state.window == WindowPresence::Closed {
            // Whoever opens the window later wants to see the latest result.
            self.show_latest_outcome();
        } else {
            self.tell(Status::ready(what));
        }
    }

    /// The desktop could not be frozen, shown, or cropped.
    pub(crate) fn region_failed(&mut self, request: &RegionRequest, error: &anyhow::Error) {
        if error.is::<Canceled>() {
            return self.region_cancelled(request);
        }

        self.restore_window(request);
        self.fail(FailureStage::Capture, &format!("{error:#}"));
        self.work_settled();
    }

    /// Write the screenshot, whose pixels are all here, or start the recording.
    pub(crate) fn region_chosen(
        &mut self,
        request: &RegionRequest,
        choice: RegionChoice,
        now: Instant,
    ) {
        // Until the overlays are off the screen, nothing has been recorded yet.
        let is_recording = choice.recorded().is_some();

        if is_recording && (self.is_selection_withdrawn() || self.pending.quit.is_some()) {
            return self.region_cancelled(request);
        }

        let RegionChoice {
            filename_stem,
            target,
            landing,
        } = choice;

        if let Some(cut) = landing {
            self.expect_landing(cut);
        }

        match target {
            RegionTarget::Screenshot(pixels) => {
                self.send_capture(Job {
                    source: JobSource::RegionCapture {
                        pixels,
                        filename_stem,
                        save_directory: request.save_directory.clone(),
                    },
                    upload: request.upload.clone(),
                    remove_exif: request.remove_exif,
                    copy_image: request.copy_image,
                    cancellation: Arc::clone(&self.cancellation),
                });
                // Nobody looks at the screen again, so the window need not wait for the file.
                self.restore_window(request);
            }

            RegionTarget::Recording(region) => {
                self.start_recording(request, region, filename_stem, now);
            }
        }

        self.work_settled();
    }

    /// A picture that the operating system's own selection tool produced.
    #[cfg(target_os = "macos")]
    pub(crate) fn native_region_captured(
        &mut self,
        request: &RegionRequest,
        payload: UploadPayload,
    ) {
        self.state.work = Work::Idle;
        self.restore_window(request);
        self.send_capture(Job {
            source: JobSource::Prepared {
                payload,
                warning: None,
                save_directory: request.save_directory.clone(),
            },
            upload: request.upload.clone(),
            remove_exif: request.remove_exif,
            copy_image: request.copy_image,
            cancellation: Arc::clone(&self.cancellation),
        });
        self.work_settled();
    }

    /// Whether the window has to come back after a capture that begins now.
    ///
    /// One that was closed stays away, even if a draft keeps it alive.
    pub(super) fn window_comes_back(&self) -> bool {
        self.state.window.is_on_screen()
            || self
                .withdrawal
                .is_some_and(|withdrawal| withdrawal.is_window_owed)
    }

    /// Whether a recording can be ended while the window is away.
    pub(super) fn can_stop_unseen(&self) -> bool {
        let slot = ShortcutSlot::Recording;
        let has_shortcut = self.state.abilities.hears_shortcuts
            && !slot.get(&self.config.shortcuts).trim().is_empty()
            && !self.state.settings.dead_shortcuts.contains_key(&slot);

        self.state.tray_available || has_shortcut
    }

    fn withdraw_for(&mut self, next: Option<TrayAction>) {
        let Work::Selecting(purpose) = self.state.work else {
            return;
        };
        // Nobody can take the selection tool of macOS off the screen from here.
        let is_native = cfg!(target_os = "macos") && purpose == SelectionPurpose::Screenshot;

        if !is_native {
            self.withdrawal = Some(Withdrawal {
                next,
                is_window_owed: false,
            });
            self.request(Effect::LeaveSelection);
        }
    }

    fn select_region(&mut self, purpose: SelectionPurpose) {
        let Some(request) = self.region_request(purpose) else {
            return;
        };

        self.withdrawal = None;
        // Selection is provisional: the previous result keeps its links and files until
        // a confirmed attempt replaces it.
        self.state.work = Work::Selecting(purpose);
        self.tell(Status::new(
            Tone::Working,
            "Select a region",
            "Drag across the screen, or press Esc to cancel.",
        ));
        self.request(Effect::SelectRegion(Box::new(request)));
    }

    fn region_request(&mut self, purpose: SelectionPurpose) -> Option<RegionRequest> {
        let request = (|| {
            let config = &self.config;
            let upload = capture_upload_options(config)?;
            let recording = RecordingLimits {
                frames_per_second: config.recording_fps,
                max_seconds: config.recording_max_seconds,
                max_gib: config.recording_max_gib,
                format: config.recording_format,
                shows_pointer: config.behavior.record_pointer,
            };

            if purpose == SelectionPurpose::Recording {
                validate_recording_fps(recording.frames_per_second)?;
                validate_recording_seconds(recording.max_seconds)?;
                validate_recording_gib(recording.max_gib)?;
            }

            Ok::<_, anyhow::Error>(RegionRequest {
                purpose,
                color_mode: color_mode(config),
                capture_resolution: config.behavior.capture_resolution,
                naming: settings::naming(config)?,
                save_directory: settings::configured_capture_directory(config)?,
                restore_window: self.window_comes_back(),
                upload,
                recording,
                remove_exif: config.privacy.remove_exif,
                copy_image: config.behavior.copy_image_after_capture,
            })
        })();

        match request {
            Ok(request) => Some(request),

            Err(error) => {
                self.fail(FailureStage::Settings, &format!("{error:#}"));
                None
            }
        }
    }

    fn start_recording(
        &mut self,
        request: &RegionRequest,
        region: capture::DesktopRegion,
        filename_stem: String,
        now: Instant,
    ) {
        let (stop, stop_receiver) = mpsc::channel();
        let limits = request.recording;

        let size = frame_size(region, request.capture_resolution, limits.format);

        self.begin_attempt();
        self.measure_landing(size);
        self.recording_stop = Some(stop);
        self.state.work = Work::Recording(RecordingWork {
            started: now,
            limit: Duration::from_secs(u64::from(limits.max_seconds)),
            size,
            uploads: request.upload.is_some(),
        });
        self.tell(Status::new(
            Tone::Working,
            "Recording region…",
            if self.state.abilities.hears_shortcuts {
                "Press Stop recording, or use the recording shortcut."
            } else {
                "Press Stop recording to end it."
            },
        ));
        self.cancellation.reset();
        self.progress.reset();
        let job = Job {
            source: JobSource::Recording {
                region,
                stop: stop_receiver,
                filename_stem,
                frames_per_second: limits.frames_per_second,
                max_seconds: limits.max_seconds,
                max_gib: limits.max_gib,
                format: limits.format,
                capture_resolution: request.capture_resolution,
                shows_pointer: limits.shows_pointer,
                save_directory: request.save_directory.clone(),
                restore_window: request.restore_window,
            },
            upload: request.upload.clone(),
            remove_exif: request.remove_exif,
            copy_image: request.copy_image,
            cancellation: Arc::clone(&self.cancellation),
        };

        self.capture_host = job.host();

        if self.jobs.send(job).is_err() {
            self.recording_stop = None;
            self.restore_window(request);
            self.fail(FailureStage::Capture, WORKER_STOPPED);
        } else if request.restore_window {
            // A window over the region would be in the recording, and in the way.
            self.request(Effect::StandBeside(region));
        } else {
            self.tell_of_recording();
        }
    }

    fn restore_window(&mut self, request: &RegionRequest) {
        if request.restore_window {
            self.request(Effect::RestoreWindow);
        }
    }
}

/// Do `work` on a background thread. The window waits for an answer, whatever goes wrong.
fn answered<T>(cx: &App, work: impl FnOnce() -> Result<T> + Send + 'static) -> Task<Result<T>>
where
    T: Send + 'static,
{
    cx.background_executor()
        .spawn(async move { contained(work).context(FAULT).flatten() })
}

/// The size of the recorded frames, if the selected rectangle alone tells it.
///
/// macOS selects in points, and only the recorder learns how many pixels they have.
/// The recorder of MP4 files adds a line where a length is odd, because H.264 needs pairs.
fn frame_size(
    region: capture::DesktopRegion,
    resolution: CaptureResolution,
    format: RecordingFormat,
) -> Option<(u32, u32)> {
    let is_exact = !cfg!(target_os = "macos") || resolution == CaptureResolution::Logical;
    let step = match format {
        RecordingFormat::Mp4 => 2,
        RecordingFormat::Webp => 1,
    };

    is_exact.then_some((
        region.width().next_multiple_of(step),
        region.height().next_multiple_of(step),
    ))
}

#[cfg(test)]
mod tests;
