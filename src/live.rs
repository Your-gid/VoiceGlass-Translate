use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::audio::{list_audio_devices, now_ms, start_capture, start_playback, PlaybackHandle};
use crate::config::{load_history, save_history, AppConfig, CallMessage, CallRecord, ChannelConfig};

pub type EventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

#[derive(Clone, Default)]
pub struct WsStatus {
    pub mic: String,
    pub sys: String,
    pub standby: String,
}

pub struct EngineController {
    running: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    sys_muted: Arc<AtomicBool>,
    mic_translate_voice: Arc<AtomicBool>,
    sys_translate_voice: Arc<AtomicBool>,
    mic_level: Arc<Mutex<f32>>,
    sys_level: Arc<Mutex<f32>>,
    ws_status: Arc<Mutex<WsStatus>>,
    call_messages: Arc<Mutex<Vec<CallMessage>>>,
    call_title: Arc<Mutex<String>>,
    continuing_call_id: Arc<Mutex<Option<String>>>,
    pending_seed: Arc<Mutex<Option<CallRecord>>>,
    stop_tx: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    emit: EventEmitter,
}

impl EngineController {
    pub fn new(emit: EventEmitter) -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            mic_muted: Arc::new(AtomicBool::new(false)),
            sys_muted: Arc::new(AtomicBool::new(false)),
            mic_translate_voice: Arc::new(AtomicBool::new(false)),
            sys_translate_voice: Arc::new(AtomicBool::new(false)),
            mic_level: Arc::new(Mutex::new(0.0)),
            sys_level: Arc::new(Mutex::new(0.0)),
            ws_status: Arc::new(Mutex::new(WsStatus {
                mic: "idle".into(),
                sys: "idle".into(),
                standby: "ready".into(),
            })),
            call_messages: Arc::new(Mutex::new(Vec::new())),
            call_title: Arc::new(Mutex::new(String::new())),
            continuing_call_id: Arc::new(Mutex::new(None)),
            pending_seed: Arc::new(Mutex::new(None)),
            stop_tx: Arc::new(Mutex::new(None)),
            emit,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn set_seed_call(&self, rec: Option<CallRecord>) {
        *self.pending_seed.lock().unwrap() = rec;
    }

    pub fn set_muted(&self, channel: &str, muted: bool) {
        if channel == "mic" {
            self.mic_muted.store(muted, Ordering::Relaxed);
        } else {
            self.sys_muted.store(muted, Ordering::Relaxed);
        }
    }

    pub fn set_translate_voice(&self, channel: &str, enabled: bool) {
        if channel == "mic" {
            self.mic_translate_voice.store(enabled, Ordering::Relaxed);
        } else {
            self.sys_translate_voice.store(enabled, Ordering::Relaxed);
        }
    }

    pub fn status_json(&self) -> Value {
        let ws = self.ws_status.lock().unwrap().clone();
        let ml = *self.mic_level.lock().unwrap();
        let sl = *self.sys_level.lock().unwrap();
        json!({
            "running": self.is_running(),
            "ws": {
                "mic": ws.mic,
                "sys": ws.sys,
                "standby": ws.standby,
            },
            "levels": { "mic": ml, "sys": sl }
        })
    }

    pub fn start(&self, cfg: AppConfig) -> Result<(), String> {
        self.stop();
        let keys: Vec<String> = cfg
            .api_keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if keys.is_empty() {
            return Err("Add at least one Gemini API key in Settings.".into());
        }

        self.running.store(true, Ordering::Relaxed);
        self.mic_muted.store(cfg.mic.muted, Ordering::Relaxed);
        self.sys_muted.store(cfg.sys.muted, Ordering::Relaxed);
        self.mic_translate_voice.store(false, Ordering::Relaxed);
        self.sys_translate_voice.store(false, Ordering::Relaxed);
        self.call_messages.lock().unwrap().clear();
        *self.continuing_call_id.lock().unwrap() = None;
        if let Some(seed) = self.pending_seed.lock().unwrap().take() {
            *self.continuing_call_id.lock().unwrap() = Some(seed.id.clone());
            *self.call_messages.lock().unwrap() = seed.messages.clone();
        }
        *self.call_title.lock().unwrap() = format!(
            "{} ↔ {}",
            cfg.mic.src_lang.to_uppercase(),
            cfg.mic.dst_lang.to_uppercase()
        );

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().unwrap() = Some(stop_tx);
        let sys_duck_until_ms = Arc::new(AtomicU64::new(0));

        {
            let mut ws = self.ws_status.lock().unwrap();
            ws.standby = if keys.len() > 1 { "armed".into() } else { "single-key".into() };
        }
        (self.emit)("status", self.status_json());

        let running = self.running.clone();
        let mic_muted = self.mic_muted.clone();
        let sys_muted = self.sys_muted.clone();
        let mic_tr_voice = self.mic_translate_voice.clone();
        let sys_tr_voice = self.sys_translate_voice.clone();
        let mic_level = self.mic_level.clone();
        let sys_level = self.sys_level.clone();
        let ws_status = self.ws_status.clone();
        let call_messages = self.call_messages.clone();
        let emit = self.emit.clone();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let inv = list_audio_devices();
                let mut handles = Vec::new();

                for (idx, (ch_name, ch_cfg, is_loop, muted_flag, tr_voice_flag, lvl_arc)) in [
                    ("mic", cfg.mic.clone(), false, mic_muted, mic_tr_voice, mic_level),
                    ("sys", cfg.sys.clone(), true, sys_muted, sys_tr_voice, sys_level),
                ]
                .into_iter()
                .enumerate()
                {
                    if !ch_cfg.enabled {
                        continue;
                    }
                    let in_dev = ch_cfg.input_device.clone().or_else(|| {
                        if ch_name == "mic" { inv.default_mic.clone() } else { inv.default_loopback.clone() }
                    });
                    let out_dev = ch_cfg.output_device.clone().or_else(|| {
                        if ch_name == "mic" { inv.default_mic_out.clone() } else { inv.default_out.clone() }
                    });

                    let keys_c = keys.clone();
                    let eng_model = cfg.engine.clone();
                    let running_c = running.clone();
                    let ws_c = ws_status.clone();
                    let emit_c = emit.clone();
                    let call_msgs_c = call_messages.clone();
                    let stop_rx_c = stop_rx.clone();
                    let duck_c = sys_duck_until_ms.clone();

                    handles.push(tokio::spawn(async move {
                        run_channel(
                            ch_name,
                            ch_cfg,
                            eng_model,
                            in_dev,
                            out_dev,
                            is_loop,
                            muted_flag,
                            tr_voice_flag,
                            duck_c,
                            lvl_arc,
                            keys_c,
                            idx,
                            running_c,
                            ws_c,
                            emit_c,
                            call_msgs_c,
                            stop_rx_c,
                        )
                        .await;
                    }));
                }

                for h in handles {
                    let _ = h.await;
                }
            });
        });

        Ok(())
    }

    pub fn stop(&self) {
        let was_running = self.running.swap(false, Ordering::Relaxed);
        if let Some(tx) = self.stop_tx.lock().unwrap().take() {
            let _ = tx.send(true);
        }

        if was_running {
            let msgs = self.call_messages.lock().unwrap().clone();
            if !msgs.is_empty() {
                let mut hist = load_history();
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let title = self.call_title.lock().unwrap().clone();
                let preview = msgs.first().map(|m| m.text.chars().take(48).collect::<String>()).unwrap_or_default();
                let cont_id = self.continuing_call_id.lock().unwrap().take();
                if let Some(pos) = cont_id.as_deref().and_then(|cid| hist.iter().position(|h| h.id == cid)) {
                    let mut rec = hist.remove(pos);
                    rec.messages = msgs;
                    hist.insert(0, rec);
                } else {
                    hist.insert(
                        0,
                        CallRecord {
                            id: format!("call_{ts}"),
                            started_at: format!("{ts}"),
                            title: if preview.is_empty() { title } else { format!("{title} · {preview}") },
                            messages: msgs,
                        },
                    );
                }
                if hist.len() > 40 {
                    hist.truncate(40);
                }
                save_history(&hist);
                (self.emit)("history_updated", json!({ "history": hist }));
            }
        }

        {
            let mut ws = self.ws_status.lock().unwrap();
            ws.mic = "idle".into();
            ws.sys = "idle".into();
        }
        *self.mic_level.lock().unwrap() = 0.0;
        *self.sys_level.lock().unwrap() = 0.0;
        (self.emit)("status", self.status_json());
    }
}

fn build_setup_msg(engine_model: &str, _ch_name: &str, ch: &ChannelConfig) -> Value {
    let mut gen_cfg = json!({
        "responseModalities": ["AUDIO"]
    });
    if !ch.voice.trim().is_empty() {
        gen_cfg["speechConfig"] = json!({
            "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": ch.voice.trim() } }
        });
    }

    let realtime_cfg = json!({
        "automaticActivityDetection": {
            "disabled": false,
            "startOfSpeechSensitivity": "START_SENSITIVITY_HIGH",
            "endOfSpeechSensitivity": "END_SENSITIVITY_HIGH",
            "prefixPaddingMs": 20,
            "silenceDurationMs": 80
        }
    });

    if engine_model == "gemini-4-live-translate" {
        gen_cfg["translationConfig"] = json!({
            "targetLanguageCode": ch.dst_lang,
            "echoTargetLanguage": true
        });
        json!({
            "setup": {
                "model": "models/gemini-4-live-translate",
                "generationConfig": gen_cfg,
                "realtimeInputConfig": realtime_cfg,
                "inputAudioTranscription": {},
                "outputAudioTranscription": {},
                "systemInstruction": {
                    "parts": [{
                        "text": format!(
                            "Strict simultaneous interpreter from {} to {}. Translate immediately as speech arrives, preserving exact meaning. Stay silent on noise.",
                            ch.src_lang, ch.dst_lang
                        )
                    }]
                }
            }
        })
    } else {
        gen_cfg["thinkingConfig"] = json!({ "thinkingLevel": "MINIMAL" });
        json!({
            "setup": {
                "model": "models/gemini-4-live",
                "generationConfig": gen_cfg,
                "realtimeInputConfig": realtime_cfg,
                "inputAudioTranscription": {},
                "outputAudioTranscription": {},
                "systemInstruction": {
                    "parts": [{
                        "text": format!(
                            "You are a simultaneous voice interpreter. Translate everything spoken (even single words) from {} into {} immediately and naturally. Speak ONLY the translation in {}. Never answer questions or add commentary.",
                            ch.src_lang, ch.dst_lang, ch.dst_lang
                        )
                    }]
                }
            }
        })
    }
}

fn update_ws(ws_arc: &Arc<Mutex<WsStatus>>, ch: &str, val: String, emit: &EventEmitter, running: &Arc<AtomicBool>, ml: &Arc<Mutex<f32>>, sl: &Arc<Mutex<f32>>) {
    {
        let mut ws = ws_arc.lock().unwrap();
        match ch {
            "mic" => ws.mic = val,
            "sys" => ws.sys = val,
            _ => {}
        }
    }
    let ws = ws_arc.lock().unwrap().clone();
    emit("status", json!({
        "running": running.load(Ordering::Relaxed),
        "ws": { "mic": ws.mic, "sys": ws.sys, "standby": ws.standby },
        "levels": { "mic": *ml.lock().unwrap(), "sys": *sl.lock().unwrap() }
    }));
}

fn log_live(msg: &str) {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("voiceglass_live.log")) {
                let _ = writeln!(f, "{msg}");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_channel(
    ch_name: &'static str,
    ch_cfg: ChannelConfig,
    engine_model: String,
    in_dev: Option<String>,
    out_dev: Option<String>,
    is_loopback: bool,
    muted: Arc<AtomicBool>,
    translate_voice: Arc<AtomicBool>,
    sys_duck_until_ms: Arc<AtomicU64>,
    level: Arc<Mutex<f32>>,
    keys: Vec<String>,
    start_key_idx: usize,
    running: Arc<AtomicBool>,
    ws_status: Arc<Mutex<WsStatus>>,
    emit: EventEmitter,
    call_messages: Arc<Mutex<Vec<CallMessage>>>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    let pb: Arc<PlaybackHandle> = match start_playback(out_dev.as_deref()) {
        Ok(p) => {
            log_live(&format!("[{ch_name}] playback started: {out_dev:?}"));
            Arc::new(p)
        }
        Err(e) => {
            log_live(&format!("[{ch_name}] playback ERR: {e}"));
            emit("error", json!({ "message": format!("Audio output ({ch_name}): {e}") }));
            return;
        }
    };
    let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(12);
    let audio_rx_shared = Arc::new(tokio::sync::Mutex::new(audio_rx));
    let _cap = match start_capture(
        in_dev.as_deref(),
        is_loopback,
        muted,
        sys_duck_until_ms.clone(),
        level.clone(),
        audio_tx,
        Some((pb.clone(), translate_voice.clone())),
    ) {
        Ok(c) => {
            log_live(&format!("[{ch_name}] capture started: {in_dev:?} loopback={is_loopback}"));
            c
        }
        Err(e) => {
            log_live(&format!("[{ch_name}] capture ERR: {e}"));
            emit("error", json!({ "message": format!("Audio input ({ch_name}): {e}") }));
            return;
        }
    };

    let dummy_lvl = Arc::new(Mutex::new(0.0f32));
    let mut key_idx = start_key_idx;

    while running.load(Ordering::Relaxed) && !*stop_rx.borrow() {
        let key = &keys[key_idx % keys.len()];
        update_ws(&ws_status, ch_name, "connecting".into(), &emit, &running, &level, &dummy_lvl);

        let url = format!(
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={key}"
        );

        let ws_res = tokio::select! {
            r = connect_async(&url) => r,
            _ = stop_rx.changed() => break,
        };

        let (ws_stream, _) = match ws_res {
            Ok(s) => s,
            Err(e) => {
                emit("error", json!({ "message": format!("WS {ch_name}: {e}") }));
                key_idx += 1;
                tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                continue;
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let setup = build_setup_msg(&engine_model, ch_name, &ch_cfg);
        if write.send(Message::Text(setup.to_string().into())).await.is_err() {
            key_idx += 1;
            continue;
        }

        // Wait for setupComplete (Gemini Live sends JSON as Binary or Text WS frames)
        match read.next().await {
            Some(Ok(Message::Text(txt))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if let Some(err) = v.get("error") {
                        emit("error", json!({ "message": format!("WS {ch_name} setup error: {err}") }));
                        key_idx += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                        continue;
                    }
                }
            }
            Some(Ok(Message::Binary(bin))) => {
                if let Ok(v) = serde_json::from_slice::<Value>(&bin) {
                    if let Some(err) = v.get("error") {
                        emit("error", json!({ "message": format!("WS {ch_name} setup error: {err}") }));
                        key_idx += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                        continue;
                    }
                }
            }
            Some(Ok(Message::Close(cf))) => {
                emit("error", json!({ "message": format!("WS {ch_name} closed on setup: {cf:?}") }));
                key_idx += 1;
                tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                continue;
            }
            Some(Err(e)) => {
                emit("error", json!({ "message": format!("WS {ch_name} read err: {e}") }));
                key_idx += 1;
                tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                continue;
            }
            None => {
                key_idx += 1;
                continue;
            }
            _ => {}
        }
        update_ws(
            &ws_status,
            ch_name,
            format!("live (key {})", (key_idx % keys.len()) + 1),
            &emit,
            &running,
            &level,
            &dummy_lvl,
        );

        let mut go_away = false;
        let recv_audio_bytes_arc = Arc::new(AtomicU64::new(0));
        let last_voice_ms = Arc::new(AtomicU64::new(0));
        let mut first_audio_logged = false;

        // Dedicated independent WS writer task so sending audio never blocks receiving translated audio
        let (ws_stop_tx, mut ws_stop_rx) = tokio::sync::watch::channel(false);
        let rx_w = audio_rx_shared.clone();
        let pb_w = pb.clone();
        let tr_w = translate_voice.clone();
        let lvm_w = last_voice_ms.clone();
        let rab_w = recv_audio_bytes_arc.clone();
        let mut stop_w = stop_rx.clone();
        let writer_handle = tokio::spawn(async move {
            let mut rx = rx_w.lock().await;
            let mut sent_chunks: u64 = 0;
            let mut prev_tr_voice = tr_w.load(Ordering::Relaxed);
            loop {
                tokio::select! {
                    _ = stop_w.changed() => break,
                    _ = ws_stop_rx.changed() => break,
                    Some(pcm) = rx.recv() => {
                        sent_chunks += 1;
                        if sent_chunks == 1 || sent_chunks % 50 == 0 {
                            let rab = rab_w.load(Ordering::Relaxed);
                            log_live(&format!("[{ch_name}] sent_chunks={sent_chunks} recv_audio_bytes={rab}"));
                        }
                        let cur_tr_voice = tr_w.load(Ordering::Relaxed);
                        if cur_tr_voice != prev_tr_voice {
                            pb_w.clear();
                            prev_tr_voice = cur_tr_voice;
                        }
                        // Mark timestamp when non-silence speech frame is sent
                        let has_energy = pcm.chunks_exact(2).step_by(4).any(|c| i16::from_le_bytes([c[0], c[1]]).abs() > 180);
                        if has_energy {
                            lvm_w.store(now_ms(), Ordering::Relaxed);
                        }
                        let b64 = B64.encode(&pcm);
                        let msg = format!(
                            r#"{{"realtimeInput":{{"audio":{{"mimeType":"audio/pcm;rate=16000","data":"{b64}"}}}}}}"#
                        );
                        if write.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    let _ = ws_stop_tx.send(true);
                    let _ = writer_handle.await;
                    return;
                }
                incoming = read.next() => {
                    let parsed: Option<Value> = match incoming {
                        Some(Ok(Message::Text(txt))) => serde_json::from_str::<Value>(&txt).ok(),
                        Some(Ok(Message::Binary(bin))) => serde_json::from_slice::<Value>(&bin).ok(),
                        Some(Ok(Message::Close(cf))) => {
                            let reason = format!("{cf:?}");
                            log_live(&format!("[{ch_name}] WS closed: {reason}"));
                            if !reason.contains("inactivity") {
                                emit("error", json!({ "message": format!("WS {ch_name} closed: {reason}") }));
                            }
                            break;
                        }
                        Some(Err(e)) => {
                            log_live(&format!("[{ch_name}] WS err: {e}"));
                            emit("error", json!({ "message": format!("WS {ch_name} err: {e}") }));
                            break;
                        }
                        None => break,
                        _ => None,
                    };
                    if let Some(v) = parsed {
                        if v.get("goAway").is_some() {
                            go_away = true;
                            break;
                        }
                        if let Some(err) = v.get("error") {
                            emit("error", json!({ "message": format!("WS {ch_name} error: {err}") }));
                            break;
                        }
                        if let Some(sc) = v.get("serverContent") {
                            let tr_on = translate_voice.load(Ordering::Relaxed);
                            if let Some(t) = sc.pointer("/inputTranscription/text").and_then(|x| x.as_str()) {
                                log_live(&format!("[TRACE {ch_name}] t={} in_tr={t:?}", now_ms() % 100_000));
                                if !tr_on {
                                    emit("transcript", json!({ "channel": ch_name, "kind": "in", "text": t }));
                                    let mut cm = call_messages.lock().unwrap();
                                    if let Some(last) = cm.last_mut() {
                                        if last.sender == ch_name {
                                            last.text.push_str(t);
                                        } else {
                                            cm.push(CallMessage { sender: ch_name.into(), text: t.into() });
                                        }
                                    } else {
                                        cm.push(CallMessage { sender: ch_name.into(), text: t.into() });
                                    }
                                } else {
                                    emit("transcript", json!({ "channel": ch_name, "kind": "in", "text": t }));
                                }
                            }
                            if let Some(t) = sc.pointer("/outputTranscription/text").and_then(|x| x.as_str()) {
                                log_live(&format!("[TRACE {ch_name}] t={} out_tr={t:?}", now_ms() % 100_000));
                                if tr_on {
                                    emit("transcript", json!({ "channel": ch_name, "kind": "out", "text": t }));
                                    let mut cm = call_messages.lock().unwrap();
                                    if let Some(last) = cm.last_mut() {
                                        if last.sender == ch_name {
                                            last.text.push_str(t);
                                        } else {
                                            cm.push(CallMessage { sender: ch_name.into(), text: t.into() });
                                        }
                                    } else {
                                        cm.push(CallMessage { sender: ch_name.into(), text: t.into() });
                                    }
                                } else {
                                    emit("transcript", json!({ "channel": ch_name, "kind": "out", "text": t }));
                                }
                            }
                            if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(|x| x.as_array()) {
                                for p in parts {
                                    if let Some(b64) = p.pointer("/inlineData/data").and_then(|x| x.as_str()) {
                                        if let Ok(pcm) = B64.decode(b64) {
                                            recv_audio_bytes_arc.fetch_add(pcm.len() as u64, Ordering::Relaxed);
                                            let has_voice = pcm.chunks_exact(2).step_by(4).any(|c| i16::from_le_bytes([c[0], c[1]]).abs() > 25);
                                            if has_voice && !first_audio_logged {
                                                first_audio_logged = true;
                                                log_live(&format!("[TRACE {ch_name}] t={} first_voice_audio len={} q_ms={}", now_ms() % 100_000, pcm.len(), pb.queue_ms()));
                                            }
                                            if translate_voice.load(Ordering::Relaxed) {
                                                if ch_name == "mic" {
                                                    // Suppress remote speaker echo for 1.3s while our translation plays
                                                    sys_duck_until_ms.store(now_ms() + 1300, Ordering::Relaxed);
                                                }
                                                pb.push_24k_pcm(&pcm);
                                            }
                                        }
                                    }
                                }
                            }
                            if sc.get("turnComplete").and_then(|x| x.as_bool()).unwrap_or(false) {
                                first_audio_logged = false;
                            }
                        }
                    }
                }
            }
        }

        let _ = ws_stop_tx.send(true);
        let _ = writer_handle.await;

        key_idx += 1;
        update_ws(
            &ws_status,
            ch_name,
            if go_away { "handoff" } else { "reconnecting" }.into(),
            &emit,
            &running,
            &level,
            &dummy_lvl,
        );
        tokio::time::sleep(std::time::Duration::from_millis(if go_away { 120 } else { 700 })).await;
    }
}

