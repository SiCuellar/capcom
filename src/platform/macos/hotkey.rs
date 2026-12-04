//! Global hotkey via `handy-keys` (CGEventTap). See `hotkey_logic` for the state machine.

use super::hotkey_logic::{Classifier, Machine, Phase, Timing};
use super::secure;
use crate::config::{self, Config, HotkeyConfig};
use crate::platform::{Hotkey, HotkeyEvent};
use anyhow::{anyhow, bail, Context, Result};
use handy_keys::{Error as HkError, Hotkey as HkHotkey, Key, KeyEvent, KeyboardListener};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

pub struct MacHotkey {
    cfg: HotkeyConfig,
}

impl MacHotkey {
    pub fn new(cfg: &HotkeyConfig) -> Self {
        Self { cfg: cfg.clone() }
    }

    pub(crate) fn parse(cfg: &HotkeyConfig) -> Result<(Vec<HkHotkey>, HkHotkey)> {
        let cancel = cfg.cancel.parse::<HkHotkey>().context("invalid hotkey.cancel")?;
        let mut triggers = Vec::new();
        for (index, value) in std::iter::once(&cfg.push_to_talk).chain(&cfg.push_to_talk_alternates).enumerate() {
            let trigger = value.parse::<HkHotkey>().with_context(|| {
                if index == 0 {
                    "invalid hotkey.push_to_talk".into()
                } else {
                    format!("invalid hotkey.push_to_talk_alternates[{}]", index - 1)
                }
            })?;
            anyhow::ensure!(trigger != cancel, "a push-to-talk trigger is also the cancel shortcut");
            if !triggers.contains(&trigger) {
                triggers.push(trigger);
            }
        }
        Ok((triggers, cancel))
    }
}

pub(crate) fn save_hotkey(slot: Option<usize>, expected: &HotkeyConfig, trigger: Option<&str>) -> Result<()> {
    let path = config::config_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let edited = edit_hotkey(&text, slot, expected, trigger)?;
    config::write_private_atomic(&path, &edited)
}

/// The slot is zero for primary, one-based for existing alternates, and None for append.
fn edit_hotkey(text: &str, slot: Option<usize>, expected: &HotkeyConfig, trigger: Option<&str>) -> Result<String> {
    use toml_edit::{value, Array, DocumentMut, Item, Table};
    let mut doc = text.parse::<DocumentMut>().map_err(|_| anyhow!("malformed config.toml"))?;
    let mut cfg = Config::from_toml(text).map_err(|_| anyhow!("invalid config.toml"))?;
    anyhow::ensure!(&cfg.hotkey == expected, "shortcuts changed on disk; reopen the Shortcuts menu");
    let new_trigger = trigger.map(str::parse::<HkHotkey>).transpose()?.map(|t| t.to_string());
    match (slot, new_trigger) {
        (Some(0), Some(trigger)) => cfg.hotkey.push_to_talk = trigger,
        (None, Some(trigger)) => cfg.hotkey.push_to_talk_alternates.push(trigger),
        (Some(n), trigger) if (1..=cfg.hotkey.push_to_talk_alternates.len()).contains(&n) => {
            if let Some(trigger) = trigger {
                cfg.hotkey.push_to_talk_alternates[n - 1] = trigger;
            } else {
                cfg.hotkey.push_to_talk_alternates.remove(n - 1);
            }
        }
        _ => bail!("shortcut slot is no longer available"),
    }
    let (unique, _) = MacHotkey::parse(&cfg.hotkey)?;
    anyhow::ensure!(
        unique.len() == cfg.hotkey.push_to_talk_alternates.len() + 1,
        "that shortcut is already assigned"
    );
    let table = doc
        .entry("hotkey")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| anyhow!("hotkey must be a TOML table"))?;
    if slot == Some(0) {
        table.insert("push_to_talk", value(cfg.hotkey.push_to_talk.as_str()));
    } else {
        let alts: Array = cfg.hotkey.push_to_talk_alternates.iter().map(String::as_str).collect();
        table.insert("push_to_talk_alternates", value(alts));
    }
    Ok(doc.to_string())
}

static LISTENING: AtomicBool = AtomicBool::new(false);
static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

struct Capture {
    result: mpsc::SyncSender<String>,
    active: Arc<AtomicBool>,
    candidate: Option<HkHotkey>,
    key_released: bool,
}

/// The UI drops this on cancel or timeout. While it is alive, the event tap is in capture mode.
pub(super) struct CaptureGuard {
    pub(super) active: Arc<AtomicBool>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        *CAPTURE.lock().unwrap() = None;
    }
}

pub(super) fn is_listening() -> bool {
    LISTENING.load(Ordering::Acquire)
}

pub(super) fn capture() -> Result<(CaptureGuard, mpsc::Receiver<String>)> {
    let mut capture = CAPTURE.lock().unwrap();
    anyhow::ensure!(
        is_listening(),
        "The hotkey listener is inactive. Check Keyboard Permissions in the Capcom menu."
    );
    anyhow::ensure!(capture.is_none(), "a shortcut capture is already open");
    let (tx, rx) = mpsc::sync_channel(1);
    let active = Arc::new(AtomicBool::new(false));
    *capture = Some(Capture {
        result: tx,
        active: active.clone(),
        candidate: None,
        key_released: false,
    });
    Ok((CaptureGuard { active }, rx))
}

impl Capture {
    fn event(&mut self, event: KeyEvent) {
        if event.key == Some(Key::Escape) {
            self.candidate = None;
            return;
        }
        if event.is_key_down {
            // Mouse buttons and Caps Lock are not useful hold-to-talk shortcuts.
            if matches!(
                event.key,
                Some(Key::MouseLeft | Key::MouseRight | Key::MouseMiddle | Key::MouseX1 | Key::MouseX2 | Key::CapsLock)
            ) {
                return;
            }
            if (self.candidate.is_none_or(|c| c.key.is_none()) || event.key == self.candidate.and_then(|c| c.key))
                && event.as_hotkey().is_ok()
            {
                self.candidate = event.as_hotkey().ok();
                self.key_released = event.key.is_none();
            }
        } else if let Some(candidate) = self.candidate {
            self.key_released |= event.key == candidate.key;
            if self.key_released && event.modifiers.is_empty() {
                let _ = self.result.try_send(candidate.to_string());
                self.candidate = None;
            }
        }
    }
}

struct Listening;

impl Drop for Listening {
    fn drop(&mut self) {
        LISTENING.store(false, Ordering::Release);
    }
}

impl Hotkey for MacHotkey {
    fn run(&mut self, tx: UnboundedSender<HotkeyEvent>, read_config: &dyn Fn() -> Option<HotkeyConfig>) -> Result<()> {
        let mut last_error = None;
        while !tx.is_closed() {
            let Some(cfg) = read_config() else { break };
            self.cfg = cfg;
            match self.listen(&tx, read_config) {
                Ok(()) => last_error = None,
                Err(error) => {
                    let message = error.to_string();
                    if last_error.as_deref() != Some(message.as_str()) {
                        tracing::warn!("hotkey listener waiting to retry: {message}");
                        last_error = Some(message);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
        Ok(())
    }
}

impl MacHotkey {
    fn listen(&mut self, tx: &UnboundedSender<HotkeyEvent>, read_config: &dyn Fn() -> Option<HotkeyConfig>) -> Result<()> {
        // handy-keys requires AX trust for its active (blocking) tap. The separate Input
        // Monitoring preflight does not determine whether this kind of tap can start.
        if !secure::accessibility_trusted() {
            bail!("Accessibility is awaiting approval for this process");
        }
        let monitoring_at_start = secure::input_monitoring_granted();
        let blocked = Arc::new(Mutex::new(HashSet::new()));
        let listener = KeyboardListener::new_with_blocking(blocked.clone())
            .map_err(|e| anyhow!("cannot create the keyboard event tap: {e}"))?;
        let (triggers, mut cancel) = Self::parse(&self.cfg).unwrap_or_else(|e| {
            tracing::warn!("invalid shortcuts: {e}; using defaults");
            Self::parse(&HotkeyConfig::default()).expect("default hotkeys parse")
        });
        let mut classifier = Classifier::new(triggers, cancel);
        let mut machine = Machine::new(Timing::default());
        let mut cancel_blocked = false;
        let _listening = Listening;
        LISTENING.store(true, Ordering::Release);
        tracing::info!("hotkey listener started");
        let mut next_permission_check = Instant::now() + Duration::from_secs(5);

        while !tx.is_closed() {
            let now = Instant::now();
            if now >= next_permission_check {
                next_permission_check = now + Duration::from_secs(5);
                if !secure::accessibility_trusted() {
                    if machine.is_active() {
                        let _ = tx.send(HotkeyEvent::Cancel);
                    }
                    bail!("Accessibility is awaiting approval for this process");
                }
                // Rebuild a tap created before the new grant, once dictation and shortcut
                // capture are idle. An operating system that caches the grant until relaunch
                // will keep reporting false here.
                if !monitoring_at_start && machine.phase == Phase::Idle && secure::input_monitoring_granted() {
                    let capture = CAPTURE.lock().unwrap();
                    if capture.is_none() {
                        LISTENING.store(false, Ordering::Release);
                        tracing::info!("Input Monitoring became available; restarting hotkey listener");
                        return Ok(());
                    }
                }
            }
            let Some(cfg) = read_config() else { return Ok(()) };
            if machine.phase == Phase::Idle && cfg != self.cfg {
                if let Ok((triggers, next_cancel)) = Self::parse(&cfg) {
                    classifier = Classifier::new(triggers, next_cancel);
                    cancel = next_cancel;
                }
                self.cfg = cfg;
            }
            let timeout = Duration::from_millis(150);
            let timeout = machine
                .deadline()
                .map_or(timeout, |d| timeout.min(d.saturating_duration_since(Instant::now())));
            let event = match listener.recv_timeout(timeout) {
                Ok(event) => Some(event),
                Err(HkError::Timeout) => None,
                Err(e) => {
                    if machine.is_active() {
                        let _ = tx.send(HotkeyEvent::Cancel);
                    }
                    return Err(anyhow!("keyboard listener stopped: {e}"));
                }
            };
            let mut capture = CAPTURE.lock().unwrap();
            let out = if let Some(capture) = capture.as_mut() {
                let was_active = machine.is_active();
                machine.phase = Phase::Idle;
                classifier.clear();
                if capture.active.load(Ordering::Acquire) {
                    if let Some(event) = event {
                        capture.event(event);
                    }
                } else {
                    capture.candidate = None;
                }
                was_active.then_some(HotkeyEvent::Cancel)
            } else {
                match event {
                    Some(ev) => classifier.classify(&ev).and_then(|input| machine.step(Instant::now(), input)),
                    None => machine.tick(Instant::now()),
                }
            };
            drop(capture);
            let active = machine.is_active();
            if active != cancel_blocked {
                cancel_blocked = active;
                let mut set = blocked.lock().unwrap();
                if active {
                    set.insert(cancel);
                } else {
                    set.remove(&cancel);
                }
            }
            if let Some(event) = out {
                if tx.send(event).is_err() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_preserves_modifier_side_and_waits_for_release() {
        let (result, rx) = mpsc::sync_channel(1);
        let mut capture = Capture {
            result,
            active: Arc::default(),
            candidate: None,
            key_released: false,
        };
        let right = handy_keys::Modifiers::CTRL_RIGHT;
        capture.event(KeyEvent {
            modifiers: right,
            key: None,
            is_key_down: true,
            changed_modifier: Some(right),
        });
        assert!(rx.try_recv().is_err());
        capture.event(KeyEvent {
            modifiers: handy_keys::Modifiers::empty(),
            key: None,
            is_key_down: false,
            changed_modifier: Some(right),
        });
        assert_eq!(rx.try_recv().unwrap().parse::<HkHotkey>().unwrap().modifiers, right);
    }

    #[test]
    fn edits_only_target_shortcut_and_rejects_stale_or_duplicate_changes() {
        let text = "# user comment\n[future]\nvalue = 42\n[hotkey]\npush_to_talk = \"F13\"\n";
        let expected = Config::from_toml(text).unwrap().hotkey;
        let edited = edit_hotkey(text, None, &expected, Some("F14")).unwrap();
        assert!(edited.starts_with(text));
        let updated = Config::from_toml(&edited).unwrap().hotkey;
        assert_eq!(updated.push_to_talk_alternates, ["F14"]);
        assert!(edit_hotkey(&edited, None, &expected, Some("F15")).is_err());
        assert!(edit_hotkey(&edited, None, &updated, Some("F13")).is_err());
        assert!(edit_hotkey(&edited, None, &updated, Some("Escape")).is_err());
        let removed = edit_hotkey(&edited, Some(1), &updated, None).unwrap();
        assert!(Config::from_toml(&removed).unwrap().hotkey.push_to_talk_alternates.is_empty());
    }
}
