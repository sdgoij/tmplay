---
name: window-testing
description: Test tmplay's GPUI window. Use when adding or checking a window case for opening, sound, pause and seek, fullscreen, the OSD and help, the queue, or resize, on Windows, WSLg or macOS; when a CI runner has no display, GPU surface or audio device; or when scripting a windowed run that is driven and captured from outside the process.
---

# Testing the window

`CONTRIBUTING.md` states the rules; this is the procedure. The window is
`crates/gpui_player` (ADR 010) driving `playback::Core`, the same rules the
terminal applies. The terminal's own procedure and its PTY harness are in
`terminal-testing`.

## What CI can run

A CI runner has no display, no GPU surface and no audio device, so an open
window, real sound, fullscreen and HiDPI are host-gated exactly as the PTY and
device suites are: compiled out or run on a developer host, never turned into a
pass by `--include-ignored`. What runs everywhere is the pure half:

- `action_for` and `scroll_action` — every key and wheel direction to an
  `Action`, and an unbound key to `None`;
- `window_size` and `decode_target` — the aspect fit, the stretch, the
  `MAX_PIXELS` cap and a degenerate content area;
- `osd_visible` and `queue_label` — the idle timeout, pause and help, and the
  `2/5` position;
- `title_for` — the file's name in the title.

`Player::load` also runs with a device opener that always fails (`no_device`),
so a queue case opens no hardware. Because it loads each fixture in the test
process, it covers the open path that a headless runner cannot see: an
audio-only file opens with a visualiser and a 720×720 picture, a file with
video opens without one, and a queue keeps an audio item in first place. The
fixtures it names are the committed media files, so this crate links the
pinned FFmpeg prefix like `media` does.

```sh
cargo test -p gpui-player
```

## Run a window

```sh
just gui crates/media/fixtures/av/av.mp4
just gui crates/media/fixtures/audio/tone.flac   # an audio-only visualisation
cargo run -r -p tmplay -- --gui crates/media/fixtures/av/av.mp4
```

A window blocks until it is closed. For a script, either bound it with a
timeout or detach it and drive it from outside:

```sh
setsid nohup ./target/release/tmplay --gui crates/media/fixtures/av/av.mp4 \
  >/tmp/tmplay.log 2>&1 &
```

`--terminal` forces the terminal player, so a script that wants the window from
a terminal session must pass `--gui`; without either flag the mode follows the
process, and a session with a terminal gets the terminal player. On Windows,
`Start-Process .\target\release\tmplay.exe -ArgumentList '--gui', 'C:\path\to\video.mp4'`
starts the window and returns the shell.

## WSLg

Build inside WSL, launch the window detached as above, and drive it from
Windows. WSLg titles the window `FILE (distro)` — for example
`av.mp4 (Ubuntu-24.04)` — so find it by a title prefix. `EnumWindows` and
`GetWindowText` locate it, `SetForegroundWindow` brings it forward, and
`Graphics.CopyFromScreen` over `GetWindowRect` captures it. Do not rely on
`SendKeys` to drive the keys: on native Windows it does not reach the GPUI
window at all (see the quirks below), and assume the same on WSLg until shown
otherwise.

```powershell
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int ht, bool repaint);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
"@

$file = 'av.mp4'          # the window is titled "av.mp4 (distro)"
$found = @{ hwnd = [IntPtr]::Zero }
[Win]::EnumWindows({ param($h, $l)
  $sb = New-Object System.Text.StringBuilder 512
  [void][Win]::GetWindowText($h, $sb, 512)
  if ($sb.ToString().StartsWith($file)) { $found.hwnd = $h; return $false }
  return $true
}, [IntPtr]::Zero) | Out-Null
$hwnd = $found.hwnd
if ($hwnd -eq [IntPtr]::Zero) { throw "no window titled $file" }

[void][Win]::SetForegroundWindow($hwnd)
# SendKeys does not reach the GPUI window; press a key by hand to hold the OSD
# up if the capture needs it (the OSD hides 2.5 s after the last input).
Start-Sleep -Milliseconds 300

$r = New-Object Win+RECT
[void][Win]::GetWindowRect($hwnd, [ref]$r)
Add-Type -AssemblyName System.Drawing
$bmp = New-Object System.Drawing.Bitmap -ArgumentList (($r.Right - $r.Left), ($r.Bottom - $r.Top))
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
$bmp.Save("$env:TEMP\tmplay.png")
```

`SendKeys` names the navigation keys `{LEFT}`, `{RIGHT}`, `{UP}`, `{DOWN}` and
`{ESC}`; a literal `+`, `^`, `%`, `~`, `(`, `)`, `{`, `}` or `[` must be
wrapped in braces.

## Windows

The native window is an ordinary HWND. The same finder and capture apply, and
`MoveWindow` resizes it — the native frame is a real window bounds change,
unlike a WSLg host resize. Pause first with a real key press: the OSD hides
2.5 s after the last input while playing, and a paused window keeps it.

```powershell
# the same $hwnd lookup as above
[void][Win]::MoveWindow($hwnd, 100, 100, 1024, 600, $true)
Start-Sleep -Milliseconds 300
# GetWindowRect and CopyFromScreen as above; press a key by hand to hold the OSD
```

## Platform quirks

- **Synthetic keys do not reach the window.** `SendKeys.SendWait` and
  `AppActivate` did not change a native Windows window in testing (a `q` left
  the process alive); GPUI appears to read input the synthetic path does not
  feed. Locate and capture with these scripts, but drive keys by hand or rely
  on the `action_for` and `Visualizer` unit tests.
- **WSLg clips a host resize, but the app's own handles work.** A `MoveWindow`
  from Windows clips the Wayland surface instead of reconfiguring it, so the
  picture does not refit. Dragging the app's edge handle does reconfigure it —
  a right-edge drag from 1280 to 1080 refit the picture — so verify the handle
  path on WSLg and the host path on Windows.
- **GPUI 0.3 cannot hide the cursor.** `CursorStyle` has no hiding variant and
  the platform hook is not reachable through `Window`, so the pointer stays
  visible over the picture. Do not write a case that expects it to disappear.
- **The title names the item.** The window is titled for the file it plays, and
  the native caption follows the queue as it advances; find it by that name,
  not by the path on the command line.
- **Fullscreen is a window-mode change, not a second window.** `f` and a
  double-click toggle it, `Esc` leaves it before it closes, and the drawn title
  bar is gone while fullscreen.

## Manual matrix

A row is a window observation, not a test case; the pure rules above stay in
`cargo test -p gpui-player`. Mark each cell on the host it names.

| Check | Windows | WSLg | macOS |
|---|---|---|---|
| opens the file in a window | | | |
| sound plays; mute silences it | | | |
| pause freezes picture and clock; seek moves both | | | |
| `f` and double-click enter fullscreen; `Esc` leaves it | | | |
| OSD shows position, duration and progress; `s` hides it; `?` lists the keys | | | |
| `<` / `>` move through a directory queue | | | |
| an audio-only file plays its visualisation; `v` cycles the mode | | | |
| resize refits the picture (edge handle; host resize) | | edge handle yes, host clips | |

## Verify

```sh
cargo test -p gpui-player   # the pure rules, on any host
just gate                   # the whole contract, as always
```

A window observation that cannot be automated is recorded in the matrix, not
hidden behind an `#[ignore]`d case that no runner executes.
