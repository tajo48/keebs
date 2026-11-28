//! OSK application loop — Rust port of `adusk.main` (lean v1: no open
//! animation, no click-through or live skin reload; those ride on the
//! tray/settings phases).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::diag;
use crate::manager;
use crate::osk_state::OskState;
use crate::render::{FrameLimiter, Screen};
use crate::sdl3::{self, sdl};
use crate::stop::StopFlag;
use crate::vkb::{Dispatcher, KEY_REPEAT_DELAY, KEY_REPEAT_INTERVAL, VirtualKeyboard};

const ACTIVE_FPS: f32 = 120.0;
const VISIBLE_IDLE_FPS: f32 = 60.0;
const HIDDEN_FPS: f32 = 15.0;
const IDLE_GRACE: f32 = 0.4;
/// Session-start retry budget: the GNOME autostart entry fires while udev
/// uaccess ACLs / the Wayland environment are still settling, and a one-shot
/// init failure used to kill keebs until the next manual restart.
/// 100 ms polling over the same 30 s budget: with the Valve controller as
/// the ONLY input device, every retry step delays typing, so the old 1 s
/// steps turned a transient blocker into ~40 s of dead input every login.
const INIT_TRIES: u32 = 300;
const INIT_RETRY_SLEEP: Duration = Duration::from_millis(100);
/// Caps refresh cadence (sysfs LED read — cheap, but never per frame).
const SLOW_TICK_MS: u64 = 250;

pub fn run(stop: Arc<StopFlag>) {
    // Pure Wayland: placement/stacking/focus policy belong to the compositor.
    //
    // The Wayland video driver MUST be requested explicitly: SDL >= 3.4
    // silently falls back to XWayland on compositors without fifo-v1 (niri
    // 26.04: "This compositor lacks support for the fifo-v1 protocol;
    // falling back to XWayland"). Under XWayland the window is sized in X11
    // pixels, so on a scaled output (1.75) the 1029x295 OSK first maps at
    // 1029x295 logical — niri anchors it bottom-center — then shrinks to
    // 588x168 (pixels / scale) with its top-left pinned: smaller than on
    // the 1x monitors AND floating mid-air. Native Wayland keeps a constant
    // logical size and a native-resolution (HIGH_PIXEL_DENSITY) buffer.
    // Normal-priority hint: an explicit SDL_VIDEO_DRIVER env still wins.
    let s = sdl();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        unsafe {
            let k = std::ffi::CString::new("SDL_VIDEO_DRIVER").unwrap();
            let v = std::ffi::CString::new("wayland").unwrap();
            (s.set_hint)(k.as_ptr(), v.as_ptr());
        }
    }
    // Stable Wayland identity BEFORE anything SDL touches the app id: the
    // xdg_toplevel app_id becomes "keebs.osk", so compositor window rules
    // (niri & co.) can match the OSK reliably instead of guessing the
    // process-name-derived default.
    unsafe {
        let name = std::ffi::CString::new("keebs OSK").unwrap();
        let version = std::ffi::CString::new("1.0").unwrap();
        let id = std::ffi::CString::new("keebs.osk").unwrap();
        let _ = (s.set_app_metadata)(name.as_ptr(), version.as_ptr(), id.as_ptr());
    }
    let state = Arc::new(OskState::new());
    // Debug/testing: open the OSK right away, no controller needed.
    if std::env::var_os("KEEBS_OSK_SHOW_AT_START").is_some() {
        state.show();
    }
    // Window scale (KEEBS_OSK_SCALE, 0.5..=1.5, default 0.8 = "smaller");
    // fonts and layout scale with the window (render.rs font_scale).
    let scale = std::env::var("KEEBS_OSK_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| (0.5..=1.5).contains(v))
        .unwrap_or(0.8);
    let (w, h) = (1286.0_f32 * scale, 369.0_f32 * scale);
    println!("osk: window {w:.0}x{h:.0} (scale {scale}, alpha via KEEBS_OSK_ALPHA)");
    state.width.store(w as usize, Ordering::SeqCst);
    state.height.store(h as usize, Ordering::SeqCst);

    unsafe {
        let mut tries = 0u32;
        loop {
            if (s.init)(sdl3::SDL_INIT_VIDEO | sdl3::SDL_INIT_EVENTS) {
                diag::log("osk: SDL_Init ok");
                break;
            }
            tries += 1;
            let err = s.get_error_string();
            if tries == 1 || tries % 10 == 0 {
                diag::log(&format!(
                    "osk: SDL_Init failed ({err}); retry {tries}/{INIT_TRIES}"
                ));
            }
            if tries >= INIT_TRIES || stop.wait(INIT_RETRY_SLEEP) {
                eprintln!("osk: SDL_Init failed after {tries} tries: {err}");
                return;
            }
        }
    }

    // Controller input thread (owns the device, lizard OFF).
    {
        let st = Arc::clone(&state);
        let sp = Arc::clone(&stop);
        std::thread::spawn(move || manager::input_thread(st, sp));
    }

    let mut screen: Option<Screen> = None;
    let mut vkb = VirtualKeyboard::new(crate::vkb::default_layout(), w, h);

    // /dev/uinput can still lack the session's uaccess ACL when the
    // autostart entry fires right at login — retry instead of exiting.
    let kb = (1..=INIT_TRIES)
        .map(|try_n| (try_n, crate::uinput::Keyboard::new()))
        .find_map(|(try_n, res)| match res {
            Ok(k) => Some(k),
            Err(e) => {
                if try_n == 1 || try_n % 10 == 0 {
                    diag::log(&format!(
                        "osk: uinput init failed ({e}); retry {try_n}/{INIT_TRIES}"
                    ));
                }
                if try_n < INIT_TRIES {
                    let _ = stop.wait(INIT_RETRY_SLEEP);
                }
                None
            }
        });
    let kb = match kb {
        Some(k) => k,
        None => {
            eprintln!("osk: uinput unavailable after {INIT_TRIES} tries; exiting");
            return;
        }
    };
    diag::log("osk: uinput keyboard ready");
    // Injected CapsLock flips the glyphs immediately (the X mask may lag one
    // tick; the 250ms refresh below self-heals regardless).
    {
        let st = Arc::clone(&state);
        kb.set_caps_hook(Box::new(move || st.refresh_caps()));
    }

    let mut was_visible = false;
    let mut current_fps = ACTIVE_FPS;
    let mut last_active = Instant::now();
    let mut limiter = FrameLimiter::new(ACTIVE_FPS);
    let mut next_slow_tick = Instant::now();
    // The first motion event after open just records the anchor (see adusk.py).
    let mut mouse_anchor: Option<(i32, i32)> = None;
    let mut mouse_repeat_at: Option<Instant> = None;

    while !stop.is_set() && !state.should_close_app() {
        let mut activity = false;

        // --- SDL events -----------------------------------------------------
        unsafe {
            let mut ev = sdl3::SDL_Event::default();
            while (s.poll_event)(&mut ev) {
                let et = ev.common.type_;
                if et == sdl3::SDL_EVENT_QUIT {
                    state.close_app.store(true, Ordering::SeqCst);
                    break;
                }
                if et == sdl3::SDL_EVENT_WINDOW_RESIZED {
                    // Logical points — only mouse-frac dims. The backbuffer
                    // layout self-heals per frame in Screen::render, so this
                    // must NOT feed the keyboard layout (points would poison
                    // a pixel-space grid on scaled outputs).
                    let (nw, nh) = (ev.window.data1.max(1), ev.window.data2.max(1));
                    state.width.store(nw as usize, Ordering::SeqCst);
                    state.height.store(nh as usize, Ordering::SeqCst);
                    activity = true;
                } else if et == sdl3::SDL_EVENT_WINDOW_FOCUS_GAINED {
                    // The OSK must NEVER hold keyboard focus (injected uinput
                    // keys would land in ourselves). If this line shows up in
                    // the diag log, the compositor/activation side is broken.
                    diag::log("osk: window FOCUS GAINED (compositor focused the OSK!)");
                } else if et == sdl3::SDL_EVENT_WINDOW_FOCUS_LOST {
                    diag::log("osk: window focus lost");
                } else if et == sdl3::SDL_EVENT_MOUSE_MOTION && state.is_visible() {
                    let mpos = (ev.motion.x as i32, ev.motion.y as i32);
                    if let Some(anchor) = mouse_anchor {
                        if mpos != anchor {
                            // Mouse events are in points; the layout is in
                            // backbuffer pixels.
                            let (mx, my) = state.point_to_px(mpos.0 as f32, mpos.1 as f32);
                            if let Some((r, c)) = vkb.find_key(mx, my) {
                                state.set_cursor(r, c);
                            }
                            activity = true;
                        }
                    }
                    mouse_anchor = Some(mpos);
                    if ev.motion.state & sdl3::SDL_BUTTON_LMASK == 0 {
                        state.set_mouse_press_cell(None);
                        mouse_repeat_at = None;
                    }
                } else if et == sdl3::SDL_EVENT_MOUSE_BUTTON_DOWN && state.is_visible() {
                    let btn = ev.button.button;
                    mouse_anchor = Some((ev.button.x as i32, ev.button.y as i32));
                    if btn == sdl3::SDL_BUTTON_LEFT {
                        let (mx, my) = state.point_to_px(ev.button.x as f32, ev.button.y as f32);
                        if let Some((r, c)) = vkb.find_key(mx, my) {
                            state.set_cursor(r, c);
                            state.set_mouse_press_cell(Some((r, c)));
                            state.queue_key_press(r, c, false);
                            mouse_repeat_at =
                                Some(Instant::now() + Duration::from_secs_f32(KEY_REPEAT_DELAY));
                        }
                        activity = true;
                    } else if btn == sdl3::SDL_BUTTON_RIGHT {
                        Dispatcher {
                            kb: &kb,
                            state: &state,
                        }
                        .toggle_shift();
                        activity = true;
                    } else if btn == sdl3::SDL_BUTTON_X1 {
                        kb.tap_code(crate::uinput::keys::KEY_BACKSPACE);
                        activity = true;
                    } else if btn == sdl3::SDL_BUTTON_X2 {
                        kb.tap_code(crate::uinput::keys::KEY_SPACE);
                        activity = true;
                    }
                } else if et == sdl3::SDL_EVENT_MOUSE_BUTTON_UP
                    && ev.button.button == sdl3::SDL_BUTTON_LEFT
                {
                    state.set_mouse_press_cell(None);
                    mouse_repeat_at = None;
                    activity = true;
                }
            }
        }

        let cur_visible = state.is_visible();
        if cur_visible != was_visible {
            if cur_visible {
                // Fresh toplevel per open: niri applies window rules only
                // when a window OPENS (bottom-center floating position!) and
                // otherwise remembers the last floating position — a recycled
                // hidden/shown window would respawn mid-air after the active
                // output or layout changed. Recreation also re-queries the
                // display scale so the HiDPI buffer matches whatever monitor
                // the OSK lands on this time. Cost per open: window +
                // renderer + font reload, ~ms, invisible in the show
                // transition.
                let sc = Screen::new(&state, w, h);
                sc.show();
                screen = Some(sc);
                // Layout runs in BACKBUFFER pixels (see render.rs) —
                // Screen::new queried them after the resize and stored them
                // in state (a hidden window may not know its output yet;
                // render() self-heals per frame if the buffer changes).
                let (pw, ph) = state.pixel_dims();
                vkb.update_dimensions(pw, ph);
                state.set_grid_dims(vkb.keys.iter().map(|r| r.len()).collect());
                mouse_anchor = None; // re-prime: opening fires a spurious motion
                state.refresh_caps();
            } else {
                Dispatcher {
                    kb: &kb,
                    state: &state,
                }
                .release_shift();
                // Drop destroys the window + renderer; niri forgets the
                // toplevel and its stale position goes with it.
                screen = None;
                mouse_repeat_at = None;
            }
            was_visible = cur_visible;
            activity = true;
        }

        if cur_visible {
            // Caps refresh on a slow tick (sysfs read — never per frame).
            if Instant::now() >= next_slow_tick {
                state.refresh_caps();
                next_slow_tick = Instant::now() + Duration::from_millis(SLOW_TICK_MS);
            }
            // DPAD / left-stick cursor steps (stick moves buzz on switch).
            let dpad_steps = state.drain_dpad_queue();
            for (dir, haptic) in &dpad_steps {
                let before = state.get_cursor();
                vkb.step_cursor(&state, *dir, *haptic);
                if *haptic && state.get_cursor() != before {
                    state.haptic_tick();
                }
            }
            activity |= !dpad_steps.is_empty();

            // Pad clicks -> find key -> dispatch (repeats only over
            // repeatable keys).
            for click in state.drain_click_queue() {
                // Layout is in backbuffer pixels (same space the pointer
                // is drawn in via frac_to_px) — NOT logical points, which
                // hit the wrong key on scaled outputs.
                let (x, y) = state.frac_to_px(click.frac);
                if let Some((r, c)) = vkb.find_key(x, y) {
                    if click.is_repeat && !vkb.is_repeatable(r, c) {
                        continue;
                    }
                    let kd = &vkb.keys[r][c];
                    diag::log(&format!("osk: dispatch pad-click '{}' ({r},{c})", kd.label));
                    Dispatcher {
                        kb: &kb,
                        state: &state,
                    }
                    .dispatch(kd);
                    // No second buzz here: the pad PRESS already popped via
                    // pad_click_haptic — a dispatch tick made every click
                    // double-buzz (user: "leave only the first one").
                }
            }

            // Mouse hold-to-repeat over repeatable keys.
            if let (Some(cell), Some(at)) = (state.get_mouse_press_cell(), mouse_repeat_at) {
                activity = true;
                if Instant::now() >= at {
                    let (pr, pc) = cell;
                    if vkb.is_repeatable(pr, pc) {
                        state.queue_key_press(pr, pc, true);
                        mouse_repeat_at =
                            Some(Instant::now() + Duration::from_secs_f32(KEY_REPEAT_INTERVAL));
                    } else {
                        mouse_repeat_at = None;
                    }
                }
            }

            // Queued key presses (A button, mouse clicks).
            for (r, c, is_repeat) in state.drain_key_press_queue() {
                if r < vkb.rows() && c < vkb.row_len(r) {
                    if is_repeat && !vkb.is_repeatable(r, c) {
                        continue;
                    }
                    let kd = &vkb.keys[r][c];
                    diag::log(&format!("osk: dispatch key '{}' ({r},{c})", kd.label));
                    Dispatcher {
                        kb: &kb,
                        state: &state,
                    }
                    .dispatch(kd);
                    state.haptic_tick();
                }
            }

            // Clicks while hidden would pile up — the manager clears them by
            // never queueing when hidden is not enforced, so drain here too.
            state.drain_click_queue();

            if let Some(sc) = screen.as_mut() {
                sc.render(&state, &mut vkb);
            }
        } else {
            // Drain queues while hidden so they don't pile up.
            state.drain_key_press_queue();
            state.drain_dpad_queue();
            state.drain_click_queue();
        }

        // Adaptive FPS: fast while active, 60 while visible-idle (key clicks
        // must not sit in the queue for a 15fps frame — that read as typing
        // lag), slow only while hidden.
        if activity {
            last_active = Instant::now();
        }
        let desired_fps = if !cur_visible {
            HIDDEN_FPS
        } else if last_active.elapsed().as_secs_f32() < IDLE_GRACE {
            ACTIVE_FPS
        } else {
            VISIBLE_IDLE_FPS
        };
        if desired_fps != current_fps {
            limiter.set_fps(desired_fps);
            current_fps = desired_fps;
        }
        limiter.delay();
    }

    Dispatcher {
        kb: &kb,
        state: &state,
    }
    .release_shift();
    state.close_app.store(true, Ordering::SeqCst);
    stop.signal(); // release the controller thread
    println!("osk: bye");
}
