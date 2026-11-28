//! OSK window + renderer: SDL3 window (borderless, transparent, no-focus,
//! always-on-top) anchored bottom-center, TTF text, key grid painting.
//!
//! Rust port of `adusk/screen.py` (lean v1: built-in DefaultTheme palette,
//! static dual labels instead of the slide/fade animation, no glyph PNGs —
//! those come with the skins/tray phases).

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::c_int;
use std::thread;
use std::time::{Duration, Instant};

use crate::diag;
use crate::osk_state::{InputState, OskState};
use crate::sdl3::{self, SDL_Color, SDL_FRect, sdl};
use crate::vkb::{Align, KeyDef, KeyLayout, VAlign, VirtualKeyboard};

// Catppuccin Frappé palette, blue accent (https://catppuccin.com/palette).
const BG: (u8, u8, u8) = (0x29, 0x2C, 0x3C); // mantle
const KEY_INACTIVE: (u8, u8, u8) = (0x41, 0x45, 0x59); // surface0
const KEY_HOVER: (u8, u8, u8) = (0x8C, 0xAA, 0xEE); // blue
const KEY_CLICK: (u8, u8, u8) = (0x85, 0xC1, 0xDC); // sapphire
const MODIFIER_IDLE: (u8, u8, u8) = (0x23, 0x26, 0x34); // crust
const TEXT_INACTIVE: (u8, u8, u8) = (0xC6, 0xD3, 0xF5); // text
const TEXT_HOVER: (u8, u8, u8) = (0x29, 0x2C, 0x3C); // mantle (dark on blue)
const TEXT_CLICK: (u8, u8, u8) = (0x23, 0x26, 0x34); // crust
const KEY_BEVEL: (u8, u8, u8) = (0x51, 0x57, 0x6D); // surface1
const SHADOW_LABEL: (u8, u8, u8) = (0x73, 0x79, 0x94); // overlay0

const BASE_HEIGHT: f32 = 369.0;

/// OSK transparency (KEEBS_OSK_ALPHA, 0.10..=1.0, default 0.5): the alpha
/// applied to background + key fills. Text/labels stay opaque for
/// readability. Native on Wayland: the window is created with
/// SDL_WINDOW_TRANSPARENT (ARGB buffer) and the compositor blends it.
fn osk_alpha() -> u8 {
    static G: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *G.get_or_init(|| {
        let a = std::env::var("KEEBS_OSK_ALPHA")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| (0.10..=1.0).contains(v))
            .unwrap_or(0.5);
        (a * 255.0) as u8
    })
}

pub struct Screen {
    pub window: sdl3::SdlWindow,
    /// Overlay layer-shell role (see layer.rs); None = plain xdg toplevel
    /// (compositor without layer-shell, X11, or KEEBS_OSK_LAYER=0).
    layer: Option<crate::layer::Layer>,
    pub renderer: sdl3::SdlRenderer,
    font_main: sdl3::TtfFont,
    font_small: sdl3::TtfFont,
    font_shadow: sdl3::TtfFont,
    font_symbol: sdl3::TtfFont,
    font_symbol_small: sdl3::TtfFont,
    font_scale: f32,
    /// Backbuffer size in pixels — THE layout coordinate system. Everything
    /// (key grid, labels, dots) draws 1:1 in buffer pixels; SDL mouse events
    /// arrive in points and are converted via OskState::point_to_px.
    pixel_w: i32,
    pixel_h: i32,
    /// Frozen base (env scale) and the applied per-output size.
    base_w: f32,
    base_h: f32,
    lw: i32,
    lh: i32,
    mult: f32,
    /// Display the window is currently on. At creation the window is hidden
    /// and SDL reports the primary display — the real one is only known
    /// after the compositor maps it, so sync_backbuffer re-evaluates the
    /// per-output mult when this changes.
    display_id: u32,
    font_main_path: String,
    font_sym_path: String,
    /// Fill alpha for bg + keys (text stays opaque).
    alpha: u8,
    /// Texture cache: (font_size, symbol, color, label) -> (tex, w, h).
    tex_cache: HashMap<(i32, bool, (u8, u8, u8), String), (sdl3::SdlTexture, i32, i32)>,
}

/// Directories to search for the bundled fonts, in order:
/// 1. $KEEBS_FONT_DIR (set by the nix wrapper to $out/share/keebs/fonts)
/// 2. next to the binary (nix store layout: ../share/keebs/fonts, ./fonts)
/// 3. the dev checkout's bundled copy (keebs/fonts, linux/data/fonts)
fn font_dirs() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(dir) = std::env::var("KEEBS_FONT_DIR") {
        v.push(dir);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(format!("{}/../share/keebs/fonts", dir.display()));
            v.push(format!("{}/fonts", dir.display()));
        }
    }
    v.push(format!("{}/fonts", env!("CARGO_MANIFEST_DIR")));
    v.push(format!(
        "{}/../linux/data/fonts",
        env!("CARGO_MANIFEST_DIR")
    ));
    v
}

fn find_font(dirs: &[String], filename: &str) -> Option<String> {
    dirs.iter()
        .map(|d| format!("{d}/{filename}"))
        .find(|p| std::path::Path::new(p).is_file())
}

/// (main font path, symbol font path). Selawik Semibold is the Steam
/// Big-Picture-look font; DejaVu covers the geometric arrows. System fonts
/// are fallbacks only (screen.py's candidate lists).
fn resolve_fonts() -> (String, String) {
    let dirs = font_dirs();
    let system_main = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ];
    let system_sym = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    ];
    let main = find_font(&dirs, "Selawik-Semibold.ttf")
        .or_else(|| find_font(&dirs, "DejaVuSansCondensed-Bold.ttf"))
        .or_else(|| {
            system_main
                .iter()
                .find(|p| std::path::Path::new(p).is_file())
                .map(|p| p.to_string())
        })
        .unwrap_or_else(|| "Selawik-Semibold.ttf".to_string());
    let sym = find_font(&dirs, "DejaVuSansCondensed-Bold.ttf")
        .or_else(|| {
            system_sym
                .iter()
                .find(|p| std::path::Path::new(p).is_file())
                .map(|p| p.to_string())
        })
        .unwrap_or_else(|| main.clone());
    (main, sym)
}

/// Which compositor output the window landed on (Wayland output name like
/// "DP-1" via the display property, falling back to SDL_GetDisplayName) —
/// lets KEEBS_OSK_MONITOR_MULT entries key monitors the same way the niri
/// config does. None when the backend exposes neither.
fn output_name(s: &sdl3::Sdl, window: sdl3::SdlWindow) -> Option<String> {
    unsafe {
        let disp = (s.get_display_for_window)(window);
        if disp == 0 {
            return None;
        }
        let props = (s.get_display_properties)(disp);
        if props != 0 {
            let key = CString::new(
                sdl3::SDL_PROP_DISPLAY_WAYLAND_OUTPUT_NAME
                    .iter()
                    .copied()
                    .take_while(|b| *b != 0)
                    .collect::<Vec<u8>>(),
            )
            .ok()?;
            let p = (s.get_pointer_property)(props, key.as_ptr(), std::ptr::null_mut());
            if !p.is_null() {
                return Some(
                    std::ffi::CStr::from_ptr(p as *const std::os::raw::c_char)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        let name = (s.get_display_name)(disp);
        (!name.is_null()).then(|| {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// SDL's wl_display when the Wayland video driver is active, else null.
fn wayland_display(s: &sdl3::Sdl) -> *mut std::ffi::c_void {
    unsafe {
        let d = (s.get_current_video_driver)();
        if d.is_null() || std::ffi::CStr::from_ptr(d).to_bytes() != b"wayland" {
            return std::ptr::null_mut();
        }
        (s.get_pointer_property)(
            (s.get_global_properties)(),
            b"SDL.video.wayland.wl_display\0".as_ptr() as *const _,
            std::ptr::null_mut(),
        )
    }
}

/// Shrink (never grow) a logical window size so it fits the display it is
/// on: at most 98% of the usable width and 45% of the usable height,
/// aspect kept. The constant-logical-size policy assumes outputs of at
/// least ~1050 logical px; the Steam Deck (1280x800 panel) under niri's
/// auto-scale is narrower than the 1029-pt OSK, which then ran off both
/// screen edges. disp == 0 (window not mapped yet) -> primary display.
fn fit_to_display(s: &sdl3::Sdl, mut disp: u32, lw: i32, lh: i32) -> (i32, i32) {
    unsafe {
        if disp == 0 {
            disp = (s.get_primary_display)();
        }
        let mut r = sdl3::SDL_Rect::default();
        if disp == 0 || !(s.get_display_usable_bounds)(disp, &mut r) || r.w <= 0 || r.h <= 0 {
            return (lw, lh);
        }
        let max_w = r.w as f32 * 0.98;
        let max_h = r.h as f32 * 0.45;
        let k = (max_w / lw as f32).min(max_h / lh as f32).min(1.0);
        if k >= 1.0 {
            return (lw, lh);
        }
        (
            ((lw as f32) * k).floor().max(1.0) as i32,
            ((lh as f32) * k).floor().max(1.0) as i32,
        )
    }
}

/// KEEBS_OSK_MONITOR_MULT: either a plain factor ("1.3") applied on every
/// monitor, or per-output entries keyed by the compositor output name
/// ("DP-1=1.3,HDMI-1=1.0", separators = comma/semicolon/space). Entries
/// match the live name exactly OR by prefix — SDL can return the wl_output
/// description with the model/size appended (niri: "DP-2 27\""), so the
/// bare connector name from `niri msg outputs` still matches. Anything
/// invalid or out of 0.25..=3.0 falls back to 1.0 (missing output -> global).
fn mult_for_output(out_name: &Option<String>) -> f32 {
    let (global, per) =
        parse_mult_spec(&std::env::var("KEEBS_OSK_MONITOR_MULT").unwrap_or_default());
    let valid = |v: f32| (0.25..=3.0).contains(&v);
    let lookup = |name: &str| {
        per.iter()
            .find(|(n, _)| n == name)
            .or_else(|| {
                per.iter()
                    .find(|(n, _)| name.starts_with(n.as_str()) || n.starts_with(name))
            })
            .map(|(_, v)| *v)
    };
    match out_name.as_deref().and_then(lookup) {
        Some(v) if valid(v) => v,
        _ if valid(global) => global,
        _ => 1.0,
    }
}

fn parse_mult_spec(spec: &str) -> (f32, Vec<(String, f32)>) {
    let mut global = 1.0_f32;
    let mut per = Vec::new();
    for part in spec.split([',', ';', ' ']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((name, val)) = part.split_once('=').or_else(|| part.split_once(':')) {
            if let Ok(v) = val.trim().parse::<f32>() {
                per.push((name.trim().to_string(), v));
            }
        } else if let Ok(v) = part.parse::<f32>() {
            global = v;
        }
    }
    (global, per)
}

impl Screen {
    pub fn new(state: &OskState, base_w: f32, base_h: f32) -> Self {
        let s = sdl();
        unsafe {
            // Never auto-activate when shown: opening the OSK must not steal
            // focus from the user's target app.
            let hint = CString::new("SDL_WINDOW_ACTIVATE_WHEN_SHOWN").unwrap();
            (s.set_hint)(hint.as_ptr(), b"0\0".as_ptr() as *const _);

            // Base size from the frozen config (env scale) — never from
            // state, whose dims SDL events overwrite and would drift.
            let (w, h) = (base_w.round() as i32, base_h.round() as i32);

            // Pure Wayland: the compositor owns placement, stacking and
            // focus policy — position/topmost requests are not ours to make.
            // Flags: BORDERLESS | HIDDEN | HIGH_PIXEL_DENSITY | TRANSPARENT
            // (ARGB buffer so the fill alpha shows through; HD renders the
            // buffer at the monitor's native resolution so text stays crisp
            // on scaled outputs). No ALWAYS_ON_TOP: Wayland has no
            // keep-above for regular toplevels (see README).
            let title = CString::new("").unwrap();
            let base_flags = sdl3::SDL_WINDOW_BORDERLESS
                | sdl3::SDL_WINDOW_HIDDEN
                | sdl3::SDL_WINDOW_HIGH_PIXEL_DENSITY;
            // Retry: at session start the compositor connection can still be
            // settling (same race as the uinput retries in osk_main/manager).
            let mut window = std::ptr::null_mut();
            let mut transparent = false;
            // Preferred path: overlay layer surface (above Noctalia & co.).
            // Size is final here: the layer-shell surface cannot be moved
            // between outputs, so fit to the display the compositor will
            // pick (the focused one == SDL's primary is the best guess;
            // sync_backbuffer corrects it once SDL sees the real output).
            let mut layer: Option<crate::layer::Layer> = None;
            let wl_display = wayland_display(s);
            if crate::layer::available(wl_display) {
                let (fw, fh) = fit_to_display(
                    s,
                    0,
                    ((w as f32) * mult_for_output(&None)).round() as i32,
                    ((h as f32) * mult_for_output(&None)).round() as i32,
                );
                let props = (s.create_properties)();
                let setb = |k: &[u8], v: bool| {
                    (s.set_boolean_property)(props, k.as_ptr() as *const _, v);
                };
                setb(b"SDL.window.create.wayland.surface_role_custom\0", true);
                setb(b"SDL.window.create.high_pixel_density\0", true);
                setb(b"SDL.window.create.transparent\0", true);
                setb(b"SDL.window.create.borderless\0", true);
                setb(b"SDL.window.create.focusable\0", false);
                (s.set_number_property)(props, b"SDL.window.create.width\0".as_ptr() as *const _, fw as i64);
                (s.set_number_property)(props, b"SDL.window.create.height\0".as_ptr() as *const _, fh as i64);
                let win = (s.create_window_with_properties)(props);
                (s.destroy_properties)(props);
                if win.is_null() {
                    diag::log(&format!(
                        "osk: custom-role window failed ({}); falling back to a toplevel",
                        s.get_error_string()
                    ));
                } else {
                    let wp = (s.get_window_properties)(win);
                    let surf = (s.get_pointer_property)(
                        wp,
                        b"SDL.window.wayland.surface\0".as_ptr() as *const _,
                        std::ptr::null_mut(),
                    );
                    match crate::layer::Layer::new(wl_display, surf, fw, fh) {
                        Ok(l) => {
                            diag::log("osk: overlay layer surface");
                            layer = Some(l);
                            window = win;
                            transparent = true;
                        }
                        Err(e) => {
                            diag::log(&format!("osk: layer-shell failed ({e}); toplevel fallback"));
                            (s.destroy_window)(win);
                        }
                    }
                }
            }
            for attempt in 0..20 {
                if !window.is_null() {
                    break;
                }
                window = (s.create_window)(
                    title.as_ptr(),
                    w,
                    h,
                    base_flags | sdl3::SDL_WINDOW_TRANSPARENT,
                );
                if !window.is_null() {
                    transparent = true;
                    break;
                }
                window = (s.create_window)(title.as_ptr(), w, h, base_flags);
                if !window.is_null() {
                    break;
                }
                diag::log(&format!(
                    "osk: SDL_CreateWindow failed ({}); retry {}/20",
                    s.get_error_string(),
                    attempt + 1
                ));
                thread::sleep(Duration::from_millis(250));
            }
            assert!(
                !window.is_null(),
                "SDL_CreateWindow failed: {}",
                s.get_error_string()
            );
            diag::log(&format!(
                "osk: window {}",
                if transparent {
                    "transparent (ARGB)"
                } else {
                    "OPAQUE — ARGB visual unavailable, alpha will not show"
                }
            ));
            // Size policy: CONSTANT LOGICAL size on every monitor. Wayland
            // scales exist precisely so that points have a similar physical
            // size across outputs (both of the user's monitors land within
            // ~1% logical PPI), so the base layout — authored in 1x points —
            // must NOT be rescaled per display. KEEBS_OSK_MONITOR_MULT
            // biases the size per output on top ("DP-2=1.2").
            let out_name = output_name(s, window);
            let mult = mult_for_output(&out_name);
            let (lw, lh) = fit_to_display(
                s,
                (s.get_display_for_window)(window),
                ((w as f32) * mult).round() as i32,
                ((h as f32) * mult).round() as i32,
            );
            if (lw, lh) != (w, h) && !(s.set_window_size)(window, lw, lh) {
                eprintln!("osk: SDL_SetWindowSize failed: {}", s.get_error_string());
            }
            if let Some(l) = layer.as_mut() {
                l.set_size(lw, lh);
            }
            // Backbuffer pixels: with HIGH_PIXEL_DENSITY the buffer matches
            // the output's native density (logical * output scale). Queried
            // AFTER the resize; also re-checked every frame in render() —
            // a hidden window may not know its output yet, and SDL resizes
            // the buffer when the window maps/remaps, so the very first
            // frames can legitimately see a change.
            let (mut pw, mut ph) = (lw, lh);
            let mut rw: c_int = 0;
            let mut rh: c_int = 0;
            if (s.get_window_size_in_pixels)(window, &mut rw, &mut rh) && rw > 0 && rh > 0 {
                pw = rw;
                ph = rh;
            }
            println!(
                "osk: output {} — window {lw}x{lh} logical, backbuffer {pw}x{ph} px, mult {mult}",
                out_name.as_deref().unwrap_or("?")
            );
            state
                .width
                .store(lw as usize, std::sync::atomic::Ordering::SeqCst);
            state
                .height
                .store(lh as usize, std::sync::atomic::Ordering::SeqCst);
            state.set_pixel_dims(pw as usize, ph as usize);

            // Never give the OSK keyboard focus: injected uinput keys must
            // keep landing in the app behind it. Pointer input still works.
            if !(s.set_window_focusable)(window, false) {
                eprintln!(
                    "osk: SDL_SetWindowFocusable(false) failed — the compositor may focus the OSK"
                );
            }

            let renderer = (s.create_renderer)(window, std::ptr::null());
            assert!(
                !renderer.is_null(),
                "SDL_CreateRenderer failed: {}",
                s.get_error_string()
            );
            let rname_ptr = (s.get_renderer_name)(renderer);
            let rname = if rname_ptr.is_null() {
                "?".to_string()
            } else {
                std::ffi::CStr::from_ptr(rname_ptr)
                    .to_string_lossy()
                    .into_owned()
            };
            println!("osk: renderer: {rname}");
            (s.set_render_draw_blend_mode)(renderer, sdl3::SDL_BLENDMODE_BLEND);

            let (font_path, sym_path) = resolve_fonts();
            println!("osk: font `{font_path}`");

            let font_scale = ph as f32 / BASE_HEIGHT;
            let open_font = |path: &str, size: f32| -> sdl3::TtfFont {
                let c = CString::new(path).unwrap();
                let font = (s.ttf_open_font)(c.as_ptr(), size * font_scale);
                assert!(
                    !font.is_null(),
                    "TTF_OpenFont failed for {path}: {}",
                    s.get_error_string()
                );
                font
            };
            (s.ttf_init)();
            let font_main = open_font(&font_path, 26.0);
            let font_small = open_font(&font_path, 20.0);
            let font_shadow = open_font(&font_path, 21.0);
            let font_symbol = open_font(&sym_path, 26.0);
            let font_symbol_small = open_font(&sym_path, 20.0);

            Self {
                window,
                layer,
                renderer,
                font_main,
                font_small,
                font_shadow,
                font_symbol,
                font_symbol_small,
                font_scale,
                pixel_w: pw,
                pixel_h: ph,
                base_w: base_w,
                base_h: base_h,
                lw,
                lh,
                mult,
                display_id: (s.get_display_for_window)(window),
                font_main_path: font_path,
                font_sym_path: sym_path,
                alpha: osk_alpha(),
                tex_cache: HashMap::new(),
            }
        }
    }

    pub fn show(&self) {
        unsafe {
            let s = sdl();
            (s.show_window)(self.window);
            // Re-assert: compositors can reset toplevel state at map time.
            (s.set_window_focusable)(self.window, false);
        }
    }

    pub fn hide(&self) {
        unsafe {
            (sdl().hide_window)(self.window);
        }
    }

    fn color(&self, c: (u8, u8, u8)) -> SDL_Color {
        SDL_Color {
            r: c.0,
            g: c.1,
            b: c.2,
            a: 255,
        }
    }

    /// Cached text texture (labels are a small fixed set; never evicted).
    fn text_texture(
        &mut self,
        label: &str,
        font_size: f32,
        symbol: bool,
        color: (u8, u8, u8),
    ) -> Option<(sdl3::SdlTexture, i32, i32)> {
        let key = (
            (font_size * self.font_scale) as i32,
            symbol,
            color,
            label.to_string(),
        );
        if let Some(v) = self.tex_cache.get(&key) {
            return Some(*v);
        }
        let font = match (symbol, key.0 > (21.0 * self.font_scale) as i32) {
            (true, _) => {
                if font_size <= 21.0 {
                    self.font_symbol_small
                } else {
                    self.font_symbol
                }
            }
            (false, true) => self.font_main,
            (false, false) => {
                if font_size == 21.0 {
                    self.font_shadow
                } else {
                    self.font_small
                }
            }
        };
        // Use the exact size font when it's a custom (non-standard) size.
        let font = if font_size != 26.0 && font_size != 20.0 && font_size != 21.0 && !symbol {
            // One-off custom size (e.g. YAML font_size: 17): fall back to the
            // closest of our two text fonts rather than opening a new font.
            if font_size <= 21.0 {
                self.font_small
            } else {
                self.font_main
            }
        } else {
            font
        };
        let tex = sdl3::render_text_texture(self.renderer, font, label, self.color(color))?;
        self.tex_cache.insert(key, tex);
        Some(tex)
    }

    fn fill(&self, rect: SDL_FRect, color: (u8, u8, u8)) {
        unsafe {
            let s = sdl();
            (s.set_render_draw_color)(self.renderer, color.0, color.1, color.2, self.alpha);
            (s.render_fill_rect)(self.renderer, &rect);
        }
    }

    /// Re-open fonts at the current backbuffer height (paths are cached on
    /// Self — this runs when the buffer size changed after creation).
    fn reopen_fonts(&mut self) {
        let s = sdl();
        self.font_scale = self.pixel_h as f32 / BASE_HEIGHT;
        unsafe {
            let open = |path: &str, size: f32, scale: f32| -> sdl3::TtfFont {
                let c = CString::new(path).unwrap();
                (s.ttf_open_font)(c.as_ptr(), size * scale)
            };
            (s.ttf_close_font)(self.font_main);
            (s.ttf_close_font)(self.font_small);
            (s.ttf_close_font)(self.font_shadow);
            (s.ttf_close_font)(self.font_symbol);
            (s.ttf_close_font)(self.font_symbol_small);
            let scale = self.font_scale;
            self.font_main = open(&self.font_main_path, 26.0, scale);
            self.font_small = open(&self.font_main_path, 20.0, scale);
            self.font_shadow = open(&self.font_main_path, 21.0, scale);
            self.font_symbol = open(&self.font_sym_path, 26.0, scale);
            self.font_symbol_small = open(&self.font_sym_path, 20.0, scale);
        }
        // All cached label textures were rasterized for the old buffer.
        self.tex_cache.clear();
    }

    /// Track display + backbuffer changes: at creation the window is hidden
    /// (SDL reports the PRIMARY display and a 1x buffer — the real output is
    /// only known after the compositor maps it), so both are re-checked
    /// every frame. On a display change the per-output mult is recomputed
    /// and the window resized; on a buffer change the layout dims, fonts and
    /// texture cache all follow.
    fn sync_backbuffer(&mut self, state: &OskState, vkb: &mut VirtualKeyboard) {
        let s = sdl();
        unsafe {
            let disp = (s.get_display_for_window)(self.window);
            if disp != 0 && disp != self.display_id {
                self.display_id = disp;
                let out = output_name(s, self.window);
                let mult = mult_for_output(&out);
                let (nlw, nlh) = fit_to_display(
                    s,
                    disp,
                    ((self.base_w) * mult).round() as i32,
                    ((self.base_h) * mult).round() as i32,
                );
                if (nlw, nlh) != (self.lw, self.lh) {
                    self.mult = mult;
                    self.lw = nlw;
                    self.lh = nlh;
                    (s.set_window_size)(self.window, self.lw, self.lh);
                    if let Some(l) = self.layer.as_mut() {
                        l.set_size(self.lw, self.lh);
                    }
                    state
                        .width
                        .store(self.lw as usize, std::sync::atomic::Ordering::SeqCst);
                    state
                        .height
                        .store(self.lh as usize, std::sync::atomic::Ordering::SeqCst);
                    diag::log(&format!(
                        "osk: output now {} — resized to {}x{} (mult {mult})",
                        out.as_deref().unwrap_or("?"),
                        self.lw,
                        self.lh
                    ));
                }
            }
        }
        let (mut rw, mut rh) = (0, 0);
        unsafe {
            (s.get_window_size_in_pixels)(self.window, &mut rw, &mut rh);
        }
        if rw <= 0 || rh <= 0 || (rw == self.pixel_w && rh == self.pixel_h) {
            return;
        }
        self.pixel_w = rw;
        self.pixel_h = rh;
        state.set_pixel_dims(rw as usize, rh as usize);
        let (fw, fh) = state.pixel_dims();
        vkb.update_dimensions(fw, fh);
        self.reopen_fonts();
        diag::log(&format!("osk: backbuffer changed to {rw}x{rh} — relayout"));
    }

    /// Clear to the background and paint every key.
    pub fn render(&mut self, state: &OskState, vkb: &mut VirtualKeyboard) {
        if let Some(l) = self.layer.as_mut() {
            l.dispatch();
        }
        self.sync_backbuffer(state, vkb);
        let s = sdl();
        unsafe {
            (s.set_render_draw_color)(self.renderer, BG.0, BG.1, BG.2, self.alpha);
            (s.render_clear)(self.renderer);
        }

        let shift_held = state.is_shift_held();
        let caps_on = state.is_caps_on();
        let highlighted = state.get_highlighted();
        let lpad_touched = state.is_lpad_touched();
        let rpad_touched = state.is_rpad_touched();
        let (cursor_row, cursor_col) = state.get_cursor();
        let mouse_press_cell = state.get_mouse_press_cell();
        let pointers = state.get_pointers();

        for key in vkb.all_key_layouts() {
            let mut input_state = InputState::Inactive;
            for ptr in &pointers {
                if ptr.state == InputState::Inactive {
                    continue;
                }
                // Pointer coords are stored as fractions of the window; keys
                // are laid out in backbuffer pixels — compare in pixel space
                // (this was the dead-touchpad bug: fracs were compared to px
                // rects).
                let (px, py) = state.frac_to_px(ptr.frac);
                if px >= key.x && py >= key.y && px <= key.x + key.w && py <= key.y + key.h {
                    if ptr.state > input_state {
                        input_state = ptr.state;
                    }
                }
            }
            let kd = &vkb.keys[key.row][key.col];
            if kd.keycode != 0 && highlighted.contains(&kd.keycode) {
                input_state = InputState::Click;
            }
            // DPAD cursor shows as hover (hidden while pads are touched).
            if key.row == cursor_row && key.col == cursor_col && !lpad_touched && !rpad_touched {
                input_state = InputState::Hover.max(input_state);
            }
            if let Some((pr, pc)) = mouse_press_cell {
                if pr == key.row && pc == key.col {
                    input_state = InputState::Click;
                }
            }

            // Fill: modifiers idle -> black; hover -> white; press -> blue.
            let fill = match input_state {
                InputState::Click => KEY_CLICK,
                InputState::Hover => KEY_HOVER,
                InputState::Inactive => {
                    if kd.modifier {
                        MODIFIER_IDLE
                    } else {
                        KEY_INACTIVE
                    }
                }
            };
            let rect = SDL_FRect {
                x: key.x,
                y: key.y,
                w: key.w,
                h: key.h,
            };
            self.fill(rect, fill);
            // Subtle top-edge bevel on idle keys.
            if input_state == InputState::Inactive {
                unsafe {
                    (s.set_render_draw_color)(
                        self.renderer,
                        KEY_BEVEL.0,
                        KEY_BEVEL.1,
                        KEY_BEVEL.2,
                        self.alpha,
                    );
                    (s.render_line)(
                        self.renderer,
                        key.x + 1.0,
                        key.y + 0.5,
                        key.x + key.w - 1.0,
                        key.y + 0.5,
                    );
                }
            }

            let text_color = match input_state {
                InputState::Click => TEXT_CLICK,
                InputState::Hover => TEXT_HOVER,
                InputState::Inactive => TEXT_INACTIVE,
            };

            let is_letter =
                kd.label.len() == 1 && kd.label.chars().next().unwrap_or(' ').is_alphabetic();
            let dual_eligible = kd.shifted.is_some() && !is_letter;
            let label = vkb.display_label(kd, shift_held, caps_on);

            if dual_eligible && !shift_held {
                // Static v1 of the dual-label slide: shifted form as a small
                // grey shadow above, main label at the bottom.
                if let Some(shifted) = kd.shifted {
                    self.draw_label(
                        shifted,
                        kd,
                        &key,
                        SHADOW_LABEL,
                        Align::Center,
                        VAlign::Top,
                        21.0,
                    );
                }
                self.draw_label(label, kd, &key, text_color, kd.align, VAlign::Bottom, 21.0);
            } else {
                let size = kd
                    .font_size
                    .unwrap_or(if kd.modifier { 20.0 } else { 26.0 });
                self.draw_label(label, kd, &key, text_color, kd.align, kd.valign, size);
            }

            // Button-hint glyph (Unicode stand-in for the Python PNG icons),
            // drawn on the opposite side from the label.
            if let Some(glyph) = kd.glyph {
                let (ga, gv) = match kd.align {
                    Align::Left => (Align::Right, VAlign::Center),
                    Align::Right => (Align::Left, VAlign::Center),
                    Align::Center => (Align::Center, VAlign::Center),
                };
                self.draw_symbol(glyph, &key, text_color, ga, gv);
            }

            // Controller-button hint ("X", "R4", …) — tiny, grey, TOP-LEFT
            // corner: the only corner no key's label or glyph ever occupies
            // (labels sit bottom/center, glyphs center/right), so the hint
            // never fights the key's own content.
            if let Some(hint) = kd.hint {
                self.draw_label(hint, kd, &key, SHADOW_LABEL, Align::Left, VAlign::Top, 14.0);
            }
        }

        // Pointer dots: single solid Catppuccin Frappé accent disc — peach
        // while hovering, yellow on click (user preference: no border).
        const POINTER_DOT: (u8, u8, u8) = (0xEF, 0x9F, 0x76); // frappé peach
        const POINTER_DOT_CLICK: (u8, u8, u8) = (0xE5, 0xC8, 0x90); // frappé yellow
        for ptr in &pointers {
            if ptr.state == InputState::Inactive {
                continue;
            }
            let (cx, cy) = state.frac_to_px(ptr.frac);
            let color = if ptr.state == InputState::Click {
                POINTER_DOT_CLICK
            } else {
                POINTER_DOT
            };
            let pts_w = state.abs_dims().0.max(1.0);
            let dot_r = 12.0 * self.pixel_w as f32 / pts_w;
            self.fill_circle(cx, cy, dot_r, color, 255);
        }

        unsafe {
            (s.render_present)(self.renderer);
        }
    }

    /// Filled circle via SDL_RenderGeometry (triangle fan).
    fn fill_circle(&self, cx: f32, cy: f32, r: f32, color: (u8, u8, u8), alpha: u8) {
        const SEGMENTS: usize = 28;
        // SDL3 vertex colors are float RGBA (SDL_FColor), not bytes.
        let fcolor = sdl3::SDL_FColor {
            r: color.0 as f32 / 255.0,
            g: color.1 as f32 / 255.0,
            b: color.2 as f32 / 255.0,
            a: alpha as f32 / 255.0,
        };
        let vtx = |x: f32, y: f32| sdl3::SDL_Vertex {
            position: sdl3::SDL_FPoint { x, y },
            color: fcolor,
            tex_coord: sdl3::SDL_FPoint { x: 0.0, y: 0.0 },
        };
        let mut verts = Vec::with_capacity(SEGMENTS + 2);
        verts.push(vtx(cx, cy));
        for i in 0..=SEGMENTS {
            let a = i as f32 / SEGMENTS as f32 * std::f32::consts::TAU;
            verts.push(vtx(cx + a.cos() * r, cy + a.sin() * r));
        }
        let mut indices = Vec::with_capacity(SEGMENTS * 3);
        for i in 0..SEGMENTS {
            indices.extend_from_slice(&[0, (i + 1) as i32, (i + 2) as i32]);
        }
        unsafe {
            (sdl().render_geometry)(
                self.renderer,
                std::ptr::null_mut(),
                verts.as_ptr(),
                (SEGMENTS + 2) as i32,
                indices.as_ptr(),
                (SEGMENTS * 3) as i32,
            );
        }
    }

    fn draw_symbol(
        &mut self,
        glyph: &str,
        key: &KeyLayout,
        color: (u8, u8, u8),
        align: Align,
        valign: VAlign,
    ) {
        if glyph.is_empty() {
            return;
        }
        let cache_key = (18, true, color, glyph.to_string());
        let tex = match self.tex_cache.get(&cache_key) {
            Some(v) => *v,
            None => {
                let Some(tex) = sdl3::render_text_texture(
                    self.renderer,
                    self.font_symbol_small,
                    glyph,
                    self.color(color),
                ) else {
                    return;
                };
                self.tex_cache.insert(cache_key, tex);
                tex
            }
        };
        let (tw, th) = (tex.1 as f32, tex.2 as f32);
        let x = match align {
            Align::Left => key.x + 8.0,
            Align::Right => key.x + key.w - tw - 8.0,
            Align::Center => key.x + (key.w - tw) / 2.0,
        };
        let y = match valign {
            VAlign::Top => key.y + 3.0,
            VAlign::Bottom => key.y + key.h - th - 4.0,
            VAlign::Center => key.y + (key.h - th) / 2.0,
        };
        let dst = SDL_FRect { x, y, w: tw, h: th };
        unsafe {
            (sdl().render_texture)(self.renderer, tex.0, std::ptr::null(), &dst);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_label(
        &mut self,
        label: &str,
        kd: &KeyDef,
        key: &KeyLayout,
        color: (u8, u8, u8),
        align: Align,
        valign: VAlign,
        font_size: f32,
    ) {
        if label.is_empty() {
            return;
        }
        let Some((tex, tw, th)) = self.text_texture(label, font_size, kd.symbol_font, color) else {
            return;
        };
        let x = match align {
            Align::Left => key.x + 8.0,
            Align::Right => key.x + key.w - tw as f32 - 8.0,
            Align::Center => key.x + (key.w - tw as f32) / 2.0,
        };
        let y = match valign {
            VAlign::Top => key.y + 3.0,
            VAlign::Bottom => key.y + key.h - th as f32 - 4.0,
            VAlign::Center => key.y + (key.h - th as f32) / 2.0,
        };
        let dst = SDL_FRect {
            x,
            y,
            w: tw as f32,
            h: th as f32,
        };
        unsafe {
            (sdl().render_texture)(self.renderer, tex, std::ptr::null(), &dst);
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe {
            let s = sdl();
            (s.destroy_renderer)(self.renderer);
            // role object first: the wl_surface dies with the SDL window
            self.layer = None;
            (s.destroy_window)(self.window);
        }
    }
}

/// Frame pacer (screen.py `_FrameLimiter`): resyncs to now after a long
/// frame instead of bursting.
pub struct FrameLimiter {
    interval: Duration,
    next: Instant,
}

impl FrameLimiter {
    pub fn new(fps: f32) -> Self {
        Self {
            interval: Duration::from_secs_f32(1.0 / fps),
            next: Instant::now(),
        }
    }

    pub fn set_fps(&mut self, fps: f32) {
        self.interval = Duration::from_secs_f32(1.0 / fps);
    }

    pub fn delay(&mut self) {
        self.next += self.interval;
        let now = Instant::now();
        if self.next > now {
            thread::sleep(self.next - now);
        } else {
            self.next = now;
        }
    }
}
