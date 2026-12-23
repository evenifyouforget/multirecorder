# multirecorder

Small app to record multiple audio streams — one track per input device, recorded
simultaneously, exported as separate WAV or FLAC files.

Built with Rust, [cpal](https://github.com/RustAudio/cpal) (WASAPI on Windows,
CoreAudio on macOS, ALSA on Linux) and [egui](https://github.com/emilk/egui).

## Download

- Tested versions: [Releases](https://github.com/evenifyouforget/multirecorder/releases).
- Latest development build, updated on every change to `main` and checked only by
  the automated tests:
  [Windows](https://github.com/evenifyouforget/multirecorder/releases/download/dev/multirecorder-windows.exe) ·
  [macOS (Apple silicon)](https://github.com/evenifyouforget/multirecorder/releases/download/dev/multirecorder-macos.tar.gz) ·
  [Linux (x86_64)](https://github.com/evenifyouforget/multirecorder/releases/download/dev/multirecorder-linux.tar.gz)

The builds aren't code-signed. On Windows, SmartScreen may say "Windows protected
your PC": choose **More info → Run anyway**. On macOS, right-click the app and
choose **Open** the first time. The Linux build needs ALSA (`libasound2`).

## Using it

1. Pick an output folder and export format (FLAC 24-bit or WAV 32-bit float).
2. Tick the devices to record, press **Record**. Besides inputs, output devices
   (speakers, headphones) can be recorded via loopback on Windows and macOS 14.6+;
   while nothing is playing, a loopback track is filled with silence.
   **Show only selected** hides the devices you aren't using.
3. Watch the level meters and the **Warnings** column while recording. The
   **Last minute** strip shows each track's level over the past 60 seconds, so a
   device that stopped receiving audio stands out as a flat line. The top
   bar shows free disk space, roughly how much recording time it allows, the
   app's memory use and the busiest track's load.
4. Press **Stop**. Each device is exported to
   `<output folder>/session-YYYYMMDD-HHMMSS/NN-<device>.flac|wav`.
   Export runs alongside the recording, so Stop finishes in seconds even after
   hours. **Open last session** shows the files.

Each device records at its own native sample rate and channel count.

### Recording individual apps (experimental, Windows)

Open **Apps (experimental)** under the device list to see the programs using
audio. Tick one, e.g. *firefox*, to record only its sound on its own track,
or *everything except discord* to record all other sound (e.g. desktop audio
without your friends' voices). An app track:

- follows the program, not a device: it keeps working when the program
  switches output device or recreates its audio stream (e.g. on pause/play);
- is silent while the program is quiet, and reconnects if the program is
  closed and started again;
- is always 48 kHz stereo.

It needs Windows 11 or a recent Windows 10; on older versions the track says
why it can't start. The capture runs in a separate helper process, so if it
crashes or hangs, only that track is affected: it shows *reconnecting* and is
filled with silence while the helper is restarted, like an unplugged device.
Nothing of this runs unless an app is ticked.

### Monitor only

**Monitor only…** runs the same checks as a recording (meters, warnings,
gaps, reconnects) **without recording anything**, e.g. to watch for audio
cutting out while streaming. It asks for confirmation first, and while it
runs the top bar says **MONITORING — NOT RECORDING**. Every problem is listed
under Messages with its time and written to `monitor-YYYYMMDD-HHMMSS.log` in
the output folder (a few KB; no audio). It sees what the device delivers to the
computer, so problems later in the chain (e.g. in OBS's encoder or upload)
won't show up.

### Logs

**Logs** (top right) lists the logs of past recordings and monitoring in the
output folder, newest first, and shows the selected one; the current session's
log follows along while it runs (**Log** button). Each log starts with the app
version and OS build, and repeated identical driver warnings are summarized to
keep logs readable. Text can be selected and copied, or copied whole with
**Copy all**.

### Lining up recordings from several computers

Every recording notes when it started, to the millisecond. 0:00 in every track
is that moment. While recording, the time is shown next to the timer (click it
to copy). Afterwards it is in the session's log (**Logs** button) and in
`session.json`, e.g.

```text
start time: 2026-11-11 14:03:22.517 +01:00 (13:03:22.517 UTC) = 0:00 in every track
```

When friends each record their own side of a call, the difference between two
start times is the offset between their recordings: if yours started at
`13:03:22.517 UTC` and theirs at `13:03:25.017 UTC`, their 0:00 is at 2.5 s in
yours. This is only as accurate as the two computers' clocks. On Windows, press
**Sync now** under Settings → Time & language → Date & time before recording.
Even synced clocks can differ by tens to hundreds of milliseconds, so for an
exact match, clap once while everyone is recording and line up the claps.

### Warnings

| Warning | Meaning |
|---|---|
| ⚠ choppy | Repeated dropouts (3+ within 3 s): short gaps of digital silence, or moments where the device sent no audio at all. Usually a driver, USB or buffer problem. |
| ⚠ clipping | The signal hits full scale and is distorted; lower the input gain. |
| no signal | Nothing above -80 dBFS for 5 s. Fine if the source is meant to be silent. |
| reconnecting | The device is missing; its track is being filled with silence. |

The top bar shows how many tracks need attention, and every warning is written
to `session.log` in the session folder.

The **Load** column shows how busy each track's audio callback, disk writer and
exporter are (busiest of the three). Values near 100% mean the computer can't
keep up and gaps are likely.

## Reliability

- Every device records on its own thread into its own file; one failing device
  never stops the others.
- All tracks share one timeline. If a device disconnects, stalls, or can't keep
  up, its track is filled with silence, and it is reopened automatically when it
  comes back. Tracks always line up and end with equal length.
- A device that stops sending audio for a moment (0.1 to 2 s) keeps its
  stream; the gap is logged and filled with silence so the audio after it stays
  in sync. Audio a driver merely delivers late, in a burst, is not a gap.
- Audio is captured to headerless raw files (`*.f32`) flushed to disk every
  second, so a crash loses at most about a second. Interrupted sessions are
  listed at startup and can be exported from there.
- The export is written alongside the raw file and finished with a rename; the
  raw file is deleted only once its export is safely on disk. If an export
  fails, the raw file is kept and exported again after Stop.
- A 4-second buffer per device absorbs slow disk writes.
- Recording runs independently of the window (minimizing is fine).
- Every event (disconnects, reconnects, gaps) is written to `session.log` in the
  session folder.

## Building

Linux / devcontainer (build needs `libasound2-dev`; running the GUI needs
`libxkbcommon-x11-0` and an X11 or Wayland display):

```sh
cargo test
cargo run
```

Windows `.exe` from Linux (devcontainer):

```sh
sudo apt-get install gcc-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
# -> target/x86_64-pc-windows-gnu/release/multirecorder.exe (standalone)
```

Natively on Windows or macOS: `cargo build --release`.

CI (`.github/workflows/ci.yml`) runs fmt/clippy, tests on Windows, macOS and
Ubuntu, and uploads release binaries as artifacts.
