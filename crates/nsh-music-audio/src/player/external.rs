//! Playback in a source's own player. The engine owns the queue and clock.
//! A single serial worker keeps plugin I/O off both the audio and UI threads.
use super::*;
use nsh_music_core::{model::RemoteState, source::MusicSource};

pub type SourceResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn MusicSource>> + Send + Sync>;
type Job = Box<dyn FnOnce() + Send>;
type Answer = Result<Option<RemoteState>, SourceError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Start,
    Pause,
    Resume,
    Seek(u64),
    Volume,
    Poll,
}

pub(super) struct Reply {
    generation: u64,
    sequence: u64,
    op: Op,
    result: Answer,
}

struct Session {
    source: Arc<dyn MusicSource>,
    sequence: u64,
    position: u64,
    anchor: Instant,
    command: Instant,
    polled: Instant,
    polling: bool,
    failures: u8,
    waiting: u8,
}

#[derive(Default)]
pub(super) struct External {
    pub resolver: Option<SourceResolver>,
    pub events: Option<Sender<EngineCommand>>,
    jobs: Option<Sender<Job>>,
    generation: u64,
    session: Option<Session>,
}

impl External {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    pub fn resolve(&self, track: &Track) -> Option<Arc<dyn MusicSource>> {
        self.resolver.as_ref()?(&track.source)
    }

    fn dispatch(&mut self, op: Op, work: impl FnOnce(&dyn MusicSource) -> Answer + Send + 'static) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(events) = self.events.clone() else {
            return;
        };
        if op != Op::Poll {
            session.sequence = session.sequence.wrapping_add(1);
            if op != Op::Volume {
                session.command = Instant::now();
            }
        }
        let generation = self.generation;
        let sequence = session.sequence;
        let source = session.source.clone();
        let jobs = self.jobs.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            thread::spawn(move || {
                for job in rx {
                    job();
                }
            });
            tx
        });
        let _ = jobs.send(Box::new(move || {
            let result = work(source.as_ref());
            let _ = events.send(EngineCommand::ExternalReply(Reply {
                generation,
                sequence,
                op,
                result,
            }));
        }));
    }

    pub fn detach(&mut self, pause: bool) {
        if pause
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.source.can("remotePause"))
        {
            self.dispatch(Op::Pause, |src| src.remote_pause().map(|_| None));
        }
        self.generation = self.generation.wrapping_add(1);
        self.session = None;
    }
}

impl EngineActor {
    pub(super) fn start_external(&mut self, source: Arc<dyn MusicSource>, index: usize) {
        self.abort_active_prefetch();
        self.decoder = None;
        self.atomics.playing.store(false, Ordering::Release);
        if self.output_request.is_some() {
            let _ = self.output.pause();
        }
        self.clear_ring_and_timeline(0);
        self.atomics.clear_spectrum();
        self.last_published_spectrum = [0.; SPECTRUM_BANDS];
        self.signals
            .spectrum_tx
            .send_replace(self.last_published_spectrum);
        self.snapshot.decoder_backend.clear();
        self.snapshot.stream_format.clear();
        let id = &self.snapshot.queue[index].source;
        let mut ids = Vec::new();
        let mut start = 0;
        let push = |idx: usize| {
            let track = &self.snapshot.queue[idx];
            if &track.source == id {
                if idx == index {
                    start = ids.len();
                }
                ids.push(track.id.clone());
            }
        };
        if self.snapshot.shuffle && !self.shuffle_order.is_empty() {
            self.shuffle_order.iter().copied().for_each(push);
        } else {
            (0..self.snapshot.queue.len()).for_each(push);
        }
        let now = Instant::now();
        self.external.session = Some(Session {
            source,
            sequence: 0,
            position: 0,
            anchor: now,
            command: now,
            polled: now,
            polling: false,
            failures: 0,
            waiting: 4,
        });
        self.external.dispatch(Op::Start, move |src| {
            if !src.can("remotePlay") {
                return Err(SourceError::Unsupported);
            }
            src.remote_play(&ids, start, 0).map(|_| None)
        });
        self.maybe_refill_queue();
    }

    pub(super) fn external_volume(&mut self) {
        if self
            .external
            .session
            .as_ref()
            .is_some_and(|s| s.source.can("remoteVolume"))
        {
            let percent = if self.snapshot.muted {
                0
            } else {
                (self.snapshot.volume * 100.).round() as i32
            };
            self.external.dispatch(Op::Volume, move |src| {
                src.remote_volume(percent).map(|_| None)
            });
        }
    }

    pub(super) fn external_pause(&mut self, pause: bool) {
        if self.snapshot.status.is_loading() {
            self.pending_pause_after_load = pause;
            return;
        }
        let capability = if pause { "remotePause" } else { "remoteResume" };
        if !self
            .external
            .session
            .as_ref()
            .is_some_and(|s| s.source.can(capability))
        {
            self.snapshot.source_error = Some(SourceError::Unsupported);
            self.publish_snapshot();
            return;
        }
        if pause {
            self.external
                .dispatch(Op::Pause, |src| src.remote_pause().map(|_| None));
        } else {
            self.external
                .dispatch(Op::Resume, |src| src.remote_resume().map(|_| None));
        }
    }

    pub(super) fn external_seek(&mut self, pos: u64) {
        if !self
            .external
            .session
            .as_ref()
            .is_some_and(|s| s.source.can("remoteSeek"))
        {
            return;
        }
        self.external.dispatch(Op::Seek(pos), move |src| {
            src.remote_seek(pos.min(i64::MAX as u64) as i64)
                .map(|_| None)
        });
    }

    fn set_external_position(&mut self, pos: u64) {
        if let Some(session) = &mut self.external.session {
            session.anchor = Instant::now();
            session.position = pos;
        }
        self.snapshot.position_ms = pos;
        self.atomics.reset_timeline(pos);
    }

    pub(super) fn tick_external(&mut self) {
        if !self.snapshot.status.is_playing() || self.is_epoch_stale(self.snapshot.epoch) {
            return;
        }
        let Some(session) = self.external.session.as_mut() else {
            return;
        };
        let polling = session.source.can("remoteState");
        if self.last_position_publish.elapsed() >= Duration::from_millis(100) {
            self.last_position_publish = Instant::now();
            let mut pos = session
                .position
                .saturating_add(session.anchor.elapsed().as_millis() as u64);
            if self.snapshot.duration_ms > 0 {
                pos = pos.min(self.snapshot.duration_ms);
            }
            self.snapshot.position_ms = pos;
            self.atomics.reset_timeline(pos);
            self.publish_position();
            if self.last_remote_pos_sync.elapsed() >= Duration::from_secs(5) {
                self.remote.update_playback_full(
                    RemotePlaybackStatus::Playing,
                    pos,
                    self.snapshot.duration_ms,
                    0,
                );
                self.last_remote_pos_sync = Instant::now();
            }
        }
        if polling
            && let Some(s) = self.external.session.as_mut()
            && !s.polling
            && s.polled.elapsed() >= Duration::from_secs(1)
        {
            s.polling = true;
            s.polled = Instant::now();
            self.external.dispatch(Op::Poll, |src| src.remote_state());
        }
    }

    pub(super) fn external_reply(&mut self, reply: Reply) {
        if reply.generation != self.external.generation || self.is_epoch_stale(self.snapshot.epoch)
        {
            return;
        }
        let Some(session) = self.external.session.as_mut() else {
            return;
        };
        if reply.op == Op::Poll {
            session.polling = false;
            if session.sequence != reply.sequence || !self.snapshot.status.is_playing() {
                return;
            }
        }
        let result = match reply.result {
            Err(err) => {
                if reply.op == Op::Poll
                    && !matches!(err, SourceError::SignIn(_) | SourceError::Setup(_))
                {
                    session.failures += 1;
                    if session.failures < 3 {
                        return;
                    }
                }
                // A rejected control did not stop the actual player. Keep
                // following it and let a later pause/seek retry the command.
                if matches!(reply.op, Op::Start | Op::Poll) {
                    self.external.detach(false);
                    self.snapshot.status = PlaybackStatus::Error(err.to_string());
                }
                self.snapshot.source_error = Some(err);
                self.sync_remote_metadata();
                self.publish_snapshot();
                return;
            }
            Ok(result) => result,
        };
        if reply.op != Op::Poll {
            self.snapshot.source_error = None;
        }
        match reply.op {
            Op::Start | Op::Resume => {
                self.snapshot.status = PlaybackStatus::Playing;
                session.anchor = Instant::now();
                session.command = session.anchor;
                session.polled = session.anchor;
                if self.pending_pause_after_load {
                    self.pending_pause_after_load = false;
                    self.external_pause(true);
                }
            }
            Op::Pause => {
                self.snapshot.status = PlaybackStatus::Paused;
                self.set_external_position(self.snapshot.position_ms);
            }
            Op::Seek(pos) => self.set_external_position(pos),
            Op::Volume => {}
            Op::Poll => {
                session.failures = 0;
                let current = self
                    .snapshot
                    .current_track
                    .as_ref()
                    .expect("external track");
                let different = result
                    .as_ref()
                    .is_some_and(|s| !s.track_id.is_empty() && s.track_id != current.id);
                if session.waiting > 0 {
                    session.waiting -= 1;
                    if session.waiting > 0
                        && (different || result.as_ref().is_none_or(|s| !s.playing))
                    {
                        return;
                    }
                }
                if session.command.elapsed() < Duration::from_millis(1500) {
                    return;
                }
                session.waiting = 0;
                let Some(state) = result else {
                    self.external_ended();
                    return;
                };
                if different {
                    if self.snapshot.repeat == RepeatMode::One {
                        self.load_current_track(None);
                        return;
                    }
                    let Some(index) = self
                        .snapshot
                        .queue
                        .iter()
                        .position(|t| t.id == state.track_id && t.source == current.source)
                    else {
                        // A listener took over elsewhere. Never pause their unrelated track.
                        self.external.detach(false);
                        self.snapshot.status = PlaybackStatus::Stopped;
                        self.sync_remote_metadata();
                        self.publish_snapshot();
                        return;
                    };
                    let track = self.snapshot.queue[index].clone();
                    self.snapshot.current_index = Some(index);
                    self.snapshot.duration_ms = track.duration.max(0) as u64;
                    self.snapshot.current_track = Some(track);
                    if let Some(cursor) = self.shuffle_order.iter().position(|i| *i == index) {
                        self.shuffle_cursor = cursor;
                    }
                }
                if state.duration > 0 {
                    self.snapshot.duration_ms = state.duration as u64;
                }
                let duration = self.snapshot.duration_ms;
                let pos = state.position.max(0) as u64;
                if !state.playing
                    && !different
                    && duration > 0
                    && pos > 0
                    && pos.saturating_add(2500) >= duration
                {
                    self.external_ended();
                    return;
                }
                self.snapshot.status = if state.playing {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::Paused
                };
                if (0..=100).contains(&state.volume) && !self.snapshot.muted {
                    self.snapshot.volume = state.volume as f32 / 100.;
                    self.atomics.set_volume(self.effective_volume());
                }
                self.set_external_position(if duration > 0 { pos.min(duration) } else { pos });
            }
        }
        self.sync_remote_metadata();
        self.publish_snapshot();
    }

    fn external_ended(&mut self) {
        self.external.detach(false);
        if self.snapshot.repeat == RepeatMode::One {
            self.load_current_track(None);
        } else {
            self.advance_next(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_music_core::model::{PlaybackMode, SourceInfo};

    #[derive(Default)]
    struct Device {
        calls: Mutex<Vec<String>>,
    }

    impl Device {
        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }
    impl MusicSource for Device {
        fn info(&self) -> SourceInfo {
            SourceInfo {
                id: "speaker".into(),
                playback: PlaybackMode::Remote,
                ..Default::default()
            }
        }
        fn can(&self, what: &str) -> bool {
            what.starts_with("remote")
        }
        fn remote_play(&self, ids: &[String], start: usize, pos: i64) -> Result<(), SourceError> {
            self.record(format!("play {} {start} {pos}", ids.join(",")));
            if ids[start] == "deny" {
                return Err(SourceError::SignIn("login".into()));
            }
            if ids[start] == "slow" {
                thread::sleep(Duration::from_millis(120));
            }
            Ok(())
        }
        fn remote_pause(&self) -> Result<(), SourceError> {
            self.record("pause".into());
            Ok(())
        }
        fn remote_resume(&self) -> Result<(), SourceError> {
            self.record("resume".into());
            Ok(())
        }
        fn remote_seek(&self, pos: i64) -> Result<(), SourceError> {
            self.record(format!("seek {pos}"));
            if pos == 5555 {
                return Err(SourceError::Message("seek refused".into()));
            }
            Ok(())
        }
        fn remote_volume(&self, v: i32) -> Result<(), SourceError> {
            self.record(format!("volume {v}"));
            Ok(())
        }
        fn remote_state(&self) -> Answer {
            self.record("poll".into());
            Ok(Some(RemoteState {
                track_id: "next".into(),
                position: 2350,
                duration: 80000,
                playing: true,
                volume: 45,
                ..Default::default()
            }))
        }
    }
    fn wait(predicate: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(6);
        while !predicate() {
            assert!(
                Instant::now() < until,
                "external playback state did not settle"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn external_controls_filter_queue_follow_device_and_ignore_stale_starts() {
        let dir = std::env::temp_dir().join(format!("nsh-external-{}", std::process::id()));
        let engine = AudioEngine::with_output(
            AudioEngineConfig {
                cache: StreamCacheConfig {
                    cache_dir: dir.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
            Box::new(crate::NullOutput::with_tick_interval(
                Duration::from_millis(5),
            )),
        )
        .unwrap();
        let device = Arc::new(Device::default());
        let src = device.clone();
        engine.set_external_resolver(Arc::new(move |id| {
            (id == "speaker").then(|| src.clone() as Arc<dyn MusicSource>)
        }));
        engine.set_stream_resolver(Some(Arc::new(|_, _| {
            panic!("remote playback must not resolve a stream")
        })));
        let track = |id: &str| Track {
            id: id.into(),
            source: "speaker".into(),
            duration: 70000,
            ..Default::default()
        };
        engine.play_queue(
            vec![
                track("one"),
                Track {
                    source: "different".into(),
                    ..track("foreign")
                },
                track("two"),
                track("next"),
            ],
            2,
        );
        wait(|| engine.snapshot().status.is_playing());
        engine.seek(1234);
        engine.set_volume(0.27);
        engine.pause();
        wait(|| engine.snapshot().status.is_paused());
        engine.play();
        wait(|| engine.snapshot().status.is_playing());
        assert_eq!(
            &device.calls.lock().unwrap()[..5],
            [
                "play one,two,next 1 0",
                "seek 1234",
                "volume 27",
                "pause",
                "resume"
            ]
        );
        wait(|| engine.snapshot().current_index == Some(3));
        let snap = engine.snapshot();
        assert_eq!(snap.duration_ms, 80000);
        assert!(snap.position_ms >= 2350);
        assert_eq!(snap.volume, 0.45);
        engine.seek(5555);
        wait(|| {
            matches!(
                engine.snapshot().source_error,
                Some(SourceError::Message(_))
            )
        });
        assert!(engine.snapshot().status.is_playing());
        engine.pause();
        wait(|| engine.snapshot().status.is_paused());
        engine.play_track(track("slow"));
        wait(|| {
            device
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.starts_with("play slow"))
        });
        engine.clear_queue();
        wait(|| {
            engine.snapshot().current_track.is_none()
                && device
                    .calls
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|s| s == "pause")
        });
        assert_eq!(engine.snapshot().status, PlaybackStatus::Stopped);
        engine.play_track(track("deny"));
        wait(|| matches!(engine.snapshot().source_error, Some(SourceError::SignIn(_))));
        assert!(matches!(engine.snapshot().status, PlaybackStatus::Error(_)));
        engine.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
