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

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, Stream, StreamConfig, SupportedStreamConfig};

    use super::output_monitor::OutputMonitor;
    use super::{AudioOutput, AudioOutputEvent, OutputConfig, OutputEventCallback, RenderCallback};
    use crate::{AudioError, AudioResult};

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
                    loop {
                        let poll_interval = monitor
                            .as_ref()
                            .and_then(|m| m.poll_interval(thread_running.load(Ordering::Relaxed)));
                        let cmd = if let Some(interval) = poll_interval {
                            match rx.recv_timeout(interval) {
                                Ok(cmd) => cmd,
                                Err(RecvTimeoutError::Timeout) => {
                                    if let Some(ref mut m) = monitor {
                                        m.poll_tick();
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
                                match build_cpal_stream(spec, render, Arc::clone(&thread_event_cb))
                                {
                                    Ok((stream, negotiated, device_name)) => {
                                        let new_monitor = OutputMonitor::start(
                                            Arc::clone(&thread_event_cb),
                                            device_name,
                                        );
                                        if let Err(err) = stream.play() {
                                            drop(new_monitor);
                                            let _ = reply.send(Err(AudioError::Output(format!(
                                                "cpal stream.play() failed: {err}"
                                            ))));
                                        } else {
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

    fn select_best_config(
        device: &cpal::Device,
        requested: OutputConfig,
    ) -> AudioResult<SupportedStreamConfig> {
        if let Ok(configs) = device.supported_output_configs() {
            let mut best: Option<(i64, SupportedStreamConfig)> = None;
            for range in configs {
                let fmt_score = match range.sample_format() {
                    SampleFormat::F32 => 0,
                    SampleFormat::I16 => 100,
                    SampleFormat::U16 => 200,
                    _ => 500,
                };
                let ch_diff = (range.channels() as i64 - requested.channels as i64).abs() * 1000;
                let min_r = range.min_sample_rate().0;
                let max_r = range.max_sample_rate().0;
                let clamped_rate = requested.sample_rate.clamp(min_r, max_r);
                let rate_diff = (clamped_rate as i64 - requested.sample_rate as i64).abs();
                let score = fmt_score + ch_diff + rate_diff;
                let candidate = range.with_sample_rate(cpal::SampleRate(clamped_rate));
                if best.as_ref().map(|(s, _)| score < *s).unwrap_or(true) {
                    best = Some((score, candidate));
                }
            }
            if let Some((_, cfg)) = best {
                return Ok(cfg);
            }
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
/// or hi-res rates (leaving resampling/downmixing to `EngineActor::convert_pcm`).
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
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::{self, NonNull};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use ohos_audio_binding::sys;

    use super::{
        AudioOutput, AudioOutputEvent, OhosPcmFormat, OutputConfig, OutputEventCallback,
        RenderCallback, ohos_candidate_configs,
    };
    use crate::{AudioError, AudioResult};

    fn check_ohos(op: &str, code: sys::OH_AudioStream_Result) -> AudioResult<()> {
        if code == sys::OH_AudioStream_Result_AUDIOSTREAM_SUCCESS {
            Ok(())
        } else {
            Err(AudioError::Output(format!(
                "OHAudio {op} failed (code={code})"
            )))
        }
    }

    struct WriteDataState {
        fmt: OhosPcmFormat,
        render_slot: Arc<Mutex<Option<RenderCallback>>>,
        local_render: Option<RenderCallback>,
        scratch: Vec<f32>,
    }

    /// Single unified `userData` context shared across all OHAudio renderer
    /// callbacks.
    ///
    /// HarmonyOS `libohaudio.so` stores a single shared `userData` slot on
    /// `OH_AudioStreamBuilder` for `SetRendererWriteDataCallback`,
    /// `SetRendererInterruptCallback`, and `SetRendererErrorCallback` (each
    /// overwrites the same field). Passing separate per-callback pointers (as
    /// `ohos-audio-binding 0.1.1` does) causes type-confusion UB/crashes on the
    /// first write callback. Sharing one `SharedCallbackContext` pointer across
    /// all callbacks keeps every trampoline sound regardless of OS layout.
    struct SharedCallbackContext {
        write: Mutex<WriteDataState>,
        event_cb: Arc<Mutex<Option<OutputEventCallback>>>,
        running: Arc<AtomicBool>,
    }

    unsafe extern "C" fn on_write_data(
        _renderer: *mut sys::OH_AudioRenderer,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        audio_data_size: i32,
    ) -> sys::OH_AudioData_Callback_Result {
        if user_data.is_null() || audio_data.is_null() || audio_data_size <= 0 {
            return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
        }
        let ctx = unsafe { &*user_data.cast::<SharedCallbackContext>() };
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(audio_data.cast::<u8>(), audio_data_size as usize)
        };
        match catch_unwind(AssertUnwindSafe(|| {
            let Ok(mut state) = ctx.write.lock() else {
                return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
            };
            if state.local_render.is_none() {
                let taken = state.render_slot.lock().ok().and_then(|mut g| g.take());
                match taken {
                    Some(r) => state.local_render = Some(r),
                    None => {
                        return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
                    }
                }
            }
            let fmt = state.fmt;
            let WriteDataState {
                local_render,
                scratch,
                ..
            } = &mut *state;
            let Some(render) = local_render.as_mut() else {
                return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
            };
            match fmt {
                OhosPcmFormat::F32Le => {
                    let sample_count = bytes.len() / 4;
                    if sample_count == 0 {
                        return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
                    }
                    scratch.resize(sample_count, 0.0);
                    scratch.fill(0.0);
                    render(scratch);
                    for (dst, &sample) in
                        bytes.as_chunks_mut::<4>().0.iter_mut().zip(scratch.iter())
                    {
                        *dst = sample.clamp(-1.0, 1.0).to_le_bytes();
                    }
                }
                OhosPcmFormat::S16Le => {
                    let sample_count = bytes.len() / 2;
                    if sample_count == 0 {
                        return sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID;
                    }
                    scratch.resize(sample_count, 0.0);
                    scratch.fill(0.0);
                    render(scratch);
                    for (dst, &sample) in
                        bytes.as_chunks_mut::<2>().0.iter_mut().zip(scratch.iter())
                    {
                        let s = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        *dst = s.to_le_bytes();
                    }
                }
            }
            sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_VALID
        })) {
            Ok(res) => res,
            Err(_) => sys::OH_AudioData_Callback_Result_AUDIO_DATA_CALLBACK_RESULT_INVALID,
        }
    }

    unsafe extern "C" fn on_device_change(
        _renderer: *mut sys::OH_AudioRenderer,
        user_data: *mut c_void,
        reason: sys::OH_AudioStream_DeviceChangeReason,
    ) {
        if user_data.is_null() {
            return;
        }
        let ctx = unsafe { &*user_data.cast::<SharedCallbackContext>() };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if reason == sys::OH_AudioStream_DeviceChangeReason_REASON_OLD_DEVICE_UNAVAILABLE {
                log::info!("OHAudio output device unavailable -> DeviceDisconnected");
                if let Some(cb) = ctx.event_cb.lock().ok().and_then(|g| g.clone()) {
                    cb(AudioOutputEvent::DeviceDisconnected);
                }
            } else {
                log::debug!("OHAudio output device changed: reason={reason}");
            }
        }));
    }

    unsafe extern "C" fn on_interrupt(
        _renderer: *mut sys::OH_AudioRenderer,
        user_data: *mut c_void,
        force_type: sys::OH_AudioInterrupt_ForceType,
        hint: sys::OH_AudioInterrupt_Hint,
    ) {
        if user_data.is_null() {
            return;
        }
        let ctx = unsafe { &*user_data.cast::<SharedCallbackContext>() };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let is_force =
                force_type == sys::OH_AudioInterrupt_ForceType_AUDIOSTREAM_INTERRUPT_FORCE;
            let event = match hint {
                sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_PAUSE
                | sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_MUTE => {
                    if is_force {
                        ctx.running.store(false, Ordering::Release);
                    }
                    log::info!(
                        "OHAudio interrupt (force={force_type}, hint={hint}) -> SystemPause"
                    );
                    Some(AudioOutputEvent::SystemPause)
                }
                sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_STOP => {
                    if is_force {
                        ctx.running.store(false, Ordering::Release);
                    }
                    log::info!("OHAudio interrupt (force={force_type}, hint={hint}) -> SystemStop");
                    Some(AudioOutputEvent::SystemStop)
                }
                sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_RESUME
                | sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_UNMUTE => {
                    log::info!(
                        "OHAudio interrupt (force={force_type}, hint={hint}) -> SystemResume"
                    );
                    Some(AudioOutputEvent::SystemResume)
                }
                sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_DUCK => {
                    log::info!("OHAudio interrupt (force={force_type}) -> Duck");
                    Some(AudioOutputEvent::Duck)
                }
                sys::OH_AudioInterrupt_Hint_AUDIOSTREAM_INTERRUPT_HINT_UNDUCK => {
                    log::info!("OHAudio interrupt (force={force_type}, hint={hint}) -> Unduck");
                    Some(AudioOutputEvent::Unduck)
                }
                _ => {
                    log::debug!("OHAudio interrupt (force={force_type}, hint={hint})");
                    None
                }
            };
            if let Some(ev) = event
                && let Some(cb) = ctx.event_cb.lock().ok().and_then(|g| g.clone())
            {
                cb(ev);
            }
        }));
    }

    unsafe extern "C" fn on_error(
        _renderer: *mut sys::OH_AudioRenderer,
        user_data: *mut c_void,
        error: sys::OH_AudioStream_Result,
    ) {
        if user_data.is_null() {
            return;
        }
        let ctx = unsafe { &*user_data.cast::<SharedCallbackContext>() };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            log::warn!("OHAudio renderer error (code={error}) -> SystemStop");
            ctx.running.store(false, Ordering::Release);
            if let Some(cb) = ctx.event_cb.lock().ok().and_then(|g| g.clone()) {
                cb(AudioOutputEvent::SystemStop);
            }
        }));
    }

    struct BuilderGuard {
        raw: NonNull<sys::OH_AudioStreamBuilder>,
        ctx: Option<*mut SharedCallbackContext>,
    }

    impl Drop for BuilderGuard {
        fn drop(&mut self) {
            let _ = unsafe { sys::OH_AudioStreamBuilder_Destroy(self.raw.as_ptr()) };
            if let Some(ctx) = self.ctx.take() {
                unsafe {
                    drop(Box::from_raw(ctx));
                }
            }
        }
    }

    struct OhosRenderer {
        raw: Option<NonNull<sys::OH_AudioRenderer>>,
        ctx: Option<*mut SharedCallbackContext>,
    }

    // SAFETY: `OH_AudioRenderer` is controlled exclusively via `&mut self`, and
    // `SharedCallbackContext` is `Send + Sync`.
    unsafe impl Send for OhosRenderer {}

    impl OhosRenderer {
        fn raw_ptr(&self) -> AudioResult<*mut sys::OH_AudioRenderer> {
            self.raw
                .map(NonNull::as_ptr)
                .ok_or_else(|| AudioError::Output("OHAudio renderer is closed".into()))
        }

        fn start(&mut self) -> AudioResult<()> {
            check_ohos("start", unsafe {
                sys::OH_AudioRenderer_Start(self.raw_ptr()?)
            })
        }

        fn pause(&mut self) -> AudioResult<()> {
            check_ohos("pause", unsafe {
                sys::OH_AudioRenderer_Pause(self.raw_ptr()?)
            })
        }

        fn stop(&mut self) -> AudioResult<()> {
            check_ohos("stop", unsafe {
                sys::OH_AudioRenderer_Stop(self.raw_ptr()?)
            })
        }

        fn flush(&mut self) -> AudioResult<()> {
            check_ohos("flush", unsafe {
                sys::OH_AudioRenderer_Flush(self.raw_ptr()?)
            })
        }

        fn state(&mut self) -> AudioResult<sys::OH_AudioStream_State> {
            let mut state: sys::OH_AudioStream_State =
                sys::OH_AudioStream_State_AUDIOSTREAM_STATE_INVALID;
            check_ohos("get_current_state", unsafe {
                sys::OH_AudioRenderer_GetCurrentState(self.raw_ptr()?, &mut state)
            })?;
            Ok(state)
        }

        fn sampling_rate(&mut self) -> AudioResult<i32> {
            let mut rate = 0;
            check_ohos("get_sampling_rate", unsafe {
                sys::OH_AudioRenderer_GetSamplingRate(self.raw_ptr()?, &mut rate)
            })?;
            Ok(rate)
        }

        fn channel_count(&mut self) -> AudioResult<i32> {
            let mut count = 0;
            check_ohos("get_channel_count", unsafe {
                sys::OH_AudioRenderer_GetChannelCount(self.raw_ptr()?, &mut count)
            })?;
            Ok(count)
        }

        fn close(mut self) -> AudioResult<()> {
            self.release_inner()
        }

        fn release_inner(&mut self) -> AudioResult<()> {
            let Some(raw) = self.raw.take() else {
                return Ok(());
            };
            let res = check_ohos("release", unsafe {
                sys::OH_AudioRenderer_Release(raw.as_ptr())
            });
            if res.is_ok() {
                if let Some(ctx) = self.ctx.take() {
                    unsafe {
                        drop(Box::from_raw(ctx));
                    }
                }
            } else {
                // Native release failed; leak context rather than risking UAF.
                let _ = self.ctx.take();
            }
            res
        }
    }

    impl Drop for OhosRenderer {
        fn drop(&mut self) {
            let _ = self.release_inner();
        }
    }

    /// HarmonyOS / OpenHarmony Tier-1 audio output wrapping native OHAudio
    /// (`OH_AudioRenderer`) with a single shared `userData` callback context.
    pub struct OhosAudioOutput {
        renderer: Option<OhosRenderer>,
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
        ) -> AudioResult<(OhosRenderer, OutputConfig)> {
            let mut raw_builder: *mut sys::OH_AudioStreamBuilder = ptr::null_mut();
            check_ohos("builder_create", unsafe {
                sys::OH_AudioStreamBuilder_Create(
                    &mut raw_builder,
                    sys::OH_AudioStream_Type_AUDIOSTREAM_TYPE_RENDERER,
                )
            })?;
            let raw_builder = NonNull::new(raw_builder).ok_or_else(|| {
                AudioError::Output("OH_AudioStreamBuilder_Create returned null".into())
            })?;
            let mut builder = BuilderGuard {
                raw: raw_builder,
                ctx: None,
            };

            let b = builder.raw.as_ptr();
            check_ohos("set_sampling_rate", unsafe {
                sys::OH_AudioStreamBuilder_SetSamplingRate(b, rate as i32)
            })?;
            check_ohos("set_channel_count", unsafe {
                sys::OH_AudioStreamBuilder_SetChannelCount(b, channels as i32)
            })?;
            let native_fmt = match fmt {
                OhosPcmFormat::F32Le => sys::OH_AudioStream_SampleFormat_AUDIOSTREAM_SAMPLE_F32LE,
                OhosPcmFormat::S16Le => sys::OH_AudioStream_SampleFormat_AUDIOSTREAM_SAMPLE_S16LE,
            };
            check_ohos("set_sample_format", unsafe {
                sys::OH_AudioStreamBuilder_SetSampleFormat(b, native_fmt)
            })?;
            check_ohos("set_encoding_type", unsafe {
                sys::OH_AudioStreamBuilder_SetEncodingType(
                    b,
                    sys::OH_AudioStream_EncodingType_AUDIOSTREAM_ENCODING_TYPE_RAW,
                )
            })?;
            check_ohos("set_renderer_info", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererInfo(
                    b,
                    sys::OH_AudioStream_Usage_AUDIOSTREAM_USAGE_MUSIC,
                )
            })?;
            check_ohos("set_latency_mode", unsafe {
                sys::OH_AudioStreamBuilder_SetLatencyMode(
                    b,
                    sys::OH_AudioStream_LatencyMode_AUDIOSTREAM_LATENCY_MODE_NORMAL,
                )
            })?;

            if let Err(err) = check_ohos("set_interrupt_mode", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererInterruptMode(
                    b,
                    sys::OH_AudioInterrupt_Mode_AUDIOSTREAM_INTERRUPT_MODE_SHARE,
                )
            }) {
                log::warn!("OHAudio interrupt_mode(Share) failed: {err}");
            }

            let ctx_ptr = Box::into_raw(Box::new(SharedCallbackContext {
                write: Mutex::new(WriteDataState {
                    fmt,
                    render_slot: Arc::clone(render_slot),
                    local_render: None,
                    scratch: Vec::with_capacity(4096),
                }),
                event_cb: Arc::clone(&self.event_cb),
                running: Arc::clone(&self.running),
            }));
            builder.ctx = Some(ctx_ptr);
            let user_data = ctx_ptr.cast::<c_void>();

            check_ohos("set_write_data_callback", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererWriteDataCallback(
                    b,
                    Some(on_write_data),
                    user_data,
                )
            })?;

            if let Err(err) = check_ohos("set_device_change_callback", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererOutputDeviceChangeCallback(
                    b,
                    Some(on_device_change),
                    user_data,
                )
            }) {
                log::warn!("OHAudio output_device_change_callback setup failed: {err}");
            }

            if let Err(err) = check_ohos("set_interrupt_callback", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererInterruptCallback(
                    b,
                    Some(on_interrupt),
                    user_data,
                )
            }) {
                log::warn!("OHAudio interrupt_callback setup failed: {err}");
            }

            if let Err(err) = check_ohos("set_error_callback", unsafe {
                sys::OH_AudioStreamBuilder_SetRendererErrorCallback(b, Some(on_error), user_data)
            }) {
                log::warn!("OHAudio error_callback setup failed: {err}");
            }

            let mut raw_renderer: *mut sys::OH_AudioRenderer = ptr::null_mut();
            check_ohos("generate_renderer", unsafe {
                sys::OH_AudioStreamBuilder_GenerateRenderer(b, &mut raw_renderer)
            })?;
            let raw_renderer = NonNull::new(raw_renderer).ok_or_else(|| {
                AudioError::Output("OH_AudioStreamBuilder_GenerateRenderer returned null".into())
            })?;

            // Transfer callback context ownership to the live renderer before
            // dropping the builder.
            let transferred_ctx = builder.ctx.take();
            drop(builder);

            let mut renderer = OhosRenderer {
                raw: Some(raw_renderer),
                ctx: transferred_ctx,
            };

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
            renderer.start()?;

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
                    Ok(sys::OH_AudioStream_State_AUDIOSTREAM_STATE_RUNNING) => {
                        if let Err(err) = renderer.pause() {
                            // The OS may have already force-paused or force-stopped the stream
                            // concurrently; check state before treating ILLEGAL_STATE as an error.
                            let already_inactive = matches!(
                                renderer.state(),
                                Ok(sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PAUSED
                                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_STOPPED
                                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PREPARED
                                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_RELEASED)
                            );
                            if !already_inactive {
                                return Err(err);
                            }
                        }
                    }
                    Ok(
                        sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PAUSED
                        | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_STOPPED
                        | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PREPARED
                        | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_NEW,
                    ) => {}
                    Ok(_) | Err(_) => {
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
                Ok(sys::OH_AudioStream_State_AUDIOSTREAM_STATE_RUNNING) => {
                    self.running.store(true, Ordering::Release);
                    Ok(())
                }
                Ok(
                    sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PREPARED
                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PAUSED
                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_STOPPED,
                ) => {
                    renderer.start()?;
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
                Ok(sys::OH_AudioStream_State_AUDIOSTREAM_STATE_RUNNING) => None,
                Ok(sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PAUSED) => {
                    self.running.store(false, Ordering::Release);
                    log::info!(
                        "OHAudio external pause detected via OH_AudioRenderer_GetCurrentState -> SystemPause"
                    );
                    Some(AudioOutputEvent::SystemPause)
                }
                Ok(
                    sys::OH_AudioStream_State_AUDIOSTREAM_STATE_STOPPED
                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_PREPARED
                    | sys::OH_AudioStream_State_AUDIOSTREAM_STATE_NEW,
                ) => {
                    self.running.store(false, Ordering::Release);
                    log::info!(
                        "OHAudio external stop detected via OH_AudioRenderer_GetCurrentState -> SystemStop"
                    );
                    Some(AudioOutputEvent::SystemStop)
                }
                Ok(_) | Err(_) => {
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
