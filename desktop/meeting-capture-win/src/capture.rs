//! Records from the default devices with WASAPI in shared mode, next to the program that is in
//! the call.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use wasapi::{
    initialize_mta, AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, SampleType,
    StreamMode, WasapiError, WaveFormat,
};

use crate::pcm::{mix_to_mono, Resampler, Timeline};
use crate::Source;

const OK: i32 = 0;
const CAPTURE_FAILED: i32 = 5;
const PERMISSION_DENIED: i32 = 6;

/// Windows answers with this when the privacy settings keep programs from the microphone.
const E_ACCESSDENIED: u32 = 0x8007_0005;

/// Computer sound sends no events before Windows 10 1703, and none while nothing plays, so both
/// sources are read on a timer.
const READ_EVERY: Duration = Duration::from_millis(20);
/// How much Windows keeps for us, in units of 100 ns: one second, in case this program has to wait.
const DEVICE_BUFFER: i64 = 10_000_000;
const LOOK_FOR_NEW_DEVICE_EVERY: Duration = Duration::from_secs(1);
/// A headset that is plugged in or connected takes a few seconds to appear.
const WAIT_FOR_DEVICE: Duration = Duration::from_secs(10);

fn direction(source: Source) -> Direction {
    match source {
        Source::Microphone => Direction::Capture,
        Source::System => Direction::Render,
    }
}

fn exit_code(error: &WasapiError) -> i32 {
    match error {
        WasapiError::Windows(e) if e.code().0 as u32 == E_ACCESSDENIED => PERMISSION_DENIED,
        _ => CAPTURE_FAILED,
    }
}

/// Succeeds when there is something to record from. Whether the user allowed the microphone only
/// shows when recording starts.
pub fn check() -> i32 {
    let _ = initialize_mta();
    let found = [Source::Microphone, Source::System]
        .into_iter()
        .any(|source| default_device_id(source).is_ok());
    if found {
        OK
    } else {
        CAPTURE_FAILED
    }
}

pub fn record(source: Source) -> i32 {
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        stopped.store(true, Ordering::Relaxed);
    });

    // Speech recognition loads its model before it reads, and can fall behind later. If the
    // recording waited for it, Windows would throw sound away.
    let (sound, received) = mpsc::channel::<Vec<u8>>();
    let writer = thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        for bytes in received {
            if stdout
                .write_all(&bytes)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return;
            }
        }
    });

    let _ = initialize_mta();
    let code = match run(source, started, &stop, &sound) {
        Ok(()) => OK,
        Err(error) => exit_code(&error),
    };
    // The last words are still on their way to the reader.
    drop(sound);
    let _ = writer.join();
    code
}

/// Returns when stdin closed or nobody reads the sound any more.
fn run(
    source: Source,
    started: Instant,
    stop: &AtomicBool,
    out: &Sender<Vec<u8>>,
) -> Result<(), WasapiError> {
    let mut timeline = Timeline::default();
    let mut stream = Some(Stream::open(source)?);
    let mut lost: Option<(Instant, WasapiError)> = None;
    let mut looked = Instant::now();
    if out.send(timeline.silence(started.elapsed())).is_err() {
        return Ok(());
    }
    loop {
        // Asked before reading, so that what was said until now is still written.
        let stopping = stop.load(Ordering::Relaxed);
        let samples = match stream.as_mut().map(Stream::read) {
            Some(Ok(samples)) => samples,
            Some(Err(error)) => {
                stream = None;
                lost = Some((Instant::now(), error));
                Vec::new()
            }
            None => Vec::new(),
        };
        let now = started.elapsed();
        let bytes = if samples.is_empty() {
            timeline.silence(now)
        } else {
            timeline.sound(now, &samples)
        };
        let reader_gone = !bytes.is_empty() && out.send(bytes).is_err();
        if stopping || reader_gone {
            return Ok(());
        }

        if looked.elapsed() >= LOOK_FOR_NEW_DEVICE_EVERY {
            looked = Instant::now();
            let default = default_device_id(source).ok();
            let changed = default.is_some() && default != stream.as_ref().map(|s| s.device.clone());
            // A stream that still works stays until the new device opened.
            if changed {
                if let Ok(opened) = Stream::open(source) {
                    stream = Some(opened);
                    lost = None;
                }
            }
        }
        if let Some((since, error)) = lost.take() {
            if since.elapsed() >= WAIT_FOR_DEVICE {
                return Err(error);
            }
            lost = Some((since, error));
        }
        thread::sleep(READ_EVERY);
    }
}

fn default_device_id(source: Source) -> Result<String, WasapiError> {
    DeviceEnumerator::new()?
        .get_default_device(direction(source))?
        .get_id()
}

struct Stream {
    source: Source,
    device: String,
    channels: usize,
    resampler: Resampler,
    reader: AudioCaptureClient,
    /// Recording ends when this is dropped.
    _client: AudioClient,
}

impl Stream {
    fn open(source: Source) -> Result<Self, WasapiError> {
        let device = DeviceEnumerator::new()?.get_default_device(direction(source))?;
        let mut client = device.get_iaudioclient()?;
        let mix = client.get_mixformat()?;
        let (rate, channels) = (mix.get_samplespersec(), usize::from(mix.get_nchannels()));
        // The format that the device has in shared mode anyway, with samples as floats. Nearly
        // every device has those already, and `autoconvert` covers the others.
        let format = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            rate as usize,
            channels,
            Some(mix.get_dwchannelmask()),
        );
        // Capturing from an output device is what makes this a loopback stream.
        client.initialize_client(
            &format,
            Direction::Capture,
            StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: DEVICE_BUFFER,
            },
            None,
        )?;
        let reader = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Self {
            source,
            device: device.get_id()?,
            channels,
            resampler: Resampler::new(rate),
            reader,
            _client: client,
        })
    }

    /// Everything the device recorded since the last call, mono at 16 kHz.
    fn read(&mut self) -> Result<Vec<f32>, WasapiError> {
        let mut bytes = std::collections::VecDeque::new();
        while self.reader.get_next_packet_size()?.unwrap_or(0) > 0 {
            self.reader.read_from_device_to_deque(&mut bytes)?;
        }
        let samples: Vec<f32> = bytes
            .make_contiguous()
            .as_chunks()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        let mono = mix_to_mono(&samples, self.channels, self.source);
        Ok(self.resampler.push(&mono))
    }
}
