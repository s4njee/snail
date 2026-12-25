//! The episode player (backlog-rss R8.2): plays a downloaded episode on the default output device,
//! with pause, seek and a speed that leaves voices at their own pitch.
//!
//! One thread owns the device and rodio's [`Player`]; the view sends it [`Command`]s and reads a
//! [`Status`] it keeps current. The device opens on the first Load, so Snail holds no audio
//! device until something plays. Speed goes through [`Stretched`], a WSOLA time-stretch, because
//! rodio's own `set_speed` resamples and so raises the pitch.

use snail_ui::tr;
use snail_ui::words::tr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, DeviceSinkBuilder, MixerDeviceSink, Player, SampleRate, Source};

/// The speeds the player offers, slowest first.
pub const SPEEDS: [f32; 5] = [0.8, 1.0, 1.25, 1.5, 2.0];

/// What the view sees.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// Which [`Engine::load`] this is about; 0 before any.
    pub load: u64,
    /// A file is loaded (it may be paused or finished).
    pub loaded: bool,
    pub playing: bool,
    /// Seconds into the episode.
    pub position: f64,
    /// The episode's length, when the file says.
    pub duration: Option<f64>,
    /// Played to the end.
    pub finished: bool,
    pub error: Option<String>,
}

enum Command {
    Load {
        id: u64,
        path: PathBuf,
        start: f64,
        play: bool,
    },
    Play,
    Pause,
    Seek(f64),
    Stop,
}

/// The handle the view keeps. Dropping it stops playback and ends the thread.
pub struct Engine {
    commands: mpsc::Sender<Command>,
    status: Arc<Mutex<Status>>,
    tempo: Arc<AtomicU32>,
    loads: u64,
}

impl Engine {
    pub fn start() -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let tempo = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        std::thread::Builder::new()
            .name("snail-player".into())
            .spawn({
                let status = status.clone();
                let tempo = tempo.clone();
                move || run(receiver, status, tempo)
            })?;
        Ok(Self {
            commands,
            status,
            tempo,
            loads: 0,
        })
    }

    /// Open `path` at `start` seconds, playing or paused. Returns the id its [`Status`] carries,
    /// so a status from before the load is not mistaken for this one.
    pub fn load(&mut self, path: PathBuf, start: f64, play: bool) -> u64 {
        self.loads += 1;
        let id = self.loads;
        let _ = self.commands.send(Command::Load {
            id,
            path,
            start,
            play,
        });
        id
    }

    pub fn play(&self) {
        let _ = self.commands.send(Command::Play);
    }

    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.commands.send(Command::Seek(seconds));
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    /// 1.0 is normal speed. Takes effect within a few milliseconds.
    pub fn set_speed(&self, speed: f32) {
        self.tempo.store(speed.to_bits(), Ordering::Relaxed);
    }

    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// What the player thread holds while a file is loaded.
struct Loaded {
    path: PathBuf,
    player: Player,
    /// Input frames read so far, including where the episode started; see [`Stretched`].
    frames: Arc<AtomicU64>,
    sample_rate: u32,
    duration: Option<f64>,
}

fn run(commands: mpsc::Receiver<Command>, status: Arc<Mutex<Status>>, tempo: Arc<AtomicU32>) {
    let mut device: Option<MixerDeviceSink> = None;
    let mut loaded: Option<Loaded> = None;
    let mut error: Option<String> = None;
    let mut load = 0;
    loop {
        match commands.recv_timeout(Duration::from_millis(100)) {
            Ok(Command::Load {
                id,
                path,
                start,
                play,
            }) => {
                load = id;
                loaded = None;
                match open(&mut device, &path, start, play, &tempo) {
                    Ok(now) => {
                        loaded = Some(now);
                        error = None;
                    }
                    Err(message) => error = Some(message),
                }
            }
            Ok(Command::Play) => {
                if let Some(now) = loaded.take() {
                    // Played to the end: Play starts it again.
                    if now.player.empty() {
                        match open(&mut device, &now.path, 0.0, true, &tempo) {
                            Ok(again) => loaded = Some(again),
                            Err(message) => error = Some(message),
                        }
                    } else {
                        now.player.play();
                        loaded = Some(now);
                    }
                }
            }
            Ok(Command::Pause) => {
                if let Some(now) = &loaded {
                    now.player.pause();
                }
            }
            Ok(Command::Seek(seconds)) => {
                if let Some(now) = loaded.take() {
                    let seconds = match now.duration {
                        Some(duration) => seconds.clamp(0.0, (duration - 0.5).max(0.0)),
                        None => seconds.max(0.0),
                    };
                    if now.player.empty() {
                        match open(&mut device, &now.path, seconds, false, &tempo) {
                            Ok(again) => loaded = Some(again),
                            Err(message) => error = Some(message),
                        }
                    } else {
                        if let Err(seek) = now.player.try_seek(Duration::from_secs_f64(seconds)) {
                            log::warn!("player: could not seek: {seek}");
                        }
                        loaded = Some(now);
                    }
                }
            }
            Ok(Command::Stop) => loaded = None,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = match &loaded {
            Some(now) => {
                let finished = now.player.empty();
                let read = now.frames.load(Ordering::Relaxed) as f64 / f64::from(now.sample_rate);
                Status {
                    load,
                    loaded: true,
                    playing: !finished && !now.player.is_paused(),
                    position: match (finished, now.duration) {
                        (true, Some(duration)) => duration,
                        _ => now.duration.map_or(read, |duration| read.min(duration)),
                    },
                    duration: now.duration,
                    finished,
                    error: error.clone(),
                }
            }
            None => Status {
                load,
                error: error.clone(),
                ..Status::default()
            },
        };
        *status.lock().unwrap_or_else(|p| p.into_inner()) = now;
    }
}

fn open(
    device: &mut Option<MixerDeviceSink>,
    path: &PathBuf,
    start: f64,
    play: bool,
    tempo: &Arc<AtomicU32>,
) -> Result<Loaded, String> {
    if device.is_none() {
        let mut opened = DeviceSinkBuilder::open_default_sink()
            .map_err(|error| tr!("No sound output: {error}", error = error))?;
        opened.log_on_drop(false);
        *device = Some(opened);
    }
    let Some(mixer) = device.as_ref().map(MixerDeviceSink::mixer) else {
        return Err(tr("No sound output").into());
    };
    let file =
        std::fs::File::open(path).map_err(|error| tr!("Couldn't open: {error}", error = error))?;
    let decoder = rodio::Decoder::try_from(file)
        .map_err(|error| tr!("Snail can't play this file: {error}", error = error))?;
    let duration = decoder
        .total_duration()
        .map(|duration| duration.as_secs_f64());
    let sample_rate = decoder.sample_rate().get();
    let frames = Arc::new(AtomicU64::new(0));
    let source = Stretched::new(decoder, tempo.clone(), frames.clone())
        .map_err(|error| tr!("Snail can't play this file: {error}", error = error))?;
    let player = Player::connect_new(mixer);
    player.pause();
    player.append(source);
    if start > 0.0 {
        let start = match duration {
            Some(duration) => start.min((duration - 0.5).max(0.0)),
            None => start,
        };
        if let Err(error) = player.try_seek(Duration::from_secs_f64(start)) {
            log::warn!("player: could not resume at {start:.0}s: {error}");
        }
    }
    if play {
        player.play();
    }
    Ok(Loaded {
        path: path.clone(),
        player,
        frames,
        sample_rate,
        duration,
    })
}

/// Speeds below this far from 1.0 count as normal speed and skip the stretch entirely.
const NORMAL: f32 = 0.001;
/// Samples read per pass-through refill, per channel.
const PASS_FRAMES: usize = 1024;

/// A source played at `tempo` without changing its pitch (WSOLA). Counts the input frames it
/// reads into `frames`, which is where the episode stands.
struct Stretched<S> {
    inner: S,
    stretch: wsola::TimeStretch,
    channels: ChannelCount,
    sample_rate: SampleRate,
    tempo: Arc<AtomicU32>,
    /// The tempo in use: 1.0 passes samples straight through.
    applied: f32,
    frames: Arc<AtomicU64>,
    out: Vec<f32>,
    at: usize,
    input: Vec<f32>,
    /// The inner source has run out.
    ended: bool,
    /// The stretch has flushed its tail after the end.
    drained: bool,
}

impl<S: Source> Stretched<S> {
    fn new(inner: S, tempo: Arc<AtomicU32>, frames: Arc<AtomicU64>) -> wsola::Result<Self> {
        let channels = inner.channels();
        let sample_rate = inner.sample_rate();
        let stretch = wsola::TimeStretch::new(sample_rate, channels)?;
        Ok(Self {
            inner,
            stretch,
            channels,
            sample_rate,
            tempo,
            applied: 1.0,
            frames,
            out: Vec::new(),
            at: 0,
            input: Vec::new(),
            ended: false,
            drained: false,
        })
    }

    fn channel_count(&self) -> usize {
        usize::from(self.channels.get())
    }

    /// Read up to `frames` whole frames from the inner source into `into`; a short last frame is
    /// padded with silence. Returns the frames read.
    fn read_frames(&mut self, frames: usize, into: &mut Vec<f32>) -> usize {
        let channels = self.channel_count();
        let before = into.len();
        for _ in 0..frames * channels {
            match self.inner.next() {
                Some(sample) => into.push(sample),
                None => {
                    self.ended = true;
                    break;
                }
            }
        }
        let partial = (into.len() - before) % channels;
        if partial != 0 {
            into.extend(std::iter::repeat_n(0.0, channels - partial));
        }
        let read = (into.len() - before) / channels;
        self.frames.fetch_add(read as u64, Ordering::Relaxed);
        read
    }

    /// Fill `out` with the next block. `false`: the end.
    fn refill(&mut self) -> bool {
        self.out.clear();
        self.at = 0;
        let wanted = f32::from_bits(self.tempo.load(Ordering::Relaxed));
        let normal = |tempo: f32| (tempo - 1.0).abs() < NORMAL;
        if !normal(wanted) || !normal(self.applied) {
            if normal(self.applied) {
                // Leaving normal speed: the stretch starts from nothing.
                self.stretch.reset();
            }
            if normal(wanted) {
                // Back to normal speed: flush what the stretch holds, then pass through.
                self.applied = 1.0;
                self.stretch.set_tempo(1.0);
                if self.stretch.buffered() > 0 {
                    self.stretch.set_draining();
                    let block = self.stretch.min_output_buff_size() * 8;
                    self.out.resize(block, 0.0);
                    let written = self.stretch.pull(&mut self.out).unwrap_or(0);
                    self.out.truncate(written);
                    self.stretch.reset();
                    if written > 0 {
                        return true;
                    }
                }
            } else {
                self.applied = wanted;
                self.stretch.set_tempo(wanted);
                return self.refill_stretched();
            }
        }
        if self.ended {
            return false;
        }
        let mut out = std::mem::take(&mut self.out);
        let read = self.read_frames(PASS_FRAMES, &mut out);
        self.out = out;
        read > 0
    }

    fn refill_stretched(&mut self) -> bool {
        let block = self.stretch.min_output_buff_size() * 4;
        self.out.resize(block, 0.0);
        loop {
            match self.stretch.pull(&mut self.out) {
                Ok(written) => {
                    self.out.truncate(written);
                    if written > 0 {
                        return true;
                    }
                }
                Err(wsola::Error::NotEnoughInput) => {}
                Err(error) => {
                    log::warn!("player: time-stretch failed: {error}");
                    self.out.clear();
                    return false;
                }
            }
            if !self.ended {
                // Feed about one stretch frame of input at a time.
                let mut input = std::mem::take(&mut self.input);
                input.clear();
                let frames = self.stretch.min_output_buff_size() / self.channel_count() * 2;
                if self.read_frames(frames.max(1), &mut input) > 0 {
                    self.stretch.push(&input);
                }
                self.input = input;
            } else if !self.drained {
                self.drained = true;
                self.stretch.set_draining();
            } else {
                self.out.clear();
                return false;
            }
        }
    }
}

impl<S: Source> Iterator for Stretched<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.at >= self.out.len() && !self.refill() {
            return None;
        }
        let sample = self.out.get(self.at).copied();
        self.at += 1;
        sample
    }
}

impl<S: Source> Source for Stretched<S> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    /// Unknown: it depends on the speed, which can change while playing.
    fn total_duration(&self) -> Option<Duration> {
        None
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)?;
        self.stretch.reset();
        self.out.clear();
        self.at = 0;
        self.ended = false;
        self.drained = false;
        let frame = position.as_secs_f64() * f64::from(self.sample_rate.get());
        self.frames.store(frame as u64, Ordering::Relaxed);
        Ok(())
    }
}

/// "1×", "1.25×".
pub fn speed_label(speed: f32) -> String {
    let text = format!("{speed:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text}×")
}

/// The next speed after `speed`, wrapping to the slowest.
pub fn next_speed(speed: f32) -> f32 {
    SPEEDS
        .iter()
        .copied()
        .find(|candidate| *candidate > speed + NORMAL)
        .unwrap_or(SPEEDS[0])
}

#[cfg(test)]
mod tests {
    use super::{Stretched, next_speed, speed_label};
    use rodio::Source;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::time::Duration;

    fn tone(seconds: f32, channels: u16) -> SamplesBuffer {
        let rate = 16_000u32;
        let frames = (seconds * rate as f32) as usize;
        let mut samples = Vec::with_capacity(frames * usize::from(channels));
        for frame in 0..frames {
            let value = (frame as f32 * 200.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5;
            samples.extend(std::iter::repeat_n(value, usize::from(channels)));
        }
        SamplesBuffer::new(
            NonZero::new(channels).unwrap(),
            NonZero::new(rate).unwrap(),
            samples,
        )
    }

    #[test]
    fn normal_speed_passes_samples_through_and_counts_frames() {
        let input: Vec<f32> = tone(0.5, 2).collect();
        let frames = Arc::new(AtomicU64::new(0));
        let tempo = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let output: Vec<f32> = Stretched::new(tone(0.5, 2), tempo, frames.clone())
            .unwrap()
            .collect();
        assert_eq!(output, input);
        assert_eq!(frames.load(Ordering::Relaxed), 8_000);
    }

    #[test]
    fn double_speed_halves_the_length_and_a_seek_moves_the_position() {
        let tempo = Arc::new(AtomicU32::new(2.0f32.to_bits()));
        let frames = Arc::new(AtomicU64::new(0));
        let output: Vec<f32> = Stretched::new(tone(2.0, 1), tempo.clone(), frames.clone())
            .unwrap()
            .collect();
        // 2 s at 2× is about 1 s.
        assert!(
            (15_000..=17_000).contains(&output.len()),
            "{}",
            output.len()
        );
        assert_eq!(frames.load(Ordering::Relaxed), 32_000);

        let mut source = Stretched::new(tone(2.0, 1), tempo, frames.clone()).unwrap();
        source.try_seek(Duration::from_secs(1)).unwrap();
        assert_eq!(frames.load(Ordering::Relaxed), 16_000);
        assert!(source.count() < 9_000);
    }

    /// A mono 16-bit WAV of `seconds` of silence at 16 kHz.
    fn silent_wav(seconds: u32) -> Vec<u8> {
        let rate = 16_000u32;
        let data = rate * seconds * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.resize(wav.len() + data as usize, 0);
        wav
    }

    #[test]
    fn a_decoded_file_stretches_and_seeks() {
        let path = std::env::temp_dir().join(format!("snail-player-{}.wav", std::process::id()));
        std::fs::write(&path, silent_wav(4)).unwrap();
        let decoder = rodio::Decoder::try_from(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(decoder.total_duration(), Some(Duration::from_secs(4)));
        let frames = Arc::new(AtomicU64::new(0));
        let tempo = Arc::new(AtomicU32::new(1.5f32.to_bits()));
        let mut source = Stretched::new(decoder, tempo, frames.clone()).unwrap();
        source.try_seek(Duration::from_secs(1)).unwrap();
        // 3 s left at 1.5× is about 2 s.
        let left = source.count();
        assert!((30_000..=34_000).contains(&left), "{left}");
        assert_eq!(frames.load(Ordering::Relaxed), 64_000);
        let _ = std::fs::remove_file(path);
    }

    /// Plays silence on the real output device: `cargo test -p snail player -- --ignored`.
    #[test]
    #[ignore = "needs a sound device"]
    fn the_engine_plays_pauses_seeks_and_finishes() {
        use super::Engine;
        let path = std::env::temp_dir().join(format!("snail-engine-{}.wav", std::process::id()));
        std::fs::write(&path, silent_wav(3)).unwrap();
        let mut engine = Engine::start().unwrap();
        let wait = |engine: &Engine, ms: u64| {
            std::thread::sleep(Duration::from_millis(ms));
            engine.status()
        };
        let load = engine.load(path.clone(), 0.5, true);
        let status = wait(&engine, 600);
        assert_eq!(status.load, load);
        assert!(status.error.is_none(), "{:?}", status.error);
        assert!(status.playing && status.position > 0.6, "{status:?}");
        assert_eq!(status.duration, Some(3.0));
        engine.pause();
        let paused = wait(&engine, 300);
        assert!(!paused.playing);
        assert!((wait(&engine, 300).position - paused.position).abs() < 0.05);
        engine.seek(2.0);
        engine.set_speed(2.0);
        engine.play();
        let status = wait(&engine, 200);
        assert!(status.position >= 2.0, "{status:?}");
        let status = wait(&engine, 900);
        assert!(status.finished && !status.playing, "{status:?}");
        assert_eq!(status.position, 3.0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn speeds_step_and_read_well() {
        assert_eq!(speed_label(1.0), "1×");
        assert_eq!(speed_label(1.25), "1.25×");
        assert_eq!(speed_label(1.5), "1.5×");
        assert_eq!(next_speed(1.0), 1.25);
        assert_eq!(next_speed(2.0), 0.8);
    }
}
