# VoiceGlass Translate

**Real-Time Bidirectional Voice Translator & Live Call Transcriber**

VoiceGlass Translate is a fast, lightweight native desktop application written in Rust for real-time two-way voice translation, live transcription, call recording/archiving, and instant direct-audio passthrough during voice and video calls (Zoom, Google Meet, Discord, Telegram, Microsoft Teams, etc.).

---

## Key Features

- **Real-Time Bidirectional Voice Translation**
  - **Outgoing channel (`mic`)**: captures your physical microphone, translates your speech in real time into your partner's language, and routes the synthesized voice into your call's virtual microphone (`CABLE Input` / `BlackHole` / PulseAudio).
  - **Incoming channel (`sys`)**: captures the other speaker's audio from the call, translates it into your language, and plays it directly into your headphones.
  - Powered by **Gemini Live** (`gemini-4-live-translate` and `gemini-4-live`) with automatic standby API key failover (`API 1` / `API 2`).
- **Immediate Startup Audio Routing & Idle Passthrough**
  - Automatically switches Windows default call/communication audio devices to virtual cables (`CABLE Output` / `Hi-Fi Cable Input`) **immediately on app launch** and runs `<1 ms` raw audio passthrough in idle preview so your microphone and headphones work seamlessly even before a call starts.
  - Automatically restores your physical microphone and headphones when the app closes.
- **Live Transcription in Both Directions**
  - Displays a clean real-time chat-style transcript of both sides of the conversation.
  - Your own speech is buffered in a live equalizer pill while you speak and revealed cleanly as soon as the other speaker replies (or when clicked), keeping the transcript easy to read.
  - Continues transcribing even when voice translation is toggled off on either channel.
- **Call History Archive & Conversation Continuation**
  - Automatically saves call transcripts locally (`voiceglass_history.json`).
  - Open any saved conversation in the **Archive** window and click **Continue Call** to resume a meeting with the full prior transcript loaded, appending new turns back into the same call record.
- **Independent Voice Translation / Direct Passthrough Toggles**
  - Toggle **My translation** and **Speaker translation** independently at any time during a call.
  - When translation is off on a channel, raw audio passes through directly (`<1 ms`) so your partner hears your natural voice or you hear theirs without delay.
- **Low-Latency Audio Pipeline**
  - `20 ms` (`640 B`) 16 kHz PCM framing, dedicated async WebSocket writer task, `80 ms` VAD end-of-speech sensitivity, and smooth `1.12x` resampler catch-up to prevent audio drift.
- **Minimalist Translucent Glass Overlay**
  - Frameless translucent overlay with adjustable opacity (`35%–100%`), live audio level meters, system tray icon, and `Ctrl+Shift+Space` to toggle Always-on-Top.
- **15 UI Languages & Guided Driver Setup**
  - Built-in onboarding wizard for language selection, virtual audio driver setup (VB-Cable on Windows, BlackHole on macOS, PipeWire/PulseAudio on Linux), and Gemini API key configuration.

---

## Hotkeys

| Shortcut | Action |
|---|---|
| `Ctrl+Shift+Space` | Toggle Always-on-Top and bring the window to front |

---

## Building from Source

### Prerequisites
- [Rust](https://rustup.rs/) (stable toolchain)
- A Google Gemini API key ([Google AI Studio](https://aistudio.google.com/))
- Virtual audio routing:
  - **Windows**: VB-Cable (can be installed directly from the onboarding wizard or Settings)
  - **macOS**: BlackHole (`brew install blackhole-2ch`)
  - **Linux**: PipeWire / PulseAudio virtual sinks

### Build & Run
```bash
cargo run --release
```

---

## Configuration & Privacy

- All audio streams and transcripts go **directly** from your machine to the official Google Gemini Live WebSocket API (`generativelanguage.googleapis.com`) using your own API key(s).
- Your API keys (`voiceglass_config.json`) and Call History (`voiceglass_history.json`) are stored **strictly locally** and ignored by `.gitignore`.

---

## License

MIT License — see [LICENSE](LICENSE).

---

## 💖 Support

* **USDT (TRC-20):** `TBqmrCobqw8tHewLGTSsdi5Nc47EuU3hmc`
* **USDT (TON):** `UQC2slsGHVN6LwnP5vlkO7kpXQew6MDmn-AbPNq9_wjdCmvM`
