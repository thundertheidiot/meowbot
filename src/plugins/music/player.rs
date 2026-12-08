//! A queue-based audio player that feeds one persistent LiveKit audio track.
//!
//! Each song is decoded by its own ffmpeg process (URL in, s16le 48 kHz
//! stereo out) running in a [`Decoder`] task that reads ahead into a
//! several-second buffer, so network hiccups from Navidrome don't starve the
//! LiveKit source (which inserts silence, i.e. an audible stutter, when it
//! runs dry). Pacing comes from the LiveKit source itself: it only accepts
//! audio as fast as it plays it out. When a song's decoder reaches EOF the
//! next song is prefetched, so transitions are gapless.
//!
//! Control goes through [`PlayerHandle`] (cloneable, channel-based) and
//! state comes back via a `watch` channel plus a stream of [`PlayerEvent`]s,
//! so the chat commands in `mod.rs` drive it without touching this module.

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use livekit::options::{AudioEncoding, TrackPublishOptions};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::subsonic::{Song, Subsonic};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const SAMPLES_PER_10MS: usize = (SAMPLE_RATE / 100) as usize;
/// How much audio the LiveKit source buffers. Bounds the latency of volume
/// changes (skip flushes it).
const QUEUE_MS: u32 = 400;
/// Decoded audio each decoder may read ahead, in 10 ms frames.
const READAHEAD_FRAMES: usize = 1000; // 10 s, ~1.9 MB

#[derive(Debug)]
pub enum PlayerCommand {
    Enqueue(Vec<Song>),
    /// Put songs at the front of the queue and skip to them.
    PlayNow(Vec<Song>),
    Skip,
    Clear,
    /// 0.0 ..= 2.0, applied in software so it takes effect immediately.
    SetVolume(f32),
    SetRepeat(Repeat),
    /// Pick each next song at random from the queue.
    SetShuffle(bool),
    Shutdown,
}

/// What happens to a song once it has played.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repeat {
    /// It's gone.
    #[default]
    Off,
    /// It goes to the back of the queue (skipped songs too).
    All,
    /// It plays again, until skipped.
    One,
}

impl Repeat {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "all" => Some(Self::All),
            "one" => Some(Self::One),
            _ => None,
        }
    }

    /// The mode after this one when toggling: off → all → one → off.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

impl std::fmt::Display for Repeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub now_playing: Option<Song>,
    /// In the order they are queued; with shuffle on, only the first is
    /// sure to play next (if it was already picked).
    pub queue: Vec<Song>,
    pub volume: f32,
    pub repeat: Repeat,
    pub shuffle: bool,
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    NowPlaying(Song),
    /// The queue ran out.
    Idle,
    Error(Song, String),
}

#[derive(Clone)]
pub struct PlayerHandle {
    tx: mpsc::UnboundedSender<PlayerCommand>,
    pub status: watch::Receiver<Status>,
}

impl PlayerHandle {
    pub fn send(&self, cmd: PlayerCommand) {
        let _ = self.tx.send(cmd);
    }
    pub fn enqueue(&self, songs: Vec<Song>) {
        self.send(PlayerCommand::Enqueue(songs));
    }
}

pub struct PlayerOpts {
    pub volume: f32,
    /// Opus bitrate in bits/s.
    pub bitrate: u64,
    /// Send redundant audio (RED): resists packet loss on the way to the SFU,
    /// at roughly double the bandwidth. LiveKit turns it off for E2EE tracks.
    pub red: bool,
    /// The ffmpeg binary that decodes songs.
    pub ffmpeg: String,
}

/// Publish the audio track and spawn the player task.
/// Returns the control handle and the event stream.
pub async fn spawn(
    room: &Room,
    subsonic: std::sync::Arc<Subsonic>,
    opts: PlayerOpts,
) -> Result<(PlayerHandle, mpsc::UnboundedReceiver<PlayerEvent>)> {
    // Stereo, full-band Opus at our bitrate instead of the SDK's mono speech
    // mode (needs the vendored livekit patch). Must be set before publishing:
    // it applies to the SDP answer of the renegotiation the publish triggers.
    livekit::music_patch::set_opus_stereo_bitrate(opts.bitrate.min(510_000) as u32);

    // No voice processing: it would mangle music.
    let source = NativeAudioSource::new(
        AudioSourceOptions {
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain_control: false,
        },
        SAMPLE_RATE,
        CHANNELS,
        QUEUE_MS,
    );
    let track =
        LocalAudioTrack::create_audio_track("music", RtcAudioSource::Native(source.clone()));
    room.local_participant()
        .publish_track(
            LocalTrack::Audio(track),
            TrackPublishOptions {
                source: TrackSource::Microphone,
                audio_encoding: Some(AudioEncoding {
                    max_bitrate: opts.bitrate,
                }),
                // DTX would cut quiet passages.
                dtx: false,
                red: opts.red,
                ..Default::default()
            },
        )
        .await
        .context("publishing audio track")?;
    info!(
        "published stereo audio track ({} kbps Opus)",
        opts.bitrate.min(510_000) / 1000
    );

    let (tx, rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (status_tx, status_rx) = watch::channel(Status {
        volume: opts.volume,
        ..Default::default()
    });
    let player = Player {
        source,
        subsonic,
        rx,
        ffmpeg: opts.ffmpeg,
        events: ev_tx,
        status: status_tx,
        queue: Queue::default(),
        volume: opts.volume,
        repeat: Repeat::Off,
        prefetched: None,
        playhead: None,
    };
    tokio::spawn(player.run());
    Ok((
        PlayerHandle {
            tx,
            status: status_rx,
        },
        ev_rx,
    ))
}

struct Player {
    source: NativeAudioSource,
    subsonic: std::sync::Arc<Subsonic>,
    rx: mpsc::UnboundedReceiver<PlayerCommand>,
    ffmpeg: String,
    events: mpsc::UnboundedSender<PlayerEvent>,
    status: watch::Sender<Status>,
    queue: Queue,
    volume: f32,
    repeat: Repeat,
    /// Decoder already started for the song expected to play next.
    prefetched: Option<Decoder>,
    /// When the audio handed to the LiveKit source runs out, if it's
    /// playing ours. If real time passes this, the source played silence.
    playhead: Option<Instant>,
}

/// What a command means for the song that's currently playing.
enum Flow {
    Continue,
    Stop,
    Shutdown,
}

impl Player {
    fn publish_status(&self, now_playing: Option<&Song>) {
        self.status.send_replace(Status {
            now_playing: now_playing.cloned(),
            queue: self.queue.songs.iter().cloned().collect(),
            volume: self.volume,
            repeat: self.repeat,
            shuffle: self.queue.shuffle,
        });
    }

    fn handle(&mut self, cmd: PlayerCommand) -> Flow {
        match cmd {
            PlayerCommand::Enqueue(songs) => {
                self.queue.songs.extend(songs);
                Flow::Continue
            }
            PlayerCommand::PlayNow(songs) => {
                self.queue.push_front(songs);
                Flow::Stop
            }
            PlayerCommand::Skip => Flow::Stop,
            PlayerCommand::Clear => {
                self.queue.clear();
                Flow::Continue
            }
            PlayerCommand::SetVolume(v) => {
                self.volume = v.clamp(0.0, 2.0);
                Flow::Continue
            }
            PlayerCommand::SetRepeat(r) => {
                self.repeat = r;
                Flow::Continue
            }
            PlayerCommand::SetShuffle(on) => {
                self.queue.set_shuffle(on);
                Flow::Continue
            }
            PlayerCommand::Shutdown => Flow::Shutdown,
        }
    }

    /// The decoder for `song`: the prefetched one if it matches, else a new one.
    fn decoder_for(&mut self, song: &Song) -> Decoder {
        match self.prefetched.take() {
            Some(d) if d.song_id == song.id => d,
            _ => Decoder::start(&self.ffmpeg, song, &self.subsonic.stream_url(&song.id)),
        }
    }

    /// Advance the playhead by one 10 ms frame, warning if the source ran
    /// dry first. A gap right at the start of a song is only expected when
    /// nothing was prefetched (stream connecting), so it gets a softer log.
    fn track_playhead(&mut self, song_start: bool) {
        let now = Instant::now();
        let frame = Duration::from_millis(10);
        self.playhead = Some(match self.playhead {
            Some(p) if now > p => {
                let gap = (now - p).as_millis();
                if song_start {
                    info!("{gap} ms of silence before song start (not prefetched)");
                } else if gap >= 10 {
                    warn!("underrun: {gap} ms of silence (decoder/network too slow?)");
                }
                now + frame
            }
            Some(p) => p + frame,
            None => now + frame,
        });
    }

    async fn run(mut self) {
        loop {
            let Some(song) = self.queue.pop() else {
                self.prefetched = None;
                self.playhead = None;
                self.publish_status(None);
                let _ = self.events.send(PlayerEvent::Idle);
                // Wait for something to play.
                loop {
                    let Some(cmd) = self.rx.recv().await else {
                        return;
                    };
                    if let Flow::Shutdown = self.handle(cmd) {
                        return;
                    }
                    self.publish_status(None);
                    if !self.queue.songs.is_empty() {
                        break;
                    }
                }
                continue;
            };

            info!("now playing: {song}");
            self.publish_status(Some(&song));
            let _ = self.events.send(PlayerEvent::NowPlaying(song.clone()));

            let mut dec = self.decoder_for(&song);
            let mut result: Option<Result<u64, String>> = None;
            let mut played: u64 = 0;
            let flow = loop {
                tokio::select! {
                    // Commands win ties so skip is responsive.
                    biased;
                    cmd = self.rx.recv() => {
                        let Some(cmd) = cmd else { break Flow::Shutdown };
                        match self.handle(cmd) {
                            Flow::Continue => self.publish_status(Some(&song)),
                            other => break other,
                        }
                    }
                    r = &mut dec.done, if result.is_none() => {
                        let r = r.unwrap_or_else(|_| Err("decoder task died".into()));
                        // Decoding finished with seconds still buffered:
                        // warm up the next song now.
                        if r.is_ok() {
                            let next = match self.repeat {
                                Repeat::One => Some(&song),
                                _ => self.queue.next().or(
                                    // repeat all with nothing else queued
                                    (self.repeat == Repeat::All).then_some(&song),
                                ),
                            };
                            if let Some(next) = next {
                                self.prefetched = Some(Decoder::start(
                                    &self.ffmpeg,
                                    next,
                                    &self.subsonic.stream_url(&next.id),
                                ));
                            }
                        }
                        result = Some(r);
                    }
                    f = dec.frames.recv() => {
                        let Some(samples) = f else { break Flow::Continue }; // song finished
                        let gain = self.volume;
                        let samples: Vec<i16> = if gain == 1.0 {
                            samples
                        } else {
                            samples
                                .into_iter()
                                .map(|s| (s as f32 * gain).clamp(i16::MIN as f32, i16::MAX as f32) as i16)
                                .collect()
                        };
                        let frame = AudioFrame {
                            data: samples.into(),
                            sample_rate: SAMPLE_RATE,
                            num_channels: CHANNELS,
                            samples_per_channel: SAMPLES_PER_10MS as u32,
                        };
                        self.track_playhead(played == 0);
                        // Waits until the source has room: this is our clock.
                        let t = Instant::now();
                        if let Err(e) = self.source.capture_frame(&frame).await {
                            warn!("audio capture: {e}");
                        }
                        // If it made us wait, the source's buffer is exactly
                        // at its threshold (QUEUE_MS): resync the estimate so
                        // tick-vs-wall-clock drift can't accumulate.
                        if t.elapsed() > Duration::from_millis(2) {
                            self.playhead = Some(Instant::now() + Duration::from_millis(QUEUE_MS as u64));
                        }
                        played += 1;
                    }
                }
            };

            match flow {
                Flow::Continue => {
                    // `done` fires before the channel drains, but be safe.
                    let r = match result {
                        Some(r) => r,
                        None => (&mut dec.done)
                            .await
                            .unwrap_or_else(|_| Err("decoder task died".into())),
                    };
                    match r {
                        Ok(_) => {
                            info!("finished: {song} ({:.1}s)", played as f64 / 100.0);
                            match self.repeat {
                                Repeat::Off => {}
                                Repeat::All => self.queue.songs.push_back(song),
                                Repeat::One => self.queue.push_front(vec![song]),
                            }
                        }
                        // not repeated: it would most likely fail again
                        Err(e) => {
                            warn!("failed: {song}: {e}");
                            let _ = self.events.send(PlayerEvent::Error(song, e));
                        }
                    }
                }
                Flow::Stop => {
                    // Drop what's still buffered so the skip is instant.
                    self.source.clear_buffer();
                    self.playhead = None;
                    info!("skipped: {song}");
                    // skipping gets out of repeat one, but repeat all keeps it
                    if self.repeat == Repeat::All {
                        self.queue.songs.push_back(song);
                    }
                }
                Flow::Shutdown => {
                    self.source.clear_buffer();
                    self.publish_status(None);
                    return;
                }
            }
        }
    }
}

/// The songs waiting to play. With shuffle on, the next song is drawn at
/// random, and fixed at the front once drawn (so it can be prefetched).
#[derive(Default)]
struct Queue {
    songs: VecDeque<Song>,
    shuffle: bool,
    /// The front song is the one that plays next, even when shuffling.
    front_fixed: bool,
}

impl Queue {
    /// Songs that play next, in order, ahead of the rest.
    fn push_front(&mut self, songs: Vec<Song>) {
        let any = !songs.is_empty();
        for s in songs.into_iter().rev() {
            self.songs.push_front(s);
        }
        self.front_fixed |= any;
    }

    fn clear(&mut self) {
        self.songs.clear();
        self.front_fixed = false;
    }

    fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        self.front_fixed = false;
    }

    /// The song that plays next, drawing it now when shuffling.
    fn next(&mut self) -> Option<&Song> {
        if self.shuffle && !self.front_fixed && self.songs.len() > 1 {
            let i = rand::random_range(0..self.songs.len());
            if let Some(s) = self.songs.remove(i) {
                self.songs.push_front(s);
            }
        }
        self.front_fixed = !self.songs.is_empty();
        self.songs.front()
    }

    fn pop(&mut self) -> Option<Song> {
        self.next();
        self.front_fixed = false;
        self.songs.pop_front()
    }
}

/// One song being decoded by ffmpeg in a background task. Dropping it kills
/// the task and the ffmpeg process.
struct Decoder {
    song_id: String,
    /// 10 ms interleaved stereo frames.
    frames: mpsc::Receiver<Vec<i16>>,
    /// Fires when ffmpeg exits: Ok(frames decoded) or an error.
    done: oneshot::Receiver<Result<u64, String>>,
    task: JoinHandle<()>,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Decoder {
    fn start(ffmpeg: &str, song: &Song, url: &str) -> Self {
        let (tx, frames) = mpsc::channel(READAHEAD_FRAMES);
        let (done_tx, done) = oneshot::channel();
        let (ffmpeg, url) = (ffmpeg.to_owned(), url.to_owned());
        let task = tokio::spawn(async move {
            let _ = done_tx.send(decode(&ffmpeg, &url, tx).await);
        });
        Decoder {
            song_id: song.id.clone(),
            frames,
            done,
            task,
        }
    }
}

async fn decode(ffmpeg: &str, url: &str, tx: mpsc::Sender<Vec<i16>>) -> Result<u64, String> {
    let ar = SAMPLE_RATE.to_string();
    let ac = CHANNELS.to_string();
    let mut proc = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args([
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
        ])
        .args(["-i", url])
        .args(["-vn", "-ac", &ac, "-ar", &ar, "-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawning {ffmpeg} (is it in PATH?): {e}"))?;
    let mut out = proc.stdout.take().unwrap();

    let mut bytes = vec![0u8; SAMPLES_PER_10MS * CHANNELS as usize * 2];
    let mut n: u64 = 0;
    // Only this task reads, so read_exact's lack of cancel safety is fine.
    while out.read_exact(&mut bytes).await.is_ok() {
        let samples = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        if tx.send(samples).await.is_err() {
            return Ok(n); // player moved on
        }
        n += 1;
    }
    let status = proc.wait().await.map_err(|e| e.to_string())?;
    // A decoder that died almost immediately is a bad URL/codec; a failure
    // late in the song still played most of it, so don't call it an error.
    if !status.success() && n < 100 {
        return Err(format!("ffmpeg failed: {status}"));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Song {
        Song {
            id: id.into(),
            title: id.into(),
            artist: None,
            album: None,
            duration: None,
        }
    }

    fn ids(q: &Queue) -> Vec<&str> {
        q.songs.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn shuffle_keeps_the_drawn_song_next() {
        let mut q = Queue::default();
        q.songs.extend(["a", "b", "c", "d"].map(song));
        q.set_shuffle(true);
        let next = q.next().unwrap().id.clone();
        // asking again (prefetch, then pop) doesn't draw again
        assert_eq!(q.next().unwrap().id, next);
        assert_eq!(q.pop().unwrap().id, next);
        assert_eq!(q.songs.len(), 3);
    }

    #[test]
    fn play_now_beats_shuffle() {
        let mut q = Queue::default();
        q.songs.extend(["a", "b", "c"].map(song));
        q.set_shuffle(true);
        q.push_front(vec![song("x"), song("y")]);
        assert_eq!(q.pop().unwrap().id, "x");
        assert_eq!(ids(&q)[0], "y");
    }

    #[test]
    fn unshuffled_plays_in_order() {
        let mut q = Queue::default();
        q.songs.extend(["a", "b"].map(song));
        assert_eq!(q.pop().unwrap().id, "a");
        assert_eq!(q.pop().unwrap().id, "b");
        assert!(q.pop().is_none());
    }
}
