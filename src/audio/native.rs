//! CoreAudio and WASAPI use the device's native format. Conversion keeps the
//! model interface mono, signed, and independent of the hardware clock.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use tokio::sync::watch;

use super::{rate::Converter, *};
use crate::recording::audio::timestamp_ns;

#[cfg(target_os = "windows")]
#[path = "wasapi.rs"]
mod wasapi;

#[derive(Default)]
pub(super) struct CpalAudio {
    output: Mutex<Output>,
    tap: Option<Arc<AudioTap>>,
    voice_state: Arc<Mutex<VoiceDeviceState>>,
}

impl CpalAudio {
    pub(super) fn with_tap(tap: Option<Arc<AudioTap>>) -> Self {
        Self {
            output: Mutex::default(),
            tap,
            voice_state: Arc::default(),
        }
    }
}

#[derive(Default)]
struct Output {
    generation: u64,
    player: Option<Player>,
    cursor: Option<(PlaybackKey, Arc<AtomicUsize>)>,
}

impl Output {
    // Each prompt/output pair owns its own counter. Queued packets from the
    // previous key can still play without advancing the new prompt's cursor.
    fn counter(&mut self, key: Option<PlaybackKey>) -> Option<Arc<AtomicUsize>> {
        if self.cursor.as_ref().map(|c| c.0) != key {
            self.cursor = key.map(|key| (key, Arc::default()));
        }
        self.cursor.as_ref().map(|c| c.1.clone())
    }
}

struct Packet {
    source: Pcm,
    rendered: Option<Arc<AtomicUsize>>,
}

struct Player {
    stream: Stream,
    tx: mpsc::Sender<Packet>,
    error: watch::Receiver<Option<String>>,
    progress: Arc<Progress>,
}

#[derive(Default)]
struct Progress {
    packets: AtomicUsize,
    drain_ns: AtomicU64,
}

fn unavailable(error: impl ToString) -> AudioError {
    AudioError::Unavailable(error.to_string())
}

// Both directions use the device's advertised sample format and layout.
macro_rules! build_stream {
    ($build:ident, $device:expr, $supported:expr, $($arg:expr),+) => {{
        let supported: cpal::SupportedStreamConfig = $supported;
        let config = supported.config();
        match supported.sample_format() {
            SampleFormat::F32 => $build::<f32>($device, config, $($arg),+),
            SampleFormat::F64 => $build::<f64>($device, config, $($arg),+),
            SampleFormat::I16 => $build::<i16>($device, config, $($arg),+),
            SampleFormat::I24 => $build::<cpal::I24>($device, config, $($arg),+),
            SampleFormat::I32 => $build::<i32>($device, config, $($arg),+),
            SampleFormat::U16 => $build::<u16>($device, config, $($arg),+),
            other => Err(cpal::Error::with_message(cpal::ErrorKind::UnsupportedConfig, other.to_string())),
        }
    }};
}

impl AudioBackend for CpalAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let tap = self.tap.clone();
        #[cfg(target_os = "windows")]
        tokio::spawn(wasapi::capture(tx, tap, self.voice_state.clone()));
        #[cfg(target_os = "macos")]
        tokio::spawn(async move {
            let (events, mut errors) = mpsc::channel(1);
            let error = match microphone(tx.clone(), events, tap) {
                Err(error) => unavailable(error),
                Ok(_stream) => tokio::select! {
                    _ = tx.closed() => return,
                    Some(Err(error)) = errors.recv() => AudioError::Capture(error.to_string()),
                },
            };
            let _ = tx.send(Err(error)).await;
        });
        capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(None, pcm)
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(Some(key), pcm)
    }

    fn playback_position(&self) -> Option<PlaybackPosition> {
        let output = self.output.lock().unwrap();
        let (key, samples) = output.cursor.as_ref()?;
        Some(PlaybackPosition {
            key: *key,
            samples: samples.load(Ordering::Acquire),
            precision: PlaybackPrecision::Confirmed,
        })
    }

    fn interrupted(&self, heard_prefix: PlaybackPosition) {
        let mut output = self.output.lock().unwrap();
        if output
            .cursor
            .as_ref()
            .is_some_and(|(key, _)| *key == heard_prefix.key)
        {
            output.cursor = None;
        }
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let mut output = self.output.lock().unwrap();
            output.generation += 1;
            output.cursor = None;
            // Destroy the stream, including callback-local samples, device
            // buffers and the receiver awaited by any blocked producers.
            output.player = None;
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .player
            .as_ref()
            .is_some_and(|player| {
                player.error.borrow().is_none()
                    && (player.progress.packets.load(Ordering::Acquire) != 0
                        || player.stream.now().as_nanos()
                            < u128::from(player.progress.drain_ns.load(Ordering::Acquire)))
            })
    }

    fn voice_device_state(&self) -> VoiceDeviceState {
        self.voice_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl CpalAudio {
    fn enqueue(&self, key: Option<PlaybackKey>, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.output.lock().unwrap().generation;
        Box::pin(async move {
            let (tx, progress, mut error, rendered) = {
                let mut output = self.output.lock().unwrap();
                if pcm.is_empty() || generation != output.generation {
                    return Ok(());
                }
                if output.player.is_none() {
                    output.player = Some(Player::open(self.tap.clone())?);
                }
                let rendered = output.counter(key);
                let player = output.player.as_ref().unwrap();
                (
                    player.tx.clone(),
                    player.progress.clone(),
                    player.error.clone(),
                    rendered,
                )
            };
            for packet in pcm.chunks(480) {
                tokio::select! {
                    biased;
                    failure = error.wait_for(Option::is_some) => {
                        // The error sender and data receiver close together on flush.
                        return match failure {
                            Ok(message) => Err(AudioError::Playback(message.clone().unwrap())),
                            Err(_) => Ok(()),
                        };
                    }
                    slot = tx.reserve() => {
                        let Ok(slot) = slot else { return Ok(()) };
                        progress.packets.fetch_add(1, Ordering::Release);
                        slot.send(Packet {
                            source: packet.to_vec(),
                            rendered: rendered.clone(),
                        });
                    }
                }
            }
            Ok(())
        })
    }
}

// A single readiness notification for WASAPI, followed by any terminal error.
type CaptureEvent = Result<(), cpal::Error>;

fn microphone(
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    events: mpsc::Sender<CaptureEvent>,
    tap: Option<Arc<AudioTap>>,
    #[cfg(target_os = "windows")] stalled: bool,
) -> Result<Stream, cpal::Error> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or(cpal::ErrorKind::DeviceNotAvailable)?;
    let open = |supported| {
        let stream = build_stream!(
            input,
            &device,
            supported,
            tx.clone(),
            events.clone(),
            tap.clone()
        )?;
        if tx.is_closed() {
            return Err(cpal::ErrorKind::DeviceNotAvailable.into());
        }
        stream.play()?;
        Ok(stream)
    };
    #[cfg(target_os = "windows")]
    return wasapi::negotiate(
        device.default_input_config(),
        || device.supported_input_configs(),
        stalled,
        open,
    );
    #[cfg(target_os = "macos")]
    open(device.default_input_config()?)
}

fn input<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    events: mpsc::Sender<CaptureEvent>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let ready = cfg!(target_os = "windows").then(|| events.clone());
    device.build_input_stream(
        config,
        capture_callback::<T>(config, tx, ready, tap),
        move |error| report_capture_error(error, &events),
        None,
    )
}

fn capture_callback<T: SizedSample>(
    config: StreamConfig,
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    mut ready: Option<mpsc::Sender<CaptureEvent>>,
    tap: Option<Arc<AudioTap>>,
) -> impl FnMut(&[T], &cpal::InputCallbackInfo) + Send + 'static
where
    f32: FromSample<T>,
{
    let mut resample = Converter::new(config.sample_rate, TAP_MIC_RATE_HZ);
    let mut packet = Vec::with_capacity(CAPTURE_SAMPLES);
    let channels = usize::from(config.channels);
    move |data: &[T], info| {
        let observer = tap.as_ref().filter(|tap| tap.is_active());
        let mut start_ns = observer.map_or(0, |_| {
            let time = info.timestamp();
            let latency = time.callback.duration_since(time.capture);
            timestamp_ns().saturating_sub(latency.as_nanos() as u64 + packet.len() as u64 * 62_500)
        });
        for frame in data.chunks_exact(channels) {
            let mono = frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32;
            resample.push(mono, |sample| {
                packet.push(i16::from_sample(sample));
                if packet.len() == CAPTURE_SAMPLES {
                    // Never block the hardware callback on a slow consumer.
                    let complete =
                        std::mem::replace(&mut packet, Vec::with_capacity(CAPTURE_SAMPLES));
                    if let Some(tap) = observer {
                        tap.try_push_mic(start_ns, &complete);
                        start_ns += 20_000_000;
                    }
                    let _ = tx.try_send(Ok(complete));
                    if let Some(ready) = ready.take() {
                        let _ = ready.try_send(Ok(()));
                    }
                }
            });
        }
    }
}

fn report_capture_error(error: cpal::Error, events: &mpsc::Sender<CaptureEvent>) {
    if error.kind() != cpal::ErrorKind::Xrun {
        let _ = events.try_send(Err(error));
    }
}

impl Player {
    fn open(tap: Option<Arc<AudioTap>>) -> Result<Self, AudioError> {
        #[cfg(target_os = "windows")]
        {
            // Isolate WASAPI output stream initialization from caller threads
            // that may have initialized COM in STA mode (RPC_E_CHANGED_MODE).
            return std::thread::Builder::new()
                .name("deskdive-wasapi-out".into())
                .spawn(move || Self::open_direct(tap))
                .map_err(unavailable)?
                .join()
                .map_err(|_| unavailable("WASAPI output open thread panicked"))?;
        }
        #[cfg(not(target_os = "windows"))]
        Self::open_direct(tap)
    }

    fn open_direct(tap: Option<Arc<AudioTap>>) -> Result<Self, AudioError> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| unavailable(std::io::ErrorKind::NotFound))?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let (failed, error) = watch::channel(None);
        let progress = Arc::new(Progress::default());
        let stream = build_stream!(
            output,
            &device,
            device.default_output_config().map_err(unavailable)?,
            rx,
            failed,
            progress.clone(),
            tap
        )
        .map_err(unavailable)?;
        stream.play().map_err(unavailable)?;
        Ok(Self {
            stream,
            tx,
            error,
            progress,
        })
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    rx: mpsc::Receiver<Packet>,
    failed: watch::Sender<Option<String>>,
    progress: Arc<Progress>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Stream, cpal::Error> {
    device.build_output_stream(
        config,
        renderer::<T>(config, rx, progress, tap),
        move |error| {
            let _ = failed.send(Some(error.to_string()));
        },
        None,
    )
}

fn renderer<T: SizedSample + FromSample<f32>>(
    config: StreamConfig,
    mut rx: mpsc::Receiver<Packet>,
    progress: Arc<Progress>,
    tap: Option<Arc<AudioTap>>,
) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo) + Send + 'static {
    let mut resample = Converter::new(TAP_PLAYBACK_RATE_HZ, config.sample_rate);
    let mut samples =
        VecDeque::with_capacity(config.sample_rate.div_ceil(TAP_PLAYBACK_RATE_HZ) as usize);
    let mut current: Option<Packet> = None;
    let mut offset = 0;
    let mut tapped = [0i16; 480];
    move |data, info| {
        let mut played = 0;
        let mut completed = 0;
        let observer = tap.as_ref().filter(|tap| tap.is_active());
        let mut count = 0;
        let mut start_ns = observer.map_or(0, |_| {
            let time = info.timestamp();
            timestamp_ns() + time.playback.duration_since(time.callback).as_nanos() as u64
        });
        // Consume just enough 24 kHz input for this output buffer. A partial
        // packet stays in the callback until the next device request.
        'frames: for frame in data.chunks_exact_mut(usize::from(config.channels)) {
            while samples.is_empty() {
                if current.is_none() {
                    current = rx.try_recv().ok();
                }
                let Some(packet) = current.as_mut() else {
                    break 'frames;
                };
                let sample = packet.source[offset];
                offset += 1;
                resample.push(f32::from_sample(sample), |s| samples.push_back(s));
                if let Some(rendered) = &packet.rendered {
                    rendered.fetch_add(1, Ordering::Release);
                }
                if let Some(tap) = observer {
                    tapped[count] = sample;
                    count += 1;
                    if count == tapped.len() {
                        tap.try_push_playback(start_ns, &tapped);
                        count = 0;
                        start_ns += 20_000_000;
                    }
                }
                if offset == packet.source.len() {
                    offset = 0;
                    current = None;
                    if samples.is_empty() {
                        completed += 1;
                    }
                }
            }
            frame.fill(T::from_sample(samples.pop_front().unwrap()));
            played += 1;
            if samples.is_empty() && current.is_none() {
                completed += 1;
            }
        }
        if let Some(tap) = observer
            && count != 0
        {
            tap.try_push_playback(start_ns, &tapped[..count]);
        }
        if played > 0 {
            let duration =
                Duration::from_secs_f64(f64::from(played) / f64::from(config.sample_rate));
            let end = info.timestamp().playback + duration;
            progress
                .drain_ns
                .store(end.as_nanos() as u64, Ordering::Release);
        }
        if completed > 0 {
            progress.packets.fetch_sub(completed, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_channel_capture_downmixes_split_buffers_into_one_mono_packet() {
        let (tx, mut packets) = mpsc::channel(1);
        let tap = AudioTap::new();
        let frames = tap.subscribe(1);
        let (notify, mut events) = mpsc::channel(1);
        let config = StreamConfig {
            channels: 4,
            sample_rate: 48_000,
            buffer_size: cpal::BufferSize::Default,
        };
        let info = cpal::InputCallbackInfo::new(cpal::InputStreamTimestamp {
            capture: cpal::StreamInstant::ZERO,
            callback: cpal::StreamInstant::ZERO,
        });
        let mut input = capture_callback(config, tx, Some(notify), Some(tap));
        let samples = [1_000i16, 2_000, 3_000, 4_000].repeat(960);
        let (first, last) = samples.split_at(191 * usize::from(config.channels));
        input(first, &info);
        assert!(events.try_recv().is_err());
        input(last, &info);
        assert_eq!(events.try_recv(), Ok(Ok(())));
        let packet = packets.try_recv().unwrap().unwrap();
        assert_eq!(packet, [2_500; 320]);
        assert_eq!(frames.try_recv().unwrap().samples, packet);
    }

    #[test]
    fn cursor_counts_consumed_source_samples_and_isolates_prompt_epochs() {
        use crate::models::{OutputId, brain::history::EpochId};

        let tap = AudioTap::new();
        let frames = tap.subscribe(4);
        let audio = CpalAudio::with_tap(Some(tap.clone()));
        let key = PlaybackKey {
            epoch: EpochId(1),
            output_id: OutputId(7),
        };
        let progress = Arc::new(Progress::default());
        progress.packets.store(1, Ordering::Release);
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Packet {
            source: vec![1, 2, 3, 4],
            rendered: audio.output.lock().unwrap().counter(Some(key)),
        })
        .unwrap();
        let mut render = renderer::<i16>(
            StreamConfig {
                channels: 2,
                sample_rate: 48_000,
                buffer_size: cpal::BufferSize::Default,
            },
            rx,
            progress.clone(),
            Some(tap),
        );
        let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::ZERO,
        });
        assert_eq!(audio.playback_position().unwrap().samples, 0);
        render(&mut [0; 8], &info);
        let heard = audio.playback_position().unwrap();
        assert_eq!(
            heard,
            PlaybackPosition {
                key,
                samples: 2,
                precision: PlaybackPrecision::Confirmed
            }
        );
        assert_eq!(frames.try_recv().unwrap().samples, [1, 2]);
        let next = PlaybackKey {
            epoch: EpochId(2),
            ..key
        };
        audio.output.lock().unwrap().counter(Some(next));
        audio.interrupted(heard);
        render(&mut [0; 8], &info);
        assert_eq!(frames.try_recv().unwrap().samples, [3, 4]);
        assert_eq!(progress.packets.load(Ordering::Acquire), 0);
        let current = audio.playback_position().unwrap();
        assert_eq!((current.key, current.samples), (next, 0));
        audio.interrupted(current);
        assert!(audio.playback_position().is_none());
    }

    #[test]
    fn capture_ignores_xruns_and_reports_device_loss() {
        let (failed, mut errors) = mpsc::channel(1);

        report_capture_error(cpal::ErrorKind::Xrun.into(), &failed);
        assert_eq!(
            errors.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty
        );

        let error = cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable);
        report_capture_error(error.clone(), &failed);
        assert_eq!(errors.try_recv(), Ok(Err(error)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn player_open_is_immune_to_caller_sta_com_mode() {
        use std::ptr::null;
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };

        let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        let result = Player::open(None);
        if hr >= 0 {
            unsafe { CoUninitialize() };
        }
        if let Err(error) = result {
            let text = error.to_string();
            assert!(
                !text.contains("-2147417850") && !text.contains("80010106"),
                "Unexpected RPC_E_CHANGED_MODE in Player::open: {text}"
            );
        }
    }
}
