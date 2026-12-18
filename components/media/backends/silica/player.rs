/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The player behind a media element. One thread per player hands what the
//! element fetches to a decoder process, and shows its frames and plays its
//! sound when they are due. It waits for what comes next and never polls.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::warn;
use malloc_size_of_derive::MallocSizeOf;
use servo_base::generic_channel::{self, GenericCallback};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{
    PlaybackState, Player, PlayerError, PlayerEvent, SeekLock, SeekLockMsg, StreamType,
};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::{MediaInstance, MediaInstanceError};
use silica_native::{
    CapHandle, ObjectType, OwnedObject, WaitMode, rights, signal_notification, wait_notification,
};
use silica_protocols::media::session::{AudioCodec, StreamInfo, VideoCodec};

use crate::input::Input;
use crate::session::{DecodeSession, Failed};
use crate::sound::Sound;

/// How much of the resource is kept at most.
const KEPT: u64 = 64 << 20;
/// Stop fetching with this much ahead of the decoder...
const AHEAD: u64 = 16 << 20;
/// ...also from a server that has to send all again to go on...
const AHEAD_WITHOUT_RANGES: u64 = 48 << 20;
/// ...and go on when it has this much left.
const AHEAD_LOW: u64 = 4 << 20;
/// Kept for a page that is not shown.
const KEPT_AT_REST: u64 = 1 << 20;
/// What is wanted this little after what is being fetched is waited for.
const SOON: u64 = 1 << 20;

/// Bytes a decoder gets, as a power of two: what video of up to 1280x720
/// needs, and the most.
const DECODER_BITS: u8 = 26;
const DECODER_BITS_MAX: u8 = 28;

/// The element hears of the position at least this often.
const POSITION_EVERY: Duration = Duration::from_millis(100);
const MEASURE_EVERY: Duration = Duration::from_secs(1);
/// The end of the tracks and of the resource may lie this far apart.
const END_TOLERANCE_US: f64 = 1e6;

struct Pixels(Arc<Vec<u8>>);

impl malloc_size_of::MallocSizeOf for Pixels {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        malloc_size_of::MallocConditionalSizeOf::conditional_size_of(&self.0, ops)
    }
}

impl Buffer for Pixels {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

enum Command {
    Data(Vec<u8>),
    EndOfData,
    /// The size of the whole resource.
    Size(u64),
    /// Whether the server gives it from any offset.
    Ranges(bool),
    Seek(f64),
    Stop,
}

/// What the element set.
#[derive(Clone, Copy, PartialEq)]
struct Settings {
    paused: bool,
    suspended: bool,
    muted: bool,
    instance_muted: bool,
    volume: f64,
    rate: f64,
    audio: bool,
    video: bool,
}

struct State {
    settings: Settings,
    duration: Option<f64>,
    buffered: Option<Range<f64>>,
    commands: VecDeque<Command>,
}

#[derive(MallocSizeOf)]
pub struct SilicaPlayer {
    id: usize,
    seekable: bool,
    #[ignore_malloc_size_of = "Shared with the player's thread"]
    state: Arc<Mutex<State>>,
    /// Wakes the player's thread.
    #[ignore_malloc_size_of = "A capability"]
    bell: Option<CapHandle>,
}

impl SilicaPlayer {
    pub fn new(
        id: usize,
        stream_type: StreamType,
        events: GenericCallback<PlayerEvent>,
        video: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        graph: Option<Arc<Mutex<dyn AudioRenderer>>>,
    ) -> Self {
        let settings = Settings {
            paused: true,
            suspended: false,
            muted: false,
            instance_muted: false,
            volume: 1.,
            rate: 1.,
            audio: true,
            video: true,
        };
        let state = Arc::new(Mutex::new(State {
            settings,
            duration: None,
            buffered: None,
            commands: VecDeque::new(),
        }));
        let thread_state = state.clone();
        let wake = OwnedObject::new(ObjectType::Notification, 0);
        let bell = wake.as_ref().and_then(|wake| wake.derive(rights::WRITE, 1));
        if let Some(wake) = wake.filter(|_| stream_type == StreamType::Seekable) {
            let errors = events.clone();
            let started = std::thread::Builder::new()
                .name(format!("MediaPlayer{id}"))
                .spawn(move || {
                    Worker::new(thread_state, settings, events, video, graph, wake).run()
                });
            if let Err(error) = started {
                let _ = errors.send(PlayerEvent::Error(error.to_string()));
            }
        }
        Self {
            id,
            seekable: stream_type == StreamType::Seekable,
            state,
            bell,
        }
    }

    fn ring(&self) {
        if let Some(bell) = &self.bell {
            signal_notification(bell.slot());
        }
    }

    fn tell(&self, command: Command) -> Result<(), PlayerError> {
        self.state.lock().unwrap().commands.push_back(command);
        self.ring();
        Ok(())
    }

    fn set(&self, change: impl FnOnce(&mut Settings)) -> Result<(), PlayerError> {
        change(&mut self.state.lock().unwrap().settings);
        self.ring();
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings
    }
}

impl Player for SilicaPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        self.set(|settings| settings.paused = false)
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.set(|settings| settings.paused = true)
    }

    fn paused(&self) -> bool {
        self.settings().paused
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.pause()?;
        self.tell(Command::Stop)
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        if !self.seekable {
            return Err(PlayerError::NonSeekableStream);
        }
        self.tell(Command::Seek(time.max(0.)))
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let duration = self.state.lock().unwrap().duration;
        duration
            .filter(|_| self.seekable)
            .map(|end| 0. ..end)
            .into_iter()
            .collect()
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        self.set(|settings| settings.muted = muted)
    }

    fn muted(&self) -> bool {
        self.settings().muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.set(|settings| settings.volume = volume.clamp(0., 1.))
    }

    fn volume(&self) -> f64 {
        self.settings().volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        self.tell(Command::Size(size))
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        self.tell(Command::Ranges(seekable))
    }

    /// Fetching ahead depends on what is kept, not on this.
    fn set_download_buffering_enabled(&self, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, rate: f64) -> Result<(), PlayerError> {
        self.set(|settings| settings.rate = rate)
    }

    fn playback_rate(&self) -> f64 {
        self.settings().rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        self.tell(Command::Data(data))
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.tell(Command::EndOfData)
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        let buffered = self.state.lock().unwrap().buffered.clone();
        buffered.into_iter().collect()
    }

    fn set_stream(&self, _stream: &MediaStreamId, _only_stream: bool) -> Result<(), PlayerError> {
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        if stream_index != 0 {
            return Err(PlayerError::SetTrackFailed);
        }
        self.set(|settings| settings.audio = enabled)
    }

    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        if stream_index != 0 {
            return Err(PlayerError::SetTrackFailed);
        }
        self.set(|settings| settings.video = enabled)
    }
}

impl MediaInstance for SilicaPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, muted: bool) -> Result<(), MediaInstanceError> {
        self.set(|settings| settings.instance_muted = muted)
            .map_err(|_| MediaInstanceError)
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.set(|settings| settings.suspended = true)
            .map_err(|_| MediaInstanceError)
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.set(|settings| settings.suspended = false)
            .map_err(|_| MediaInstanceError)
    }
}

impl Drop for SilicaPlayer {
    fn drop(&mut self) {
        let _ = self.tell(Command::Stop);
    }
}

/// The time in the media, in microseconds.
struct Clock {
    at_us: f64,
    /// When it was `at_us`, while it runs.
    since: Option<Instant>,
    rate: f64,
}

impl Clock {
    fn now_us(&self) -> f64 {
        let ran = self.since.map_or(0., |since| since.elapsed().as_secs_f64());
        self.at_us + ran * 1e6 * self.rate
    }

    fn set(&mut self, at_us: f64) {
        self.at_us = at_us;
        self.since = self.since.map(|_| Instant::now());
    }

    fn set_rate(&mut self, rate: f64) {
        self.set(self.now_us());
        self.rate = rate;
    }

    fn run(&mut self, runs: bool) {
        if runs != self.since.is_some() {
            self.at_us = self.now_us();
            self.since = runs.then(Instant::now);
        }
    }

    /// Agree with the sound, whose position is known to some milliseconds.
    fn follow(&mut self, heard_us: f64) {
        let error = heard_us - self.now_us();
        if error.abs() > 40_000. {
            self.set(heard_us);
        } else {
            self.at_us += error / 8.;
        }
    }
}

/// How long it takes to play `media_us` at `rate`, up to an hour.
pub(crate) fn real_time(media_us: f64, rate: f64) -> Duration {
    Duration::from_secs_f64((media_us / rate / 1e6).clamp(0., 3600.))
}

#[derive(Clone, Copy, PartialEq)]
enum Fetch {
    /// Data comes, and follows what is kept.
    Runs,
    /// There is enough for now. Whether data came that was not kept.
    Stopped { missed: bool },
    Done,
}

/// Why a player cannot go on.
enum End {
    /// The element does not need it any more.
    Stopped,
    Error(String),
    /// The decoder failed. What it was given could need more memory.
    Decoder,
}

impl From<Failed> for End {
    fn from(_: Failed) -> Self {
        Self::Decoder
    }
}

struct Worker {
    state: Arc<Mutex<State>>,
    settings: Settings,
    events: GenericCallback<PlayerEvent>,
    video: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    graph: Option<Arc<Mutex<dyn AudioRenderer>>>,
    wake: OwnedObject,

    input: Input,
    size: Option<u64>,
    ranges: bool,
    fetch: Fetch,
    /// The offset the decoder is to go on at, and which of its requests that
    /// answers; none for its start.
    wanted: Option<(Option<u64>, u64)>,

    session: Option<DecodeSession>,
    decoder_bits: u8,
    /// Known once the decoder recognised the resource.
    info: Option<StreamInfo>,

    sound: Option<Sound>,
    clock: Clock,
    /// The next output is the first, or the first after a seek: it is not
    /// waited for its time, but time waits for it.
    first: bool,
    /// The element knows that it can play.
    ready: bool,
    /// Paused with what it shows: its decoder ended, and starts again where
    /// it is when it plays or seeks. A page holds many paused elements (sounds
    /// it plays now and then): none of them holds a decoder's memory.
    parked: bool,
    seek: Option<f64>,
    ended: bool,
    /// When the last frame shown ends.
    shown_to_us: f64,
    position_at: Instant,
    measured_at: Option<Instant>,
}

impl Worker {
    fn new(
        state: Arc<Mutex<State>>,
        settings: Settings,
        events: GenericCallback<PlayerEvent>,
        video: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        graph: Option<Arc<Mutex<dyn AudioRenderer>>>,
        wake: OwnedObject,
    ) -> Self {
        Self {
            state,
            settings,
            events,
            video,
            graph,
            wake,
            input: Input::default(),
            size: None,
            ranges: false,
            fetch: Fetch::Runs,
            wanted: None,
            session: None,
            decoder_bits: DECODER_BITS,
            info: None,
            sound: None,
            clock: Clock {
                at_us: 0.,
                since: None,
                rate: settings.rate,
            },
            first: true,
            ready: false,
            parked: false,
            seek: None,
            ended: false,
            shown_to_us: 0.,
            position_at: Instant::now(),
            measured_at: None,
        }
    }

    fn tell(&self, event: PlayerEvent) {
        if let Err(error) = self.events.send(event) {
            warn!("A media element does not hear from its player: {error:?}");
        }
    }

    fn run(mut self) {
        self.tell(PlayerEvent::NeedData);
        let end = loop {
            let wait = match self.turn() {
                Ok(None) => WaitMode::Forever,
                Ok(Some(due)) => WaitMode::TimeoutNs(due.as_nanos().max(1) as u64),
                Err(end) => break end,
            };
            wait_notification(self.wake.slot(), wait);
        };
        match end {
            End::Stopped => self.tell(PlayerEvent::StateChanged(PlaybackState::Stopped)),
            End::Error(error) => self.tell(PlayerEvent::Error(error)),
            End::Decoder => self.tell(PlayerEvent::Error("The media decoder failed".into())),
        }
    }

    /// Do all there is to do now. Returns when there is more if nothing
    /// happens before.
    fn turn(&mut self) -> Result<Option<Duration>, End> {
        loop {
            let (settings, commands) = {
                let mut state = self.state.lock().unwrap();
                (state.settings, std::mem::take(&mut state.commands))
            };
            for command in commands {
                self.obey(command)?;
            }
            self.apply(settings);
            if settings.suspended {
                self.rest();
                return Ok(None);
            }
            if self.parked {
                if settings.paused && self.seek.is_none() {
                    return Ok(None);
                }
                self.parked = false;
            }
            let mut session = match self.session.take() {
                Some(session) => session,
                None if self.fetch == Fetch::Runs && self.input.range().is_empty() => {
                    return Ok(None);
                },
                None => self.start_decoder()?,
            };
            match self.advance(&mut session) {
                Err(End::Decoder) if self.decoder_bits < DECODER_BITS_MAX => self.decoder_bits += 1,
                Err(end) => return Err(end),
                Ok(_) if settings.paused && self.ready && !self.first => {
                    self.park();
                    return Ok(None);
                },
                Ok(due) => {
                    self.session = Some(session);
                    return Ok(due);
                },
            }
        }
    }

    /// The page is not shown, and may never be again: hold nothing for it that
    /// can be had again. It goes on where it is now.
    fn rest(&mut self) {
        self.clock.run(false);
        if let Some(sound) = &mut self.sound {
            sound.flush();
        }
        self.session = None;
        if self.input.len() > KEPT_AT_REST {
            if self.fetch == Fetch::Runs {
                self.tell(PlayerEvent::EnoughData);
            }
            self.fetch = Fetch::Stopped { missed: true };
            self.input.restart(0);
        }
    }

    /// Paused, and the element has what it shows: the decoder ends, and with
    /// it the memory it held; fetching stops until it is needed again.
    fn park(&mut self) {
        self.clock.run(false);
        if let Some(sound) = &mut self.sound {
            sound.flush();
        }
        self.session = None;
        if self.fetch == Fetch::Runs {
            self.tell(PlayerEvent::EnoughData);
            self.fetch = Fetch::Stopped { missed: false };
        }
        self.parked = true;
    }

    fn obey(&mut self, command: Command) -> Result<(), End> {
        match (command, self.fetch) {
            (Command::Data(data), Fetch::Runs) => self.input.push(data),
            (Command::Data(_), Fetch::Stopped { .. }) => {
                self.fetch = Fetch::Stopped { missed: true }
            },
            (Command::EndOfData, Fetch::Runs | Fetch::Stopped { missed: false }) => {
                self.fetch = Fetch::Done;
                self.input.complete = true;
                self.set_size(self.input.range().end);
            },
            (Command::Data(_) | Command::EndOfData, _) => {},
            // After a request for a part this may be the size of that.
            (Command::Size(size), _) if size >= self.input.range().end => self.set_size(size),
            (Command::Size(_), _) => {},
            (Command::Ranges(ranges), _) => self.ranges = ranges,
            (Command::Seek(to), _) => self.seek_to(to),
            (Command::Stop, _) => return Err(End::Stopped),
        }
        Ok(())
    }

    fn set_size(&mut self, size: u64) {
        self.size = Some(size);
        if let Some(session) = &self.session {
            session.input.set_input_len(self.size);
        }
    }

    fn apply(&mut self, settings: Settings) {
        let before = std::mem::replace(&mut self.settings, settings);
        if settings.rate != before.rate {
            self.clock.set_rate(settings.rate);
        }
        if settings != before {
            self.set_volume();
        }
        if settings.paused != before.paused {
            self.tell_state();
        }
    }

    fn set_volume(&mut self) {
        let settings = self.settings;
        let silent = settings.muted || settings.instance_muted || !settings.audio;
        if let Some(sound) = &mut self.sound {
            sound.set_volume(settings.volume, silent);
        }
    }

    fn tell_state(&self) {
        let state = if self.settings.paused {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        };
        self.tell(PlayerEvent::StateChanged(state));
    }

    fn seek_to(&mut self, to: f64) {
        self.seek = Some(to);
        (self.first, self.ended) = (true, false);
        self.clock.run(false);
        self.clock.set(to * 1e6);
        self.shown_to_us = to * 1e6;
        if let Some(sound) = &mut self.sound {
            sound.flush();
        }
        // One that failed is started again, and then goes on there.
        if let Some(session) = &mut self.session &&
            session.seek((to * 1e6) as u64).is_err()
        {
            self.session = None;
        }
    }

    /// Start a decoder, which goes on where the last one was.
    fn start_decoder(&mut self) -> Result<DecodeSession, End> {
        let failed = |error| End::Error(format!("No media decoder: {error}"));
        let mut session =
            DecodeSession::start(self.decoder_bits, self.size, &self.wake).map_err(failed)?;
        self.wanted = Some((None, 0));
        self.first = true;
        self.clock.run(false);
        if let Some(sound) = &mut self.sound {
            sound.flush();
        }
        let at_us = self.clock.now_us();
        if at_us > 0. {
            // If this fails, so does what comes next.
            let _ = session.seek(at_us as u64);
        }
        Ok(session)
    }

    /// Have the resource fetched from `offset` on.
    fn fetch_from(&mut self, offset: u64) -> Result<(), End> {
        let (lock_channel, unlocked) =
            generic_channel::channel::<SeekLockMsg>().ok_or(End::Stopped)?;
        self.tell(PlayerEvent::SeekData(offset, SeekLock { lock_channel }));
        // Not answered if the element has another player by now.
        let Ok((true, answer)) = unlocked.recv() else {
            return Err(End::Stopped);
        };
        // What is there now is from before.
        self.state
            .lock()
            .unwrap()
            .commands
            .retain(|command| !matches!(command, Command::Data(_) | Command::EndOfData));
        let _ = answer.send(());
        self.fetch = Fetch::Runs;
        self.tell(PlayerEvent::NeedData);
        Ok(())
    }

    /// Give the decoder the input it wants. Returns whether it got any.
    fn feed(&mut self, session: &DecodeSession) -> Result<bool, End> {
        if let Some((request, offset)) = session.input.asked() {
            self.wanted = Some((Some(request), offset));
        }
        if let Some((_, offset)) = self.wanted &&
            !self.input.go_to(offset)
        {
            let end = self.input.range().end;
            if self.size.is_some_and(|size| offset >= size) {
                self.input.restart(offset);
                self.input.complete = true;
                self.fetch = Fetch::Done;
            } else if self.fetch == Fetch::Runs &&
                offset > end &&
                (!self.ranges || offset - end <= SOON)
            {
                // It comes. What comes before it is not needed.
                self.input.go_to(end);
                self.input.trim(KEPT);
                return Ok(false);
            } else {
                self.fetch_from(offset)?;
                self.input.restart(offset);
            }
        }
        if let Some((Some(request), _)) = self.wanted.take() {
            session.input.restart(request);
        }
        let fed = self.input.feed(&session.input);
        self.input.trim(KEPT);

        let ahead = self.input.ahead();
        let enough = if self.ranges {
            AHEAD
        } else {
            AHEAD_WITHOUT_RANGES
        };
        match self.fetch {
            Fetch::Runs if ahead > enough => {
                self.fetch = Fetch::Stopped { missed: false };
                self.tell(PlayerEvent::EnoughData);
            },
            Fetch::Stopped { .. } if ahead < AHEAD_LOW => {
                self.fetch_from(self.input.range().end)?
            },
            _ => {},
        }
        Ok(fed)
    }

    /// Give the decoder input, and show and play what it made.
    fn advance(&mut self, session: &mut DecodeSession) -> Result<Option<Duration>, End> {
        let fed = self.feed(session)?;
        if session.has_ended() {
            return Err(End::Decoder);
        }
        let status = session.status()?;
        let info = status.info;
        let has_video = info.video_codec != VideoCodec::None;
        let has_audio = info.audio_codec != AudioCodec::None;
        if !has_video && !has_audio {
            if status.eos {
                return Err(End::Error("Not a supported media format".into()));
            }
            if fed {
                session.moved()?;
            }
            return Ok(None);
        }
        if self.info.is_none() {
            let needed = match u64::from(info.width) * u64::from(info.height) {
                0..=921_600 => DECODER_BITS,
                921_601..=2_088_960 => DECODER_BITS + 1,
                _ => DECODER_BITS_MAX,
            };
            if needed > self.decoder_bits {
                self.decoder_bits = needed - 1;
                return Err(End::Decoder);
            }
            self.recognised(info.clone(), has_video, has_audio);
        }
        // All that is in the pool has to be taken before it is replaced.
        if has_video && info.width > 0 && session.frames.next_pts_us().is_none() {
            session.fit_frames(info.width, info.height)?;
        }
        let nothing = status.video_frames_decoded == 0 && status.audio_frames_decoded == 0;
        if status.eos && nothing && !self.ready {
            return Err(End::Error("Nothing in it can be decoded".into()));
        }

        let (took, due) = self.present(session, has_video, status.eos);
        self.tell_buffered(session);
        if fed || took {
            session.moved()?;
        }
        Ok(due)
    }

    /// Tell the element what the resource is.
    fn recognised(&mut self, info: StreamInfo, has_video: bool, has_audio: bool) {
        let duration = (info.duration_us > 0).then(|| Duration::from_micros(info.duration_us));
        self.state.lock().unwrap().duration = duration.map(|duration| duration.as_secs_f64());
        let tracks = |any: bool| any.then(|| "0".to_owned()).into_iter().collect();
        self.tell(PlayerEvent::MetadataUpdated(Metadata {
            duration,
            width: info.width,
            height: info.height,
            format: String::new(),
            is_seekable: duration.is_some(),
            video_tracks: tracks(has_video),
            audio_tracks: tracks(has_audio),
            is_live: duration.is_none() && self.size.is_none(),
            title: None,
        }));
        self.info = Some(info);
        if has_audio {
            self.sound = Some(Sound::new(self.graph.clone(), &self.wake));
            self.set_volume();
        }
    }

    /// Show and play what is due. Returns whether the decoder has room for more
    /// output, and when the next is due. `eos`: all output there is was given.
    fn present(
        &mut self,
        session: &DecodeSession,
        has_video: bool,
        eos: bool,
    ) -> (bool, Option<Duration>) {
        let (frames, audio) = (&session.frames, &session.audio);
        let settings = self.settings;

        // Time stands still while there is nothing to show or play.
        let left = frames.next_pts_us().is_some() ||
            audio.readable_frames() > 0 ||
            self.sound.as_ref().is_some_and(|sound| !sound.is_silent());
        let runs = !self.first &&
            !self.ended &&
            !settings.paused &&
            !settings.suspended &&
            settings.rate > 0. &&
            (left || eos);
        if !runs &&
            self.clock.since.is_some() &&
            let Some(sound) = &mut self.sound
        {
            sound.pause();
        }
        self.clock.run(runs);
        if runs &&
            let Some(heard_us) = self.sound.as_mut().and_then(Sound::position_us)
        {
            self.clock.follow(heard_us);
        }
        let now_us = self.clock.now_us();

        // The last of the frames that are due; those before it are late.
        let (mut took, mut shown) = (false, None);
        let mut next: Option<Duration> = None;
        let mut due = |after: Duration| next = Some(next.map_or(after, |next| next.min(after)));
        let until = |us: f64| real_time(us - now_us, settings.rate);
        while let Some(pts_us) = frames.next_pts_us() {
            let pts_us = pts_us as f64;
            if !self.first && (!runs || pts_us > now_us) {
                if runs {
                    due(until(pts_us));
                }
                break;
            }
            let mut pixels = Vec::new();
            took = true;
            if let Some(frame) = frames.take_next(&mut pixels) {
                shown = Some((frame, pixels));
                if self.first {
                    break;
                }
            }
        }
        let showed = shown.is_some();
        if let Some((frame, pixels)) = shown {
            let info = self.info.as_ref();
            let frame_us = info
                .filter(|info| info.fps_num > 0)
                .map_or(0., |info| f64::from(info.fps_den) * 1e6 / f64::from(info.fps_num));
            self.shown_to_us = frame.pts_us as f64 + frame_us;
            if settings.video &&
                let Some(video) = &self.video &&
                let Some(frame) = VideoFrame::new(
                    frame.width as i32,
                    frame.height as i32,
                    Arc::new(Pixels(Arc::new(pixels))),
                )
            {
                video.lock().unwrap().render(frame);
                self.tell(PlayerEvent::VideoFrameUpdated);
            }
        }
        if self.first {
            let arrived = if has_video {
                showed || eos && frames.next_pts_us().is_none()
            } else {
                eos || audio.readable_frames() > 0
            };
            if arrived {
                self.first = false;
                if let Some(to) = self.seek.take() {
                    self.tell(PlayerEvent::SeekDone(to));
                }
                if !self.ready {
                    self.ready = true;
                    self.tell_state();
                }
                // Now time runs.
                due(Duration::ZERO);
            }
            return (took, next);
        }
        if !runs {
            return (took, None);
        }

        if let Some(sound) = &mut self.sound {
            let (heard, more) = sound.play(audio, now_us, settings.rate);
            took |= heard;
            more.map(&mut due);
            if eos && audio.readable_frames() == 0 {
                sound.finish();
            }
            // It is known after something was written.
            if self
                .measured_at
                .is_none_or(|at| at.elapsed() > MEASURE_EVERY)
            {
                self.measured_at = Some(Instant::now());
                if !sound.measure() {
                    warn!("The mixer is gone");
                    *sound = Sound::new(self.graph.clone(), &self.wake);
                    self.set_volume();
                }
            }
        }

        let duration_us = self.info.as_ref().map_or(0., |info| info.duration_us as f64);
        let heard_to_us = self.sound.as_ref().map_or(0., Sound::end_us);
        let mut end_us = self.shown_to_us.max(heard_to_us);
        if (duration_us - end_us).abs() < END_TOLERANCE_US {
            end_us = duration_us;
        }
        let given = eos &&
            frames.next_pts_us().is_none() &&
            audio.readable_frames() == 0 &&
            self.sound.as_ref().is_none_or(Sound::is_silent);
        if given && now_us >= end_us {
            self.end(end_us);
            return (took, None);
        }
        if given {
            due(until(end_us));
        }
        let since = self.position_at.elapsed();
        if showed || since >= POSITION_EVERY {
            self.tell_position(now_us);
            due(POSITION_EVERY);
        } else {
            due(POSITION_EVERY - since);
        }
        (took, next)
    }

    fn tell_position(&mut self, at_us: f64) {
        self.position_at = Instant::now();
        let at = at_us / 1e6;
        let duration = self.state.lock().unwrap().duration;
        let at = duration.map_or(at, |duration| at.min(duration));
        self.tell(PlayerEvent::PositionChanged(at));
    }

    /// Everything was played.
    fn end(&mut self, end_us: f64) {
        self.ended = true;
        self.clock.run(false);
        self.clock.set(end_us);
        let end = Duration::from_secs_f64(end_us / 1e6);
        let known = self.info.as_ref().map(|info| info.duration_us);
        if known != Some(end_us as u64) {
            self.state.lock().unwrap().duration = Some(end.as_secs_f64());
            self.tell(PlayerEvent::DurationChanged(Some(end)));
        }
        self.tell_position(end_us);
        self.tell(PlayerEvent::EndOfStream);
    }

    /// Which part of the time is kept. Where in the bytes a time is, is known for
    /// the start, the end, and what the decoder is at. Between those it goes by
    /// the share of the bytes.
    fn tell_buffered(&self, session: &DecodeSession) {
        let mut state = self.state.lock().unwrap();
        let (Some(duration), Some(size)) = (state.duration, self.size) else {
            return;
        };
        let kept = self.input.range();
        if kept.is_empty() {
            state.buffered = None;
            return;
        }
        let (size, duration_us) = (size.max(1) as f64, duration * 1e6);
        let read = self.input.read(&session.input) as f64;
        let heard_to_us = self.sound.as_ref().map_or(0., Sound::end_us);
        let decoded_us = self.shown_to_us.max(heard_to_us);
        // Nothing of what is there now was decoded yet after a seek.
        let (read, decoded_us) = if self.first || read <= 0. || read >= size {
            (size, duration_us)
        } else {
            (read, decoded_us.min(duration_us))
        };
        let at = |offset: u64| {
            let offset = offset as f64;
            if offset < read {
                offset / read * decoded_us
            } else if read < size {
                decoded_us + (offset - read) / (size - read) * (duration_us - decoded_us)
            } else {
                duration_us
            }
        };
        let (mut start_us, mut end_us) = (at(kept.start), at(kept.end));
        if !self.first {
            // What is played is there.
            let now_us = self.clock.now_us().min(duration_us);
            (start_us, end_us) = (start_us.min(now_us), end_us.max(now_us));
        }
        state.buffered = Some(start_us / 1e6..end_us / 1e6);
    }
}
