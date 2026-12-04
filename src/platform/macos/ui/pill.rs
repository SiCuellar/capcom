//! Floating "pill" overlay (Wispr Flow bar style): a small near-black capsule with white vertical
//! bars that follow the voice.
//!
//! - Placement uses the focused text field or caret when available, with window and mouse-screen
//!   fallbacks. The overlay keeps its position throughout each dictation.
//! - Non-activating, borderless `NSPanel`: never becomes key/main, never steals focus from the
//!   app being dictated into. Shown with `orderFrontRegardless`, never `makeKeyAndOrderFront`.
//! - Floats above everything at status-window level, on all Spaces and over full-screen apps.
//! - Ignores mouse events (click-through) for the MVP. TODO: draggable + right-click menu.
//! - Rendering: plain CALayers (capsule + [`anim::BARS`] bar layers). A 60 fps main-run-loop
//!   `NSTimer` drives [`anim::Animator`] only while the pill is visible; it is invalidated as soon
//!   as the pill is hidden, so an idle pill costs zero CPU.
//!
//! Must be created and driven on the AppKit main thread ([`UiComponent::handle`] contract).

pub mod anchor;
pub mod anim;
pub mod demo;
pub mod placement;

use crate::config::{PillElements, PillPosition, UiConfig};
use crate::ui::{UiComponent, UiEvent, UiState};
use anim::{Animator, Frame, BARS, BAR_GAP, BAR_MIN_H, BAR_W};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSPanel, NSScreen, NSStatusWindowLevel, NSView, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGPath};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer};
use objc2_quartz_core::{kCAAlignmentCenter, kCAAlignmentLeft, kCATruncationEnd, CALayer, CATextLayer, CATransaction, CATransform3D};
use placement::{Anchor, Placement, ScreenGeom};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::time::Instant;

/// Visible capsule height (points).
const PILL_H: f64 = 54.0;
const METER_W: f64 = BARS as f64 * BAR_W + (BARS as f64 - 1.0) * BAR_GAP;
const PADDING: f64 = 16.0;

fn text_width(elements: PillElements) -> f64 {
    if elements.status || elements.microphone {
        184.0
    } else if elements.detail {
        150.0
    } else if elements.hands_free {
        125.0
    } else if elements.elapsed_time {
        60.0
    } else {
        0.0
    }
}

fn capsule_width(elements: PillElements) -> f64 {
    let text = text_width(elements);
    let meter = if elements.waveform { METER_W } else { 0.0 };
    let gap = if text > 0.0 && meter > 0.0 { 13.0 } else { 0.0 };
    (text + meter + gap + 2.0 * PADDING).max(PILL_H)
}
/// Transparent margin around the capsule so its shadow is not clipped by the window.
const MARGIN: f64 = 18.0;
const FPS: f64 = 60.0;

/// Near-black capsule fill (r, g, b, a) and the error red it tints toward.
const FILL: [f64; 4] = [0.055, 0.055, 0.063, 0.94];
const FILL_ERR: [f64; 4] = [0.74, 0.15, 0.16, 0.96];

struct Inner {
    mtm: MainThreadMarker,
    panel: Retained<NSPanel>,
    capsule: Retained<CALayer>,
    bars: Vec<Retained<CALayer>>,
    title: Retained<CATextLayer>,
    detail: Retained<CATextLayer>,
    started: Option<Instant>,
    microphone: String,
    has_content: bool,
    hands_free: bool,
    last_second: Option<u64>,
    timer: Option<Retained<NSTimer>>,
    anim: Animator,
    last: Instant,
    last_tint: f32,
    on_screen: bool,
    config: UiConfig,
    active_config: UiConfig,
    /// Human-readable description of the last placement (strategy, rects, timing).
    last_placement: String,
    weak: Weak<RefCell<Inner>>,
}

/// The pill overlay. Register it with the app host as a [`UiComponent`].
pub struct Pill {
    inner: Rc<RefCell<Inner>>,
}

fn cg(c: [f64; 4]) -> objc2_core_foundation::CFRetained<CGColor> {
    CGColor::new_generic_rgb(c[0], c[1], c[2], c[3])
}

fn lerp4(a: [f64; 4], b: [f64; 4], t: f64) -> [f64; 4] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t, a[3] + (b[3] - a[3]) * t]
}

impl Pill {
    pub fn new(mtm: MainThreadMarker, config: UiConfig) -> Self {
        let win_w = capsule_width(config.pill_elements) + 2.0 * MARGIN;
        let win_h = PILL_H + 2.0 * MARGIN;
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(win_w, win_h));
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setFloatingPanel(true);
        panel.setBecomesKeyOnlyIfNeeded(true);
        panel.setHidesOnDeactivate(false);
        panel.setWorksWhenModal(true);
        panel.setLevel(NSStatusWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        panel.setIgnoresMouseEvents(true);
        panel.setOpaque(false);
        panel.setHasShadow(false); // the capsule layer draws its own shadow
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
        panel.setAlphaValue(0.0);

        let view = NSView::initWithFrame(NSView::alloc(mtm), rect);
        view.setWantsLayer(true);
        panel.setContentView(Some(&view));
        let root = view.layer().expect("layer-backed view has a layer");

        let scale = NSScreen::mainScreen(mtm).map(|s| s.backingScaleFactor()).unwrap_or(2.0);
        let capsule = CALayer::layer();
        capsule.setContentsScale(scale);
        capsule.setCornerRadius(PILL_H / 2.0);
        capsule.setBackgroundColor(Some(&cg(FILL)));
        capsule.setBorderWidth(1.0);
        capsule.setBorderColor(Some(&cg([1.0, 1.0, 1.0, 0.13])));
        capsule.setShadowColor(Some(&cg([0.0, 0.0, 0.0, 1.0])));
        capsule.setShadowOpacity(0.45);
        capsule.setShadowRadius(8.0);
        capsule.setShadowOffset(CGSize::new(0.0, -2.0));
        root.addSublayer(&capsule);

        let white = cg([1.0, 1.0, 1.0, 1.0]);
        let bars = (0..BARS)
            .map(|_| {
                let b = CALayer::layer();
                b.setContentsScale(scale);
                b.setBackgroundColor(Some(&white));
                b.setCornerRadius(BAR_W / 2.0);
                b.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(BAR_W, BAR_MIN_H)));
                capsule.addSublayer(&b);
                b
            })
            .collect();

        let title = text_layer(scale, 13.0, [1.0, 1.0, 1.0, 1.0]);
        let detail = text_layer(scale, 11.0, [0.83, 0.83, 0.85, 1.0]);
        capsule.addSublayer(&title);
        capsule.addSublayer(&detail);

        let inner = Rc::new_cyclic(|weak| {
            RefCell::new(Inner {
                mtm,
                panel,
                capsule,
                bars,
                title,
                detail,
                started: None,
                microphone: String::new(),
                has_content: false,
                hands_free: false,
                last_second: None,
                timer: None,
                anim: Animator::new(),
                last: Instant::now(),
                last_tint: 0.0,
                on_screen: false,
                config,
                active_config: config,
                last_placement: String::new(),
                weak: weak.clone(),
            })
        });
        Self { inner }
    }

    /// True while the pill is on screen (including fade-out).
    pub fn is_visible(&self) -> bool {
        self.inner.borrow().on_screen
    }

    /// Description of where the pill was last placed and why (strategy, AX rects, timing).
    pub fn last_placement(&self) -> String {
        self.inner.borrow().last_placement.clone()
    }

    /// Debug aid: render the pill's current frame (layers + window alpha) to a PNG at 3x, twice
    /// side by side over a light and a dark backdrop. Works without Screen Recording permission
    /// (used by `capcom pill-demo` with `CAPCOM_PILL_SNAPSHOTS=<dir>`).
    pub fn snapshot_png(&self, path: &std::path::Path) -> anyhow::Result<()> {
        use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
        use objc2_core_graphics::{CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImageAlphaInfo};
        use objc2::AllocAnyThread;
        use objc2_foundation::NSDictionary;
        let inner = self.inner.borrow();
        let Some(view) = inner.panel.contentView() else { anyhow::bail!("no content view") };
        let Some(root) = view.layer() else { anyhow::bail!("no root layer") };
        let (w, h, k) = (capsule_width(inner.active_config.pill_elements) + 2.0 * MARGIN, PILL_H + 2.0 * MARGIN, 3.0);
        let (pw, ph) = ((2.0 * w * k) as usize, (h * k) as usize);
        let cs = CGColorSpace::new_device_rgb();
        let ctx = unsafe {
            CGBitmapContextCreate(std::ptr::null_mut(), pw, ph, 8, 0, cs.as_deref(), CGImageAlphaInfo::PremultipliedLast.0)
        }
        .ok_or_else(|| anyhow::anyhow!("CGBitmapContextCreate failed"))?;
        let c = Some(&*ctx);
        CGContext::scale_ctm(c, k, k);
        CGContext::set_rgb_fill_color(c, 0.93, 0.93, 0.94, 1.0);
        CGContext::fill_rect(c, CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h)));
        CGContext::set_rgb_fill_color(c, 0.16, 0.18, 0.22, 1.0);
        CGContext::fill_rect(c, CGRect::new(CGPoint::new(w, 0.0), CGSize::new(w, h)));
        CGContext::set_alpha(c, inner.panel.alphaValue());
        root.renderInContext(&ctx);
        CGContext::translate_ctm(c, w, 0.0);
        root.renderInContext(&ctx);
        let img = CGBitmapContextCreateImage(c).ok_or_else(|| anyhow::anyhow!("CGBitmapContextCreateImage failed"))?;
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &img);
        let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
            .ok_or_else(|| anyhow::anyhow!("PNG encoding failed"))?;
        std::fs::write(path, data.to_vec())?;
        Ok(())
    }
}

fn text_layer(scale: f64, font_size: f64, color: [f64; 4]) -> Retained<CATextLayer> {
    let layer = CATextLayer::layer();
    layer.setContentsScale(scale);
    layer.setFontSize(font_size);
    layer.setForegroundColor(Some(&cg(color)));
    unsafe { layer.setTruncationMode(kCATruncationEnd) };
    layer
}

fn set_label(layer: &CATextLayer, label: &str) {
    // SAFETY: CATextLayer accepts NSString and retains its value.
    unsafe { layer.setString(Some(&NSString::from_str(label))) };
}

impl UiComponent for Pill {
    fn handle(&mut self, ev: &UiEvent) {
        let mut inner = self.inner.borrow_mut();
        let listening = matches!(ev, UiEvent::State(UiState::Listening));
        let reanchor = !inner.on_screen || listening;
        if reanchor {
            inner.active_config = inner.config;
        }
        match ev {
            UiEvent::Recording { microphone, started } => {
                inner.started = Some(*started);
                inner.microphone = microphone.as_deref().unwrap_or("Microphone").into();
                inner.hands_free = false;
                return;
            }
            UiEvent::HandsFree => {
                inner.hands_free = true;
                inner.last_second = None;
                inner.update_elapsed();
            }
            UiEvent::State(UiState::Listening) => {
                if inner.started.is_none() {
                    inner.started = Some(Instant::now());
                    inner.microphone = "Microphone".into();
                }
                inner.last_second = None;
                inner.update_elapsed();
            }
            UiEvent::State(UiState::Processing) => inner.set_status("Transcribing", ""),
            UiEvent::TranscriptionRetry => inner.set_status("Retrying transcription", "Reconnecting to server"),
            UiEvent::State(UiState::Done) => inner.set_status("Transcript ready", ""),
            UiEvent::State(UiState::Cancelled) => inner.set_status("Recording discarded", ""),
            UiEvent::State(UiState::Idle) => {
                inner.started = None;
                inner.hands_free = false;
            }
            UiEvent::Error(msg) => {
                tracing::debug!("pill error flash: {msg}");
                inner.set_status("Dictation error", "Details in menu bar");
            }
            UiEvent::ConfigChanged(cfg) => {
                inner.config = cfg.ui;
                return;
            }
            _ => {}
        }
        if inner.anim.event(ev) {
            inner.ensure_shown(reanchor);
        }
    }
}

impl Inner {
    fn set_status(&mut self, title: &str, detail: &str) {
        self.started = None;
        self.hands_free = false;
        let elements = self.active_config.pill_elements;
        self.has_content = self.set_labels(if elements.status { title } else { "" }, if elements.detail { detail } else { "" });
    }

    fn update_elapsed(&mut self) {
        let Some(started) = self.started else { return };
        let elements = self.active_config.pill_elements;
        let seconds = if elements.elapsed_time { started.elapsed().as_secs() } else { 0 };
        if self.last_second == Some(seconds) {
            return;
        }
        self.last_second = Some(seconds);
        let mode = if elements.hands_free && self.hands_free {
            "Hands-free"
        } else if elements.status {
            "Recording"
        } else {
            ""
        };
        let clock;
        let title = if elements.elapsed_time {
            let sep = if mode.is_empty() { "" } else { "  " };
            clock = format!("{mode}{sep}{}:{:02}", seconds / 60, seconds % 60);
            &clock
        } else {
            mode
        };
        self.has_content = self.set_labels(title, if elements.microphone { &self.microphone } else { "" });
    }

    fn set_labels(&self, title: &str, detail: &str) -> bool {
        let elements = self.active_config.pill_elements;
        let single = title.is_empty() || detail.is_empty();
        let alignment = if elements.waveform { unsafe { kCAAlignmentLeft } } else { unsafe { kCAAlignmentCenter } };
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.title.setAlignmentMode(alignment);
        self.detail.setAlignmentMode(alignment);
        for (layer, text, y) in [(&self.title, title, 28.0), (&self.detail, detail, 10.0)] {
            set_label(layer, text);
            layer.setHidden(text.is_empty());
            let y = if single { (PILL_H - 16.0) / 2.0 } else { y };
            layer.setFrame(CGRect::new(CGPoint::new(PADDING, y), CGSize::new(text_width(elements), 16.0)));
        }
        CATransaction::commit();
        elements.waveform || !title.is_empty() || !detail.is_empty()
    }

    fn ensure_shown(&mut self, reanchor: bool) {
        let elements = self.active_config.pill_elements;
        if !elements.waveform && text_width(elements) == 0.0 {
            self.hide();
            self.anim = Animator::new();
            return;
        }
        if reanchor {
            self.place();
            self.last = Instant::now();
            let f = self.anim.tick(0.0);
            self.apply(&f);
        }
        if !self.on_screen {
            self.panel.orderFrontRegardless();
            self.on_screen = true;
        }
        if self.timer.is_none() {
            let weak = self.weak.clone();
            let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
                if let Some(rc) = weak.upgrade() {
                    // `try_borrow_mut`: never re-enter if a handler is mid-update.
                    if let Ok(mut inner) = rc.try_borrow_mut() {
                        inner.frame();
                    }
                }
            });
            // SAFETY: the timer is added to the *main* run loop and only ever fires on the main
            // thread, the same thread that owns the Rc captured by the block.
            let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(1.0 / FPS, true, &block) };
            unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
            self.timer = Some(timer);
        }
    }

    /// Anchor to the caret / focused field / window (or the screen under the mouse), once per show.
    fn place(&mut self) {
        let (screens, geoms) = screen_geoms(self.mtm);
        let elements = self.active_config.pill_elements;
        let width = capsule_width(elements);
        let (p, desc) = compute_placement(&geoms, self.active_config, None);
        let Some(p) = p else { return };
        let (win_w, win_h) = (width + 2.0 * MARGIN, PILL_H + 2.0 * MARGIN);
        self.panel.setFrame_display(NSRect::new(window_origin(&p), NSSize::new(win_w, win_h)), false);
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, PILL_H));
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.capsule.setBounds(bounds);
        self.capsule.setPosition(CGPoint::new(win_w / 2.0, win_h / 2.0));
        let radius = PILL_H / 2.0;
        let shadow = unsafe { CGPath::with_rounded_rect(bounds, radius, radius, std::ptr::null()) };
        self.capsule.setShadowPath(Some(&shadow));
        let x0 = width - PADDING - METER_W + BAR_W / 2.0;
        for (i, bar) in self.bars.iter().enumerate() {
            bar.setHidden(!elements.waveform);
            bar.setPosition(CGPoint::new(x0 + i as f64 * (BAR_W + BAR_GAP), PILL_H / 2.0));
        }
        CATransaction::commit();
        tracing::debug!("pill placed: {desc}");
        self.last_placement = desc;
        if let Some(screen) = screens.get(p.screen) {
            let scale = screen.backingScaleFactor();
            self.capsule.setContentsScale(scale);
            self.title.setContentsScale(scale);
            self.detail.setContentsScale(scale);
            for b in &self.bars {
                b.setContentsScale(scale);
            }
        }
    }

    fn frame(&mut self) {
        self.update_elapsed();
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let f = self.anim.tick(dt);
        self.apply(&f);
        if !f.visible {
            self.hide();
        }
    }

    fn hide(&mut self) {
        if self.on_screen {
            self.panel.orderOut(None);
            self.on_screen = false;
        }
        if let Some(t) = self.timer.take() {
            t.invalidate();
        }
    }

    fn apply(&mut self, f: &Frame) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for ((b, &h), &o) in self.bars.iter().zip(f.heights.iter()).zip(f.opacity.iter()) {
            b.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(BAR_W, h as CGFloat)));
            b.setOpacity(o);
        }
        let s = f.scale as CGFloat;
        self.capsule.setTransform(CATransform3D::new_scale(s, s, 1.0));
        if (f.tint - self.last_tint).abs() > 1e-3 {
            self.capsule.setBackgroundColor(Some(&cg(lerp4(FILL, FILL_ERR, f.tint as f64))));
            self.last_tint = f.tint;
        }
        CATransaction::commit();
        self.panel.setAlphaValue(if self.has_content { f.alpha as CGFloat } else { 0.0 });
    }
}

/// `NSScreen.screens` (primary first) and their geometry.
pub fn screen_geoms(mtm: MainThreadMarker) -> (Vec<Retained<NSScreen>>, Vec<ScreenGeom>) {
    let screens: Vec<_> = NSScreen::screens(mtm).iter().collect();
    let r = |f: NSRect| placement::Rect::new(f.origin.x, f.origin.y, f.size.width, f.size.height);
    let geoms = screens.iter().map(|s| ScreenGeom { frame: r(s.frame()), visible: r(s.visibleFrame()) }).collect();
    (screens, geoms)
}

/// Run the anchor lookup (unless screen-bottom mode is selected) and the placement geometry.
/// Returns the placement and a one-line description for logs / `anchor-probe`.
/// `target`: probe this pid instead of the focused app (debugging).
pub fn compute_placement(geoms: &[ScreenGeom], config: UiConfig, target: Option<i32>) -> (Option<Placement>, String) {
    let mouse = NSEvent::mouseLocation();
    let mut desc = String::new();
    let anchor = match config.pill_position {
        PillPosition::Bottom => {
            desc.push_str("strategy=screen (pill_position=bottom)");
            None
        }
        PillPosition::Caret | PillPosition::Adaptive => {
            let rep = anchor::find_anchor_for(geoms, target);
            desc = rep.to_string();
            if config.pill_position == PillPosition::Adaptive {
                rep.adaptive_anchor()
            } else {
                rep.anchor
            }
        }
    };
    let width = capsule_width(config.pill_elements);
    if config.pill_position == PillPosition::Adaptive {
        desc.push_str(&format!("; adaptive anchor={}", anchor.map(|a| a.strategy()).unwrap_or("screen")));
    }
    let mut p = anchor.and_then(|a| placement::place(a, geoms, width, PILL_H));
    if p.is_none() {
        p = placement::place(Anchor::Mouse(mouse.x, mouse.y), geoms, width, PILL_H);
    }
    if let Some(p) = &p {
        let c = p.capsule;
        desc.push_str(&format!(
            " -> pill[cocoa]=({:.0},{:.0} {:.0}x{:.0}) {:?} on screen {}",
            c.x, c.y, c.w, c.h, p.side, p.screen
        ));
    }
    (p, desc)
}

/// Panel origin for a capsule placement (the window has a shadow margin around the capsule).
fn window_origin(p: &Placement) -> NSPoint {
    NSPoint::new((p.capsule.x - MARGIN).round(), (p.capsule.y - MARGIN).round())
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(t) = self.timer.take() {
            t.invalidate();
        }
        self.panel.orderOut(None);
    }
}
