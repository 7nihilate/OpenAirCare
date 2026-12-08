//! OpenAirCare: an egui desktop UI over `airpods-link`.
//!
//! UI -> session: `SessionHandle::send(Command)`.
//! Session -> UI: the session thread (and the other background threads) put
//! an [`AppEvent`] on a channel and ask egui for a repaint; `App::logic`
//! drains the channel before every frame.
//!
//! The window is drawn with eframe's OpenGL (glow) renderer, which needs
//! only OpenGL 2.0 / OpenGL ES 2.0. egui repaints on input and on request,
//! not continuously, so the app idles at no CPU cost.

mod audio;
mod hearing_test;
mod settings;
mod setup;
mod tone;

use std::ops::RangeInclusive;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airpods_link::session::{Command, ConnectionState, SessionEvent, SessionHandle, SetupEvent, Snapshot};
use airpods_link::{DeviceEntry, HostStatus, Transport};
use airpods_proto::hearing::{Adjustments, Audiogram, BANDS_HZ, DB_HL_MAX, DB_HL_MIN};
use airpods_proto::model;
use airpods_proto::ListeningMode;
use eframe::egui;

use crate::audio::AudioOut;
use crate::hearing_test::{Presentation, TestRunner};
use crate::settings::Settings;
use crate::setup::{SetupAction, SetupDone};
use crate::tone::{db_hl_to_amp, Ear, ToneShared, BURST_SECS};

/// Apple's own UI stops here. Anything above is written to the buds only
/// after the user confirms the warning dialog.
const SAFE_AMP_MAX: f32 = 1.0;

const MAX_LOG_LINES: usize = 14;

/// Hearing test timing (seconds). The silence before a burst is random in
/// `PRE_DELAY_MIN..PRE_DELAY_MIN + PRE_DELAY_SPREAD` so the user cannot
/// anticipate it; a response is accepted during the burst and for
/// `RESPONSE_WINDOW` after it.
const PRE_DELAY_MIN: f64 = 1.0;
const PRE_DELAY_SPREAD: f64 = 1.5;
const RESPONSE_WINDOW: f64 = 1.5;
/// Presses during the silence before a tone; above this the user is warned.
const FALSE_PRESS_WARN: u32 = 5;

const BACKGROUND: egui::Color32 = egui::Color32::from_rgb(0x14, 0x14, 0x14);
const TEXT: egui::Color32 = egui::Color32::from_gray(0xF0);
const WARNING: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xB0, 0x20);
const WARNING_FILL: egui::Color32 = egui::Color32::from_rgb(0x3A, 0x2A, 0x10);
const DANGER: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x50, 0x50);
const DANGER_FILL: egui::Color32 = egui::Color32::from_rgb(0x3A, 0x10, 0x10);

/// Width of the band-name column on the Audiogram tab and in manual mode.
const BAND_WIDTH: f32 = 58.0;
const DB_FIELD_WIDTH: f32 = 100.0;
const BAND_LABELS: [&str; 8] = ["250 Hz", "500 Hz", "1 kHz", "2 kHz", "3 kHz", "4 kHz", "6 kHz", "8 kHz"];

fn main() -> eframe::Result {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OpenAirCare")
            .with_app_id("openaircare")
            .with_inner_size([600.0, 820.0])
            // Small enough for the little screens people attach to a Raspberry Pi.
            .with_min_inner_size([320.0, 240.0]),
        ..Default::default()
    };
    eframe::run_native(
        "OpenAirCare",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx, make_transport(), Settings::load())))),
    )
}

/// Everything the background threads tell the UI.
enum AppEvent {
    Session(SessionEvent),
    /// Result of a `setup.sh` action.
    SetupDone(SetupDone),
    /// The sound server's default sink, see [`audio::default_sink`].
    Sink(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Setup,
    Status,
    Hearing,
    Test,
    Audiogram,
    Adjust,
}

impl Tab {
    const ALL: [(Tab, &'static str); 6] = [
        (Tab::Setup, "Setup"),
        (Tab::Status, "Status"),
        (Tab::Hearing, "Hearing Health"),
        (Tab::Test, "Hearing Test"),
        (Tab::Audiogram, "Audiogram"),
        (Tab::Adjust, "Adjustments"),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TestPhase {
    #[default]
    Idle,
    /// Silence before the burst.
    PreDelay,
    /// The burst is playing.
    Playing,
    /// Burst over, still accepting a response.
    Window,
}

/// The hearing test's audio output. Open only while the Hearing Test tab
/// needs it (see `audio.rs`).
enum AudioState {
    Closed,
    Open(AudioOut),
    /// Why there is no output, worded for the user.
    Failed(String),
}

struct App {
    ctx: egui::Context,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    session: SessionHandle,
    snap: Option<Snapshot>,
    logs: Vec<String>,
    settings: Settings,
    tab: Tab,
    /// The first-launch disclaimer covers the window.
    disclaimer_open: bool,
    /// The user pressed Quit on the disclaimer: leave the disk untouched.
    declined: bool,

    // ---- status ----
    mac_input: String,
    /// Controls that mirror the buds: set on every snapshot, and by the
    /// user's click until the next snapshot confirms it.
    auto_reconnect: bool,
    listening_mode: Option<ListeningMode>,
    hearing_aid: bool,
    gain_swipe: bool,

    // ---- audiogram ----
    ag_left: [String; 8],
    ag_right: [String; 8],
    /// The user edited audiogram fields since the last device sync.
    audiogram_dirty: bool,
    ag_status: String,

    // ---- adjustments ----
    adj: Adjustments,
    own_voice: f32,
    /// An adjustment slider is held down this frame: snapshots must not move it.
    adj_held: bool,
    /// The user confirmed the warning and may boost above [`SAFE_AMP_MAX`].
    /// Re-armed once the amplification drops back to the safe range.
    amp_boost_confirmed: bool,
    /// The slider sits above [`SAFE_AMP_MAX`] without confirmation: the buds
    /// are held at the safe value and the slider is not overwritten from the
    /// device snapshot until the user answers the dialog.
    amp_boost_pending: bool,
    amp_warn_open: bool,

    // ---- hearing test ----
    /// Handle to the tone generator on the audio thread.
    tone: ToneShared,
    audio: AudioState,
    /// The sound server's default sink, when it could be asked.
    sink: Option<String>,
    /// User correction (dB) on top of the estimated dB HL -> dBFS table.
    offset_db: f32,
    /// Hearing test in progress, if any.
    test: Option<TestRunner>,
    test_phase: TestPhase,
    /// When the current phase ends.
    test_deadline: Option<Instant>,
    /// Presses while no tone was playing, this run.
    false_presses: u32,
    /// Finished run waiting to be copied into the Audiogram tab.
    test_result: Option<(Audiogram, Vec<String>)>,
    test_result_text: String,
    ht_warn_open: bool,
    /// Listening mode and Hearing Health state to put back when the
    /// automatic test or manual mode ends.
    buds_restore: Option<(Option<ListeningMode>, Option<bool>)>,
    /// The manual (slider) sub-page is shown instead of the automatic test.
    manual_mode: bool,
    /// Manual-mode levels in dB HL: `[left, right]` by band.
    manual_db: [[f32; 8]; 2],
    /// Manual-mode slider currently held down, so its tone is playing.
    manual_playing: Option<(Ear, usize)>,
    /// xorshift state for the pre-tone delay (no `rand` dependency).
    rng: u64,

    // ---- setup ----
    /// Latest answer to `Command::CheckSetup`.
    host: Option<HostStatus>,
    /// The Setup tab was offered (or found unnecessary) once this launch.
    setup_tab_decided: bool,
    /// A password-prompt action (`setup::spawn`) is running.
    setup_busy: bool,
    scanning: bool,
    pairing: bool,
    /// Scan results, one "Pair" button each.
    found: Vec<DeviceEntry>,
    /// The Apple identity was just set while AirPods were already paired:
    /// they still hold the old identity and need pairing again.
    repair_hint: bool,
    setup_msg: String,
    pair_status: String,
}

fn make_transport() -> Arc<dyn Transport> {
    #[cfg(feature = "mock")]
    {
        log::info!("using the mock AirPods transport");
        let mock = airpods_link::mock::MockTransport::new();
        // Start like a computer that was never set up, to exercise the Setup tab.
        if std::env::var_os("OPENAIRCARE_MOCK_FRESH").is_some() {
            let mut st = mock.state.lock().unwrap();
            st.paired = false;
            st.apple_identity = false;
        }
        return Arc::new(mock);
    }
    #[allow(unreachable_code)]
    airpods_link::default_transport()
        .expect("no Bluetooth transport on this platform; build with `--features mock` for development")
}

fn apply_style(ctx: &egui::Context) {
    use egui::{FontId, TextStyle};
    // One fixed look, whatever the desktop's light/dark preference.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        for (text_style, font) in style.text_styles.iter_mut() {
            *font = match text_style {
                TextStyle::Heading => FontId::proportional(20.0),
                TextStyle::Monospace => FontId::monospace(14.0),
                TextStyle::Small => FontId::proportional(12.0),
                _ => FontId::proportional(15.0),
            };
        }
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        // Rows as tall as a button: easier to hit on a touchscreen, and a
        // label lines up with the field or slider beside it.
        style.spacing.interact_size.y = 30.0;
        // egui's dark theme draws text in mid grey; this app is mostly text.
        let visuals = &mut style.visuals;
        visuals.panel_fill = BACKGROUND;
        visuals.widgets.noninteractive.fg_stroke.color = TEXT;
        visuals.widgets.inactive.fg_stroke.color = TEXT;
        visuals.warn_fg_color = WARNING;
    });
}

impl App {
    fn new(ctx: &egui::Context, transport: Arc<dyn Transport>, settings: Settings) -> Self {
        apply_style(ctx);
        let (tx, rx) = mpsc::channel();

        let emit: airpods_link::session::Emit = {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            Arc::new(move |e: SessionEvent| {
                let _ = tx.send(AppEvent::Session(e));
                ctx.request_repaint();
            })
        };
        let session = airpods_link::session::spawn(transport, emit);
        if let Some(auto) = settings.auto_reconnect {
            session.send(Command::SetAutoReconnect(auto));
        }
        session.send(Command::CheckSetup);
        // First launch: nothing talks to the buds until the disclaimer is
        // acknowledged. The dialog cannot be dismissed and covers the UI.
        let accepted = settings.disclaimer_accepted == Some(true);
        if accepted {
            session.send(Command::Connect(settings.device_mac.clone()));
        }

        let mut app = Self {
            ctx: ctx.clone(),
            tx,
            rx,
            session,
            snap: None,
            logs: Vec::new(),
            tab: Tab::Status,
            disclaimer_open: !accepted,
            declined: false,
            mac_input: settings.device_mac.clone().unwrap_or_default(),
            auto_reconnect: settings.auto_reconnect.unwrap_or(true),
            listening_mode: None,
            hearing_aid: false,
            gain_swipe: false,
            ag_left: Default::default(),
            ag_right: Default::default(),
            audiogram_dirty: false,
            ag_status: String::new(),
            adj: Adjustments::RESET,
            own_voice: 0.0,
            adj_held: false,
            amp_boost_confirmed: false,
            amp_boost_pending: false,
            amp_warn_open: false,
            tone: ToneShared::default(),
            audio: AudioState::Closed,
            sink: None,
            offset_db: settings.hearing_test_offset_db.unwrap_or(0.0),
            test: None,
            test_phase: TestPhase::Idle,
            test_deadline: None,
            false_presses: 0,
            test_result: None,
            test_result_text: String::new(),
            ht_warn_open: false,
            buds_restore: None,
            manual_mode: false,
            manual_db: [[0.0; 8]; 2],
            manual_playing: None,
            rng: 0,
            host: None,
            setup_tab_decided: false,
            setup_busy: false,
            scanning: false,
            pairing: false,
            found: Vec::new(),
            repair_hint: false,
            setup_msg: String::new(),
            pair_status: String::new(),
            settings,
        };
        if let Some(ag) = app.settings.audiogram {
            app.audiogram_to_ui(&ag);
        }
        app.push_log("started".into());
        app
    }

    fn send(&self, cmd: Command) {
        self.session.send(cmd);
    }

    fn push_log(&mut self, line: String) {
        self.logs.push(line);
        if self.logs.len() > MAX_LOG_LINES {
            let drop = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(..drop);
        }
    }

    fn connected(&self) -> bool {
        matches!(self.snap.as_ref().map(|s| &s.state), Some(ConnectionState::Connected))
    }

    fn mac_from_input(&self) -> Option<String> {
        let t = self.mac_input.trim().to_uppercase();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    }

    // ---- background events ----

    fn drain_events(&mut self) {
        let mut got_snapshot = false;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                AppEvent::Session(SessionEvent::Snapshot(s)) => {
                    self.snap = Some(s);
                    got_snapshot = true;
                }
                AppEvent::Session(SessionEvent::Log(line)) => self.push_log(line),
                AppEvent::Session(SessionEvent::Setup(ev)) => self.on_setup_event(ev),
                AppEvent::SetupDone(done) => self.on_setup_done(done),
                AppEvent::Sink(sink) => self.sink = sink,
            }
        }
        if got_snapshot {
            self.sync_from_snapshot();
        }
    }

    /// Copy the device's values from the latest snapshot into the controls.
    fn sync_from_snapshot(&mut self) {
        let Some(snap) = self.snap.clone() else { return };
        self.listening_mode = snap.listening_mode;
        self.hearing_aid = snap.hearing_aid_enabled.unwrap_or(false);
        self.gain_swipe = snap.gain_swipe.unwrap_or(false);
        self.auto_reconnect = snap.auto_reconnect;
        if let Some(d) = snap.data {
            // A slider under the pointer follows the pointer, not an echo of
            // a value it sent a moment ago.
            if !self.adj_held {
                let amplification = self.adj.amplification;
                self.adj = d.adjustments();
                if self.amp_boost_pending {
                    self.adj.amplification = amplification;
                }
                self.own_voice = d.own_voice_amplification;
            }
            if !self.audiogram_dirty {
                self.audiogram_to_ui(&d.audiogram());
            }
        }
    }

    // ---- audiogram ----

    fn audiogram_from_ui(&self) -> Result<Audiogram, String> {
        let mut ag = Audiogram::default();
        for i in 0..8 {
            ag.left[i] = parse_db(&self.ag_left[i]).map_err(|e| format!("left {} Hz: {e}", BANDS_HZ[i]))?;
            ag.right[i] = parse_db(&self.ag_right[i]).map_err(|e| format!("right {} Hz: {e}", BANDS_HZ[i]))?;
        }
        Ok(ag)
    }

    fn audiogram_to_ui(&mut self, ag: &Audiogram) {
        for i in 0..8 {
            self.ag_left[i] = format_db(ag.left[i]);
            self.ag_right[i] = format_db(ag.right[i]);
        }
        self.audiogram_dirty = false;
    }

    /// Put `ag` into the Audiogram tab's fields (marked unsaved, so the
    /// next device snapshot does not overwrite them) and switch to that tab.
    fn show_audiogram_in_tab(&mut self, ag: &Audiogram, status: &str) {
        self.audiogram_to_ui(ag);
        self.audiogram_dirty = true;
        self.ag_status = status.to_string();
        self.tab = Tab::Audiogram;
    }

    // ---- adjustments ----

    /// Inline warning under the amplification slider whenever it is above
    /// Apple's maximum (pending or confirmed).
    fn amp_warning(&self) -> String {
        let amp = self.adj.amplification;
        if amp <= SAFE_AMP_MAX {
            String::new()
        } else if self.amp_boost_pending {
            format!(
                "Warning: {amp:.2} is above Apple's maximum of {SAFE_AMP_MAX:.2}. The AirPods are held at {SAFE_AMP_MAX:.2} until you confirm.",
            )
        } else {
            format!(
                "Warning: {amp:.2} is above Apple's maximum of {SAFE_AMP_MAX:.2} and above safe listening limits. This could damage your hearing and/or the AirPods.",
            )
        }
    }

    /// Write the adjustments on screen to the buds, holding the
    /// amplification at [`SAFE_AMP_MAX`] until a higher value is confirmed.
    fn apply_adjustments(&mut self) {
        let mut adj = self.adj;
        if adj.amplification > SAFE_AMP_MAX {
            if !self.amp_boost_confirmed {
                self.amp_boost_pending = true;
                adj.amplification = SAFE_AMP_MAX;
            }
        } else {
            // Back in the safe range: ask again the next time the user goes above it.
            self.amp_boost_pending = false;
            self.amp_boost_confirmed = false;
        }
        self.settings.adjustments = Some(adj);
        self.send(Command::SetAdjustments(adj));
    }

    // ---- hearing test ----

    fn rand_unit(&mut self) -> f64 {
        if self.rng == 0 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9E37_79B9_7F4A_7C15);
            self.rng = nanos | 1;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 11) as f64 / (1u64 << 53) as f64
    }

    fn test_running(&self) -> bool {
        self.test.is_some()
    }

    fn audio_ready(&self) -> bool {
        matches!(self.audio, AudioState::Open(_))
    }

    /// Open the output stream and ask the sound server where it plays.
    fn open_audio(&mut self) {
        let ctx = self.ctx.clone();
        self.audio = match AudioOut::open(self.tone.clone(), move || ctx.request_repaint()) {
            Ok(out) => AudioState::Open(out),
            Err(e) => {
                log::warn!("no audio output: {e}");
                AudioState::Failed(e)
            }
        };
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let spawned = std::thread::Builder::new().name("openaircare-sink".into()).spawn(move || {
            let _ = tx.send(AppEvent::Sink(audio::default_sink()));
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            log::warn!("cannot start the audio check thread: {e}");
        }
    }

    /// Keep the output stream open exactly while the Hearing Test tab, a
    /// running test or manual mode needs it, and notice when it breaks.
    fn tick_audio(&mut self) {
        let wanted = self.tab == Tab::Test || self.test_running() || self.manual_mode;
        let lost = matches!(&self.audio, AudioState::Open(out) if out.failed());
        if lost {
            self.audio = AudioState::Failed("the audio device was lost".into());
            if self.test_running() {
                self.end_test();
                self.push_log("hearing test stopped: audio output lost".into());
            } else {
                self.tone.stop();
                self.manual_playing = None;
            }
        } else if wanted && matches!(self.audio, AudioState::Closed) {
            self.open_audio();
        } else if !wanted && !matches!(self.audio, AudioState::Closed) {
            self.tone.stop();
            self.audio = AudioState::Closed;
        }
    }

    fn audio_text(&self) -> String {
        const NOT_AIRPODS: &str = "not the AirPods: select them as the Bluetooth audio sink first";
        match &self.audio {
            AudioState::Closed => "Audio output: checking...".to_string(),
            AudioState::Failed(e) => format!("Audio output: {e}"),
            AudioState::Open(out) if out.is_airpods => format!("Audio output: {}", out.name),
            AudioState::Open(out) => match &self.sink {
                Some(sink) if audio::mentions_airpods(sink) => format!("Audio output: {sink}"),
                Some(sink) => format!("Audio output: {sink} ({NOT_AIRPODS})"),
                None => format!(
                    "Audio output: {} (the system's default output; make sure that is the AirPods)",
                    out.name
                ),
            },
        }
    }

    /// Isolate the tones: ANC on, Hearing Health off. The previous state is
    /// kept for `restore_buds`; a second call while isolated is a no-op so
    /// the isolated state is never mistaken for the original.
    fn isolate_buds(&mut self) {
        if self.buds_restore.is_some() {
            return;
        }
        if let Some(snap) = &self.snap {
            if matches!(snap.state, ConnectionState::Connected) {
                self.buds_restore = Some((snap.listening_mode, snap.hearing_aid_enabled));
                self.send(Command::SetListeningMode(ListeningMode::NoiseCancellation));
                if snap.hearing_aid_enabled == Some(true) {
                    self.send(Command::SetHearingAid(false));
                }
            }
        }
    }

    fn restore_buds(&mut self) {
        if let Some((mode, ha)) = self.buds_restore.take() {
            if let Some(m) = mode {
                self.send(Command::SetListeningMode(m));
            }
            if ha == Some(true) {
                self.send(Command::SetHearingAid(true));
            }
            self.push_log("hearing test: restored listening mode / Hearing Health".into());
        }
    }

    fn begin_test(&mut self) {
        if self.test_running() || self.manual_mode {
            return;
        }
        self.isolate_buds();
        self.test = Some(TestRunner::new());
        self.false_presses = 0;
        self.test_result = None;
        self.test_result_text.clear();
        self.push_log("hearing test started".into());
        self.next_trial();
    }

    /// End the current phase `secs` from now. egui sleeps until there is
    /// input, so it is asked to wake up for the deadline.
    fn set_test_timeout(&mut self, secs: f64) {
        let wait = Duration::from_secs_f64(secs);
        self.test_deadline = Some(Instant::now() + wait);
        self.ctx.request_repaint_after(wait);
    }

    /// Schedule the next presentation (or finish). Also restarts the
    /// current one after a false press.
    fn next_trial(&mut self) {
        self.test_deadline = None;
        let done = self.test.as_ref().map(|t| t.is_done()).unwrap_or(true);
        if done {
            self.finish_test();
            return;
        }
        self.test_phase = TestPhase::PreDelay;
        let delay = PRE_DELAY_MIN + PRE_DELAY_SPREAD * self.rand_unit();
        self.set_test_timeout(delay);
    }

    fn current_presentation(&self) -> Option<Presentation> {
        self.test.as_ref().and_then(|t| t.current())
    }

    /// Advance the test when the current phase's deadline has passed.
    fn tick_test(&mut self) {
        let Some(deadline) = self.test_deadline else { return };
        let now = Instant::now();
        if now >= deadline {
            self.test_deadline = None;
            self.on_test_timer();
        }
        // A repaint for another reason drops the earlier wake-up request.
        if let Some(deadline) = self.test_deadline {
            self.ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn on_test_timer(&mut self) {
        match self.test_phase {
            TestPhase::Idle => {}
            TestPhase::PreDelay => {
                let Some(p) = self.current_presentation() else {
                    self.finish_test();
                    return;
                };
                let amp = db_hl_to_amp(p.band, p.db_hl, self.offset_db);
                self.tone.play(p.freq_hz(), amp, p.ear);
                self.test_phase = TestPhase::Playing;
                self.set_test_timeout(BURST_SECS as f64);
            }
            TestPhase::Playing => {
                self.tone.stop();
                self.test_phase = TestPhase::Window;
                self.set_test_timeout(RESPONSE_WINDOW);
            }
            TestPhase::Window => {
                if let Some(t) = &mut self.test {
                    t.respond(false);
                }
                self.next_trial();
            }
        }
    }

    fn heard_pressed(&mut self) {
        match self.test_phase {
            TestPhase::Idle => {}
            TestPhase::PreDelay => {
                // Nothing was playing: count it and re-randomise the delay.
                self.false_presses += 1;
                self.next_trial();
            }
            TestPhase::Playing | TestPhase::Window => {
                self.tone.stop();
                if let Some(t) = &mut self.test {
                    t.respond(true);
                }
                self.next_trial();
            }
        }
    }

    fn finish_test(&mut self) {
        let res = self.test.as_ref().and_then(|t| t.result());
        self.end_test();
        if let Some((ag, notes)) = &res {
            let mut text = String::from("Result (dB HL, approximate)\n");
            for (i, hz) in BANDS_HZ.iter().enumerate() {
                text.push_str(&format!("{hz:>5} Hz    L {:>3}    R {:>3}\n", format_db(ag.left[i]), format_db(ag.right[i])));
            }
            if self.false_presses > 0 {
                text.push_str(&format!("\n{} press(es) while no tone was playing.", self.false_presses));
            }
            for n in notes {
                text.push('\n');
                text.push_str(n);
            }
            self.test_result_text = text;
            self.push_log("hearing test finished".into());
        }
        self.test_result = res;
    }

    /// Stop everything and put the buds back; used by Stop, finish, an
    /// audio-device loss and shutdown.
    fn end_test(&mut self) {
        self.tone.stop();
        self.test_deadline = None;
        self.test_phase = TestPhase::Idle;
        self.test = None;
        self.manual_playing = None;
        self.restore_buds();
    }

    /// Show or hide the manual (slider) sub-page. The buds are isolated
    /// while it is shown, like during the automatic test.
    fn set_manual_mode(&mut self, on: bool) {
        if on && self.test_running() {
            self.push_log("stop the running test before switching to manual mode".into());
            return;
        }
        self.tone.stop();
        self.manual_playing = None;
        self.manual_mode = on;
        if on {
            self.isolate_buds();
            self.push_log("manual hearing test mode on".into());
        } else {
            if !self.test_running() {
                self.restore_buds();
            }
            self.push_log("manual hearing test mode off".into());
        }
    }

    /// Audiogram from the 16 manual sliders, clamped to the AirPods' range
    /// (the sliders go down to -10 dB HL).
    fn manual_audiogram(&self) -> Audiogram {
        Audiogram {
            left: self.manual_db[0].map(|v| v.clamp(DB_HL_MIN, DB_HL_MAX)),
            right: self.manual_db[1].map(|v| v.clamp(DB_HL_MIN, DB_HL_MAX)),
        }
    }

    /// One manual-mode slider: hold to play that band in that ear, release
    /// to stop.
    fn manual_slider(&mut self, ui: &mut egui::Ui, ear: Ear, band: usize) {
        let side = if ear == Ear::Left { 0 } else { 1 };
        let response = ui
            .horizontal(|ui| {
                fixed_label(ui, BAND_WIDTH, &format!("{} Hz", BANDS_HZ[band]));
                // Room for the value box, and for the scroll bar at the window's edge.
                ui.spacing_mut().slider_width = (ui.available_width() - 68.0).max(48.0);
                ui.add(egui::Slider::new(&mut self.manual_db[side][band], -10.0..=80.0).step_by(5.0).fixed_decimals(0))
            })
            .inner;
        let freq = BANDS_HZ[band] as f32;
        let amp = db_hl_to_amp(band, self.manual_db[side][band], self.offset_db);
        let held = response.is_pointer_button_down_on() || response.dragged();
        let this = Some((ear, band));
        if held {
            if self.manual_playing != this {
                self.tone.play_looping(freq, amp, ear);
                self.manual_playing = this;
            } else if response.changed() {
                self.tone.set_amp(amp);
            }
        } else if self.manual_playing == this {
            self.tone.stop();
            self.manual_playing = None;
        } else if response.changed() {
            // Typed or keyboard-stepped value: one burst so it can be checked.
            self.tone.play(freq, amp, ear);
        }
    }

    // ---- setup ----

    /// Open the Setup tab once per launch when something on it is still
    /// to do. Waits for the disclaimer, which covers the window until then.
    fn maybe_open_setup(&mut self) {
        if self.setup_tab_decided || self.settings.disclaimer_accepted != Some(true) {
            return;
        }
        let Some(host) = &self.host else { return };
        self.setup_tab_decided = true;
        if !host.ready() {
            self.tab = Tab::Setup;
        }
    }

    /// Start a `setup.sh` action; the result comes back as an [`AppEvent::SetupDone`].
    fn run_setup_action(&mut self, action: SetupAction) {
        self.setup_busy = true;
        self.setup_msg = match action {
            SetupAction::DesktopEntry => "Adding OpenAirCare to the app menu...",
            _ => "Waiting for your password...",
        }
        .to_string();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        setup::spawn(action, move |done| {
            let _ = tx.send(AppEvent::SetupDone(done));
            ctx.request_repaint();
        });
    }

    fn on_setup_done(&mut self, done: SetupDone) {
        self.setup_busy = false;
        let text = match (done.action, done.result) {
            (SetupAction::Apply { grant_access }, Ok(())) => {
                let was_apple = self.host.as_ref().map(|h| h.apple_identity).unwrap_or(false);
                let has_paired = self.host.as_ref().map(|h| !h.paired_airpods.is_empty()).unwrap_or(false);
                self.repair_hint = !was_apple && has_paired;
                self.send(Command::CheckSetup);
                if grant_access {
                    "Bluetooth is set up. Close OpenAirCare and open it again so it can use Bluetooth.".to_string()
                } else {
                    "Bluetooth is set up.".to_string()
                }
            }
            (SetupAction::Undo, Ok(())) => {
                self.repair_hint = false;
                self.send(Command::CheckSetup);
                "Bluetooth is back to how it was before setup. Pair the AirPods again if they stop connecting.".to_string()
            }
            (SetupAction::DesktopEntry, Ok(())) => "OpenAirCare is in the app menu.".to_string(),
            (_, Err(e)) => e,
        };
        self.push_log(format!("setup: {}", text.lines().next().unwrap_or_default()));
        self.setup_msg = text;
    }

    fn on_setup_event(&mut self, ev: SetupEvent) {
        match ev {
            SetupEvent::Status(host) => {
                if host.paired_airpods.is_empty() {
                    self.repair_hint = false;
                }
                self.host = Some(host);
                self.maybe_open_setup();
            }
            SetupEvent::ScanResult(result) => {
                self.scanning = false;
                self.found.clear();
                self.pair_status = match result {
                    Ok(devices) if devices.is_empty() => {
                        "No AirPods found. Check that the case light is flashing white, then search again.".to_string()
                    }
                    Ok(devices) => {
                        self.found = devices;
                        "Press the AirPods you want to pair.".to_string()
                    }
                    Err(e) => format!("The search failed: {e}"),
                };
            }
            SetupEvent::PairResult { mac, result } => {
                self.pairing = false;
                match result {
                    Ok(()) => {
                        self.found.clear();
                        self.repair_hint = false;
                        self.pair_status =
                            "Paired. Wear the AirPods: OpenAirCare is connecting (see the Status tab).".to_string();
                        self.push_log(format!("paired with {mac}"));
                        self.send(Command::Connect(Some(mac)));
                    }
                    Err(e) => {
                        self.pair_status =
                            format!("{e}. Hold the case button until the light flashes white, then search again.");
                    }
                }
            }
            SetupEvent::ForgetResult { mac, result } => match result {
                Ok(()) => {
                    self.push_log(format!("removed the pairing with {mac}"));
                    self.pair_status = "Pairing removed. Put the AirPods in pairing mode, then search.".to_string();
                }
                Err(e) => self.pair_status = format!("Could not remove the pairing: {e}"),
            },
        }
    }

    /// The Bluetooth step: its status line, whether "Set up Bluetooth" has
    /// anything to do, and whether an adapter was found.
    fn bluetooth_status(&self) -> (String, bool, bool) {
        match &self.host {
            None => ("Checking Bluetooth...".to_string(), false, false),
            Some(h) => match (&h.adapter_error, h.apple_identity, &h.socket_error) {
                (Some(e), _, _) => (
                    format!("No Bluetooth adapter was found ({e}). Check that Bluetooth is installed (package bluez) and switched on, then press Check again."),
                    false,
                    false,
                ),
                (None, false, _) => (
                    "To do: this computer does not identify as an Apple device yet. AirPods only open their Hearing Health settings to one.".to_string(),
                    true,
                    true,
                ),
                (None, true, Some(e)) => (
                    format!("To do: OpenAirCare is not allowed to open a Bluetooth connection ({e})."),
                    true,
                    true,
                ),
                (None, true, None) => ("Done: Bluetooth identifies as an Apple device.".to_string(), false, true),
            },
        }
    }

    /// The pairing step's status line.
    fn pairing_status(&self, adapter_ok: bool) -> String {
        let paired = self.host.as_ref().and_then(|h| h.paired_airpods.first());
        if self.pairing {
            "Pairing... keep the lid open.".to_string()
        } else if self.scanning {
            "Searching for about 15 seconds. Keep the lid open.".to_string()
        } else if let Some(d) = paired {
            if self.repair_hint {
                format!(
                    "To do: {} ({}) was paired before this computer identified as Apple, and still remembers the old identity. Remove the pairing, then pair again.",
                    d.name, d.mac
                )
            } else {
                format!("Done: paired with {} ({}).", d.name, d.mac)
            }
        } else if adapter_ok {
            "To do: no AirPods are paired with this computer yet.".to_string()
        } else {
            String::new()
        }
    }

    // ---- pages ----

    fn page_setup(&mut self, ui: &mut egui::Ui) {
        let (bt_text, needs_apply, adapter_ok) = self.bluetooth_status();
        ui.heading("1. Bluetooth");
        ui.label(bt_text);
        ui.label("Set up Bluetooth asks for your password, then restarts Bluetooth: mice, keyboards and headphones on Bluetooth drop for a few seconds.");
        if ui.add_enabled(needs_apply && !self.setup_busy, egui::Button::new("Set up Bluetooth")).clicked() {
            let grant_access = self.host.as_ref().map(|h| h.socket_error.is_some()).unwrap_or(false);
            self.run_setup_action(SetupAction::Apply { grant_access });
        }

        ui.separator();
        ui.heading("2. AirPods");
        text(ui, &self.pairing_status(adapter_ok));
        ui.label("To pair: put the AirPods in the case, leave the lid open, and hold the button on the back of the case until the light flashes white. Then search.");
        let idle = adapter_ok && !self.scanning && !self.pairing;
        let paired = self.host.as_ref().map(|h| h.paired_airpods.clone()).unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(idle, egui::Button::new("Search for AirPods")).clicked() {
                self.scanning = true;
                self.found.clear();
                self.pair_status.clear();
                self.send(Command::ScanForAirpods);
            }
            if ui.add_enabled(idle && !paired.is_empty(), egui::Button::new("Remove pairing")).clicked() {
                for d in &paired {
                    self.send(Command::Forget(d.mac.clone()));
                }
            }
        });
        let mut pair = None;
        for d in &self.found {
            if ui.add_enabled(idle, egui::Button::new(format!("Pair {} ({})", d.name, d.mac))).clicked() {
                pair = Some(d.mac.clone());
            }
        }
        if let Some(mac) = pair {
            self.pairing = true;
            self.pair_status.clear();
            self.send(Command::Pair(mac));
        }
        text(ui, &self.pair_status);

        ui.separator();
        ui.heading("3. Connect");
        ui.label("Wear the AirPods, open the Status tab and press Connect.");

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Check again").clicked() {
                self.send(Command::CheckSetup);
            }
            if ui.add_enabled(!self.setup_busy, egui::Button::new("Add to app menu")).clicked() {
                self.run_setup_action(SetupAction::DesktopEntry);
            }
            if ui.add_enabled(!self.setup_busy, egui::Button::new("Undo Bluetooth changes")).clicked() {
                self.run_setup_action(SetupAction::Undo);
            }
        });
        text(ui, &self.setup_msg);
    }

    fn page_status(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.as_ref();
        ui.heading("Connection");
        ui.label(state_text(snap));
        text(ui, &error_text(snap));
        ui.label(device_text(snap));
        text(ui, &battery_text(snap));
        let connected = self.connected();
        let disconnected = snap.map(|s| s.state == ConnectionState::Disconnected).unwrap_or(false);
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!connected, egui::Button::new("Connect")).clicked() {
                let mac = self.mac_from_input();
                self.settings.device_mac = mac.clone();
                self.settings.save();
                self.send(Command::Connect(mac));
            }
            if ui.add_enabled(!disconnected, egui::Button::new("Disconnect")).clicked() {
                self.send(Command::Disconnect);
            }
            if ui.button("List devices").clicked() {
                self.send(Command::RefreshDevices);
            }
        });
        ui.label("Device MAC (leave empty for the first paired AirPods)");
        ui.add(egui::TextEdit::singleline(&mut self.mac_input).hint_text("XX:XX:XX:XX:XX:XX").desired_width(f32::INFINITY));
        if ui.checkbox(&mut self.auto_reconnect, "Reconnect automatically").changed() {
            self.settings.auto_reconnect = Some(self.auto_reconnect);
            self.settings.save();
            self.send(Command::SetAutoReconnect(self.auto_reconnect));
        }

        ui.separator();
        ui.heading("Listening mode");
        ui.label("Hearing Health only works in Transparency mode.");
        ui.horizontal_wrapped(|ui| {
            let names = ["Off", "Noise Cancellation", "Transparency", "Adaptive"];
            for (mode, name) in ListeningMode::ALL.into_iter().zip(names) {
                if ui.selectable_label(self.listening_mode == Some(mode), name).clicked() {
                    self.listening_mode = Some(mode);
                    self.send(Command::SetListeningMode(mode));
                }
            }
        });

        ui.separator();
        ui.heading("Log");
        text(ui, &self.logs.join("\n"));
    }

    fn page_hearing(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.as_ref();
        ui.heading("Hearing Health");
        ui.label(capability_text(snap));
        let ha_label = match snap {
            Some(snap) => {
                let state = match (snap.hearing_aid_enabled, snap.hearing_aid_enrolled) {
                    (Some(true), _) => "Hearing Health is ON.",
                    (Some(false), true) => "Hearing Health is off (audiogram enrolled).",
                    (Some(false), false) => "Hearing Health is off.",
                    (None, _) => "Hearing Health state unknown yet.",
                };
                format!("Hearing Health enabled - {state}")
            }
            None => "Hearing Health enabled".to_string(),
        };
        let att = att_text(snap);
        if ui.checkbox(&mut self.hearing_aid, ha_label).changed() {
            self.send(Command::SetHearingAid(self.hearing_aid));
        }
        if ui.checkbox(&mut self.gain_swipe, "Swipe the stem to adjust amplification").changed() {
            self.send(Command::SetGainSwipe(self.gain_swipe));
        }
        ui.separator();
        text(ui, &att);
        ui.label("Enabling Hearing Health turns off Customized Transparency and Headphone Accommodation on the AirPods. Use the Audiogram tab to load your hearing test results, then fine tune on the Adjustments tab.");
    }

    fn page_test(&mut self, ui: &mut egui::Ui) {
        ui.heading("Hearing Test (pure-tone screening)");
        ui.label("Plays short beeps at the 8 audiogram bands, one ear at a time, and finds the quietest level you respond to. This is a screening aid, not a clinical test: tone levels are estimated, not calibrated. The results fill the Audiogram tab for you to review before applying.");
        ui.label("Before you start: sit somewhere quiet, wear both AirPods, set the system volume to 100 %, and make sure the AirPods are the audio output. Remove the AirPods at once if anything is uncomfortably loud.");
        ui.label(self.audio_text());
        let running = self.test_running();
        if ui.add_enabled(!running, egui::Button::new("Check the audio output again")).clicked() {
            self.tone.stop();
            self.manual_playing = None;
            self.open_audio();
        }
        ui.label(if self.connected() {
            "During the test, and while manual mode is on, the AirPods are switched to Noise Cancellation and Hearing Health is turned off, so the existing profile does not colour the tones. Both are restored afterwards."
        } else {
            "AirPods not connected: the test still plays through the current audio output, but nothing is switched on the buds."
        });
        let offset = slider(
            ui,
            "Level offset (dB)  - the sample tone should be clearly audible but not loud; adjust if it is not",
            &mut self.offset_db,
            -20.0..=20.0,
            1.0,
            0,
        );
        if released(&offset) {
            self.settings.hearing_test_offset_db = Some(self.offset_db);
            self.settings.save();
        }
        let mut manual = self.manual_mode;
        if ui.add_enabled(!running, egui::Checkbox::new(&mut manual, "Manual mode: set each tone's level yourself")).changed() {
            self.set_manual_mode(manual);
        }
        if self.manual_mode {
            self.test_manual(ui);
        } else {
            self.test_automatic(ui);
        }
    }

    fn test_automatic(&mut self, ui: &mut egui::Ui) {
        let running = self.test_running();
        let can_play = !running && self.audio_ready();
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(can_play, egui::Button::new("Play sample tone (1 kHz, 40 dB HL)")).clicked() {
                self.tone.play(1000.0, db_hl_to_amp(2, 40.0, self.offset_db), Ear::Both);
            }
            if ui.add_enabled(can_play, egui::Button::new("Start test")).clicked() {
                self.ht_warn_open = true;
            }
            if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                self.end_test();
                self.push_log("hearing test stopped".into());
            }
        });
        ui.separator();
        if let Some(p) = self.current_presentation() {
            let (done, total) = self.test.as_ref().map(|t| t.progress()).unwrap_or((0, 0));
            let ear = if p.ear == Ear::Left { "Left" } else { "Right" };
            ui.label(format!("{ear} ear  -  {} Hz  -  band {} of {total}", p.freq_hz() as u32, done + 1));
        }
        // The same text through every phase, so it gives no cue that a tone
        // has started.
        ui.label(if running {
            "Press the button (or Space) as soon as you hear the beeps."
        } else if self.test_result.is_some() {
            "Test complete. Review the result below, then use it in the Audiogram tab."
        } else {
            "Not running."
        });
        let heard = egui::Button::new("I heard it   (or press Space)").min_size(egui::vec2(ui.available_width(), 90.0));
        if ui.add_enabled(running, heard).clicked() {
            self.heard_pressed();
        }
        if running && self.false_presses > FALSE_PRESS_WARN {
            ui.colored_label(
                WARNING,
                format!(
                    "{} presses while nothing was playing. Wait for the beeps; pressing early makes the result unreliable.",
                    self.false_presses
                ),
            );
        }
        ui.separator();
        if !self.test_result_text.is_empty() {
            ui.monospace(self.test_result_text.as_str());
        }
        if ui.add_enabled(self.test_result.is_some(), egui::Button::new("Use in Audiogram tab")).clicked() {
            if let Some((ag, _)) = self.test_result.clone() {
                self.show_audiogram_in_tab(&ag, "Filled from the hearing test (approximate). Review, then press Apply to AirPods.");
            }
        }
    }

    fn test_manual(&mut self, ui: &mut egui::Ui) {
        ui.label("Drag a slider from the left: that band's beeps play in that ear while you hold it, and get louder as you move right. Leave each slider where the beeps are only just audible. Levels are estimated, not calibrated, and are capped like the automatic test. Remove the AirPods at once if anything is uncomfortably loud.");
        ui.columns(2, |columns| {
            for (column, (ear, title)) in columns.iter_mut().zip([(Ear::Left, "Left ear"), (Ear::Right, "Right ear")]) {
                column.heading(title);
                for band in 0..8 {
                    self.manual_slider(column, ear, band);
                }
            }
        });
        if ui.button("Use in Audiogram tab").clicked() {
            let ag = self.manual_audiogram();
            self.show_audiogram_in_tab(&ag, "Filled from the manual hearing test (approximate). Review, then press Apply to AirPods.");
        }
    }

    fn page_audiogram(&mut self, ui: &mut egui::Ui) {
        ui.heading("Audiogram (hearing loss in dB HL)");
        ui.label("Enter the values from a professional hearing test. 0 = no loss, 120 = maximum. AirPods use bands 250 Hz to 8 kHz.");
        ui.horizontal(|ui| {
            fixed_label(ui, BAND_WIDTH, "Band");
            fixed_label(ui, DB_FIELD_WIDTH, "Left");
            fixed_label(ui, DB_FIELD_WIDTH, "Right");
        });
        for (i, band) in BAND_LABELS.iter().enumerate() {
            ui.horizontal(|ui| {
                fixed_label(ui, BAND_WIDTH, band);
                let left = db_field(ui, &mut self.ag_left[i]);
                let right = db_field(ui, &mut self.ag_right[i]);
                self.audiogram_dirty |= left || right;
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("Apply to AirPods").clicked() {
                match self.audiogram_from_ui() {
                    Ok(ag) => {
                        self.settings.audiogram = Some(ag);
                        self.settings.save();
                        self.audiogram_dirty = false;
                        self.send(Command::SetAudiogram(ag));
                        self.ag_status = "Audiogram sent to AirPods (and saved locally).".to_string();
                    }
                    Err(e) => self.ag_status = format!("Invalid value: {e}"),
                }
            }
            if ui.button("Reload from AirPods").clicked() {
                self.audiogram_dirty = false;
                self.send(Command::Reload);
                self.ag_status = "Reloading from AirPods...".to_string();
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui.button("Save locally").clicked() {
                match self.audiogram_from_ui() {
                    Ok(ag) => {
                        self.settings.audiogram = Some(ag);
                        self.settings.save();
                        self.ag_status = format!("Saved to {}", settings::settings_path().display());
                    }
                    Err(e) => self.ag_status = format!("Invalid value: {e}"),
                }
            }
            if ui.button("Load saved").clicked() {
                match self.settings.audiogram {
                    Some(ag) => {
                        self.audiogram_to_ui(&ag);
                        self.audiogram_dirty = true; // keep until applied
                        self.ag_status = "Loaded saved audiogram; press Apply to send it.".to_string();
                    }
                    None => self.ag_status = "No saved audiogram yet.".to_string(),
                }
            }
        });
        text(ui, &self.ag_status);
    }

    fn page_adjust(&mut self, ui: &mut egui::Ui) {
        ui.heading("Adjustments");
        ui.label(adjust_hint(self.snap.as_ref()));
        let amp = slider(
            ui,
            "Amplification  (1.00 = Apple's maximum; above that asks for confirmation, hard limit 1.50)",
            &mut self.adj.amplification,
            -1.0..=1.5,
            0.01,
            2,
        );
        let warning = self.amp_warning();
        if !warning.is_empty() {
            ui.colored_label(WARNING, warning);
        }
        let balance = slider(ui, "Balance  (left  <->  right)", &mut self.adj.balance, -1.0..=1.0, 0.01, 2);
        let tone = slider(ui, "Tone  (darker  <->  brighter)", &mut self.adj.tone, -1.0..=1.0, 0.01, 2);
        let noise = slider(ui, "Ambient noise reduction", &mut self.adj.ambient_noise_reduction, 0.0..=1.0, 0.01, 2);
        let conversation = ui.checkbox(&mut self.adj.conversation_boost, "Conversation boost");
        let own_voice = slider(
            ui,
            "Own voice amplification  (how loud you hear yourself)",
            &mut self.own_voice,
            0.0..=1.0,
            0.01,
            2,
        );
        self.adj_held = [&amp, &balance, &tone, &noise, &own_voice]
            .iter()
            .any(|r| r.is_pointer_button_down_on() || r.dragged());

        if amp.changed() || balance.changed() || tone.changed() || noise.changed() || conversation.changed() {
            self.apply_adjustments();
        }
        if own_voice.changed() {
            self.send(Command::SetOwnVoice(self.own_voice));
        }
        // Ask once the drag (or typed value) is finished, not on every step.
        if released(&amp) && self.adj.amplification > SAFE_AMP_MAX && !self.amp_boost_confirmed {
            self.amp_boost_pending = true;
            self.amp_warn_open = true;
        }
        if ui.button("Reset adjustments").clicked() {
            self.amp_boost_pending = false;
            self.amp_boost_confirmed = false;
            self.amp_warn_open = false;
            self.adj = Adjustments::RESET;
            self.settings.adjustments = Some(Adjustments::RESET);
            self.settings.save();
            self.send(Command::ResetAdjustments);
        }
    }

    // ---- dialogs ----

    /// The dialogs cover the window; only their own buttons close them.
    fn dialogs(&mut self, ctx: &egui::Context) {
        if self.disclaimer_open {
            // First-launch disclaimer: the session stays disconnected until
            // the user accepts.
            dialog(ctx, "disclaimer", DANGER_FILL, DANGER, 520.0, |ui| {
                ui.heading("Read before first use");
                ui.label("This software is an uncertified, experimental research utility for Linux hardware interoperability. It is NOT a medical device, is NOT approved by any regulatory health agency (including the FDA or Health Canada), and must NOT be used as a replacement for a prescribed hearing aid. The developers accept no liability for hearing damage or device malfunction.");
                ui.label("If you have, or suspect, hearing loss, see a qualified hearing-care professional. Stop and remove the AirPods immediately if you notice discomfort, ringing, or unexpectedly loud output.");
                ui.label("AirPods and AirPods Pro are registered trademarks of Apple Inc. This project is independent and not affiliated with, endorsed by, or sponsored by Apple Inc.");
                match dialog_buttons(ui, "Quit", "I have read the above and accept") {
                    Some(true) => {
                        self.settings.disclaimer_accepted = Some(true);
                        self.settings.save();
                        self.disclaimer_open = false;
                        self.push_log("disclaimer acknowledged".into());
                        self.send(Command::Connect(self.settings.device_mac.clone()));
                        self.maybe_open_setup();
                    }
                    Some(false) => {
                        // Not accepted: nothing was written to the buds or to disk.
                        self.declined = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    None => {}
                }
            });
            return;
        }
        if self.ht_warn_open {
            dialog(ctx, "hearing-test-warning", WARNING_FILL, WARNING, 460.0, |ui| {
                ui.heading("Before the hearing test");
                ui.label("Tones start at a moderate level and get louder only when you do not respond, up to a fixed cap. The levels are estimated from typical AirPods Pro output and are not calibrated, so the result is a screening aid, not a diagnosis.");
                ui.label("Remove the AirPods immediately if any tone is uncomfortably loud, and see a hearing-care professional for a real audiogram.");
                if let Some(start) = dialog_buttons(ui, "Cancel", "Start test") {
                    self.ht_warn_open = false;
                    if start {
                        self.begin_test();
                    }
                }
            });
        }
        if self.amp_warn_open {
            // Shown when the amplification slider is released above Apple's maximum.
            dialog(ctx, "amplification-warning", WARNING_FILL, WARNING, 460.0, |ui| {
                ui.heading("Warning: amplification above safe limits");
                ui.label(format!(
                    "You are about to set amplification to {:.2}. Apple's maximum is {SAFE_AMP_MAX:.2}.",
                    self.adj.amplification
                ));
                ui.label("Apple's own controls stop at 1.00. Values above that are outside the range Apple allows and beyond safe listening limits. Boosting this high could damage your hearing and/or the AirPods.");
                ui.label("Are you sure you want to boost above Apple's maximum?");
                match dialog_buttons(ui, "No, keep at 1.00", "Yes, boost above 1.00") {
                    Some(true) => {
                        self.amp_boost_confirmed = true;
                        self.amp_boost_pending = false;
                        self.amp_warn_open = false;
                        self.push_log(format!(
                            "amplification boosted to {:.2}, above Apple's maximum of {SAFE_AMP_MAX:.2} (user confirmed)",
                            self.adj.amplification
                        ));
                        self.apply_adjustments();
                    }
                    Some(false) => {
                        self.amp_boost_pending = false;
                        self.amp_warn_open = false;
                        self.adj.amplification = SAFE_AMP_MAX;
                        self.apply_adjustments();
                    }
                    None => {}
                }
            });
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.tick_audio();
        self.tick_test();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.adj_held = false;
        // Space answers the test wherever the focus is. Taking the key away
        // also keeps it from pressing a focused button a second time.
        if self.test_running() && take_space_press(&ctx) {
            self.heard_pressed();
        }

        let tab = self.tab;
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (tab, name) in Tab::ALL {
                    ui.selectable_value(&mut self.tab, tab, name);
                }
            });
            ui.add_space(2.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt(self.tab).auto_shrink(false).show(ui, |ui| match self.tab {
                Tab::Setup => self.page_setup(ui),
                Tab::Status => self.page_status(ui),
                Tab::Hearing => self.page_hearing(ui),
                Tab::Test => self.page_test(ui),
                Tab::Audiogram => self.page_audiogram(ui),
                Tab::Adjust => self.page_adjust(ui),
            });
        });
        self.dialogs(&ctx);

        // A manual-mode tone never outlives the press that started it, even
        // when the release happened somewhere the slider did not see.
        if self.manual_playing.is_some() && !ctx.input(|i| i.pointer.any_down()) {
            self.tone.stop();
            self.manual_playing = None;
        }
        if self.tab != tab {
            // The audio output follows the tab; see `tick_audio`.
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Best effort: put the buds back if a test was running.
        self.end_test();
        if !self.declined {
            self.settings.save();
        }
    }
}

// ---- widgets ----

/// A label that takes no room when there is nothing to say.
fn text(ui: &mut egui::Ui, text: &str) {
    if !text.is_empty() {
        ui.label(text);
    }
}

/// A caption with a slider across the page under it.
fn slider(
    ui: &mut egui::Ui,
    caption: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f64,
    decimals: usize,
) -> egui::Response {
    ui.label(caption);
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 72.0).max(80.0);
        ui.add(egui::Slider::new(value, range).step_by(step).fixed_decimals(decimals))
    })
    .inner
}

/// The user finished setting a slider: let go of it, or typed a value.
fn released(slider: &egui::Response) -> bool {
    slider.drag_stopped() || (slider.changed() && !slider.dragged())
}

/// A label in a column of fixed width, so that what follows it lines up
/// from row to row.
fn fixed_label(ui: &mut egui::Ui, width: f32, text: &str) {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(width);
        ui.label(text);
    });
}

/// One dB HL field of the audiogram. Returns whether the user edited it.
fn db_field(ui: &mut egui::Ui, value: &mut String) -> bool {
    let changed = ui.add(egui::TextEdit::singleline(value).hint_text("0").desired_width(DB_FIELD_WIDTH)).changed();
    if changed {
        value.retain(|c| c.is_ascii_digit() || c == '.');
    }
    changed
}

/// A dialog over the whole window. It scrolls when the window is shorter
/// than its text.
fn dialog(
    ctx: &egui::Context,
    id: &str,
    fill: egui::Color32,
    border: egui::Color32,
    width: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let frame = egui::Frame::new().fill(fill).stroke(egui::Stroke::new(1.0, border)).corner_radius(8).inner_margin(22);
    let screen = ctx.content_rect();
    egui::Modal::new(egui::Id::unique(id)).frame(frame).show(ctx, |ui| {
        ui.set_width(width.min(screen.width() - 64.0).max(160.0));
        egui::ScrollArea::vertical().max_height((screen.height() - 80.0).max(100.0)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 12.0;
            add_contents(ui);
        });
    });
}

/// The two buttons that close a dialog. `Some(true)` when the user pressed
/// `confirm`, `Some(false)` for `cancel`. `cancel` comes first, so that is
/// where the Tab key lands first.
fn dialog_buttons(ui: &mut egui::Ui, cancel: &str, confirm: &str) -> Option<bool> {
    let mut choice = None;
    ui.horizontal_wrapped(|ui| {
        if ui.button(cancel).clicked() {
            choice = Some(false);
        }
        if ui.button(confirm).clicked() {
            choice = Some(true);
        }
    });
    choice
}

/// Remove this frame's Space presses from the input and report whether one
/// was a fresh press (not a key repeat).
fn take_space_press(ctx: &egui::Context) -> bool {
    let mut pressed = false;
    ctx.input_mut(|input| {
        input.events.retain(|event| match event {
            egui::Event::Key { key: egui::Key::Space, pressed: true, repeat, .. } => {
                pressed |= !repeat;
                false
            }
            _ => true,
        });
    });
    pressed
}

// ---- texts ----

fn state_text(snap: Option<&Snapshot>) -> String {
    let Some(snap) = snap else { return "Disconnected".to_string() };
    match &snap.state {
        ConnectionState::Disconnected => "Disconnected".to_string(),
        ConnectionState::Connecting(stage) => format!("Connecting: {stage}"),
        ConnectionState::Connected => format!("Connected via {}", snap.backend),
        ConnectionState::Reconnecting { attempt, in_secs } => format!("Retrying in {in_secs}s (attempt {attempt})"),
        ConnectionState::Error(e) => format!("Error: {e}"),
    }
}

fn error_text(snap: Option<&Snapshot>) -> String {
    match snap.map(|s| (&s.state, &s.last_error)) {
        Some((ConnectionState::Error(_), _)) | Some((_, None)) | None => String::new(),
        Some((_, Some(e))) => format!("Last error: {e}"),
    }
}

fn device_text(snap: Option<&Snapshot>) -> String {
    match snap.map(|s| (&s.device, &s.info)) {
        Some((Some(d), Some(i))) => format!(
            "{} [{}] - {} {} - firmware {}",
            i.name,
            d.mac,
            model::family_name(&i.model_number),
            i.model_number,
            i.firmware_version
        ),
        Some((Some(d), None)) => format!("{} [{}]", d.name, d.mac),
        _ => "No device".to_string(),
    }
}

fn battery_text(snap: Option<&Snapshot>) -> String {
    use airpods_proto::aacp::battery::BatteryStatus;
    let Some(snap) = snap else { return String::new() };
    snap.battery
        .iter()
        .map(|b| match b.status {
            BatteryStatus::Charging => format!("{} {}% (charging)", b.component.label(), b.level),
            // Case lid closed / bud not in the case: the level byte is meaningless.
            BatteryStatus::Disconnected => format!("{} --", b.component.label()),
            _ => format!("{} {}%", b.component.label(), b.level),
        })
        .collect::<Vec<_>>()
        .join("   ")
}

fn capability_text(snap: Option<&Snapshot>) -> String {
    let Some(snap) = snap else { return "Connect your AirPods first.".to_string() };
    let connected = matches!(snap.state, ConnectionState::Connected);
    match (connected, snap.hearing_aid_capable, &snap.info) {
        (false, _, _) => "Connect your AirPods first (Status tab).".to_string(),
        (true, Some(true), Some(i)) => {
            format!("{} ({}) supports Hearing Health.", model::family_name(&i.model_number), i.model_number)
        }
        (true, Some(false), Some(i)) => {
            format!("{} ({}) does not support Hearing Health (AirPods Pro 2 / Pro 3 only).", i.name, i.model_number)
        }
        (true, _, _) => "Waiting for device information...".to_string(),
    }
}

fn att_text(snap: Option<&Snapshot>) -> String {
    let Some(snap) = snap else { return String::new() };
    if !matches!(snap.state, ConnectionState::Connected) {
        String::new()
    } else if snap.att_ok {
        match snap.data {
            Some(_) => "Hearing Health settings channel (ATT) open; audiogram and adjustments are live.".to_string(),
            None => "ATT channel open, waiting for Hearing Health data...".to_string(),
        }
    } else {
        format!(
            "Hearing Health settings channel unavailable: {}\n\nOpen the Setup tab and finish the steps there, then pair the AirPods again. Close any other app that is talking to them.",
            snap.att_error.clone().unwrap_or_default()
        )
    }
}

fn adjust_hint(snap: Option<&Snapshot>) -> &'static str {
    let Some(snap) = snap else { return "" };
    let audiogram_is_flat_zero = snap
        .data
        .map(|d| d.left.eq.iter().chain(d.right.eq.iter()).all(|v| v.abs() < 0.5))
        .unwrap_or(false);
    if !(snap.att_ok && snap.data.is_some()) {
        "Not available until the Hearing Health settings channel is open (see Hearing Health tab)."
    } else if audiogram_is_flat_zero {
        "The audiogram on the AirPods is all zeros (no hearing loss), so amplification has nothing to amplify: enter your audiogram first (Audiogram tab). Changes are written as you move the sliders."
    } else if snap.hearing_aid_enabled != Some(true) {
        "Changes are written as you move the sliders, but you will only hear them once Hearing Health is on (Hearing Health tab) and the buds are in Transparency mode."
    } else {
        "Changes are written to the AirPods as you move the sliders."
    }
}

fn parse_db(s: &str) -> Result<f32, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0.0);
    }
    let v = t.parse::<f32>().map_err(|_| format!("'{t}' is not a number"))?;
    // The proto layer clamps again on encode; rejecting here tells the user
    // instead of silently sending a different value.
    if !v.is_finite() || !(DB_HL_MIN..=DB_HL_MAX).contains(&v) {
        return Err(format!("'{t}' is outside {DB_HL_MIN:.0}-{DB_HL_MAX:.0} dB HL"));
    }
    Ok(v)
}

fn format_db(v: f32) -> String {
    if (v - v.round()).abs() < 1e-3 {
        format!("{}", v.round() as i32)
    } else {
        format!("{v:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_values_are_checked_against_the_airpods_range() {
        assert_eq!(parse_db(""), Ok(0.0));
        assert_eq!(parse_db(" 35 "), Ok(35.0));
        assert_eq!(parse_db("12.5"), Ok(12.5));
        assert!(parse_db("121").is_err());
        assert!(parse_db("-5").is_err());
        assert!(parse_db("abc").is_err());
    }

    #[test]
    fn db_values_print_without_a_needless_decimal() {
        assert_eq!(format_db(40.0), "40");
        assert_eq!(format_db(12.5), "12.5");
    }

    /// The app on the fake AirPods, without a window: egui's context works
    /// with no display behind it.
    #[cfg(feature = "mock")]
    fn mock_app() -> App {
        let settings = Settings { disclaimer_accepted: Some(true), ..Default::default() };
        let mut app = App::new(&egui::Context::default(), Arc::new(airpods_link::mock::MockTransport::new()), settings);
        wait_until(&mut app, "the fake AirPods to connect", |app| {
            app.connected() && app.snap.as_ref().is_some_and(|s| s.data.is_some() && s.listening_mode.is_some())
        });
        app
    }

    /// Feed the session's events to the app until `done` holds.
    #[cfg(feature = "mock")]
    fn wait_until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let give_up = Instant::now() + Duration::from_secs(10);
        loop {
            app.drain_events();
            if done(app) {
                return;
            }
            assert!(Instant::now() < give_up, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(feature = "mock")]
    #[test]
    fn a_test_run_fills_the_audiogram_tab_and_puts_the_buds_back() {
        let mut app = mock_app();
        let mode_before = app.listening_mode;
        assert_ne!(mode_before, Some(ListeningMode::NoiseCancellation));

        app.begin_test();
        assert!(app.test_running());
        assert_eq!(app.test_phase, TestPhase::PreDelay);
        wait_until(&mut app, "noise cancellation during the test", |app| {
            app.listening_mode == Some(ListeningMode::NoiseCancellation)
        });

        // One press before any tone, then a listener who hears every tone.
        app.heard_pressed();
        assert_eq!(app.false_presses, 1);
        let mut tones = 0;
        while app.test_running() {
            app.on_test_timer(); // the silence is over: the tone starts
            assert_eq!(app.test_phase, TestPhase::Playing);
            app.heard_pressed();
            tones += 1;
            assert!(tones < 1000, "the test did not finish");
        }

        assert_eq!(app.test_phase, TestPhase::Idle);
        assert!(app.test_deadline.is_none());
        let (audiogram, _) = app.test_result.clone().expect("a finished run has a result");
        assert_eq!(audiogram, Audiogram::default(), "every tone was heard: no loss");
        assert!(app.test_result_text.contains("1000 Hz"), "{}", app.test_result_text);
        assert!(app.test_result_text.contains("1 press(es) while no tone was playing"));
        wait_until(&mut app, "the listening mode to be restored", |app| app.listening_mode == mode_before);

        app.show_audiogram_in_tab(&audiogram, "from the test");
        assert_eq!(app.tab, Tab::Audiogram);
        assert!(app.audiogram_dirty, "a snapshot must not overwrite the result before it is applied");
        assert!(app.ag_left.iter().chain(app.ag_right.iter()).all(|field| field == "0"));
    }

    #[cfg(feature = "mock")]
    #[test]
    fn amplification_above_apples_maximum_is_held_until_confirmed() {
        let mut app = mock_app();
        let sent = |app: &App| app.settings.adjustments.expect("adjustments were applied").amplification;

        app.adj.amplification = 1.3;
        app.apply_adjustments();
        assert!(app.amp_boost_pending);
        assert_eq!(sent(&app), SAFE_AMP_MAX);
        assert!(app.amp_warning().contains("held at 1.00"));
        // The buds report the held value; the slider stays where the user left it.
        wait_until(&mut app, "the held value to be written", |app| {
            app.snap.as_ref().and_then(|s| s.data).is_some_and(|d| d.adjustments().amplification == SAFE_AMP_MAX)
        });
        assert_eq!(app.adj.amplification, 1.3);

        app.amp_boost_confirmed = true;
        app.amp_boost_pending = false;
        app.apply_adjustments();
        assert_eq!(sent(&app), 1.3);

        // Back in the safe range: the next boost asks again.
        app.adj.amplification = 0.5;
        app.apply_adjustments();
        assert!(!app.amp_boost_confirmed);
        app.adj.amplification = 1.2;
        app.apply_adjustments();
        assert!(app.amp_boost_pending);
        assert_eq!(sent(&app), SAFE_AMP_MAX);
    }
}
