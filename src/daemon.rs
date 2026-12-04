//! The long-running daemon: owns the state machine, history, platform hooks and the IPC server.

use crate::audio::capture::{CaptureEvent, CpalSource};
use crate::audio::{self, wav, AudioSource};
use crate::config::Config;
use crate::history::{Entry, History};
use crate::ipc::{self, Request, Response};
use crate::pipeline::{self, Clients, Outcome};
use crate::platform::{FeedbackEvent, Platform};
use crate::state::{step, Action, Event, State};
use crate::ui::{NullSink, UiEvent, UiSink, UiState};
use anyhow::Result;
use serde_json::json;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Inner {
    state: State,
    audio: Option<Box<dyn AudioSource>>,
    last: Option<Outcome>,
    last_entry: Option<Entry>,
}

pub struct Daemon {
    settings: Mutex<(Config, Clients)>,
    capture_tx: Option<tokio::sync::mpsc::UnboundedSender<CaptureEvent>>,
    platform: Arc<Platform>,
    history: Mutex<History>,
    inner: Mutex<Inner>,
    ui: Arc<dyn UiSink>,
    /// Bumped on every UI emission; a delayed "settle back to Idle" only fires if nothing newer
    /// was emitted in between.
    ui_gen: Arc<AtomicU64>,
}

/// How long a terminal UI state stays visible before the daemon emits `State(Idle)`.
const SETTLE_DONE: Duration = Duration::from_millis(700);
const SETTLE_CANCELLED: Duration = Duration::from_millis(400);
const SETTLE_ERROR: Duration = Duration::from_millis(2500);

impl Daemon {
    pub fn new(cfg: Config, clients: Clients, platform: Platform, audio: Option<Box<dyn AudioSource>>) -> Self {
        let history = Mutex::new(History::open_default(cfg.history.keep));
        Self {
            settings: Mutex::new((cfg, clients)),
            capture_tx: None,
            platform: Arc::new(platform),
            history,
            inner: Mutex::new(Inner { state: State::Idle, audio, last: None, last_entry: None }),
            ui: Arc::new(NullSink),
            ui_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Route UI events (menu-bar icon, pill) to `sink` instead of dropping them.
    pub fn with_ui(mut self, sink: Arc<dyn UiSink>) -> Self {
        self.ui = sink;
        self
    }

    fn config(&self) -> Config {
        self.settings.lock().unwrap().0.clone()
    }

    fn history(&self) -> std::sync::MutexGuard<'_, History> {
        self.history.lock().unwrap()
    }

    fn install_config(&self, cfg: Config) -> Result<()> {
        validate_config(&cfg)?;
        let clients = Clients::from_config(&cfg)?;
        let mut inner = self.inner.lock().unwrap();
        anyhow::ensure!(inner.state == State::Idle, "dictation is active");
        let mut settings = self.settings.lock().unwrap();
        if settings.0.setup_problem().is_none() {
            anyhow::ensure!(cfg.setup_problem().is_none(), "configured endpoint or model is missing");
        }
        if cfg.audio != settings.0.audio || inner.audio.is_none() {
            let mut src = CpalSource::new(&cfg.audio, self.capture_tx.clone())?;
            attach_meter(&mut src, &self.ui);
            inner.audio = Some(Box::new(src));
        }
        self.history().set_retention(cfg.history.keep);
        *settings = (cfg.clone(), clients);
        self.ui.send(UiEvent::ConfigChanged(Box::new(cfg)));
        Ok(())
    }

    fn state(&self) -> State {
        self.inner.lock().unwrap().state
    }

    /// Apply an event under the lock, returning the action.
    fn apply(&self, ev: Event) -> (State, Action) {
        let mut g = self.inner.lock().unwrap();
        let (s, a) = step(g.state, ev, self.settings.lock().unwrap().0.audio.min_clip_ms);
        g.state = s;
        (s, a)
    }

    /// Sound/notification feedback. Every feedback hook sits exactly at a user-visible
    /// transition, so this is also where the UI is told (see `ui_for_feedback`).
    fn fb(&self, ev: FeedbackEvent) {
        self.emit_ui_for(&ev);
        self.platform.feedback.event(ev);
    }

    /// Map a feedback event to the UI contract and emit it. Terminal events (Done, Cancelled,
    /// Error) are followed by `State(Idle)` after a short settle delay, unless something newer
    /// was emitted meanwhile.
    fn emit_ui_for(&self, ev: &FeedbackEvent) {
        let Some((ui, settle)) = ui_for_feedback(ev) else { return };
        let gen = self.ui_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.ui.send(ui);
        let Some(delay) = settle else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let (sink, gens) = (self.ui.clone(), self.ui_gen.clone());
        rt.spawn(async move {
            tokio::time::sleep(delay).await;
            if gens.load(Ordering::SeqCst) == gen {
                sink.send(UiEvent::State(UiState::Idle));
            }
        });
    }

    pub async fn handle(self: &Arc<Self>, req: Request) -> Response {
        match req {
            Request::Start => self.cmd_start(),
            Request::Stop => self.cmd_stop(),
            Request::Toggle => self.cmd_toggle(),
            Request::Cancel => self.cmd_cancel(),
            Request::Status => {
                let g = self.inner.lock().unwrap();
                let last = g.last.as_ref().map(|o| json!({
                    "final_text": o.final_text, "asr_ms": o.timings.asr_ms,
                    "cleanup_ms": o.timings.cleanup_ms, "cleanup_used": o.cleanup_used, "error": o.error,
                }));
                Response::ok_data(g.state, json!({ "has_audio_source": g.audio.is_some(), "last": last }))
            }
            Request::PasteLast => self.cmd_paste_last().await,
            Request::History { n } => {
                let entries = self.history().read_last(n);
                match entries {
                    Ok(v) => Response::ok_data(self.state(), json!(v)),
                    Err(e) => Response::err(e.to_string()),
                }
            }
            Request::SetDevice { name } => {
                let mut g = self.inner.lock().unwrap();
                match g.audio.as_mut().map(|a| a.set_device(&name)) {
                    Some(Ok(())) => Response::ok(g.state),
                    Some(Err(e)) => Response::err(e.to_string()),
                    None => Response::err("no audio source on this platform yet"),
                }
            }
            Request::PasteTranscript { entry } => {
                if self.state() != State::Idle {
                    return Response::err("dictation is active");
                }
                if !self.has_transcript(&entry) {
                    return Response::err("transcript is no longer available");
                }
                match self.paste(entry.final_text).await {
                    Ok(()) => Response::ok(self.state()),
                    Err(e) => Response::err(format!("paste failed: {e}")),
                }
            }
            Request::DeleteTranscript { entry } => {
                let result = self.history().update(&entry, None);
                match result {
                    Ok(()) => {
                        let mut g = self.inner.lock().unwrap();
                        if g.last_entry.as_ref() == Some(&entry) {
                            g.last_entry = None;
                            g.last = None;
                        }
                        self.ui.send(UiEvent::HistoryChanged);
                        Response::ok(g.state)
                    }
                    Err(e) => Response::err(e.to_string()),
                }
            }
            Request::ReprocessTranscript { entry } => self.reprocess(entry).await,
            #[cfg(target_os = "macos")]
            Request::SaveHotkey { slot, expected, trigger } => {
                match crate::platform::macos::save_hotkey(slot, &expected, trigger.as_deref()) {
                    Ok(()) => Response::ok(self.state()),
                    Err(e) => Response::err(e.to_string()),
                }
            }
            #[cfg(target_os = "macos")]
            Request::EditPill { edit } => {
                match crate::config::save_pill_edit(&crate::config::config_path(), edit) {
                    Ok(()) => Response::ok(self.state()),
                    Err(e) => Response::err(format!("cannot save pill settings: {e:#}")),
                }
            }
            Request::DebugTranscribe { path } => self.cmd_debug_transcribe(path).await,
        }
    }

    fn cmd_toggle(self: &Arc<Self>) -> Response {
        if self.state() == State::Recording {
            return self.cmd_stop();
        }
        let response = self.cmd_start();
        if response.state == Some(State::Recording) {
            self.ui.send(UiEvent::HandsFree);
        }
        response
    }

    fn cmd_start(self: &Arc<Self>) -> Response {
        if let Some(p) = self.config().setup_problem() {
            if self.state() == State::Idle {
                self.fb(FeedbackEvent::Error(p.clone()));
                return Response::err(p);
            }
        }
        {
            let g = self.inner.lock().unwrap();
            if g.audio.is_none() && g.state == State::Idle {
                return Response::err("no audio source on this platform yet");
            }
        }
        let (s, a) = self.apply(Event::Start);
        match a {
            Action::BeginCapture => {
                // A prior result's settle timer must not reset this clip's UI while the mic opens.
                self.ui_gen.fetch_add(1, Ordering::SeqCst);
                let res = self.inner.lock().unwrap().audio.as_mut().map(|a| (a.start(), a.emits_live_event()));
                let live_deferred = match res {
                    Some((Err(e), _)) => {
                        self.apply(Event::Cancel);
                        self.fb(FeedbackEvent::Error(format!("cannot start recording: {e}")));
                        return Response::err(format!("cannot start recording: {e}"));
                    }
                    Some((Ok(()), deferred)) => deferred,
                    None => false,
                };
                // FEEDBACK HOOK ("capture is live"): the mic is already buffering at this point
                // (start() returned), but the start sound must wait for the first samples.
                // When the audio source emits `CaptureEvent::Live` (CpalSource does), the
                // RecordingStarted feedback is fired from `on_capture_event`, i.e. only after
                // capture is verifiably live. Sources without events fire it immediately.
                if live_deferred {
                    self.spawn_live_watchdog();
                } else {
                    self.fb(FeedbackEvent::RecordingStarted);
                }
                Response::ok(s)
            }
            Action::Busy => {
                self.fb(FeedbackEvent::Busy);
                Response::err("busy")
            }
            _ => Response::ok(s),
        }
    }

    /// If no samples arrive within 2 s (permission denied, stalled device), abort loudly.
    fn spawn_live_watchdog(self: &Arc<Self>) {
        let me = self.clone();
        let gen = self.audio_generation();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let stalled = {
                let g = me.inner.lock().unwrap();
                g.state == State::Recording
                    && g.audio.as_ref().is_some_and(|a| a.generation() == gen && !a.first_sample_received())
            };
            if stalled {
                me.cmd_cancel();
                me.fb(FeedbackEvent::Error("no audio from the microphone (permission denied or device stalled)".into()));
            }
        });
    }

    fn audio_generation(&self) -> u64 {
        self.inner.lock().unwrap().audio.as_ref().map(|a| a.generation()).unwrap_or(0)
    }

    /// Consume capture events (live / max length / stream error) from the audio source.
    pub fn spawn_capture_events(self: &Arc<Self>, mut rx: tokio::sync::mpsc::UnboundedReceiver<CaptureEvent>) {
        let me = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                me.on_capture_event(ev);
            }
        });
    }

    fn on_capture_event(self: &Arc<Self>, ev: CaptureEvent) {
        let current = self.state() == State::Recording;
        match ev {
            CaptureEvent::Live { gen, after } if current && gen == self.audio_generation() => {
                tracing::debug!("capture live after {} ms", after.as_millis());
                let microphone = self.inner.lock().unwrap().audio.as_ref().and_then(|a| a.device_name().map(str::to_owned));
                self.ui.send(UiEvent::Recording { microphone, started: std::time::Instant::now() - after });
                self.fb(FeedbackEvent::RecordingStarted);
            }
            CaptureEvent::MaxSecondsReached { gen } if current && gen == self.audio_generation() => {
                // Never silently drop: process what we have and tell the user why it ended.
                self.fb(FeedbackEvent::Notify(format!(
                    "Recording stopped at the {} s limit; transcribing what was captured",
                    self.config().audio.max_seconds
                )));
                let _ = self.cmd_stop();
            }
            CaptureEvent::StreamError { gen, message } if current && gen == self.audio_generation() => {
                self.fb(FeedbackEvent::Error(format!("microphone error, using audio captured so far: {message}")));
                let _ = self.cmd_stop();
            }
            _ => {}
        }
    }

    fn cmd_stop(self: &Arc<Self>) -> Response {
        if self.state() != State::Recording {
            return Response::err("not recording");
        }
        let samples = {
            let mut g = self.inner.lock().unwrap();
            match g.audio.as_mut().map(|a| a.stop()) {
                Some(Ok(s)) => s,
                Some(Err(e)) => {
                    g.state = State::Idle;
                    drop(g);
                    self.fb(FeedbackEvent::Error(format!("capture failed: {e}")));
                    return Response::err(format!("capture failed: {e}"));
                }
                None => vec![],
            }
        };
        let (s, a) = self.apply(Event::Stop { clip_ms: audio::clip_ms(&samples) });
        match a {
            Action::RunPipeline => {
                self.fb(FeedbackEvent::RecordingStopped);
                match wav::encode_wav_16k_mono(&samples) {
                    Ok(bytes) => {
                        let me = self.clone();
                        tokio::spawn(async move {
                            me.run_pipeline(bytes).await;
                        });
                        Response::ok(s)
                    }
                    Err(e) => {
                        self.apply(Event::AsrFailed);
                        let error = format!("wav encode failed: {e}");
                        self.fb(FeedbackEvent::Error(error.clone()));
                        Response::err(error)
                    }
                }
            }
            Action::DiscardTooShort => {
                self.fb(FeedbackEvent::Discarded);
                Response::ok(s)
            }
            _ => Response::ok(s),
        }
    }

    fn cmd_cancel(self: &Arc<Self>) -> Response {
        let (s, a) = self.apply(Event::Cancel);
        if a == Action::DiscardCancelled {
            if let Some(au) = self.inner.lock().unwrap().audio.as_mut() {
                au.cancel();
            }
            self.fb(FeedbackEvent::Discarded);
        }
        Response::ok(s)
    }

    fn has_transcript(&self, entry: &Entry) -> bool {
        let cfg = self.config();
        cfg.history.enabled && self.history().read_last(cfg.history.keep).is_ok_and(|entries| entries.contains(entry))
    }

    async fn reprocess(&self, entry: Entry) -> Response {
        let (cfg, clients) = self.settings.lock().unwrap().clone();
        if !cfg.cleanup.enabled || cfg.setup_problem().is_some() || entry.raw.is_empty() || !self.has_transcript(&entry) {
            return Response::err("transcript or cleanup is unavailable");
        }
        let mut outcome = pipeline::clean_transcript(Outcome {
            raw: entry.raw.clone(),
            final_text: entry.raw.clone(),
            timings: pipeline::Timings { asr_ms: entry.asr_ms, cleanup_ms: 0 },
            ..Outcome::default()
        }, &clients).await;
        if let Some(error) = outcome.error.take() {
            return Response::err(format!("cleanup failed: {error}"));
        }
        if !self.has_transcript(&entry) {
            return Response::err("transcript is no longer available");
        }
        let mut updated = Entry::from_outcome(&outcome);
        updated.ts_ms = entry.ts_ms;
        if let Err(e) = self.history().update(&entry, Some(&updated)) {
            return Response::err(e.to_string());
        }
        let mut g = self.inner.lock().unwrap();
        if g.last_entry.as_ref() == Some(&entry) {
            g.last_entry = Some(updated);
            g.last = Some(outcome);
        }
        self.ui.send(UiEvent::HistoryChanged);
        Response::ok(g.state)
    }

    async fn cmd_paste_last(self: &Arc<Self>) -> Response {
        let entry = self.history().last();
        match entry {
            Ok(Some(e)) if !e.final_text.is_empty() => match self.paste(e.final_text).await {
                Ok(()) => Response::ok(self.state()),
                Err(e) => Response::err(format!("paste failed: {e}")),
            },
            Ok(_) => Response::err("history is empty"),
            Err(e) => Response::err(e.to_string()),
        }
    }

    async fn cmd_debug_transcribe(self: &Arc<Self>, path: String) -> Response {
        if self.state() != State::Idle {
            return Response::err("busy");
        }
        let bytes = match std::fs::read(&path).map_err(anyhow::Error::from).and_then(|b| wav::read_wav_16k_mono(&b)) {
            Ok(s) => match wav::encode_wav_16k_mono(&s) {
                Ok(b) => b,
                Err(e) => return Response::err(e.to_string()),
            },
            Err(e) => return Response::err(format!("{path}: {e}")),
        };
        // Stand in for a recording: Idle -> Recording -> Transcribing via the real transitions.
        self.apply(Event::Start);
        self.apply(Event::Stop { clip_ms: u64::MAX });
        self.ui_gen.fetch_add(1, Ordering::SeqCst);
        self.ui.send(UiEvent::State(UiState::Processing));
        let o = self.run_pipeline(bytes).await;
        Response::ok_data(self.state(), serde_json::to_value(&o).unwrap_or_default())
    }

    async fn paste(&self, text: String) -> Result<()> {
        let p = self.platform.clone();
        tokio::task::spawn_blocking(move || p.paster.paste(&text)).await?
    }

    /// Transcribing -> (Cleaning) -> Pasting -> Idle. History is written *before* pasting.
    async fn run_pipeline(self: &Arc<Self>, wav: Vec<u8>) -> Outcome {
        let (cfg, clients) = self.settings.lock().unwrap().clone();
        let o = pipeline::process_with_retry(wav, &cfg, &clients, || {
            self.ui.send(UiEvent::TranscriptionRetry);
        }).await;
        let asr_failed = o.raw.is_empty() && o.error.is_some();
        let skipped = !o.cleanup_used && o.error.is_none();

        let (_, action) = if asr_failed {
            self.apply(Event::AsrFailed)
        } else if skipped {
            self.apply(Event::AsrDoneSkipCleanup)
        } else {
            self.apply(Event::AsrDone);
            self.apply(if o.cleanup_used { Event::CleanupDone } else { Event::CleanupFailed })
        };

        let mut last_entry = None;
        if cfg.history.enabled && !o.final_text.is_empty() {
            let entry = Entry::from_outcome(&o);
            match self.history().append(&entry) {
                Ok(()) => {
                    last_entry = Some(entry);
                    self.ui.send(UiEvent::HistoryChanged);
                }
                Err(e) => tracing::warn!("history append failed: {e}"),
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            inner.last = Some(o.clone());
            inner.last_entry = last_entry;
        }

        match action {
            Action::NotifyError => {
                self.fb(FeedbackEvent::Error(o.error.clone().unwrap_or_default()));
            }
            Action::Paste | Action::PasteRawAndNotify => {
                if o.final_text.is_empty() {
                    self.fb(FeedbackEvent::Discarded);
                } else if let Err(e) = self.paste(o.final_text.clone()).await {
                    self.fb(FeedbackEvent::Error(format!("paste failed: {e}")));
                } else if action == Action::PasteRawAndNotify {
                    self.fb(FeedbackEvent::Error(format!("cleanup failed, pasted raw text: {}", o.error.clone().unwrap_or_default())));
                } else {
                    self.fb(FeedbackEvent::Done);
                }
                self.apply(Event::PasteDone);
            }
            _ => {}
        }
        o
    }
}

fn attach_meter(src: &mut CpalSource, ui: &Arc<dyn UiSink>) {
    let ui = ui.clone();
    src.set_level_sink(Some(Arc::new(move |level| ui.send(UiEvent::Level(level)))));
}

fn validate_config(cfg: &Config) -> Result<()> {
    audio::capture::MicMode::parse(&cfg.audio.mic_mode)?;
    anyhow::ensure!(cfg.audio.max_seconds > 0 && cfg.audio.max_seconds <= 86_400, "audio.max_seconds must be between 1 and 86400");
    anyhow::ensure!(cfg.audio.preroll_ms <= 60_000, "audio.preroll_ms must be at most 60000");
    for (field, endpoint) in [("asr_url", &cfg.server.asr_url), ("llm_url", &cfg.server.llm_url)] {
        if !endpoint.is_empty() {
            let valid = reqwest::Url::parse(endpoint).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some());
            anyhow::ensure!(valid, "server.{field} must be an HTTP or HTTPS URL");
        }
    }
    #[cfg(target_os = "macos")]
    crate::platform::macos::MacHotkey::parse(&cfg.hotkey)?;
    Ok(())
}

// A missing or unreadable file is an error after it has existed. Distinguish that from
// a fresh install, whose default settings are valid until setup creates the file.
fn read_reload_candidate(path: &std::path::Path, previously_present: bool) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !previously_present => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn sidecar_stamp(path: &str) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(crate::config::expand_tilde(path)).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

impl Daemon {
    fn watch_config(self: &Arc<Self>, path: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        let mut seen_file = path.exists();
        let mut last_input = None;
        let mut pending = None;
        let mut last_error = None;
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(500));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                if me.state() != State::Idle {
                    continue;
                }
                let source = read_reload_candidate(&path, seen_file).map_err(|e| e.to_string());
                seen_file |= matches!(&source, Ok(Some(_)));
                let parsed = match &source {
                    Ok(Some(text)) => Config::from_toml(text).map_err(|_| "Malformed config.toml".to_owned()),
                    Ok(None) => Ok(me.config()),
                    Err(e) => Err(format!("Cannot read config.toml: {e}")),
                };
                let stamps = parsed.as_ref().ok().map(|cfg| {
                    (sidecar_stamp(&cfg.server.api_key_file), sidecar_stamp(&cfg.cleanup.prompt_file))
                });
                let input = (source, stamps);
                if last_input.as_ref() == Some(&input) {
                    pending = None;
                    continue;
                }
                // Coalesce editor saves and setup's separate key/prompt writes.
                if pending.as_ref() != Some(&input) {
                    pending = Some(input);
                    continue;
                }
                last_input = pending.take();
                let error = parsed.and_then(|cfg| {
                    me.install_config(cfg).map_err(|e| e.to_string())
                }).err();
                if error != last_error {
                    if let Some(e) = &error {
                        tracing::warn!("config reload rejected: {e}");
                    }
                    me.ui.send(UiEvent::ConfigError(error.clone()));
                    last_error = error;
                }
            }
        })
    }

    #[cfg(target_os = "macos")]
    fn watch_audio_devices(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut previous = None;
            let mut ticks = tokio::time::interval(Duration::from_secs(2));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let audio = me.config().audio;
                let probe = audio.clone();
                let Ok(selected) = tokio::task::spawn_blocking(move || CpalSource::selected_device(&probe)).await else { continue };
                if audio != me.config().audio {
                    continue;
                }
                if let Some((prior_setting, prior_device)) = &previous {
                    if prior_device != &selected {
                        if prior_setting == &audio.device {
                            if let Some(src) = me.inner.lock().unwrap().audio.as_mut() {
                                src.refresh_device();
                            }
                        }
                        let message = match &selected {
                            Some((_, name)) => format!("Microphone: {name}"),
                            None => "Selected microphone is unavailable".into(),
                        };
                        me.platform.feedback.event(FeedbackEvent::Notify(message));
                        me.ui.send(UiEvent::AudioDeviceChanged);
                    }
                }
                previous = Some((audio.device, selected));
            }
        });
    }
}

/// Pure mapping from a feedback hook to (UI event, settle-to-Idle delay).
fn ui_for_feedback(ev: &FeedbackEvent) -> Option<(UiEvent, Option<Duration>)> {
    Some(match ev {
        // Fired only once capture is verifiably live (see the FEEDBACK HOOK in `cmd_start`).
        FeedbackEvent::RecordingStarted => (UiEvent::State(UiState::Listening), None),
        FeedbackEvent::RecordingStopped => (UiEvent::State(UiState::Processing), None),
        FeedbackEvent::Discarded => (UiEvent::State(UiState::Cancelled), Some(SETTLE_CANCELLED)),
        FeedbackEvent::Done => (UiEvent::State(UiState::Done), Some(SETTLE_DONE)),
        FeedbackEvent::Error(m) => (UiEvent::Error(m.clone()), Some(SETTLE_ERROR)),
        // "busy" leaves the current cycle untouched; notifications are not state.
        FeedbackEvent::Busy | FeedbackEvent::Notify(_) => return None,
    })
}

/// Run the daemon until SIGINT/SIGTERM (headless: UI events are dropped).
pub async fn run(cfg: Config) -> Result<()> {
    run_with(cfg, Arc::new(NullSink), std::future::pending()).await
}

/// Run the daemon until SIGINT/SIGTERM or until `shutdown` resolves (e.g. "Quit" in the menu),
/// emitting UI events on `ui`. The socket is removed on every exit path.
pub async fn run_with(cfg: Config, ui: Arc<dyn UiSink>, shutdown: impl Future<Output = ()>) -> Result<()> {
    let clients = Clients::from_config(&cfg)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let audio: Option<Box<dyn AudioSource>> = match CpalSource::new(&cfg.audio, Some(tx.clone())) {
        Ok(mut src) => {
            // Live mic level -> pill waveform (called ~30 Hz on the audio thread, only while recording).
            attach_meter(&mut src, &ui);
            Some(Box::new(src))
        }
        Err(e) => {
            tracing::error!("audio capture unavailable: {e:#}");
            None
        }
    };
    let mut platform = Platform::detect_with(&cfg.hotkey);
    let hotkey = platform.hotkey.take();
    let mut daemon = Daemon::new(cfg, clients, platform, audio).with_ui(ui.clone());
    daemon.capture_tx = Some(tx);
    let daemon = Arc::new(daemon);
    daemon.watch_config(crate::config::config_path());
    #[cfg(target_os = "macos")]
    daemon.watch_audio_devices();
    daemon.spawn_capture_events(rx);
    daemon.spawn_hotkey(hotkey);
    let path = ipc::socket_path();
    tracing::info!("capcom daemon listening on {}", path.display());
    let d = daemon.clone();
    let serve = ipc::serve(path.clone(), move |req| {
        let d = d.clone();
        async move { d.handle(req).await }
    });
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    ui.send(UiEvent::State(UiState::Idle));
    ui.send(UiEvent::HistoryChanged);
    let res = tokio::select! {
        r = serve => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = term.recv() => Ok(()),
        _ = shutdown => {
            tracing::info!("shutdown requested");
            Ok(())
        }
    };
    let _ = std::fs::remove_file(&path);
    res
}

impl Daemon {
    /// Run the platform hotkey listener (if any) on its own thread and apply its events.
    /// A listener failure (e.g. missing macOS permissions) is logged; the daemon keeps running.
    fn spawn_hotkey(self: &Arc<Self>, hotkey: Option<Box<dyn crate::platform::Hotkey>>) {
        use crate::platform::HotkeyEvent;
        let Some(mut hk) = hotkey else { return };
        if std::env::var_os("CAPCOM_NO_HOTKEY").is_some() {
            // Dev/test: lets a second daemon run without grabbing the real hotkey.
            tracing::info!("CAPCOM_NO_HOTKEY set: hotkey listener disabled");
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Arc::downgrade(self);
        let config = move || settings.upgrade().map(|d| d.settings.lock().unwrap().0.hotkey.clone());
        let spawned = std::thread::Builder::new().name("capcom-hotkey".into()).spawn(move || {
            if let Err(e) = hk.run(tx, &config) {
                tracing::error!("hotkey disabled: {e:#}");
            }
        });
        if let Err(e) = spawned {
            tracing::error!("cannot start hotkey thread: {e}");
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let resp = match ev {
                    HotkeyEvent::Start => me.cmd_start(),
                    HotkeyEvent::Stop => me.cmd_stop(),
                    HotkeyEvent::Toggle => me.cmd_toggle(),
                    HotkeyEvent::Cancel => me.cmd_cancel(),
                    HotkeyEvent::HandsFree => {
                        if me.state() == State::Recording {
                            me.ui.send(UiEvent::HandsFree);
                        }
                        Response::ok(me.state())
                    }
                };
                if !resp.ok {
                    tracing::debug!("hotkey {ev:?}: {:?}", resp.error);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_maps_to_ui_contract() {
        let st = |ev| ui_for_feedback(&ev).map(|(u, s)| (u, s.is_some()));
        assert_eq!(st(FeedbackEvent::RecordingStarted), Some((UiEvent::State(UiState::Listening), false)));
        assert_eq!(st(FeedbackEvent::RecordingStopped), Some((UiEvent::State(UiState::Processing), false)));
        assert_eq!(st(FeedbackEvent::Done), Some((UiEvent::State(UiState::Done), true)));
        assert_eq!(st(FeedbackEvent::Discarded), Some((UiEvent::State(UiState::Cancelled), true)));
        assert_eq!(st(FeedbackEvent::Error("x".into())), Some((UiEvent::Error("x".into()), true)));
        assert_eq!(st(FeedbackEvent::Busy), None);
        assert_eq!(st(FeedbackEvent::Notify("n".into())), None);
    }

    struct Rec(Mutex<Vec<UiEvent>>);
    impl UiSink for Rec {
        fn send(&self, ev: UiEvent) {
            self.0.lock().unwrap().push(ev);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_states_settle_to_idle_unless_superseded() {
        let rec = Arc::new(Rec(Mutex::new(vec![])));
        let platform = Platform { paster: Box::new(crate::platform::LogPaster), feedback: Box::new(crate::platform::LogFeedback), hotkey: None };
        let cfg = Config::default();
        let http = crate::asr::http_client();
        let clients = Clients {
            asr: crate::asr::AsrClient::new(http.clone(), "http://127.0.0.1:9/v1/audio/transcriptions", "m", "k"),
            cleanup: crate::cleanup::CleanupClient::new(http, "http://127.0.0.1:9/v1/chat/completions", "m", "k", String::new()),
        };
        let d = Daemon::new(cfg, clients, platform, None).with_ui(rec.clone());
        d.fb(FeedbackEvent::Done);
        tokio::time::sleep(SETTLE_DONE + Duration::from_millis(50)).await;
        assert_eq!(*rec.0.lock().unwrap(), vec![UiEvent::State(UiState::Done), UiEvent::State(UiState::Idle)]);

        rec.0.lock().unwrap().clear();
        d.fb(FeedbackEvent::Error("boom".into()));
        d.fb(FeedbackEvent::RecordingStarted); // a new dictation starts before the error settles
        tokio::time::sleep(SETTLE_ERROR * 2).await;
        assert_eq!(*rec.0.lock().unwrap(), vec![UiEvent::Error("boom".into()), UiEvent::State(UiState::Listening)]);
    }

    struct FakeAudio(Arc<Mutex<Vec<String>>>);
    impl AudioSource for FakeAudio {
        fn start(&mut self) -> Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> Result<Vec<i16>> {
            Ok(vec![])
        }
        fn cancel(&mut self) {}
        fn set_device(&mut self, name: &str) -> Result<()> {
            self.0.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    fn test_daemon(audio: Option<Box<dyn AudioSource>>) -> Arc<Daemon> {
        let platform = Platform { paster: Box::new(crate::platform::LogPaster), feedback: Box::new(crate::platform::LogFeedback), hotkey: None };
        let http = crate::asr::http_client();
        let clients = Clients {
            asr: crate::asr::AsrClient::new(http.clone(), "http://127.0.0.1:9/v1/audio/transcriptions", "m", "k"),
            cleanup: crate::cleanup::CleanupClient::new(http, "http://127.0.0.1:9/v1/chat/completions", "m", "k", String::new()),
        };
        Arc::new(Daemon::new(Config::default(), clients, platform, audio))
    }

    #[tokio::test(start_paused = true)]
    async fn reload_waits_until_idle_and_recovers_after_invalid_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut daemon = test_daemon(Some(Box::new(FakeAudio(Arc::default()))));
        let events = Arc::new(Rec(Mutex::new(Vec::new())));
        Arc::get_mut(&mut daemon).unwrap().ui = events.clone();
        let original = daemon.config();
        std::fs::write(&path, original.to_toml().unwrap()).unwrap();
        let watcher = daemon.watch_config(path.clone());
        tokio::time::sleep(Duration::from_millis(1250)).await;

        std::fs::write(&path, "[audio\n").unwrap();
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert_eq!(daemon.config(), original);
        assert!(events.0.lock().unwrap().iter().any(|e| matches!(e, UiEvent::ConfigError(Some(_)))));

        daemon.apply(Event::Start);
        let mut edited = original.clone();
        edited.history.keep = 17;
        edited.ui.pill_position = crate::config::PillPosition::Bottom;
        std::fs::write(&path, edited.to_toml().unwrap()).unwrap();
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert_eq!(daemon.config(), original);
        daemon.apply(Event::Cancel);
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert_eq!(daemon.config(), edited);
        assert!(events.0.lock().unwrap().contains(&UiEvent::ConfigError(None)));

        edited.audio.mic_mode = "invalid".into();
        std::fs::write(&path, edited.to_toml().unwrap()).unwrap();
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert_eq!(daemon.config().audio.mic_mode, original.audio.mic_mode);
        assert_eq!(daemon.config().history.keep, 17);
        watcher.abort();
    }

    #[tokio::test]
    async fn reprocess_updates_history_without_pasting_and_delete_clears_last() {
        struct NeverPaste;
        impl crate::platform::Paster for NeverPaste {
            fn paste(&self, _: &str) -> Result<()> {
                panic!("reprocessing history must not paste");
            }
        }
        let llm = crate::testutil::mock_http(vec![
            (200, r#"{"choices":[{"finish_reason":"stop","message":{"content":"Updated transcript."}}]}"#.into()),
            (500, r#"{"error":"cleanup unavailable"}"#.into()),
        ]).await;
        let mut cfg = Config::default();
        cfg.server.asr_url = "http://127.0.0.1:1".into();
        cfg.server.asr_model = "asr".into();
        cfg.server.llm_url = llm;
        cfg.server.llm_model = "cleanup".into();
        cfg.server.api_key_file.clear();
        let platform = Platform { paster: Box::new(NeverPaste), feedback: Box::new(crate::platform::LogFeedback), hotkey: None };
        let dir = tempfile::tempdir().unwrap();
        let clients = Clients::from_config(&cfg).unwrap();
        let mut daemon = Daemon::new(cfg, clients, platform, None);
        *daemon.history.get_mut().unwrap() = History::new(dir.path().join("history.jsonl"), 10);
        let outcome = Outcome { raw: "updated transcript".into(), final_text: "Original transcript.".into(), ..Outcome::default() };
        let original = Entry::from_outcome(&outcome);
        daemon.history().append(&original).unwrap();
        daemon.inner.get_mut().unwrap().last_entry = Some(original.clone());
        daemon.inner.get_mut().unwrap().last = Some(outcome);
        let daemon = Arc::new(daemon);
        let result = daemon.handle(Request::ReprocessTranscript { entry: original.clone() }).await;
        assert!(result.ok, "{result:?}");
        let updated = daemon.history().last().unwrap().unwrap();
        assert_eq!(updated.final_text, "Updated transcript.");
        assert_eq!(updated.ts_ms, original.ts_ms);
        assert!(!daemon.handle(Request::DeleteTranscript { entry: original }).await.ok);
        assert!(!daemon.handle(Request::ReprocessTranscript { entry: updated.clone() }).await.ok);
        assert_eq!(daemon.history().last().unwrap(), Some(updated.clone()));
        assert!(daemon.handle(Request::DeleteTranscript { entry: updated }).await.ok);
        assert!(daemon.history().last().unwrap().is_none());
        assert!(daemon.inner.lock().unwrap().last.is_none());
    }

    #[tokio::test]
    async fn set_device_reaches_the_audio_source() {
        let seen = Arc::new(Mutex::new(vec![]));
        let d = test_daemon(Some(Box::new(FakeAudio(seen.clone()))));
        let r = d.handle(Request::SetDevice { name: "Shure MV7".into() }).await;
        assert!(r.ok, "{r:?}");
        assert_eq!(*seen.lock().unwrap(), vec!["Shure MV7"]);

        let r = test_daemon(None).handle(Request::SetDevice { name: "x".into() }).await;
        assert!(!r.ok && r.error.unwrap().contains("no audio source"));
    }
}
