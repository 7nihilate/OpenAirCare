# Optional egui UI for older hardware

## Context

Makepad's Linux renderer requires OpenGL ES 3: it asks for an ES3 context and asserts on failure (`platform/src/os/linux/opengl_cx.rs:103-210` in the pinned checkout). The Pi 3B+ and Zero 2 W have VideoCore IV GPUs, which Mesa's `vc4` driver exposes as GLES 2.0 / GL 2.1. That explains the failure on those boards. Older x86 machines without GLES 3 should hit the same wall.

The goal is a second UI built on egui, optional at build time, for those machines. The makepad build stays the default and keeps working.

`app/src/main.rs` mixes widget calls with hearing-safety logic: the amplification gate, test sequencer, disclaimer and bud restore. Both UIs will share that logic through a new tested core crate, so the safety rules can't drift apart.

**Scope**
- Full parity: all six tabs and three modals.
- 64-bit only on Pi (`aarch64`), plus `x86_64`.
- GitHub work (CI, release jobs, artifact names) is out of scope. It stays with the user.

## Design

| Package | Path | Contents |
|---|---|---|
| `openaircare-core` (new) | `crates/openaircare-core` | Controller, hearing test, settings, setup, tone synth; no UI dependency |
| `openaircare` (unchanged name and binary) | `app/` | Makepad script layout plus a thin adapter |
| `openaircare-egui` (new, binary of the same name) | `app-egui/` | egui UI and cpal audio |

Separate packages rather than Cargo features, because mutually exclusive features break under `--workspace` and both builds would write the same binary. Root `default-members` excludes `app-egui`, so a bare `cargo build` and `cargo build -p openaircare --release --locked` are unchanged.

### Controller
Lives in `crates/openaircare-core/src/controller.rs`. Dependencies are injected through a `Ports` struct (send command, run setup action, save settings, flush, tone handle), plus an RNG seed and `Instant` arguments, so tests never touch real config, `pkexec` or the clock.

- **Inputs:** one intent method per user action, plus `on_session_event`, `on_setup_done`, `on_audio_output` and `tick(now)`.
- **Outputs:** `next_deadline()`, `take_effects()` (refresh panel, push widgets, show tab, open or close modal, quit), and view structs per panel.
- **No-cue rule by construction:** `TestView` has no phase field, and phase changes emit no refresh.
- **Disclaimer gate:** `Connect` is refused inside the Controller until accepted, not merely hidden behind a modal.

**Value ownership:** the Controller owns whatever the device, settings or a safety gate can write. That covers the adjustment draft, own voice, audiogram fields with their dirty flag, and test offset. The UI owns manual-slider levels, MAC text, active tab and drag state, and passes them in as intent arguments.

### Timers
- **Makepad:** `cx.start_timeout(deadline - now)` after each intent.
- **egui:** in `App::logic`, drain events, call `tick`, then `request_repaint_after`. eframe 0.37 still calls `logic` while the window is hidden, so no wake thread is needed.
- **Overdue ticks:** `tick` makes one transition per call and schedules from `now`, so a stall can't fire tones in a burst.

### egui specifics
- **Pin:** `eframe = "=0.37.0"` (depends on 0.37's `App::ui`/`logic` split; MSRV 1.95, which the `stable` toolchain satisfies).
- **Features:** `default-features = false` with `glow`, `x11`, `wayland`, `default_fonts`, `clipboard`. Add a direct `winit` dep with `wayland-dlopen` and `wayland-csd-adwaita`, or GNOME gets no title bar.
- **Options:** `Renderer::Glow`, no depth or MSAA, no dithering, animation time 0, reactive repaint, `with_app_id("openaircare")`, `ScrollArea` on every tab so it fits small screens. Decide vsync from gate results.
- **Custom slider (safety):** stock `egui::Slider` jumps to the pointer on press (`egui-0.37.0/src/widgets/slider.rs:532-536`), so one click on a manual slider could start a tone at a high level. Write a relative-drag slider with no keyboard stepping that emits `Start`, `Slide`, `End` and `Typed`, matching makepad's events. Typed values commit on Enter only.
- **Space key:** filter it in `raw_input_hook` while a test runs, because a focused button treats Space as a click and could press Stop. Remove both the key event and the `" "` text event.
- **Shutdown:** `on_exit` calls `controller.shutdown()`.

### Audio (`app-egui/src/audio.rs`)
- **Backend:** cpal 0.18 with the `pulseaudio` feature. `cpal::default_host()` already falls back from PulseAudio to ALSA.
- **Thread:** a dedicated thread owns the stream, because enumeration and `Stream::drop` block.
- **Device choice:** enumerate each second on Pulse, or at start and on error on ALSA. Prefer a description containing "airpod", otherwise the default. Rebuild when the choice changes.
- **Buffer:** `BufferSize::Fixed(1024)`, clamped, falling back to the default. Pulse's default could otherwise skew the 1.5 s response window.
- **Errors:** only `DeviceNotAvailable`, `StreamInvalidated` and `HostUnavailable` trigger re-enumeration. An xrun must not end a test.
- **Panics:** no `unwrap`/`expect` on this thread. `panic = "abort"` would skip the bud restore.

### Tone changes (`tone.rs`)
- Add `ToneShared::try_read` and a pure `interleave` keeping the mono mixdown from `tone.rs:195-200`.
- **Replay fix:** a fresh `ToneSynth` has serial 0 and restarts the burst (`tone.rs:142-145`), so a device change would replay the last tone. Add a constructor that adopts the current serial and treats a finished burst as finished.
- **Loop lease:** only `stop` silences a looping tone, and egui adds new ways to miss a release (hidden window, stalled thread). Add an optional sample-counted lease of about 1 s that the egui UI renews while a slider is held, so the tone fades without renewal. Makepad leaves it off. End the hold if focus is lost or no slider reports held in a frame.

## Steps

Each step is one reviewable change, and the makepad app must work after every step. Repeat these checks throughout:
- `cargo test --workspace --features airpods-link/mock`
- `bash setup.sh --self-test`
- `cargo build -p openaircare --release --locked`

**0. Hardware gate (blocks everything else).** A throwaway crate outside the workspace, in the scratchpad, with nothing in the repo changed. It logs `GL_VERSION`, renderer, GLSL version, both OES extensions and `glGetError`, renders text, a modal and a dragged slider, logs a tick counter while minimized, and plays 1 kHz through cpal on the AirPods. The user runs it on the **Pi 3B+ (64-bit Pi OS)** and the **older x86 PC**, once normally and once with `LIBGL_ALWAYS_SOFTWARE=1`.
- **Pass:** correct pixels (needs a human look, since vc4 could draw nothing without an error), no GL errors, usable drag, ticks while minimized, audio reaches the AirPods.
- **Hardware failure but llvmpipe is usable:** continue, and set `LIBGL_ALWAYS_SOFTWARE=1` in the desktop entry for affected boards.
- **Both unusable:** stop and re-plan, with the makepad app untouched.

**1. Baseline.** Add tests for `parse_db`/`format_db`. Record command traces from today's binary using `RUST_LOG=airpods_link=debug` with the mock feature, covering: disclaimer, amp over limit with cancel and confirm, audiogram edit and apply, test start and stop, manual hold. These are the makepad reference, since most of `main.rs` needs a `Cx` and can't be unit-tested. The GUI steps may need the user to click through.

**2. Create the core crate, verbatim moves only.** Move `hearing_test`, `settings`, `setup`, `tone` minus `install`, `parse_db` and `format_db`. Move `install` to `app/src/tone_output.rs`. Update `setup.rs:13` to `include_str!("../../../setup.sh")`. Add `default-members`. Save a `cargo tree -p openaircare` baseline.

**3. Move display text** from `sync_ui`, `update_setup_ui`, `update_test_ui` and the amp warning into pure functions. Strings stay verbatim, with a test per branch.

**4. Move the amp gate and adjustment draft.** Preserve these:
- the slider value and sent value differ while pending (`main.rs:729,751`)
- snapshots skip amp only (`:712-717`)
- typed values fire apply before the modal check (`:1684-1705`)
- adjustments are saved at shutdown, since `:758` only updates memory

**5. Move the sequencer, bud isolation and manual logic.** This is the riskiest step, so diff traces carefully. Keep the `manual_playing` check that stops a later `set_amp` re-sounding a stopped loop (`:1181`).

**6. Move setup state, logs, disclaimer and audiogram fields** into the composed Controller. `main.rs` becomes the script plus a thin adapter. Diff all traces against step 1.

**7. Stop when the AirPods drop (behaviour change, own commit, both UIs).** If the chosen output was the AirPods when a test or manual mode began and it then moves elsewhere, end the test, restore the buds and log why. Tests deliberately started on a non-AirPods output keep working. Today the test only stops when no output remains, because `match_outputs` falls back to the default (`platform/src/audio.rs:115-130`).

**8. Tone and shutdown hardening.** Add the synth constructor, `interleave` and the loop lease. Add `Command::Flush(Sender<()>)` to `crates/airpods-link/src/session.rs` and wait up to 1 s in `shutdown()`, so restore commands and the debounced write aren't lost on exit.

**9. Build `app-egui/`.** First the window, disclaimer, Hearing Test tab and audio, since that's the safety path. Then the remaining tabs and modals. Forward the `mock` feature. Re-run the `cargo tree` baseline: makepad's tree must be identical, and `Cargo.lock` must show additions only.

**10. Setup script and docs.**
- `setup.sh`: `find_binary` (295-303) also accepts `openaircare-egui`, preferring makepad if both exist, with `--egui` to override. Omit `MAKEPAD_GPU` from the desktop `Exec` (537) and `launch_app` (800) for egui, with self-tests. Add `libxkbcommon-x11-0` and `libx11-xcb1` only for the egui binary, so makepad users get no new prompt.
- Add `run-egui.sh` and `run-egui-mock.sh`.
- `README.md`: add a section on which UI to use and how to build each, and update the requirements (18, 174-180).
- `SETUP.md`: fix the misleading "aarch64 for a Raspberry Pi" guidance (9) and the package list (63), without naming release artifacts.

**11. Parity run.** Run one checklist on both UIs with mock and real AirPods, then on the 3B+ and the x86 PC. Include minimizing during a test and during a manual hold, and removing the AirPods mid-test.

## Tests (new, in `openaircare-core` unless noted)

- **Amp gate:** hold at 1.0 while the slider shows more; snapshot during pending; modal on release; typed-value order; confirm, cancel, reset; re-arm below 1.0; the existing balance-above-1.0 quirk (pinned, not fixed).
- **Sequencer:** pre-delay within 1.0-2.5 s; a false press re-randomises and records nothing; heard during Playing and Window; timeout is a miss; offset read at tone time; overdue tick makes one transition; `TestView` identical across phases.
- **Buds:** a second isolate is a no-op; restore order; disconnected sends nothing; Hearing Health restored only if it was on; shutdown restores for test and manual mode.
- **Audio output:** no output ends a test; moving off the AirPods ends it; a non-AirPods start continues.
- **Manual:** gating rules; no `set_amp` after stop.
- **Audiogram:** dirty survives a snapshot; reload, apply, load, use; invalid input sends nothing.
- **Disclaimer:** no `Connect` before accept; accept saves and connects; decline doesn't save; Setup tab waits for accept.
- **Synth:** no replay on a new stream; lease expiry and renewal; `interleave` mono and stereo.
- **`app-egui`:** Space filter; slider step function and no jump on press.
- **Integration:** one Controller test through `MockTransport`.

## Verification

- All new and existing tests pass, and the commands above stay green.
- Traces from step 1 match after steps 5 and 6, apart from the deliberate change in step 7.
- `cargo build -p openaircare-egui --release` works, and `cargo tree -p openaircare-egui` contains no makepad crates.
- `cargo run -p openaircare-egui --features mock` runs the whole checklist.
- The user confirms the 3B+ and x86 PC parity runs on real hardware. Linux-only behaviour (BlueZ, Pulse, `setcap`) can't be verified on this Windows machine.

## Known limits

- **Untested boards:** the Zero 2 W and Pi 4 aren't in the test set. The Zero 2 W has the same GPU family as the 3B+ but only 512 MB of RAM, and vc4's CMA pool defaults to 64 MB, so memory there remains unproven. Document it as expected to work but untested.
- **vc4 index limit:** vc4 truncates 32-bit indices to 16 bits, and `egui_glow` always draws with `UNSIGNED_INT`. A page would need about 16k glyphs in one mesh to hit this. Log lines stay capped at 14.
- **egui radios and toggles** show the snapshot state instead of flipping on click, so they lag slightly behind a click. Accepted, since it isn't a safety issue.
