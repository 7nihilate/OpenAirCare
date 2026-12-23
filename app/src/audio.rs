//! Audio output for the hearing test: a `cpal` stream that renders the
//! tone generator in `tone.rs`.
//!
//! On Linux `cpal` talks plain ALSA. With PipeWire or PulseAudio running, the
//! ALSA `default` device is the sound server's default sink, so the tones go
//! wherever the desktop sends audio; the app cannot pick a sink itself and
//! [`default_sink`] only reports which one that is. Without a sound server
//! (a bare Raspberry Pi with `bluez-alsa`), the AirPods are an ALSA device of
//! their own and [`AudioOut::open`] picks them by name.
//!
//! The stream is opened only while the Hearing Test tab needs it: on a
//! system without a sound server an open stream can keep the sound card
//! from other programs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

use crate::tone::{ToneCmd, ToneShared, ToneSynth};

/// An open output stream. Dropping it closes the device.
pub struct AudioOut {
    _stream: cpal::Stream,
    /// The device as `cpal` names it (on Linux often just `default`).
    pub name: String,
    /// The device itself is the AirPods, going by its name.
    pub is_airpods: bool,
    failed: Arc<AtomicBool>,
}

impl AudioOut {
    /// Open the AirPods if the system lists them as an output device of
    /// their own, otherwise the default output. The error is worded for the user.
    pub fn open(shared: ToneShared, on_error: impl Fn() + Send + 'static) -> Result<Self, String> {
        let host = cpal::default_host();
        let airpods = host
            .output_devices()
            .ok()
            .and_then(|mut devices| devices.find(|d| mentions_airpods(&device_text(d))));
        let is_airpods = airpods.is_some();
        let device = airpods.or_else(|| host.default_output_device()).ok_or("none available")?;
        let name = device
            .description()
            .map(|d| d.name().to_string())
            .or_else(|_| device.id().map(|id| id.to_string()))
            .unwrap_or_else(|_| "unknown device".into());

        let supported = device.default_output_config().map_err(|e| format!("{name} cannot be used ({e})"))?;
        let format = supported.sample_format();
        let config: StreamConfig = supported.into();
        log::info!("audio output: {name}, {} channel(s), {} Hz, {format}", config.channels, config.sample_rate);
        let failed = Arc::new(AtomicBool::new(false));
        let on_error = {
            let failed = failed.clone();
            move || {
                failed.store(true, Ordering::Relaxed);
                on_error();
            }
        };
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, config, shared, on_error),
            SampleFormat::I16 => build::<i16>(&device, config, shared, on_error),
            SampleFormat::I32 => build::<i32>(&device, config, shared, on_error),
            SampleFormat::I24 => build::<cpal::I24>(&device, config, shared, on_error),
            SampleFormat::U16 => build::<u16>(&device, config, shared, on_error),
            SampleFormat::I8 => build::<i8>(&device, config, shared, on_error),
            SampleFormat::U8 => build::<u8>(&device, config, shared, on_error),
            SampleFormat::F64 => build::<f64>(&device, config, shared, on_error),
            other => return Err(format!("{name} uses a sample format this app cannot play ({other})")),
        }
        .map_err(|e| format!("{name} cannot be opened ({e})"))?;
        stream.play().map_err(|e| format!("{name} cannot be started ({e})"))?;
        Ok(Self { _stream: stream, name, is_airpods, failed })
    }

    /// The device went away or the stream broke; the stream has to be reopened.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

/// Everything `cpal` knows about a device as one string, to search for a name in.
fn device_text(device: &cpal::Device) -> String {
    let id = device.id().map(|id| id.to_string()).unwrap_or_default();
    let description = device.description().map(|d| format!("{d:?}")).unwrap_or_default();
    format!("{id} {description}")
}

pub fn mentions_airpods(text: &str) -> bool {
    text.to_ascii_lowercase().contains("airpod")
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: ToneShared,
    on_error: impl Fn() + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate as f32;
    let mut synth = ToneSynth::default();
    let mut cmd = ToneCmd::default();
    let mut left: Vec<f32> = Vec::new();
    let mut right: Vec<f32> = Vec::new();
    device.build_output_stream(
        config,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            if channels == 0 {
                return;
            }
            // Never block the audio thread: keep the last command if the UI
            // happens to hold the lock.
            if let Some(c) = shared.try_snapshot() {
                cmd = c;
            }
            let frames = out.len() / channels;
            left.resize(frames, 0.0);
            right.resize(frames, 0.0);
            synth.render(&cmd, sample_rate, &mut left, &mut right);
            for (i, frame) in out.chunks_exact_mut(channels).enumerate() {
                if channels == 1 {
                    // Mono device: the ear selection cannot be honoured, so mix down.
                    frame[0] = T::from_sample(left[i] + right[i]);
                } else {
                    frame[0] = T::from_sample(left[i]);
                    frame[1] = T::from_sample(right[i]);
                    for extra in &mut frame[2..] {
                        *extra = T::from_sample(0.0);
                    }
                }
            }
        },
        move |e| {
            // Underruns and a changed default device do not stop the stream.
            if matches!(e.kind(), cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied) {
                log::debug!("audio: {e}");
            } else {
                log::warn!("audio stream failed: {e}");
                on_error();
            }
        },
        None,
    )
}

/// The description of the sound server's default sink ("AirPods Pro"), asked
/// from `pactl`, which both PipeWire (`pipewire-pulse`) and PulseAudio
/// answer. `None` when there is no sound server or no `pactl`. Runs two
/// short subprocesses: call it off the UI thread.
pub fn default_sink() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let pactl = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("pactl").args(args).env("LC_ALL", "C").output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let name = default_sink_name(&pactl(&["info"])?)?;
    let description = pactl(&["list", "sinks"]).and_then(|sinks| sink_description(&sinks, &name));
    Some(description.unwrap_or(name))
}

/// `Default Sink: ...` from `pactl info`.
fn default_sink_name(info: &str) -> Option<String> {
    info.lines()
        .find_map(|l| l.trim().strip_prefix("Default Sink:"))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// The `Description:` of the sink called `name` in `pactl list sinks`.
fn sink_description(sinks: &str, name: &str) -> Option<String> {
    let mut in_sink = false;
    for line in sinks.lines().map(str::trim) {
        if let Some(n) = line.strip_prefix("Name:") {
            in_sink = n.trim() == name;
        } else if let Some(d) = line.strip_prefix("Description:") {
            if in_sink {
                return Some(d.trim().to_string()).filter(|d| !d.is_empty());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINKS: &str = "Sink #54\n\tState: SUSPENDED\n\tName: alsa_output.pci-0000_00_1f.3.analog-stereo\n\tDescription: Built-in Audio Analog Stereo\n\tDriver: PipeWire\n\nSink #91\n\tState: RUNNING\n\tName: bluez_output.AC_DE_48_00_11_22.1\n\tDescription: AirPods Pro\n\tDriver: PipeWire\n";

    #[test]
    fn default_sink_is_read_from_pactl_info() {
        let info = "Server String: /run/user/1000/pulse/native\nServer Name: PulseAudio (on PipeWire 1.0.5)\nDefault Sink: bluez_output.AC_DE_48_00_11_22.1\nDefault Source: alsa_input.pci\n";
        assert_eq!(default_sink_name(info).as_deref(), Some("bluez_output.AC_DE_48_00_11_22.1"));
        assert_eq!(default_sink_name("Server Name: x\n"), None);
        assert_eq!(default_sink_name("Default Sink: \n"), None);
    }

    #[test]
    fn description_comes_from_the_matching_sink() {
        assert_eq!(sink_description(SINKS, "bluez_output.AC_DE_48_00_11_22.1").as_deref(), Some("AirPods Pro"));
        assert_eq!(
            sink_description(SINKS, "alsa_output.pci-0000_00_1f.3.analog-stereo").as_deref(),
            Some("Built-in Audio Analog Stereo")
        );
        assert_eq!(sink_description(SINKS, "missing"), None);
    }

    #[test]
    fn airpods_are_recognised_by_name() {
        assert!(mentions_airpods("bluealsa:DEV=AC:DE:48:00:11:22 AirPods Pro, trusted audio, playback"));
        assert!(mentions_airpods("Headphones (Someone's AIRPODS Pro)"));
        assert!(!mentions_airpods("Built-in Audio Analog Stereo"));
    }
}
