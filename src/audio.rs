use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub const TARGET_IN_RATE: u32 = 16000;
pub const TARGET_OUT_RATE: u32 = 24000;
pub const IN_CHUNK_BYTES: usize = 640; // 20ms of 16kHz 16-bit mono PCM for lowest latency

#[derive(Debug, Clone, Serialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioInventory {
    pub mics: Vec<AudioDeviceInfo>,
    pub loopbacks: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
    pub default_mic: Option<String>,
    pub default_loopback: Option<String>,
    pub default_out: Option<String>,
    pub default_mic_out: Option<String>,
    pub has_virtual_cable: bool,
    pub has_second_cable: bool,
}

fn is_cable1_name(name: &str) -> bool {
    let low = name.to_lowercase();
    low.contains("vb-audio virtual cable")
        || (low.contains("cable") && !low.contains("hi-fi"))
        || (low.contains("blackhole") && !low.contains("16ch"))
        || low.contains("voiceglass_mic_cable")
}

fn is_cable2_name(name: &str) -> bool {
    let low = name.to_lowercase();
    low.contains("hi-fi")
        || low.contains("hifi")
        || low.contains("voiceglass_sys_cable")
        || low.contains("blackhole 16ch")
}

fn is_virtual_name(name: &str) -> bool {
    let low = name.to_lowercase();
    is_cable1_name(&low)
        || is_cable2_name(&low)
        || low.contains("voicemeeter")
        || low.contains("virtual")
        || low.contains("monitor")
}

pub fn list_audio_devices() -> AudioInventory {
    let host = cpal::default_host();
    let mut mics = Vec::new();
    let mut loopbacks = Vec::new();
    let mut outputs = Vec::new();
    let mut has_virtual_cable = false;
    let mut has_second_cable = false;

    let def_in_name = host.default_input_device().and_then(|d| d.name().ok());
    let def_out_name = host.default_output_device().and_then(|d| d.name().ok());

    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let virt = is_virtual_name(&name);
                if is_cable1_name(&name) {
                    has_virtual_cable = true;
                }
                if is_cable2_name(&name) {
                    has_second_cable = true;
                }
                #[cfg(not(target_os = "windows"))]
                {
                    // On macOS / Linux, virtual/monitor sources appear in input_devices
                    loopbacks.push(AudioDeviceInfo { name: name.clone(), is_virtual: virt });
                }
                mics.push(AudioDeviceInfo { name, is_virtual: virt });
            }
        }
    }

    let mut default_mic_out = None;
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let virt = is_virtual_name(&name);
                if is_cable1_name(&name) {
                    has_virtual_cable = true;
                    if default_mic_out.is_none() {
                        default_mic_out = Some(name.clone());
                    }
                }
                if is_cable2_name(&name) {
                    has_second_cable = true;
                }
                outputs.push(AudioDeviceInfo { name: name.clone(), is_virtual: virt });
                // On Windows WASAPI, cpal can open an output device as a loopback input stream
                #[cfg(target_os = "windows")]
                loopbacks.push(AudioDeviceInfo { name, is_virtual: virt });
            }
        }
    }

    if default_mic_out.is_none() {
        default_mic_out = def_out_name.clone();
    }

    // Channel 2 (System -> User) prefers 2nd virtual cable (Hi-Fi Cable) if installed,
    // otherwise physical speakers/headphones (never Cable 1!).
    let default_loopback = loopbacks
        .iter()
        .find(|l| is_cable2_name(&l.name))
        .map(|l| l.name.clone())
        .or_else(|| def_out_name.clone().filter(|n| !is_virtual_name(n)))
        .or_else(|| loopbacks.iter().find(|l| !l.is_virtual).map(|l| l.name.clone()))
        .or_else(|| loopbacks.first().map(|l| l.name.clone()));

    let default_out = def_out_name
        .filter(|n| !is_virtual_name(n))
        .or_else(|| outputs.iter().find(|o| !o.is_virtual).map(|o| o.name.clone()))
        .or_else(|| outputs.first().map(|o| o.name.clone()));

    AudioInventory {
        default_mic: def_in_name.or_else(|| mics.first().map(|m| m.name.clone())),
        default_loopback,
        default_out,
        default_mic_out,
        mics,
        loopbacks,
        outputs,
        has_virtual_cable,
        has_second_cable,
    }
}

fn find_input_device(name: Option<&str>) -> Option<Device> {
    let host = cpal::default_host();
    if let Some(target) = name {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(target)) {
                return Some(d);
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(name: Option<&str>) -> Option<Device> {
    let host = cpal::default_host();
    if let Some(target) = name {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(target)) {
                return Some(d);
            }
        }
    }
    host.default_output_device()
}

/// Phase-continuous linear resampler so audio chunks never click or slow down.
struct ContinuousResampler {
    base_step: f64,
    step: f64,
    pos: f64,
    prev: f32,
}

impl ContinuousResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        let base_step = src_rate as f64 / dst_rate as f64;
        Self {
            base_step,
            step: base_step,
            pos: 0.0,
            prev: 0.0,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if (self.step - 1.0).abs() < 1e-6 {
            out.extend_from_slice(input);
            self.prev = *input.last().unwrap_or(&0.0);
            return;
        }
        let n = input.len();
        while self.pos < n as f64 {
            let idx = self.pos.floor() as isize;
            let frac = (self.pos - idx as f64) as f32;
            let s0 = if idx <= 0 { self.prev } else { input[(idx as usize - 1).min(n - 1)] };
            let s1 = input[(idx.max(0) as usize).min(n - 1)];
            out.push(s0 + (s1 - s0) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = *input.last().unwrap_or(&0.0);
    }
}

pub struct CaptureHandle {
    _stop_tx: std::sync::mpsc::Sender<()>,
}

pub fn start_capture(
    device_name: Option<&str>,
    is_loopback: bool,
    muted: Arc<AtomicBool>,
    duck_until_ms: Arc<AtomicU64>,
    level_out: Arc<Mutex<f32>>,
    tx: mpsc::Sender<Vec<u8>>,
    passthrough: Option<(Arc<PlaybackHandle>, Arc<AtomicBool>)>,
) -> Result<CaptureHandle, String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let dev_owned = device_name.map(|s| s.to_string());

    std::thread::spawn(move || {
        let res = (|| -> Result<Stream, String> {
            #[cfg(target_os = "windows")]
            let (device, supported) = if is_loopback {
                let d = find_output_device(dev_owned.as_deref()).ok_or_else(|| "Loopback device not found".to_string())?;
                let s = d.default_output_config().map_err(|e| e.to_string())?;
                (d, s)
            } else {
                let d = find_input_device(dev_owned.as_deref()).ok_or_else(|| "Input mic not found".to_string())?;
                let s = d.default_input_config().map_err(|e| e.to_string())?;
                (d, s)
            };

            #[cfg(not(target_os = "windows"))]
            let (device, supported) = {
                let d = find_input_device(dev_owned.as_deref()).ok_or_else(|| {
                    if is_loopback { "Loopback device not found".to_string() } else { "Input mic not found".to_string() }
                })?;
                let s = d.default_input_config().map_err(|e| e.to_string())?;
                (d, s)
            };

            let src_rate = supported.sample_rate().0;
            let channels = supported.channels() as usize;
            let fmt = supported.sample_format();
            let cfg: StreamConfig = supported.into();

            let mut resampler = ContinuousResampler::new(src_rate, TARGET_IN_RATE);
            let mut pcm_bytes: Vec<u8> = Vec::with_capacity(IN_CHUNK_BYTES * 4);
            let mut mono_buf: Vec<f32> = Vec::with_capacity(2048);
            let mut resampled: Vec<f32> = Vec::with_capacity(2048);
            let noise_floor: f32 = if is_loopback { 0.0015 } else { 0.0025 };

            let mut handle_mono = move |mono: &[f32]| {
                if muted.load(Ordering::Relaxed) {
                    if let Ok(mut l) = level_out.lock() {
                        *l = 0.0;
                    }
                    return;
                }
                let mut sum_sq = 0.0f32;
                for &s in mono {
                    sum_sq += s * s;
                }
                let rms = if mono.is_empty() { 0.0 } else { (sum_sq / mono.len() as f32).sqrt() };
                if let Ok(mut l) = level_out.lock() {
                    *l = (rms * 4.5).min(1.0);
                }

                // Stream continuously so overlapping speech is never dropped; zero out only very faint room hiss.
                let _ = &duck_until_ms;
                let effective_mono: &[f32] = if rms < noise_floor { &[] } else { mono };
                resampled.clear();
                if effective_mono.is_empty() {
                    let out_n = ((mono.len() as f64) * TARGET_IN_RATE as f64 / src_rate as f64).round() as usize;
                    resampled.resize(out_n, 0.0);
                } else {
                    resampler.process(effective_mono, &mut resampled);
                }
                let mut frame_bytes = Vec::with_capacity(resampled.len() * 2);
                for &s in &resampled {
                    let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                    frame_bytes.extend_from_slice(&v.to_le_bytes());
                }
                if let Some((pb_ref, tr_flag)) = &passthrough {
                    if !tr_flag.load(Ordering::Relaxed) && !frame_bytes.is_empty() {
                        pb_ref.push_16k_pcm(&frame_bytes);
                    }
                }
                pcm_bytes.extend_from_slice(&frame_bytes);
                while pcm_bytes.len() >= IN_CHUNK_BYTES {
                    let chunk: Vec<u8> = pcm_bytes.drain(..IN_CHUNK_BYTES).collect();
                    let _ = tx.try_send(chunk);
                }
            };

            let stream = match fmt {
                SampleFormat::F32 => device.build_input_stream(
                    &cfg,
                    move |data: &[f32], _| {
                        mono_buf.clear();
                        for frame in data.chunks(channels) {
                            let sum: f32 = frame.iter().copied().sum();
                            mono_buf.push(sum / channels as f32);
                        }
                        handle_mono(&mono_buf);
                    },
                    |err| eprintln!("[Capture f32 err] {err}"),
                    None,
                ),
                SampleFormat::I16 => device.build_input_stream(
                    &cfg,
                    move |data: &[i16], _| {
                        mono_buf.clear();
                        for frame in data.chunks(channels) {
                            let sum: f32 = frame.iter().map(|&s| s as f32 / 32768.0).sum();
                            mono_buf.push(sum / channels as f32);
                        }
                        handle_mono(&mono_buf);
                    },
                    |err| eprintln!("[Capture i16 err] {err}"),
                    None,
                ),
                _ => return Err(format!("Unsupported input format: {fmt:?}")),
            }
            .map_err(|e| e.to_string())?;

            stream.play().map_err(|e| e.to_string())?;
            Ok(stream)
        })();

        match res {
            Ok(stream) => {
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv();
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        }
    });

    ready_rx.recv().map_err(|e| e.to_string())??;
    Ok(CaptureHandle { _stop_tx: stop_tx })
}

pub struct PlaybackHandle {
    _stop_tx: std::sync::mpsc::Sender<()>,
    queue: Arc<Mutex<VecDeque<f32>>>,
    resampler: Arc<Mutex<ContinuousResampler>>,
    resampler_16k: Arc<Mutex<ContinuousResampler>>,
    max_queue_len: usize,
}

impl PlaybackHandle {
    pub fn clear(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
    }

    pub fn queue_ms(&self) -> usize {
        let len = self.queue.lock().map(|q| q.len()).unwrap_or(0);
        // max_queue_len corresponds to 1200ms
        (len * 1200) / self.max_queue_len.max(1)
    }

    fn push_resampled(&self, bytes: &[u8], rs_arc: &Arc<Mutex<ContinuousResampler>>) {
        let mut mono = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0;
            mono.push(s);
        }
        let mut resampled = Vec::with_capacity(mono.len() * 3);
        if let Ok(mut rs) = rs_arc.lock() {
            rs.process(&mono, &mut resampled);
        }
        if let Ok(mut q) = self.queue.lock() {
            // Cap buffer at ~350ms (rate-independent) so translated audio stays on the live edge
            let max_len = self.max_queue_len;
            if q.len() > max_len {
                let drop_n = q.len() - max_len;
                q.drain(..drop_n);
            }
            q.extend(resampled);
        }
    }

    /// Push 24kHz 16-bit mono PCM bytes from Gemini Live into the playback ring buffer.
    /// Drops dead-zero frames and uses smooth resampler 1.12x speed catch-up when queue > 240ms.
    pub fn push_24k_pcm(&self, bytes: &[u8]) {
        let has_audio = bytes.chunks_exact(2).step_by(4).any(|c| i16::from_le_bytes([c[0], c[1]]).abs() > 25);
        if !has_audio {
            return;
        }
        let cur_q = self.queue.lock().map(|q| q.len()).unwrap_or(0);
        if let Ok(mut rs) = self.resampler.lock() {
            // Smoothly speed up by 1.12x (no sample-dropping clicks!) when backlog > 240ms
            let mult = if cur_q > (self.max_queue_len / 5) { 1.12 } else { 1.0 };
            rs.step = rs.base_step * mult;
        }
        self.push_resampled(bytes, &self.resampler);
    }

    /// Push 16kHz 16-bit mono PCM bytes (direct raw passthrough) into the playback ring buffer.
    pub fn push_16k_pcm(&self, bytes: &[u8]) {
        self.push_resampled(bytes, &self.resampler_16k);
    }
}

pub fn start_playback(device_name: Option<&str>) -> Result<PlaybackHandle, String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(Arc<Mutex<VecDeque<f32>>>, Arc<Mutex<ContinuousResampler>>, Arc<Mutex<ContinuousResampler>>, usize), String>>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let dev_owned = device_name.map(|s| s.to_string());

    std::thread::spawn(move || {
        let res = (|| -> Result<(Stream, Arc<Mutex<VecDeque<f32>>>, Arc<Mutex<ContinuousResampler>>, Arc<Mutex<ContinuousResampler>>, usize), String> {
            let device = find_output_device(dev_owned.as_deref()).ok_or_else(|| "Output device not found".to_string())?;
            let supported = device.default_output_config().map_err(|e| e.to_string())?;
            let dst_rate = supported.sample_rate().0;
            let channels = supported.channels() as usize;
            let fmt = supported.sample_format();
            let cfg: StreamConfig = supported.into();

            let queue: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(48000)));
            let q_clone = queue.clone();
            let resampler = Arc::new(Mutex::new(ContinuousResampler::new(TARGET_OUT_RATE, dst_rate)));
            let resampler_16k = Arc::new(Mutex::new(ContinuousResampler::new(TARGET_IN_RATE, dst_rate)));
            let prebuffer_len = (dst_rate as usize * 10) / 1000;
            eprintln!("[Playback] dev={dev_owned:?} rate={dst_rate} ch={channels} fmt={fmt:?}");
            let mut buffering = true;
            let mut last_sample = 0.0f32;

            let stream = match fmt {
                SampleFormat::F32 => device.build_output_stream(
                    &cfg,
                    move |data: &mut [f32], _| {
                        let mut q = q_clone.lock().unwrap();
                        if buffering {
                            if q.len() >= prebuffer_len {
                                buffering = false;
                            } else {
                                for frame in data.chunks_mut(channels) {
                                    last_sample *= 0.92;
                                    for ch in frame.iter_mut() {
                                        *ch = last_sample;
                                    }
                                }
                                return;
                            }
                        }
                        for frame in data.chunks_mut(channels) {
                            let s = if let Some(v) = q.pop_front() {
                                last_sample = v;
                                v
                            } else {
                                buffering = true;
                                last_sample *= 0.92;
                                last_sample
                            };
                            for ch in frame.iter_mut() {
                                *ch = s;
                            }
                        }
                    },
                    |err| eprintln!("[Playback f32 err] {err}"),
                    None,
                ),
                SampleFormat::I16 => device.build_output_stream(
                    &cfg,
                    move |data: &mut [i16], _| {
                        let mut q = q_clone.lock().unwrap();
                        if buffering {
                            if q.len() >= prebuffer_len {
                                buffering = false;
                            } else {
                                for frame in data.chunks_mut(channels) {
                                    last_sample *= 0.92;
                                    let v = (last_sample.clamp(-1.0, 1.0) * 32767.0) as i16;
                                    for ch in frame.iter_mut() {
                                        *ch = v;
                                    }
                                }
                                return;
                            }
                        }
                        for frame in data.chunks_mut(channels) {
                            let s = if let Some(v) = q.pop_front() {
                                last_sample = v;
                                v
                            } else {
                                buffering = true;
                                last_sample *= 0.92;
                                last_sample
                            };
                            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                            for ch in frame.iter_mut() {
                                *ch = v;
                            }
                        }
                    },
                    |err| eprintln!("[Playback i16 err] {err}"),
                    None,
                ),
                _ => return Err(format!("Unsupported output format: {fmt:?}")),
            }
            .map_err(|e| e.to_string())?;

            let max_queue_len = ((dst_rate as usize * 1200) / 1000).max(12000);
            stream.play().map_err(|e| e.to_string())?;
            Ok((stream, queue, resampler, resampler_16k, max_queue_len))
        })();

        match res {
            Ok((stream, queue, resampler, resampler_16k, max_queue_len)) => {
                let _ = ready_tx.send(Ok((queue, resampler, resampler_16k, max_queue_len)));
                let _ = stop_rx.recv();
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        }
    });

    let (queue, resampler, resampler_16k, max_queue_len) = ready_rx.recv().map_err(|e| e.to_string())??;
    Ok(PlaybackHandle {
        _stop_tx: stop_tx,
        queue,
        resampler,
        resampler_16k,
        max_queue_len,
    })
}

/// Play a short pleasant two-tone chime on the chosen output device to verify routing.
pub fn play_test_tone(device_name: Option<&str>) -> Result<(), String> {
    let pb = start_playback(device_name)?;
    let mut pcm = Vec::with_capacity(24000 * 2);
    for i in 0..12000 {
        let t = i as f32 / 24000.0;
        let freq = if i < 6000 { 523.25 } else { 659.25 };
        let env = (1.0 - (i as f32 / 12000.0)).min(1.0);
        let sample = ((2.0 * std::f32::consts::PI * freq * t).sin() * 0.22 * env * 32767.0) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    pb.push_24k_pcm(&pcm);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(650));
        drop(pb);
    });
    Ok(())
}

/// Download & launch official VB-Audio Virtual Cable + Hi-Fi Cable (2nd cable) installers if missing.
#[cfg(target_os = "windows")]
pub fn install_vbcable_async<F: FnOnce() + Send + 'static>(on_done: F) -> Result<(), String> {
    let inv = list_audio_devices();
    let need_c1 = !inv.has_virtual_cable;
    let need_c2 = !inv.has_second_cable;
    std::thread::spawn(move || {
        let mut script = String::from("$ErrorActionPreference = 'Stop'\n$exes = @()\n");
        if need_c1 {
            script.push_str(
                r#"
$zip1 = Join-Path $env:TEMP 'VBCABLE_Driver_Pack46.zip'
$dir1 = Join-Path $env:TEMP 'VBCableDriver1'
Invoke-WebRequest -Uri 'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip' -OutFile $zip1
if (Test-Path $dir1) { Remove-Item $dir1 -Recurse -Force }
Expand-Archive -Path $zip1 -DestinationPath $dir1 -Force
$exe1 = Join-Path $dir1 'VBCABLE_Setup_x64.exe'
if (Test-Path $exe1) { $exes += $exe1 }
"#,
            );
        }
        if need_c2 {
            script.push_str(
                r#"
$zip2 = Join-Path $env:TEMP 'HiFiCableAsioBridgeSetup_v1007.zip'
$dir2 = Join-Path $env:TEMP 'VBCableDriver2'
Invoke-WebRequest -Uri 'https://download.vb-audio.com/Download_CABLE/HiFiCableAsioBridgeSetup_v1007.zip' -OutFile $zip2
if (Test-Path $dir2) { Remove-Item $dir2 -Recurse -Force }
Expand-Archive -Path $zip2 -DestinationPath $dir2 -Force
$exe2 = Get-ChildItem -Path $dir2 -Filter '*Setup*.exe' -Recurse | Select-Object -First 1 -ExpandProperty FullName
if ($exe2) { $exes += $exe2 }
"#,
            );
        }
        script.push_str(
            r#"
$procs = @()
foreach ($e in $exes) {
    $procs += Start-Process -FilePath $e -Verb RunAs -PassThru
}
if ($procs.Count -gt 0) { $procs | Wait-Process }
"#,
        );
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        on_done();
    });
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install_vbcable_async<F: FnOnce() + Send + 'static>(on_done: F) -> Result<(), String> {
    let inv = list_audio_devices();
    let need_c1 = !inv.has_virtual_cable;
    let need_c2 = !inv.has_second_cable;
    std::thread::spawn(move || {
        let has_brew = std::process::Command::new("which")
            .arg("brew")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_brew {
            if need_c1 {
                let _ = std::process::Command::new("brew")
                    .args(["install", "--cask", "blackhole-2ch"])
                    .status();
            }
            if need_c2 {
                let _ = std::process::Command::new("brew")
                    .args(["install", "--cask", "blackhole-16ch"])
                    .status();
            }
        } else {
            let _ = std::process::Command::new("open")
                .arg("https://existential.audio/blackhole/")
                .status();
        }
        on_done();
    });
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_vbcable_async<F: FnOnce() + Send + 'static>(on_done: F) -> Result<(), String> {
    std::thread::spawn(move || {
        let sinks = std::process::Command::new("pactl")
            .args(["list", "short", "sinks"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default();
        if !sinks.contains("voiceglass_mic_cable") {
            let _ = std::process::Command::new("pactl")
                .args([
                    "load-module",
                    "module-null-sink",
                    "sink_name=voiceglass_mic_cable",
                    "sink_properties=device.description=VoiceGlass_Mic_Cable",
                ])
                .status();
        }
        if !sinks.contains("voiceglass_sys_cable") {
            let _ = std::process::Command::new("pactl")
                .args([
                    "load-module",
                    "module-null-sink",
                    "sink_name=voiceglass_sys_cable",
                    "sink_properties=device.description=VoiceGlass_Sys_Cable",
                ])
                .status();
        }
        // Also persist PulseAudio/PipeWire virtual sinks across reboots if ~/.config/pulse exists or can be created
        if let Some(home) = std::env::var_os("HOME") {
            let pa_dir = std::path::PathBuf::from(home).join(".config").join("pulse");
            let _ = std::fs::create_dir_all(&pa_dir);
            let default_pa = pa_dir.join("default.pa");
            let existing = std::fs::read_to_string(&default_pa).unwrap_or_default();
            if !existing.contains("voiceglass_mic_cable") {
                let mut next = if existing.is_empty() {
                    ".include /etc/pulse/default.pa\n".to_string()
                } else {
                    existing
                };
                next.push_str("\n# VoiceGlass virtual audio cables\n");
                next.push_str("load-module module-null-sink sink_name=voiceglass_mic_cable sink_properties=device.description=VoiceGlass_Mic_Cable\n");
                next.push_str("load-module module-null-sink sink_name=voiceglass_sys_cable sink_properties=device.description=VoiceGlass_Sys_Cable\n");
                let _ = std::fs::write(default_pa, next);
            }
        }
        on_done();
    });
    Ok(())
}
