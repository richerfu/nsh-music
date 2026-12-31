use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::{AudioError, AudioResult};

/// Negotiated audio output stream configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputConfig {
    pub sample_rate: u32,
    pub channels: u16,
}

#[cfg(not(any(target_arch = "wasm32", target_env = "ohos")))]
impl OutputConfig {
    fn is_music_format(self) -> bool {
        self.channels >= 2 && self.sample_rate >= 32_000
    }

    fn limited_by(self, actual: Self) -> bool {
        self.is_music_format() && !actual.is_music_format()
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            sample_rate: 44_100,
            channels: 2,
        }
    }
}

/// Hardware or OS-level audio focus / routing events raised by [`AudioOutput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutputEvent {
    /// System audio focus requested transient pause/mute (phone call, voice message, etc.);
    /// playback may auto-resume on a matching [`Self::SystemResume`].
    SystemPause,
    /// System audio focus was permanently lost (another media/video app took focus, or the OS
    /// stopped/invalidated the hardware stream). Playback must pause and NEVER auto-resume.
    SystemStop,
    /// System audio focus signaled that a transient interruption ended and playback may resume.
    SystemResume,
    /// Active audio output device disconnected (Bluetooth headphones, wired headset, USB DAC).
    /// Playback must pause and NEVER auto-resume.
    DeviceDisconnected,
    /// The route or its format changed without disconnecting. Re-negotiate
    /// the stream when playing, but never start playback on this event.
    RouteChanged,
    /// System requested temporary volume attenuation (navigation/notification prompt).
    Duck,
    /// System ended volume attenuation.
    Unduck,
}

/// Callback invoked by an [`AudioOutput`] backend when hardware or OS audio focus events occur.
pub type OutputEventCallback = Arc<dyn Fn(AudioOutputEvent) + Send + Sync>;

/// Clonable handle allowing headless tests to emit simulated [`AudioOutputEvent`]s into
/// a [`NullOutput`] after it has been moved into [`AudioEngine`](crate::AudioEngine).
#[derive(Clone, Default)]
pub struct OutputEventEmitter {
    cb: Arc<Mutex<Option<OutputEventCallback>>>,
}

impl OutputEventEmitter {
    pub fn emit(&self, event: AudioOutputEvent) {
        if let Some(cb) = self.cb.lock().ok().and_then(|g| g.clone()) {
            cb(event);
        }
    }
}

/// Real-time PCM callback invoked by the audio output device to fill interleaved `f32` samples.
pub type RenderCallback = Box<dyn FnMut(&mut [f32]) + Send + 'static>;

/// Cross-platform audio output sink abstraction.
pub trait AudioOutput: Send {
    /// Starts rendering audio with the requested `spec`, returning the actual hardware
    /// [`OutputConfig`] negotiated with the OS audio stack.
    fn start(&mut self, spec: OutputConfig, render: RenderCallback) -> AudioResult<OutputConfig>;
    fn pause(&mut self) -> AudioResult<()>;
    fn resume(&mut self) -> AudioResult<()>;
    fn stop(&mut self) -> AudioResult<()>;
    fn is_running(&self) -> bool;
    fn backend_name(&self) -> &'static str;
    fn set_event_callback(&mut self, _callback: Option<OutputEventCallback>) {}
    /// Polls the backend for external hardware/OS state transitions (for example,
    /// when the OS forcibly pauses, stops, or invalidates the native audio stream
    /// without delivering an interrupt callback).
    fn poll_external_event(&mut self) -> Option<AudioOutputEvent> {
        None
    }
}

/// Headless / software-paced audio output for tests, CI environments, and systems without
/// hardware audio devices.
///
/// Blocks on a [`Condvar`] when paused so idle/paused playback consumes 0% CPU.
pub struct NullOutput {
    tick_interval: Duration,
    running: Arc<AtomicBool>,
    pause_state: Arc<(Mutex<bool>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    frames_rendered: Arc<AtomicU64>,
    last_rms_bits: Arc<AtomicU32>,
    event_cb: Arc<Mutex<Option<OutputEventCallback>>>,
    worker: Option<JoinHandle<()>>,
}

impl Default for NullOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl NullOutput {
    /// Creates a real-time paced `NullOutput` (10 ms buffer cadence).
    pub fn new() -> Self {
        Self::with_tick_interval(Duration::from_millis(10))
    }

    /// Creates a `NullOutput` with a custom pacing interval (e.g., 2 ms for rapid tests).
    pub fn with_tick_interval(tick_interval: Duration) -> Self {
        Self {
            tick_interval: tick_interval.max(Duration::from_millis(1)),
            running: Arc::new(AtomicBool::new(false)),
            pause_state: Arc::new((Mutex::new(false), Condvar::new())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            frames_rendered: Arc::new(AtomicU64::new(0)),
            last_rms_bits: Arc::new(AtomicU32::new(0)),
            event_cb: Arc::new(Mutex::new(None)),
            worker: None,
        }
    }

    /// Returns a clonable emitter handle for injecting simulated OS audio events in tests.
    pub fn event_emitter(&self) -> OutputEventEmitter {
        OutputEventEmitter {
            cb: Arc::clone(&self.event_cb),
        }
    }

    /// Emits a simulated [`AudioOutputEvent`] directly through the registered callback.
    pub fn emit_event(&self, event: AudioOutputEvent) {
        self.event_emitter().emit(event);
    }

    /// Returns an inspectable counter of total PCM frames rendered by this output.
    pub fn frames_rendered_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.frames_rendered)
    }

    /// Returns the most recent rendered buffer RMS amplitude (useful in headless tests).
    pub fn last_rms(&self) -> f32 {
        f32::from_bits(self.last_rms_bits.load(Ordering::Relaxed))
    }
}

impl AudioOutput for NullOutput {
    fn start(
        &mut self,
        spec: OutputConfig,
        mut render: RenderCallback,
    ) -> AudioResult<OutputConfig> {
        self.stop()?;

        let running = Arc::clone(&self.running);
        let pause_state = Arc::clone(&self.pause_state);
        let stop_flag = Arc::clone(&self.stop_flag);
        let frames_counter = Arc::clone(&self.frames_rendered);
        let last_rms_bits = Arc::clone(&self.last_rms_bits);
        let tick = self.tick_interval;

        stop_flag.store(false, Ordering::SeqCst);
        if let Ok(mut paused) = pause_state.0.lock() {
            *paused = false;
        }
        running.store(true, Ordering::SeqCst);

        let frames_per_tick = ((spec.sample_rate as u64 * 10) / 1000).clamp(64, 4096) as usize;
        let samples_per_tick = frames_per_tick * (spec.channels as usize).max(1);

        let handle = thread::Builder::new()
            .name("nsh-audio-null-out".into())
            .spawn(move || {
                let mut buf = vec![0.0f32; samples_per_tick];
                while !stop_flag.load(Ordering::Relaxed) {
                    // Block cleanly on Condvar while paused (0% CPU).
                    if let Ok(mut paused) = pause_state.0.lock() {
                        while *paused && !stop_flag.load(Ordering::Relaxed) {
                            match pause_state.1.wait(paused) {
                                Ok(next) => paused = next,
                                Err(_) => break,
                            }
                        }
                    }
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    buf.fill(0.0);
                    render(&mut buf);
                    frames_counter.fetch_add(frames_per_tick as u64, Ordering::Relaxed);
                    let sum_sq: f32 = buf.iter().map(|s| s * s).sum();
                    let rms = (sum_sq / (buf.len().max(1) as f32)).sqrt();
                    last_rms_bits.store(rms.to_bits(), Ordering::Relaxed);
                    thread::sleep(tick);
                }
                running.store(false, Ordering::SeqCst);
            })
            .map_err(|e| AudioError::Output(format!("failed to spawn NullOutput thread: {e}")))?;

        self.worker = Some(handle);
        Ok(spec)
    }

    fn pause(&mut self) -> AudioResult<()> {
        if let Ok(mut paused) = self.pause_state.0.lock() {
            *paused = true;
        }
        Ok(())
    }

    fn resume(&mut self) -> AudioResult<()> {
        if let Ok(mut paused) = self.pause_state.0.lock() {
            *paused = false;
            self.pause_state.1.notify_all();
        }
        Ok(())
    }

    fn stop(&mut self) -> AudioResult<()> {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        if let Ok(mut paused) = self.pause_state.0.lock() {
            *paused = false;
            self.pause_state.1.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        let paused = self.pause_state.0.lock().map(|p| *p).unwrap_or(false);
        self.running.load(Ordering::Relaxed) && !paused
    }

    fn backend_name(&self) -> &'static str {
        "null"
    }

    fn set_event_callback(&mut self, callback: Option<OutputEventCallback>) {
        if let Ok(mut guard) = self.event_cb.lock() {
            *guard = callback;
        }
    }
}

impl Drop for NullOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(not(any(target_arch = "wasm32", target_env = "ohos")))]
#[path = "output_monitor.rs"]
mod output_monitor;

#[cfg(not(any(target_arch = "wasm32", target_env = "ohos")))]
mod cpal_impl {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use std::time::{Duration, Instant};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, Stream, StreamConfig, SupportedStreamConfig};

    use super::output_monitor::{OutputMonitor, emit_event};
    use super::{AudioOutput, AudioOutputEvent, OutputConfig, OutputEventCallback, RenderCallback};
    use crate::{AudioError, AudioResult};

    const FORMAT_CHECK_INTERVAL: Duration = Duration::from_secs(2);

    enum CpalCmd {
        Start {
            spec: OutputConfig,
            render: RenderCallback,
            reply: Sender<AudioResult<OutputConfig>>,
        },
        Pause(Sender<AudioResult<()>>),
        Resume(Sender<AudioResult<()>>),
        Stop(Sender<AudioResult<()>>),
        Shutdown,
    }

    /// Cross-platform hardware audio output powered by `cpal` (macOS CoreAudio,
    /// Windows WASAPI, Linux ALSA/PipeWire, iOS AudioUnit, Android AAudio/Oboe).
    ///
    /// Owns the non-`Send` `cpal::Stream` on a dedicated lightweight control thread so
    /// [`CpalOutput`] is cleanly `Send` on every platform without `unsafe`.
    pub struct CpalOutput {
        tx: Sender<CpalCmd>,
        running: Arc<AtomicBool>,
        event_cb: Arc<Mutex<Option<OutputEventCallback>>>,
        worker: Option<JoinHandle<()>>,
    }

    impl CpalOutput {
        pub fn new() -> AudioResult<Self> {
            // Probe host & default output device eagerly so headless systems fall back cleanly.
            let host = cpal::default_host();
            let _device = host
                .default_output_device()
                .ok_or_else(|| AudioError::Output("no default audio output device found".into()))?;

            let (tx, rx) = mpsc::channel::<CpalCmd>();
            let running = Arc::new(AtomicBool::new(false));
            let thread_running = Arc::clone(&running);
            let event_cb: Arc<Mutex<Option<OutputEventCallback>>> = Arc::new(Mutex::new(None));
            let thread_event_cb = Arc::clone(&event_cb);

            let worker = thread::Builder::new()
                .name("nsh-audio-cpal".into())
                .spawn(move || {
                    let mut active_stream: Option<Stream> = None;
                    let mut monitor: Option<OutputMonitor> = None;
                    let mut limited_request = None;
                    let mut last_check = Instant::now();
                    loop {
                        let running = thread_running.load(Ordering::Relaxed);
                        let poll_interval = monitor
                            .as_ref()
                            .and_then(|m| m.poll_interval(running))
                            .or_else(|| {
                                (running && limited_request.is_some())
                                    .then_some(FORMAT_CHECK_INTERVAL)
                            });
                        let cmd = if let Some(interval) = poll_interval {
                            match rx.recv_timeout(interval) {
                                Ok(cmd) => cmd,
                                Err(RecvTimeoutError::Timeout) => {
                                    if let Some(ref mut m) = monitor {
                                        m.poll_tick();
                                    }
                                    // A profile switch can keep the same device ID and send no
                                    // route notification. Probe only a downgraded client stream.
                                    if running
                                        && let Some(request) = limited_request
                                        && last_check.elapsed() >= FORMAT_CHECK_INTERVAL
                                    {
                                        last_check = Instant::now();
                                        if stereo_available(request) {
                                            limited_request = None;
                                            emit_event(
                                                &thread_event_cb,
                                                AudioOutputEvent::RouteChanged,
                                            );
                                        }
                                    }
                                    continue;
                                }
                                Err(RecvTimeoutError::Disconnected) => break,
                            }
                        } else {
                            match rx.recv() {
                                Ok(cmd) => cmd,
                                Err(_) => break,
                            }
                        };

                        match cmd {
                            CpalCmd::Start {
                                spec,
                                render,
                                reply,
                            } => {
                                drop(monitor.take());
                                active_stream = None;
                                thread_running.store(false, Ordering::SeqCst);
                                #[cfg(target_os = "ios")]
                                OutputMonitor::prepare_start();
                                match build_cpal_stream(spec, render, Arc::clone(&thread_event_cb))
                                {
                                    Ok((stream, negotiated, device_name)) => {
                                        let new_monitor = OutputMonitor::start(
                                            Arc::clone(&thread_event_cb),
                                            device_name,
                                            #[cfg(target_os = "macos")]
                                            spec,
                                        );
                                        if let Err(err) = stream.play() {
                                            drop(new_monitor);
                                            let _ = reply.send(Err(AudioError::Output(format!(
                                                "cpal stream.play() failed: {err}"
                                            ))));
                                        } else {
                                            limited_request =
                                                spec.limited_by(negotiated).then_some(spec);
                                            last_check = Instant::now();
                                            active_stream = Some(stream);
                                            monitor = Some(new_monitor);
                                            thread_running.store(true, Ordering::SeqCst);
                                            let _ = reply.send(Ok(negotiated));
                                        }
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err));
                                    }
                                }
                            }
                            CpalCmd::Pause(reply) => {
                                let res = if let Some(ref stream) = active_stream {
                                    stream
                                        .pause()
                                        .map_err(|e| AudioError::Output(format!("cpal pause: {e}")))
                                } else {
                                    Ok(())
                                };
                                if res.is_ok() {
                                    thread_running.store(false, Ordering::SeqCst);
                                    if let Some(ref mut m) = monitor {
                                        m.set_active(false);
                                    }
                                }
                                let _ = reply.send(res);
                            }
                            CpalCmd::Resume(reply) => {
                                if let Some(ref mut m) = monitor {
                                    m.prepare_resume();
                                }
                                let res = if let Some(ref stream) = active_stream {
                                    stream
                                        .play()
                                        .map_err(|e| AudioError::Output(format!("cpal play: {e}")))
                                } else {
                                    Ok(())
                                };
                                if res.is_ok() {
                                    thread_running.store(true, Ordering::SeqCst);
                                    if let Some(ref mut m) = monitor {
                                        m.set_active(true);
                                    }
                                }
                                let _ = reply.send(res);
                            }
                            CpalCmd::Stop(reply) => {
                                limited_request = None;
                                drop(monitor.take());
                                active_stream = None;
                                thread_running.store(false, Ordering::SeqCst);
                                let _ = reply.send(Ok(()));
                            }
                            CpalCmd::Shutdown => {
                                drop(monitor.take());
                                drop(active_stream.take());
                                thread_running.store(false, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                    drop(monitor.take());
                    drop(active_stream.take());
                })
                .map_err(|e| {
                    AudioError::Output(format!("failed to spawn cpal control thread: {e}"))
                })?;

            Ok(Self {
                tx,
                running,
                event_cb,
                worker: Some(worker),
            })
        }
    }

    impl AudioOutput for CpalOutput {
        fn start(
            &mut self,
            spec: OutputConfig,
            render: RenderCallback,
        ) -> AudioResult<OutputConfig> {
            let (reply_tx, reply_rx) = mpsc::channel();
            self.tx
                .send(CpalCmd::Start {
                    spec,
                    render,
                    reply: reply_tx,
                })
                .map_err(|_| AudioError::Output("cpal control thread stopped".into()))?;
            reply_rx
                .recv()
                .map_err(|_| AudioError::Output("cpal start response dropped".into()))?
        }

        fn pause(&mut self) -> AudioResult<()> {
            let (reply_tx, reply_rx) = mpsc::channel();
            let _ = self.tx.send(CpalCmd::Pause(reply_tx));
            reply_rx.recv().unwrap_or(Ok(()))
        }

        fn resume(&mut self) -> AudioResult<()> {
            let (reply_tx, reply_rx) = mpsc::channel();
            let _ = self.tx.send(CpalCmd::Resume(reply_tx));
            reply_rx.recv().unwrap_or(Ok(()))
        }

        fn stop(&mut self) -> AudioResult<()> {
            let (reply_tx, reply_rx) = mpsc::channel();
            let _ = self.tx.send(CpalCmd::Stop(reply_tx));
            reply_rx.recv().unwrap_or(Ok(()))
        }

        fn is_running(&self) -> bool {
            self.running.load(Ordering::Relaxed)
        }

        fn backend_name(&self) -> &'static str {
            "cpal"
        }

        fn set_event_callback(&mut self, callback: Option<OutputEventCallback>) {
            if let Ok(mut guard) = self.event_cb.lock() {
                *guard = callback;
            }
        }
    }

    impl Drop for CpalOutput {
        fn drop(&mut self) {
            let _ = self.tx.send(CpalCmd::Shutdown);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn stereo_available(requested: OutputConfig) -> bool {
        cpal::default_host()
            .default_output_device()
            .and_then(|device| select_best_config(&device, requested).ok())
            .is_some_and(|cfg| {
                OutputConfig {
                    sample_rate: cfg.sample_rate().0,
                    channels: cfg.channels(),
                }
                .is_music_format()
            })
    }

    fn best_supported_config(
        configs: impl Iterator<Item = cpal::SupportedStreamConfigRange>,
        requested: OutputConfig,
    ) -> Option<SupportedStreamConfig> {
        configs
            .filter_map(|range| {
                let fmt_score = match range.sample_format() {
                    SampleFormat::F32 => 0,
                    SampleFormat::I16 => 100,
                    SampleFormat::U16 => 200,
                    _ => return None,
                };
                let rate = requested
                    .sample_rate
                    .clamp(range.min_sample_rate().0, range.max_sample_rate().0);
                let candidate = OutputConfig {
                    sample_rate: rate,
                    channels: range.channels(),
                };
                // For music, 48 kHz stereo beats 44.1 kHz mono even for a 44.1 kHz track.
                let distance = fmt_score
                    + u64::from(candidate.channels.abs_diff(requested.channels)) * 1000
                    + u64::from(rate.abs_diff(requested.sample_rate));
                let score = (requested.limited_by(candidate), distance);
                Some((score, range.with_sample_rate(cpal::SampleRate(rate))))
            })
            .min_by_key(|(score, _)| *score)
            .map(|(_, cfg)| cfg)
    }

    fn select_best_config(
        device: &cpal::Device,
        requested: OutputConfig,
    ) -> AudioResult<SupportedStreamConfig> {
        if let Ok(configs) = device.supported_output_configs()
            && let Some(config) = best_supported_config(configs, requested)
        {
            return Ok(config);
        }
        device
            .default_output_config()
            .map_err(|e| AudioError::Output(format!("no supported output config: {e}")))
    }

    fn build_cpal_stream(
        requested: OutputConfig,
        mut render: RenderCallback,
        event_cb: Arc<Mutex<Option<OutputEventCallback>>>,
    ) -> AudioResult<(Stream, OutputConfig, Option<String>)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| AudioError::Output("no default audio output device".into()))?;
        let device_name = device.name().ok();
        let supported = select_best_config(&device, requested)?;
        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();
        let negotiated = OutputConfig {
            sample_rate: stream_config.sample_rate.0,
            channels: stream_config.channels,
        };

        let err_fn = move |err: cpal::StreamError| {
            if matches!(err, cpal::StreamError::DeviceNotAvailable) {
                log::info!("cpal audio output device unavailable -> DeviceDisconnected");
                if let Some(cb) = event_cb.lock().ok().and_then(|g| g.clone()) {
                    cb(AudioOutputEvent::DeviceDisconnected);
                }
            } else {
                log::warn!("cpal audio output stream error: {err}");
            }
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _| {
                    render(data);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => {
                let mut scratch = Vec::<f32>::with_capacity(4096);
                device.build_output_stream(
                    &stream_config,
                    move |data: &mut [i16], _| {
                        scratch.resize(data.len(), 0.0);
                        render(&mut scratch);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                        }
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::U16 => {
                let mut scratch = Vec::<f32>::with_capacity(4096);
                device.build_output_stream(
                    &stream_config,
                    move |data: &mut [u16], _| {
                        scratch.resize(data.len(), 0.0);
                        render(&mut scratch);
                        for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                            let norm = (src.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32;
                            *dst = norm as u16;
                        }
                    },
                    err_fn,
                    None,
                )
            }
            other => {
                return Err(AudioError::Output(format!(
                    "unsupported cpal sample format: {other:?}"
                )));
            }
        }
        .map_err(|e| AudioError::Output(format!("failed to build cpal stream: {e}")))?;

        Ok((stream, negotiated, device_name))
    }

    #[test]
    fn music_prefers_stereo_and_only_probes_a_downgraded_stream() {
        let music = OutputConfig::default();
        let mono = OutputConfig {
            channels: 1,
            ..music
        };
        let stereo = OutputConfig {
            sample_rate: 48_000,
            ..music
        };
        assert!(music.limited_by(mono));
        assert!(!music.limited_by(stereo));
        assert!(!mono.limited_by(mono));
        let options = [mono, stereo].map(|spec| {
            let rate = cpal::SampleRate(spec.sample_rate);
            cpal::SupportedStreamConfigRange::new(
                spec.channels,
                rate,
                rate,
                cpal::SupportedBufferSize::Unknown,
                SampleFormat::F32,
            )
        });
        let selected = best_supported_config(options.into_iter(), music).unwrap();
        assert_eq!(selected.channels(), 2);
        assert_eq!(selected.sample_rate().0, 48_000);
        assert_eq!(
            best_supported_config(options.into_iter(), mono)
                .unwrap()
                .channels(),
            1
        );
    }
}

#[cfg(not(any(target_arch = "wasm32", target_env = "ohos")))]
pub use cpal_impl::CpalOutput;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OhosPcmFormat {
    F32Le,
    S16Le,
}

/// Standard sampling rates accepted by HarmonyOS `OH_AudioStreamBuilder_SetSamplingRate`.
#[allow(dead_code)]
const OHOS_STANDARD_SAMPLE_RATES: &[u32] = &[
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000,
    176_400, 192_000,
];

/// Builds an ordered list of `(sample_rate, channels, format)` candidates for
/// `OH_AudioRenderer` creation, normalizing exotic/multi-channel local files and
/// falling back cleanly to 48 kHz stereo and `S16Le` if hardware rejects `F32Le`
/// or hi-res rates (leaving resampling/downmixing to `PcmConverter`).
#[allow(dead_code)]
fn ohos_candidate_configs(spec: OutputConfig) -> Vec<(u32, u16, OhosPcmFormat)> {
    let req_rate = if OHOS_STANDARD_SAMPLE_RATES.contains(&spec.sample_rate) {
        spec.sample_rate
    } else {
        48_000
    };
    let req_ch = spec.channels.clamp(1, 2);

    let mut out = Vec::with_capacity(4);
    for fmt in [OhosPcmFormat::F32Le, OhosPcmFormat::S16Le] {
        let primary = (req_rate, req_ch, fmt);
        if !out.contains(&primary) {
            out.push(primary);
        }
        let fallback = (48_000, 2, fmt);
        if !out.contains(&fallback) {
            out.push(fallback);
        }
    }
    out
}

#[cfg(target_env = "ohos")]
mod ohos_impl {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use ohos_audio_binding::{
        AudioDataCallbackResult, AudioRenderer, AudioStreamBuilder, DeviceChangeReason,
        EncodingType, InterruptForceType, InterruptHint, InterruptMode, LatencyMode, SampleFormat,
        StreamState, StreamUsage,
    };

    use super::{
        AudioOutput, AudioOutputEvent, OhosPcmFormat, OutputConfig, OutputEventCallback,
        RenderCallback, ohos_candidate_configs,
    };
    use crate::{AudioError, AudioResult};

    /// HarmonyOS / OpenHarmony Tier-1 audio output wrapping `ohos-audio-binding`
    /// (`OH_AudioRenderer`, `>= 0.1.2` with unified `userData` callback storage).
    pub struct OhosAudioOutput {
        renderer: Option<AudioRenderer>,
        running: Arc<AtomicBool>,
        event_cb: Arc<Mutex<Option<OutputEventCallback>>>,
    }

    impl Default for OhosAudioOutput {
        fn default() -> Self {
            Self::new()
        }
    }

    impl OhosAudioOutput {
        pub fn new() -> Self {
            Self {
                renderer: None,
                running: Arc::new(AtomicBool::new(false)),
                event_cb: Arc::new(Mutex::new(None)),
            }
        }

        fn try_start_candidate(
            &self,
            rate: u32,
            channels: u16,
            fmt: OhosPcmFormat,
            render_slot: &Arc<Mutex<Option<RenderCallback>>>,
        ) -> AudioResult<(AudioRenderer, OutputConfig)> {
            let mut builder = AudioStreamBuilder::new_renderer()
                .map_err(|e| AudioError::Output(format!("OHAudio builder create failed: {e}")))?;
            builder
                .sampling_rate(rate as i32)
                .map_err(|e| AudioError::Output(format!("OHAudio sampling_rate failed: {e}")))?;
            builder
                .channel_count(channels as i32)
                .map_err(|e| AudioError::Output(format!("OHAudio channel_count failed: {e}")))?;
            let native_fmt = match fmt {
                OhosPcmFormat::F32Le => SampleFormat::F32Le,
                OhosPcmFormat::S16Le => SampleFormat::S16Le,
            };
            builder
                .sample_format(native_fmt)
                .map_err(|e| AudioError::Output(format!("OHAudio sample_format failed: {e}")))?;
            builder
                .encoding_type(EncodingType::Raw)
                .map_err(|e| AudioError::Output(format!("OHAudio encoding_type failed: {e}")))?;
            builder
                .usage(StreamUsage::Music)
                .map_err(|e| AudioError::Output(format!("OHAudio usage failed: {e}")))?;
            builder
                .latency_mode(LatencyMode::Normal)
                .map_err(|e| AudioError::Output(format!("OHAudio latency_mode failed: {e}")))?;

            if let Err(err) = builder.interrupt_mode(InterruptMode::Share) {
                log::warn!("OHAudio interrupt_mode(Share) failed: {err}");
            }

            let cb_render_slot = Arc::clone(render_slot);
            let mut local_render: Option<RenderCallback> = None;
            let mut scratch = Vec::<f32>::with_capacity(4096);
            builder
                .write_data_callback(move |bytes: &mut [u8]| {
                    let render = match local_render {
                        Some(ref mut r) => r,
                        None => {
                            let taken = cb_render_slot.lock().ok().and_then(|mut g| g.take());
                            match taken {
                                Some(r) => local_render.insert(r),
                                None => return AudioDataCallbackResult::Invalid,
                            }
                        }
                    };
                    match fmt {
                        OhosPcmFormat::F32Le => {
                            let sample_count = bytes.len() / 4;
                            if sample_count == 0 {
                                return AudioDataCallbackResult::Invalid;
                            }
                            scratch.resize(sample_count, 0.0);
                            scratch.fill(0.0);
                            render(&mut scratch);
                            for (dst, &sample) in
                                bytes.as_chunks_mut::<4>().0.iter_mut().zip(scratch.iter())
                            {
                                *dst = sample.clamp(-1.0, 1.0).to_le_bytes();
                            }
                        }
                        OhosPcmFormat::S16Le => {
                            let sample_count = bytes.len() / 2;
                            if sample_count == 0 {
                                return AudioDataCallbackResult::Invalid;
                            }
                            scratch.resize(sample_count, 0.0);
                            scratch.fill(0.0);
                            render(&mut scratch);
                            for (dst, &sample) in
                                bytes.as_chunks_mut::<2>().0.iter_mut().zip(scratch.iter())
                            {
                                let s = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                                *dst = s.to_le_bytes();
                            }
                        }
                    }
                    AudioDataCallbackResult::Valid
                })
                .map_err(|e| AudioError::Output(format!("OHAudio callback setup failed: {e}")))?;

            let device_cb = Arc::clone(&self.event_cb);
            if let Err(err) = builder.output_device_change_callback(move |reason| match reason {
                DeviceChangeReason::OldDeviceUnavailable => {
                    log::info!("OHAudio output device unavailable -> DeviceDisconnected");
                    if let Some(cb) = device_cb.lock().ok().and_then(|g| g.clone()) {
                        cb(AudioOutputEvent::DeviceDisconnected);
                    }
                }
                DeviceChangeReason::NewDeviceAvailable | DeviceChangeReason::Overrode => {
                    if let Some(cb) = device_cb.lock().ok().and_then(|g| g.clone()) {
                        cb(AudioOutputEvent::RouteChanged);
                    }
                }
                other => {
                    log::debug!("OHAudio output device changed: {other:?}");
                }
            }) {
                log::warn!("OHAudio output_device_change_callback setup failed: {err}");
            }

            let interrupt_cb = Arc::clone(&self.event_cb);
            let interrupt_running = Arc::clone(&self.running);
            if let Err(err) =
                builder.interrupt_callback(move |force: InterruptForceType, hint: InterruptHint| {
                    let event = match hint {
                        InterruptHint::Pause | InterruptHint::Mute => {
                            if force == InterruptForceType::Force {
                                interrupt_running.store(false, Ordering::Release);
                            }
                            log::info!("OHAudio interrupt ({force:?}, {hint:?}) -> SystemPause");
                            Some(AudioOutputEvent::SystemPause)
                        }
                        InterruptHint::Stop => {
                            if force == InterruptForceType::Force {
                                interrupt_running.store(false, Ordering::Release);
                            }
                            log::info!("OHAudio interrupt ({force:?}, {hint:?}) -> SystemStop");
                            Some(AudioOutputEvent::SystemStop)
                        }
                        InterruptHint::Resume | InterruptHint::Unmute => {
                            log::info!("OHAudio interrupt ({force:?}, {hint:?}) -> SystemResume");
                            Some(AudioOutputEvent::SystemResume)
                        }
                        InterruptHint::Duck => {
                            log::info!("OHAudio interrupt ({force:?}) -> Duck");
                            Some(AudioOutputEvent::Duck)
                        }
                        InterruptHint::Unduck => {
                            log::info!("OHAudio interrupt ({force:?}, {hint:?}) -> Unduck");
                            Some(AudioOutputEvent::Unduck)
                        }
                        InterruptHint::None => {
                            log::debug!("OHAudio interrupt ({force:?}, None)");
                            None
                        }
                    };
                    if let Some(ev) = event
                        && let Some(cb) = interrupt_cb.lock().ok().and_then(|g| g.clone())
                    {
                        cb(ev);
                    }
                })
            {
                log::warn!("OHAudio interrupt_callback setup failed: {err}");
            }

            let error_cb = Arc::clone(&self.event_cb);
            let error_running = Arc::clone(&self.running);
            if let Err(err) = builder.error_callback(move |err| {
                log::warn!("OHAudio renderer error ({err}) -> SystemStop");
                error_running.store(false, Ordering::Release);
                if let Some(cb) = error_cb.lock().ok().and_then(|g| g.clone()) {
                    cb(AudioOutputEvent::SystemStop);
                }
            }) {
                log::warn!("OHAudio error_callback setup failed: {err}");
            }

            let mut renderer = builder
                .build()
                .map_err(|e| AudioError::Output(format!("OHAudio build failed: {e}")))?;
            let actual_rate = renderer
                .sampling_rate()
                .ok()
                .filter(|&r| r > 0)
                .map(|r| r as u32)
                .unwrap_or(rate);
            let actual_channels = renderer
                .channel_count()
                .ok()
                .filter(|&c| c > 0)
                .map(|c| c as u16)
                .unwrap_or(channels);
            renderer
                .start()
                .map_err(|e| AudioError::Output(format!("OHAudio start failed: {e}")))?;

            log::info!(
                "OHAudio renderer started: requested={}Hz/{}ch/{:?}, actual={}Hz/{}ch",
                rate,
                channels,
                fmt,
                actual_rate,
                actual_channels
            );

            Ok((
                renderer,
                OutputConfig {
                    sample_rate: actual_rate,
                    channels: actual_channels,
                },
            ))
        }
    }

    impl AudioOutput for OhosAudioOutput {
        fn start(
            &mut self,
            spec: OutputConfig,
            render: RenderCallback,
        ) -> AudioResult<OutputConfig> {
            self.stop()?;

            let render_slot = Arc::new(Mutex::new(Some(render)));
            let candidates = ohos_candidate_configs(spec);
            let mut last_err = None;

            for (rate, channels, fmt) in candidates {
                match self.try_start_candidate(rate, channels, fmt, &render_slot) {
                    Ok((renderer, negotiated)) => {
                        self.renderer = Some(renderer);
                        self.running.store(true, Ordering::Release);
                        return Ok(negotiated);
                    }
                    Err(err) => {
                        log::warn!(
                            "OHAudio candidate ({rate}Hz, {channels}ch, {fmt:?}) failed: {err}"
                        );
                        last_err = Some(err);
                        // If the render callback was already moved into a started stream,
                        // do not retry with an empty slot.
                        if render_slot.lock().ok().is_none_or(|g| g.is_none()) {
                            break;
                        }
                    }
                }
            }

            Err(last_err.unwrap_or_else(|| {
                AudioError::Output("OHAudio failed to initialize audio stream".into())
            }))
        }

        fn pause(&mut self) -> AudioResult<()> {
            self.running.store(false, Ordering::Release);
            if let Some(ref mut renderer) = self.renderer {
                match renderer.state() {
                    Ok(StreamState::Running) => {
                        if let Err(err) = renderer.pause() {
                            // The OS may have already force-paused or force-stopped the stream
                            // concurrently; check state before treating ILLEGAL_STATE as an error.
                            let already_inactive = matches!(
                                renderer.state(),
                                Ok(StreamState::Paused
                                    | StreamState::Stopped
                                    | StreamState::Prepared
                                    | StreamState::Released)
                            );
                            if !already_inactive {
                                return Err(AudioError::Output(format!(
                                    "OHAudio pause failed: {err}"
                                )));
                            }
                        }
                    }
                    Ok(
                        StreamState::Paused
                        | StreamState::Stopped
                        | StreamState::Prepared
                        | StreamState::New,
                    ) => {}
                    Ok(StreamState::Released | StreamState::Invalid) | Err(_) => {
                        self.renderer = None;
                    }
                }
            }
            Ok(())
        }

        fn resume(&mut self) -> AudioResult<()> {
            let Some(ref mut renderer) = self.renderer else {
                self.running.store(false, Ordering::Release);
                return Err(AudioError::Output(
                    "OHAudio renderer is not initialized".into(),
                ));
            };
            match renderer.state() {
                Ok(StreamState::Running) => {
                    self.running.store(true, Ordering::Release);
                    Ok(())
                }
                Ok(StreamState::Prepared | StreamState::Paused | StreamState::Stopped) => {
                    renderer
                        .start()
                        .map_err(|e| AudioError::Output(format!("OHAudio resume failed: {e}")))?;
                    self.running.store(true, Ordering::Release);
                    Ok(())
                }
                other => {
                    self.renderer = None;
                    self.running.store(false, Ordering::Release);
                    Err(AudioError::Output(format!(
                        "OHAudio renderer not resumable (state={other:?})"
                    )))
                }
            }
        }

        fn stop(&mut self) -> AudioResult<()> {
            if let Some(mut renderer) = self.renderer.take() {
                let _ = renderer.stop();
                let _ = renderer.flush();
                let _ = renderer.close();
            }
            self.running.store(false, Ordering::Release);
            Ok(())
        }

        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }

        fn backend_name(&self) -> &'static str {
            "ohos-audio"
        }

        fn set_event_callback(&mut self, callback: Option<OutputEventCallback>) {
            if let Ok(mut guard) = self.event_cb.lock() {
                *guard = callback;
            }
        }

        fn poll_external_event(&mut self) -> Option<AudioOutputEvent> {
            if !self.running.load(Ordering::Acquire) {
                return None;
            }
            let Some(ref mut renderer) = self.renderer else {
                self.running.store(false, Ordering::Release);
                return Some(AudioOutputEvent::SystemStop);
            };
            match renderer.state() {
                Ok(StreamState::Running) => None,
                Ok(StreamState::Paused) => {
                    self.running.store(false, Ordering::Release);
                    log::info!(
                        "OHAudio external pause detected via OH_AudioRenderer_GetCurrentState -> SystemPause"
                    );
                    Some(AudioOutputEvent::SystemPause)
                }
                Ok(StreamState::Stopped | StreamState::Prepared | StreamState::New) => {
                    self.running.store(false, Ordering::Release);
                    log::info!(
                        "OHAudio external stop detected via OH_AudioRenderer_GetCurrentState -> SystemStop"
                    );
                    Some(AudioOutputEvent::SystemStop)
                }
                Ok(StreamState::Released | StreamState::Invalid) | Err(_) => {
                    self.renderer = None;
                    self.running.store(false, Ordering::Release);
                    log::warn!("OHAudio renderer invalidated externally -> SystemStop");
                    Some(AudioOutputEvent::SystemStop)
                }
            }
        }
    }

    impl Drop for OhosAudioOutput {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }
}

#[cfg(target_env = "ohos")]
pub use ohos_impl::OhosAudioOutput;

/// Creates the platform's default hardware [`AudioOutput`], falling back gracefully to
/// [`NullOutput`] on headless machines or environments without audio devices.
pub fn default_audio_output() -> Box<dyn AudioOutput> {
    #[cfg(target_env = "ohos")]
    {
        Box::new(OhosAudioOutput::new())
    }

    #[cfg(not(any(target_arch = "wasm32", target_env = "ohos")))]
    {
        match CpalOutput::new() {
            Ok(output) => Box::new(output),
            Err(err) => {
                log::warn!("falling back to NullOutput: {err}");
                Box::new(NullOutput::new())
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    {
        Box::new(NullOutput::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ohos_candidate_configs_prioritize_native_then_fallback_to_48k_and_s16() {
        assert_eq!(
            ohos_candidate_configs(OutputConfig {
                sample_rate: 44_100,
                channels: 2,
            }),
            vec![
                (44_100, 2, OhosPcmFormat::F32Le),
                (48_000, 2, OhosPcmFormat::F32Le),
                (44_100, 2, OhosPcmFormat::S16Le),
                (48_000, 2, OhosPcmFormat::S16Le),
            ]
        );

        // 48 kHz stereo deduplicates primary and fallback for each format.
        assert_eq!(
            ohos_candidate_configs(OutputConfig {
                sample_rate: 48_000,
                channels: 2,
            }),
            vec![
                (48_000, 2, OhosPcmFormat::F32Le),
                (48_000, 2, OhosPcmFormat::S16Le),
            ]
        );

        // Exotic sample rates and surround channel counts normalize cleanly.
        assert_eq!(
            ohos_candidate_configs(OutputConfig {
                sample_rate: 37_800,
                channels: 6,
            }),
            vec![
                (48_000, 2, OhosPcmFormat::F32Le),
                (48_000, 2, OhosPcmFormat::S16Le),
            ]
        );

        assert_eq!(
            ohos_candidate_configs(OutputConfig {
                sample_rate: 0,
                channels: 0,
            }),
            vec![
                (48_000, 1, OhosPcmFormat::F32Le),
                (48_000, 2, OhosPcmFormat::F32Le),
                (48_000, 1, OhosPcmFormat::S16Le),
                (48_000, 2, OhosPcmFormat::S16Le),
            ]
        );
    }
}
