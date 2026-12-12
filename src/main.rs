//! Xbox 360 controller overlay.
//!
//! A borderless, transparent, always-on-top GTK4 window that composites the
//! art layers of the "GamePad 36ster" tester and animates them live from
//! `gilrs` gamepad input.
//!
//! Every sprite ships as a full 1920x1080 RGBA canvas with its artwork already
//! positioned inside it (the original XNA game just draws them all at
//! `Vector2.Zero`), so this port does the same: decode each PNG once, crop it
//! to its visible bounding box, and paint it back at that same offset.
//!
//! `gamepadframe.png` is the one exception: it carries an opaque grey studio
//! background, which is keyed out at load time with a flood fill that walks the
//! smooth gradient and stops dead on the hard black outline of the controller.

// Cairo reports status codes through `Result` on its drawing primitives. The
// drawing performed here is always valid, so failures cannot happen and
// threading `?`/`unwrap` through every call would only add noise.
#![allow(unused_must_use)]

use gilrs::{Axis, Button, EventType, Gilrs};
use gtk4::cairo::{Context, Filter, Format, ImageSurface, LineCap, LineJoin};
use gtk4::gdk::{self, Display, Key, ModifierType};
use gtk4::glib::{self, Propagation};
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, CssProvider, DrawingArea, EventControllerKey,
    EventControllerScroll, EventControllerScrollFlags, GestureClick, GestureDrag, PopoverMenu,
};
use gtk4::gio;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Transparent margin kept around the artwork so that the stick pucks (which
/// slide up to `STICK_RANGE * STICK_DRAW_SCALE` = 48 px) and the mini move
/// button never get clipped by the window edge.
const PAD: i32 = 56;

const SCALE_MIN: f64 = 0.4;
const SCALE_MAX: f64 = 2.5;

/// One step of the scroll-wheel / menu / keyboard scaling controls.
const SIZE_STEP: f64 = 1.06;

/// Pointer travel (in widget pixels) before a press turns into a window drag;
/// without this a double-click would start moving the window on its first
/// click and swallow the second.
const DRAG_THRESHOLD: f64 = 4.0;

/// Starting size: the artwork is ~1185 px wide at scale 1.0, so the overlay
/// opens at roughly the size of the old vector build.
const DEFAULT_SCALE: f64 = 0.5;

const TAU: f64 = std::f64::consts::TAU;

// Animation constants, mirroring the original game.
const GLOW_PERIOD: f64 = 3.5; // GlowingGuideButton.GlowDuration
const STICK_RANGE: f64 = 40.0; // GamepadRenderer.StickMovementScale
const STICK_SMOOTH: f64 = 0.20; // GamepadRenderer.SmoothingFactor
const STICK_DRAW_SCALE: f64 = 1.2; // GamepadRenderer.StickDrawScale
/// Canvas Y at which the original draws the LT/RT fill strips (`LTRT.cs`:
/// `PositionY = 138`).
const TRIGGER_FILL_Y: i32 = 138;

// ---------------------------------------------------------------------------
// Colours (only used by the mini move button)
// ---------------------------------------------------------------------------

fn rgb(hex: u32) -> (f64, f64, f64) {
    (
        ((hex >> 16) & 0xff) as f64 / 255.0,
        ((hex >> 8) & 0xff) as f64 / 255.0,
        (hex & 0xff) as f64 / 255.0,
    )
}

fn shell() -> (f64, f64, f64) {
    rgb(0xE4E4E4)
}

fn hi() -> (f64, f64, f64) {
    rgb(0xFFFFFF)
}

// ---------------------------------------------------------------------------
// Gamepad state
// ---------------------------------------------------------------------------

const AXIS_COUNT: usize = 9; // gilrs::Axis discriminants are 0..=8
const BUTTON_COUNT: usize = 24; // gilrs::Button discriminants are 0..=19

#[derive(Clone)]
struct PadState {
    axes: [f32; AXIS_COUNT],
    axis_seen: [bool; AXIS_COUNT],
    axis_min: [f32; AXIS_COUNT],
    btns: [f32; BUTTON_COUNT],
    connected: bool,
    /// Eased stick positions, in the original's 40 px input units.
    smooth_l: (f64, f64),
    smooth_r: (f64, f64),
}

impl Default for PadState {
    fn default() -> Self {
        PadState {
            axes: [0.0; AXIS_COUNT],
            axis_seen: [false; AXIS_COUNT],
            axis_min: [0.0; AXIS_COUNT],
            btns: [0.0; BUTTON_COUNT],
            connected: false,
            smooth_l: (0.0, 0.0),
            smooth_r: (0.0, 0.0),
        }
    }
}

impl PadState {
    fn apply(&mut self, ev: EventType) {
        match ev {
            EventType::AxisChanged(axis, value, _) => {
                let i = axis as usize;
                if i < AXIS_COUNT {
                    self.axes[i] = value;
                    if !self.axis_seen[i] {
                        self.axis_seen[i] = true;
                        self.axis_min[i] = value;
                    } else if value < self.axis_min[i] {
                        self.axis_min[i] = value;
                    }
                }
            }
            EventType::ButtonChanged(button, value, _) => {
                let i = button as usize;
                if i < BUTTON_COUNT {
                    self.btns[i] = value.clamp(0.0, 1.0);
                }
            }
            EventType::ButtonPressed(button, _) => {
                let i = button as usize;
                if i < BUTTON_COUNT {
                    self.btns[i] = 1.0;
                }
            }
            EventType::ButtonReleased(button, _) => {
                let i = button as usize;
                if i < BUTTON_COUNT {
                    self.btns[i] = 0.0;
                }
            }
            EventType::Connected => self.connected = true,
            EventType::Disconnected => *self = PadState::default(),
            _ => {}
        }
    }

    fn axis(&self, a: Axis) -> f32 {
        let i = a as usize;
        if i < AXIS_COUNT && self.axis_seen[i] {
            self.axes[i]
        } else {
            0.0
        }
    }

    fn is_pressed(&self, b: Button) -> bool {
        let i = b as usize;
        i < BUTTON_COUNT && self.btns[i] >= 0.5
    }

    /// Analog trigger value in `0.0..=1.0`.
    ///
    /// Reads both the digital `*Trigger2` button and the analog `*Z` axis. The
    /// axis is rescaled with its running minimum so that both common evdev
    /// ranges (0..255 and 0..1) normalise correctly to 0..1.
    fn trigger(&self, z: Axis, digital: Button) -> f32 {
        let mut v = {
            let i = digital as usize;
            if i < BUTTON_COUNT {
                self.btns[i]
            } else {
                0.0
            }
        };
        let i = z as usize;
        if i < AXIS_COUNT && self.axis_seen[i] {
            let raw = self.axes[i];
            let min = self.axis_min[i];
            let denom = 1.0 - min;
            let norm = if denom > 0.1 { (raw - min) / denom } else { raw };
            if norm.is_finite() && norm > v {
                v = norm;
            }
        }
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// `(up, down, left, right)` — gilrs reports positive Y as "up".
    fn dpad(&self) -> (bool, bool, bool, bool) {
        let dy = self.axis(Axis::DPadY);
        let dx = self.axis(Axis::DPadX);
        (
            self.is_pressed(Button::DPadUp) || dy > 0.5,
            self.is_pressed(Button::DPadDown) || dy < -0.5,
            self.is_pressed(Button::DPadLeft) || dx < -0.5,
            self.is_pressed(Button::DPadRight) || dx > 0.5,
        )
    }

    /// Ease the stick positions towards their targets once per polling tick,
    /// exactly like `Vector2.Lerp(..., 0.20f)` in the original.
    fn tick_sticks(&mut self) {
        let target = |pad: &Self, ax: Axis, ay: Axis| -> (f64, f64) {
            (
                pad.axis(ax) as f64 * STICK_RANGE,
                // gilrs: positive Y is up; screen Y grows downwards.
                -pad.axis(ay) as f64 * STICK_RANGE,
            )
        };

        let tl = target(self, Axis::LeftStickX, Axis::LeftStickY);
        let tr = target(self, Axis::RightStickX, Axis::RightStickY);

        self.smooth_l.0 += (tl.0 - self.smooth_l.0) * STICK_SMOOTH;
        self.smooth_l.1 += (tl.1 - self.smooth_l.1) * STICK_SMOOTH;
        self.smooth_r.0 += (tr.0 - self.smooth_r.0) * STICK_SMOOTH;
        self.smooth_r.1 += (tr.1 - self.smooth_r.1) * STICK_SMOOTH;
    }
}

// ---------------------------------------------------------------------------
// UI state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct UiState {
    scale: f64,
    show_move_button: bool,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            scale: DEFAULT_SCALE,
            show_move_button: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Art assets
// ---------------------------------------------------------------------------

/// A rectangle in the 1920x1080 sprite canvas.
#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn union(self, other: Rect) -> Rect {
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = (self.x + self.w).max(other.x + other.w);
        let y2 = (self.y + self.h).max(other.y + other.h);
        Rect {
            x: x1,
            y: y1,
            w: x2 - x1,
            h: y2 - y1,
        }
    }
}

/// One PNG layer, cropped to its visible pixels. `rect` is where those pixels
/// sit inside the sprite canvas, so drawing is just "paint at rect.x/rect.y".
struct Layer {
    surface: ImageSurface,
    rect: Rect,
}

impl Layer {
    /// Shift the layer's canvas position down by `dy` pixels.
    fn at_y(mut self, dy: i32) -> Layer {
        self.rect.y += dy;
        self
    }

    fn load(path: &Path, cut_background: bool) -> Result<Layer, String> {
        let (mut px, w, h) = decode_png(path)?;
        if cut_background {
            key_out_background(&mut px, w, h);
        }
        let rect = alpha_bbox(&px, w, h)
            .ok_or_else(|| format!("{}: contains no visible pixels", path.display()))?;
        let cropped = crop_rgba(&px, w, rect);
        let surface = to_surface(&cropped, rect.w, rect.h)?;
        Ok(Layer { surface, rect })
    }
}

struct Assets {
    frame: Layer,
    left_stick: Layer,
    right_stick: Layer,
    ls: Layer,
    rs: Layer,
    /// Guide glow frames, in b1..b4 order.
    guide: [Layer; 4],
    /// Face buttons in A, B, X, Y order.
    face: [Layer; 4],
    back: Layer,
    start: Layer,
    /// D-pad arms in up, down, left, right order.
    dpad: [Layer; 4],
    lb: Layer,
    rb: Layer,
    lt_fill: Layer,
    rt_fill: Layer,
    /// Window content rectangle, in canvas coordinates.
    view: Rect,
    /// Centre of `view`, used to keep the artwork centred in the window.
    centre: (f64, f64),
    /// Mini move button position, in canvas coordinates.
    move_button: (f64, f64),
}

thread_local! {
    static ASSETS: OnceLock<Assets> = OnceLock::new();
}

/// Access the decoded artwork. It is loaded once, lazily, on the GTK main
/// thread — `ImageSurface` is not `Sync`, so the cache lives in thread-local
/// storage rather than a `static`.
fn with_assets<R>(f: impl FnOnce(&Assets) -> R) -> R {
    ASSETS.with(|cell| {
        f(cell.get_or_init(|| {
            Assets::load().unwrap_or_else(|err| {
                eprintln!("xbox360_overlay: cannot load artwork: {err}");
                std::process::exit(1);
            })
        }))
    })
}

impl Assets {
    fn load() -> Result<Assets, String> {
        let dir = asset_dir()?;
        let get = |name: &str| Layer::load(&dir.join(name), false);

        let frame = Layer::load(&dir.join("gamepadframe.png"), true)?;
        let left_stick = get("LeftStick.png")?;
        let right_stick = get("RightStick.png")?;
        let ls = get("LS.png")?;
        let rs = get("RS.png")?;
        let guide = [
            get("guide_b1.png")?,
            get("guide_b2.png")?,
            get("guide_b3.png")?,
            get("guide_b4.png")?,
        ];
        let face = [get("A.png")?, get("B.png")?, get("X.png")?, get("Y.png")?];
        let back = get("back.png")?;
        let start = get("start.png")?;
        let dpad = [
            get("dpad_up.png")?,
            get("dpad_down.png")?,
            get("dpad_left.png")?,
            get("dpad_right.png")?,
        ];
        let lb = get("lb.png")?;
        let rb = get("rb.png")?;
        // The strips are full-width 1920x226 canvases whose visible art sits
        // at strip-local coordinates; the original paints them at (0, 138) in
        // canvas space, so shift the cropped rect onto the canvas.
        let lt_fill = get("LeftTFill.png")?.at_y(TRIGGER_FILL_Y);
        let rt_fill = get("RightTFill.png")?.at_y(TRIGGER_FILL_Y);

        // The window covers everything the art can ever reach, plus a margin
        // for the sliding sticks and the move button.
        let mut view = frame.rect;
        for layer in [
            &left_stick, &right_stick, &ls, &rs, &lb, &rb, &back, &start, &lt_fill, &rt_fill,
        ] {
            view = view.union(layer.rect);
        }
        for layer in guide.iter().chain(face.iter()).chain(dpad.iter()) {
            view = view.union(layer.rect);
        }
        view.x -= PAD;
        view.y -= PAD;
        view.w += 2 * PAD;
        view.h += 2 * PAD;

        Ok(Assets {
            centre: (
                view.x as f64 + view.w as f64 / 2.0,
                view.y as f64 + view.h as f64 / 2.0,
            ),
            move_button: (
                view.x as f64 + view.w as f64 / 2.0,
                view.y as f64 + 30.0,
            ),
            frame,
            left_stick,
            right_stick,
            ls,
            rs,
            guide,
            face,
            back,
            start,
            dpad,
            lb,
            rb,
            lt_fill,
            rt_fill,
            view,
        })
    }
}

/// Search order: next to the executable, the project directory the binary was
/// compiled in, then the working directory.
fn asset_dir() -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets"));
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"));
    candidates.push(PathBuf::from("assets"));

    for dir in candidates {
        if dir.join("gamepadframe.png").is_file() {
            return Ok(dir);
        }
    }

    Err(
        "gamepadframe.png not found; looked in `assets/` next to the executable, in \
         `{}/assets` and in `./assets`"
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// PNG decoding and layer preparation
// ---------------------------------------------------------------------------

fn decode_png(path: &Path) -> Result<(Vec<u8>, usize, usize), String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;

    let (w, h) = (info.width as usize, info.height as usize);
    let raw = &buf[..info.line_size.saturating_mul(h).min(buf.len())];

    let mut rgba = Vec::with_capacity(w * h * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(&raw[..(w * h * 4).min(raw.len())]),
        png::ColorType::Rgb => {
            for p in raw[..(w * h * 3).min(raw.len())].chunks_exact(3) {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &v in &raw[..(w * h).min(raw.len())] {
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for p in raw[..(w * h * 2).min(raw.len())].chunks_exact(2) {
                rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        other => return Err(format!("{}: unsupported colour type {other:?}", path.display())),
    }

    if rgba.len() != w * h * 4 {
        return Err(format!(
            "{}: decoded {} bytes, expected {}",
            path.display(),
            rgba.len(),
            w * h * 4
        ));
    }

    Ok((rgba, w, h))
}

/// Key out the flat studio background of `gamepadframe.png`.
///
/// The background is a very smooth grey gradient (<= 5 levels per pixel) with a
/// soft floor reflection (<= 11), while the controller outline is a hard black
/// edge (>= 37). A flood fill seeded from the image border and from inside the
/// two enclosed trigger-meter boxes therefore walks the whole background and
/// the reflection, but stops dead on the controller.
fn key_out_background(px: &mut [u8], w: usize, h: usize) {
    const TOL: i32 = 18;
    /// Pixels darker than this are the controller's black outline and act as
    /// an impassable barrier. The outline's edge is a soft gradient in places
    /// (measured: floor 165 -> shadow 146 -> 97 -> 61 -> core 15), so colour
    /// steps alone let the fill crawl straight across it and swallow the white
    /// body. Backgrounds measure >= 142 and the blurred floor reflection
    /// >= ~100, so 60 sits safely between the two.
    const OUTLINE_FLOOR: i32 = 60;

    let mut visited = vec![false; w * h];
    let mut queue: VecDeque<usize> = VecDeque::new();

    for x in 0..w {
        enqueue(px, &mut visited, &mut queue, w, x, 0);
        enqueue(px, &mut visited, &mut queue, w, x, h - 1);
    }
    for y in 0..h {
        enqueue(px, &mut visited, &mut queue, w, 0, y);
        enqueue(px, &mut visited, &mut queue, w, w - 1, y);
    }
    // Interiors of the LT / RT meter boxes: enclosed by their own black
    // outline, so the border fill can never reach them.
    enqueue(px, &mut visited, &mut queue, w, 455, 250);
    enqueue(px, &mut visited, &mut queue, w, 1463, 250);

    while let Some(i) = queue.pop_front() {
        px[i * 4 + 3] = 0;

        let (x, y) = (i % w, i / w);
        let mut neighbours = [0usize; 4];
        let mut n = 0;
        if x + 1 < w {
            neighbours[n] = i + 1;
            n += 1;
        }
        if x > 0 {
            neighbours[n] = i - 1;
            n += 1;
        }
        if y + 1 < h {
            neighbours[n] = i + w;
            n += 1;
        }
        if y > 0 {
            neighbours[n] = i - w;
            n += 1;
        }

        for &j in &neighbours[..n] {
            if visited[j] || px[j * 4 + 3] == 0 {
                continue;
            }
            // Never step onto the black outline itself; see OUTLINE_FLOOR.
            if (px[j * 4] as i32 + px[j * 4 + 1] as i32 + px[j * 4 + 2] as i32) / 3
                < OUTLINE_FLOOR
            {
                continue;
            }
            if colour_step(px, i, j) <= TOL {
                visited[j] = true;
                queue.push_back(j);
            }
        }
    }
}

fn enqueue(px: &[u8], visited: &mut [bool], queue: &mut VecDeque<usize>, w: usize, x: usize, y: usize) {
    let i = y * w + x;
    if !visited[i] && px[i * 4 + 3] > 0 {
        visited[i] = true;
        queue.push_back(i);
    }
}

/// Largest per-channel difference between two pixels, ignoring alpha.
fn colour_step(px: &[u8], i: usize, j: usize) -> i32 {
    let a = &px[i * 4..i * 4 + 3];
    let b = &px[j * 4..j * 4 + 3];
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (*x as i32 - *y as i32).abs())
        .max()
        .unwrap_or(0)
}

/// Bounding box of every pixel with alpha >= 8, in canvas coordinates.
fn alpha_bbox(px: &[u8], w: usize, h: usize) -> Option<Rect> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
    let mut found = false;

    for y in 0..h {
        for x in 0..w {
            if px[(y * w + x) * 4 + 3] >= 8 {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    found.then_some(Rect {
        x: min_x as i32,
        y: min_y as i32,
        w: (max_x - min_x + 1) as i32,
        h: (max_y - min_y + 1) as i32,
    })
}

fn crop_rgba(px: &[u8], w: usize, rect: Rect) -> Vec<u8> {
    let mut out = Vec::with_capacity(rect.w as usize * rect.h as usize * 4);
    for y in rect.y..rect.y + rect.h {
        let start = (y as usize * w + rect.x as usize) * 4;
        let end = start + rect.w as usize * 4;
        out.extend_from_slice(&px[start..end]);
    }
    out
}

/// Upload straight-alpha RGBA pixels into a premultiplied ARGB32 Cairo surface.
fn to_surface(rgba: &[u8], w: i32, h: i32) -> Result<ImageSurface, String> {
    let mut data = Vec::with_capacity(rgba.len());
    for p in rgba.chunks_exact(4) {
        let a = p[3] as u32;
        data.push(((p[2] as u32 * a) / 255) as u8); // B
        data.push(((p[1] as u32 * a) / 255) as u8); // G
        data.push(((p[0] as u32 * a) / 255) as u8); // R
        data.push(p[3]);
    }

    ImageSurface::create_for_data(data, Format::ARgb32, w, h, w * 4)
        .map_err(|err| format!("cannot create a {w}x{h} image surface: {err}"))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    // Always on top is only expressible through EWMH (`_NET_WM_STATE_ABOVE`),
    // which needs the X11 backend (XWayland under a Wayland session). X11 is
    // tried first, Wayland is kept as a fallback so the app still runs.
    gtk4::gdk::set_allowed_backends("x11,wayland");

    let app = Application::builder()
        .application_id("com.xbox360overlay.app")
        .build();

    app.connect_activate(build_ui);
    app.run();
}

fn build_ui(app: &Application) {
    // GApplication is single-instance, so launching the app again while it is
    // already running re-emits `activate` here. Reuse the existing overlay
    // instead of drawing a second one.
    let existing = app.windows();
    if let Some(first) = existing.first() {
        first.present();
        return;
    }

    // Decode the artwork before anything else so a missing asset fails loudly
    // and immediately.
    let (view, centre) = with_assets(|art| (art.view, art.centre));

    install_transparent_css();

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Xbox 360 Controller Overlay")
        .decorated(false)
        .resizable(true)
        .build();

    let ui = Rc::new(RefCell::new(UiState::default()));
    let pad = Rc::new(RefCell::new(PadState::default()));

    // --- drawing surface ---------------------------------------------------
    let drawing_area = DrawingArea::new();
    drawing_area.set_content_width(px(view.w, ui.borrow().scale));
    drawing_area.set_content_height(px(view.h, ui.borrow().scale));
    drawing_area.set_can_focus(false);
    drawing_area.set_hexpand(true);
    drawing_area.set_vexpand(true);

    {
        let ui = ui.clone();
        let pad = pad.clone();
        drawing_area.set_draw_func(move |_, cr, width, height| {
            let ui = ui.borrow();
            let pad = pad.borrow();
            cr.save();
            cr.translate(
                width as f64 / 2.0 - ui.scale * centre.0,
                height as f64 / 2.0 - ui.scale * centre.1,
            );
            cr.scale(ui.scale, ui.scale);
            with_assets(|art| draw_controller(cr, art, &pad, ui.show_move_button));
            cr.restore();
        });
    }

    window.set_child(Some(&drawing_area));

    // --- gamepad polling (60 fps) ------------------------------------------
    start_gamepad_polling(pad.clone(), drawing_area.clone());

    // --- interaction -------------------------------------------------------
    install_scroll(drawing_area.clone(), ui.clone());
    let menu = build_menu(&window, &ui, &drawing_area);
    install_double_click(drawing_area.clone(), menu);
    install_drag(window.clone());
    install_keys(window.clone(), ui.clone(), drawing_area.clone());

    // --- always on top -----------------------------------------------------
    window.present();

    // The window must be mapped before EWMH state changes are honoured, and a
    // few compositors drop the very first request, so retry for a while.
    let attempts = Rc::new(RefCell::new(0u32));
    let attempts = attempts.clone();
    glib::timeout_add_local(Duration::from_millis(400), move || {
        window_hints::apply();
        let mut n = attempts.borrow_mut();
        *n += 1;
        if *n >= 15 {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Logical size of a canvas dimension at the given scale, rounded to whole
/// device pixels.
fn px(canvas: i32, scale: f64) -> i32 {
    (canvas as f64 * scale).round() as i32
}

fn install_transparent_css() {
    let provider = CssProvider::new();
    provider.load_from_data(
        "window { background-color: transparent; }\n\
         window > drawingarea { background-color: transparent; }",
    );

    if let Some(display) = Display::default() {
        if !display.is_rgba() {
            eprintln!(
                "xbox360_overlay: warning: display has no alpha channel, \
                 the background will not be fully transparent"
            );
        }
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn start_gamepad_polling(pad: Rc<RefCell<PadState>>, drawing_area: DrawingArea) {
    let gilrs = match Gilrs::new() {
        Ok(g) => Some(g),
        Err(err) => {
            eprintln!("xbox360_overlay: gamepad support unavailable: {err}");
            None
        }
    };
    let gilrs = Rc::new(RefCell::new(gilrs));

    glib::timeout_add_local(Duration::from_millis(16), move || {
        if let Some(gilrs) = gilrs.borrow_mut().as_mut() {
            while let Some(event) = gilrs.next_event() {
                pad.borrow_mut().apply(event.event);
            }
        }
        pad.borrow_mut().tick_sticks();
        drawing_area.queue_draw();
        glib::ControlFlow::Continue
    });
}

fn install_scroll(drawing_area: DrawingArea, ui: Rc<RefCell<UiState>>) {
    let controller =
        EventControllerScroll::new(EventControllerScrollFlags::BOTH_AXES);
    let area = drawing_area.clone();
    controller.connect_scroll(move |_, dx, dy| {
        let delta = if dy.abs() > f64::EPSILON { dy } else { dx };
        if delta.abs() > f64::EPSILON {
            let step = if delta < 0.0 { SIZE_STEP } else { 1.0 / SIZE_STEP };
            let scale = ui.borrow().scale * step;
            apply_scale(&ui, &area, scale);
        }
        Propagation::Proceed
    });
    drawing_area.add_controller(controller);
}

/// Apply a new art scale: clamp it, resize the drawing area (which resizes
/// the window) and redraw.
fn apply_scale(ui: &Rc<RefCell<UiState>>, drawing_area: &DrawingArea, scale: f64) {
    let mut state = ui.borrow_mut();
    state.scale = scale.clamp(SCALE_MIN, SCALE_MAX);
    let scale = state.scale;
    drop(state);

    let view = with_assets(|art| art.view);
    drawing_area.set_content_width(px(view.w, scale));
    drawing_area.set_content_height(px(view.h, scale));
    drawing_area.queue_draw();
}

/// Double-clicking the controller opens the customization menu right there.
///
/// The menu is opened on the *release* of the second click rather than on its
/// press: opening on the press leaves the trailing button-release to be
/// delivered to the freshly-mapped popover, which GTK's autohide then
/// interprets as a click outside the menu and immediately dismisses it. The
/// first popup after launch happened to survive only because creating the
/// popover window is slow enough to lose that race; later popups won it and
/// vanished on the spot.
fn install_double_click(drawing_area: DrawingArea, menu: PopoverMenu) {
    let controller = GestureClick::new();
    controller.connect_released(move |_, n_press, x, y| {
        if n_press == 2 && !menu.is_visible() {
            menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            menu.popup();
        }
    });
    drawing_area.add_controller(controller);
}

/// Build the double-click menu: size controls, a view toggle and an exit
/// entry. The actions live on the window so the popover can resolve them
/// through the widget hierarchy.
fn build_menu(
    window: &ApplicationWindow,
    ui: &Rc<RefCell<UiState>>,
    drawing_area: &DrawingArea,
) -> PopoverMenu {
    let bigger = gio::SimpleAction::new("bigger", None);
    {
        let ui = ui.clone();
        let area = drawing_area.clone();
        bigger.connect_activate(move |_, _| {
            let scale = ui.borrow().scale * SIZE_STEP;
            apply_scale(&ui, &area, scale);
        });
    }
    window.add_action(&bigger);

    let smaller = gio::SimpleAction::new("smaller", None);
    {
        let ui = ui.clone();
        let area = drawing_area.clone();
        smaller.connect_activate(move |_, _| {
            let scale = ui.borrow().scale / SIZE_STEP;
            apply_scale(&ui, &area, scale);
        });
    }
    window.add_action(&smaller);

    let reset = gio::SimpleAction::new("reset-size", None);
    {
        let ui = ui.clone();
        let area = drawing_area.clone();
        reset.connect_activate(move |_, _| apply_scale(&ui, &area, DEFAULT_SCALE));
    }
    window.add_action(&reset);

    let toggle_move = gio::SimpleAction::new_stateful(
        "toggle-move",
        None,
        &glib::Variant::from(ui.borrow().show_move_button),
    );
    {
        let ui = ui.clone();
        let area = drawing_area.clone();
        toggle_move.connect_activate(move |action, _| {
            let mut ui = ui.borrow_mut();
            ui.show_move_button = !ui.show_move_button;
            let shown = ui.show_move_button;
            drop(ui);
            action.set_state(&glib::Variant::from(shown));
            area.queue_draw();
        });
    }
    window.add_action(&toggle_move);

    let quit = gio::SimpleAction::new("quit", None);
    {
        let target = window.clone();
        quit.connect_activate(move |_, _| target.close());
    }
    window.add_action(&quit);

    let size = gio::Menu::new();
    size.append(Some("Bigger"), Some("win.bigger"));
    size.append(Some("Smaller"), Some("win.smaller"));
    size.append(Some("Reset size"), Some("win.reset-size"));

    let view = gio::Menu::new();
    view.append(Some("Move button"), Some("win.toggle-move"));

    let exit = gio::Menu::new();
    exit.append(Some("Exit"), Some("win.quit"));

    let model = gio::Menu::new();
    model.append_section(Some("Size"), &size);
    model.append_section(Some("View"), &view);
    model.append_section(None, &exit);

    let menu = PopoverMenu::from_model(Some(&model));
    menu.set_parent(drawing_area);
    menu
}

/// Dragging anywhere on the controller (or on the mini move button) drags the
/// window around — but only once the pointer actually travels a few pixels,
/// so plain clicks (including the two halves of a double-click) stay clicks.
fn install_drag(window: ApplicationWindow) {
    let controller = GestureDrag::new();
    let start = Rc::new(Cell::new((0.0f64, 0.0f64)));
    let started = Rc::new(Cell::new(false));

    {
        let start = start.clone();
        let started = started.clone();
        controller.connect_drag_begin(move |_, x, y| {
            start.set((x, y));
            started.set(false);
        });
    }
    {
        let started = started.clone();
        let target = window.clone();
        controller.connect_drag_update(move |gesture, offset_x, offset_y| {
            if started.get() || offset_x.hypot(offset_y) < DRAG_THRESHOLD {
                return;
            }
            started.set(true);

            let device = gesture.current_event_device().or_else(|| {
                Display::default()
                    .and_then(|d| d.default_seat())
                    .and_then(|s| s.pointer())
            });
            let device = match device {
                Some(d) => d,
                None => return,
            };
            let timestamp = gesture
                .current_event()
                .map(|event| event.time())
                .unwrap_or(0);

            let (x, y) = start.get();
            let surface = target.surface();
            let toplevel: gdk::Toplevel = match surface.downcast() {
                Ok(t) => t,
                Err(_) => return,
            };
            toplevel.begin_move(&device, 1, x, y, timestamp);
        });
    }
    window.add_controller(controller);
}

fn install_keys(
    window: ApplicationWindow,
    ui: Rc<RefCell<UiState>>,
    drawing_area: DrawingArea,
) {
    let controller = EventControllerKey::new();
    let close_target = window.clone();
    controller.connect_key_pressed(move |_, key, _, modifiers| {
        let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);

        if key == Key::Escape || (ctrl && key == Key::q) {
            close_target.close();
            return Propagation::Stop;
        }

        let new_scale = match key {
            k if k == Key::plus || k == Key::KP_Add => {
                Some(ui.borrow().scale * SIZE_STEP)
            }
            k if k == Key::minus || k == Key::KP_Subtract => {
                Some(ui.borrow().scale / SIZE_STEP)
            }
            _ => None,
        };

        if let Some(scale) = new_scale {
            apply_scale(&ui, &drawing_area, scale);
            Propagation::Stop
        } else {
            Propagation::Proceed
        }
    });
    window.add_controller(controller);
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// Paint one cropped sprite layer at its canvas position.
fn draw_layer(cr: &Context, layer: &Layer, alpha: f64) {
    if alpha <= 0.004 {
        return;
    }
    cr.save();
    cr.set_source_surface(&layer.surface, layer.rect.x as f64, layer.rect.y as f64);
    cr.source().set_filter(Filter::Good);
    if alpha >= 0.999 {
        cr.paint();
    } else {
        cr.paint_with_alpha(alpha);
    }
    cr.restore();
}

/// Same, but shifted — used for the sliding stick pucks.
fn draw_layer_at(cr: &Context, layer: &Layer, dx: f64, dy: f64) {
    cr.save();
    cr.set_source_surface(
        &layer.surface,
        layer.rect.x as f64 + dx,
        layer.rect.y as f64 + dy,
    );
    cr.source().set_filter(Filter::Good);
    cr.paint();
    cr.restore();
}

fn draw_controller(cr: &Context, art: &Assets, pad: &PadState, show_move_button: bool) {
    // Body first; everything else is composited on top of it.
    draw_layer(cr, &art.frame, 1.0);

    // Buttons light up from their own layer while held.
    let lit = [
        (pad.is_pressed(Button::South), &art.face[0]), // A
        (pad.is_pressed(Button::East), &art.face[1]),  // B
        (pad.is_pressed(Button::West), &art.face[2]),  // X
        (pad.is_pressed(Button::North), &art.face[3]), // Y
        (pad.is_pressed(Button::Select), &art.back),
        (pad.is_pressed(Button::Start), &art.start),
        (pad.is_pressed(Button::LeftTrigger), &art.lb),
        (pad.is_pressed(Button::RightTrigger), &art.rb),
    ];
    for (on, layer) in lit {
        if on {
            draw_layer(cr, layer, 1.0);
        }
    }

    let (up, down, left, right) = pad.dpad();
    for (on, layer) in [
        (up, &art.dpad[0]),
        (down, &art.dpad[1]),
        (left, &art.dpad[2]),
        (right, &art.dpad[3]),
    ] {
        if on {
            draw_layer(cr, layer, 1.0);
        }
    }

    // Stick pucks slide with the eased axis values.
    let (lx, ly) = pad.smooth_l;
    draw_layer_at(cr, &art.left_stick, lx * STICK_DRAW_SCALE, ly * STICK_DRAW_SCALE);
    if pad.is_pressed(Button::LeftThumb) {
        draw_layer_at(cr, &art.ls, lx * STICK_DRAW_SCALE, ly * STICK_DRAW_SCALE);
    }

    let (rx, ry) = pad.smooth_r;
    draw_layer_at(cr, &art.right_stick, rx * STICK_DRAW_SCALE, ry * STICK_DRAW_SCALE);
    if pad.is_pressed(Button::RightThumb) {
        draw_layer_at(cr, &art.rs, rx * STICK_DRAW_SCALE, ry * STICK_DRAW_SCALE);
    }

    // Trigger meters fill from the bottom up.
    draw_trigger_fill(
        cr,
        &art.lt_fill,
        pad.trigger(Axis::LeftZ, Button::LeftTrigger2) as f64,
    );
    draw_trigger_fill(
        cr,
        &art.rt_fill,
        pad.trigger(Axis::RightZ, Button::RightTrigger2) as f64,
    );

    // Guide button: cross-fade b1 -> b2 -> b3 -> b4 -> b3 -> b2 -> b1.
    let opacities = guide_opacities(glow_phase());
    for (layer, alpha) in art.guide.iter().zip(opacities) {
        draw_layer(cr, layer, alpha);
    }

    if show_move_button {
        draw_move_button(cr, art.move_button.0, art.move_button.1);
    }
}

/// The trigger meter strips are drawn at full height and revealed bottom-up,
/// which is what the original does with its source rectangle.
fn draw_trigger_fill(cr: &Context, layer: &Layer, value: f64) {
    let fill = (value.clamp(0.0, 1.0) * layer.rect.h as f64).round();
    if fill < 1.0 {
        return;
    }

    let x = layer.rect.x as f64;
    let y = layer.rect.y as f64;

    cr.save();
    cr.rectangle(x, y + layer.rect.h as f64 - fill, layer.rect.w as f64, fill);
    cr.clip();
    cr.set_source_surface(&layer.surface, x, y);
    cr.source().set_filter(Filter::Good);
    cr.paint();
    cr.restore();
}

/// Position of the guide glow inside its 3.5 s loop, in `0.0..6.0`.
fn glow_phase() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_secs_f64();
    (elapsed / GLOW_PERIOD * 6.0) % 6.0
}

/// Opacities of the four guide glow frames, following the original's
/// `GlowingGuideButton.Draw` cross-fade exactly.
fn guide_opacities(phase: f64) -> [f64; 4] {
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    if phase < 1.0 {
        [lerp(1.0, 0.0, phase), lerp(0.0, 1.0, phase), 0.0, 0.0]
    } else if phase < 2.0 {
        let t = phase - 1.0;
        [0.0, lerp(1.0, 0.0, t), lerp(0.0, 1.0, t), 0.0]
    } else if phase < 3.0 {
        let t = phase - 2.0;
        [0.0, 0.0, lerp(1.0, 0.0, t), lerp(0.0, 1.0, t)]
    } else if phase < 4.0 {
        let t = phase - 3.0;
        [0.0, 0.0, lerp(0.0, 1.0, t), lerp(1.0, 0.0, t)]
    } else if phase < 5.0 {
        let t = phase - 4.0;
        [0.0, lerp(0.0, 1.0, t), lerp(1.0, 0.0, t), 0.0]
    } else {
        let t = phase - 5.0;
        [lerp(0.0, 1.0, t), lerp(1.0, 0.0, t), 0.0, 0.0]
    }
}

/// Paint the current path with a dual halo: a soft dark shadow first (so the
/// line is outlined against a light wallpaper) and a white glow on top of it
/// (so it pops against a dark one), then the line itself.
fn paint(cr: &Context, colour: (f64, f64, f64), width: f64) {
    paint_a(cr, colour, 1.0, width);
}

fn paint_a(cr: &Context, colour: (f64, f64, f64), alpha: f64, width: f64) {
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.3);
    cr.set_line_width(width + 4.0);
    let _ = cr.stroke_preserve();

    cr.set_source_rgba(1.0, 1.0, 1.0, 0.45);
    cr.set_line_width(width + 2.0);
    let _ = cr.stroke_preserve();

    cr.set_source_rgba(colour.0, colour.1, colour.2, alpha);
    cr.set_line_width(width);
    let _ = cr.stroke();
}

fn fill(cr: &Context, colour: (f64, f64, f64)) {
    cr.set_source_rgb(colour.0, colour.1, colour.2);
}

fn fill_a(cr: &Context, colour: (f64, f64, f64), alpha: f64) {
    cr.set_source_rgba(colour.0, colour.1, colour.2, alpha);
}

/// The mini "move window" button, parked in the margin above the controller.
fn draw_move_button(cr: &Context, cx: f64, cy: f64) {
    const R: f64 = 16.0;

    cr.new_path();
    cr.arc(cx, cy, R, 0.0, TAU);
    fill_a(cr, hi(), 0.35);
    cr.fill_preserve();
    paint(cr, shell(), 2.8);

    cr.new_path();
    cr.arc(cx, cy, 4.0, 0.0, TAU);
    fill(cr, shell());
    cr.fill();

    cr.new_path();
    cr.move_to(cx, cy - 7.0);
    cr.line_to(cx, cy - 12.0);
    cr.move_to(cx, cy + 7.0);
    cr.line_to(cx, cy + 12.0);
    cr.move_to(cx - 7.0, cy);
    cr.line_to(cx - 12.0, cy);
    cr.move_to(cx + 7.0, cy);
    cr.line_to(cx + 12.0, cy);
    paint(cr, shell(), 2.2);
}

// ---------------------------------------------------------------------------
// EWMH "always on top"
// ---------------------------------------------------------------------------

/// GTK4 dropped `gtk_window_set_keep_above()`, and Wayland has no equivalent
/// protocol, so always-on-top is requested through EWMH on the X11 surface.
mod window_hints {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask,
    };

    fn intern<C: Connection>(conn: &C, name: &[u8]) -> Option<u32> {
        conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
    }

    pub fn apply() {
        let (conn, screen_num) = match x11rb::connect(None) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("xbox360_overlay: cannot reach X server for window hints: {err}");
                return;
            }
        };

        let setup = conn.setup();
        let root = match setup.roots.get(screen_num) {
            Some(s) => s.root,
            None => return,
        };

        let pid_atom = match intern(&conn, b"_NET_WM_PID") {
            Some(a) => a,
            None => return diag("no _NET_WM_PID atom"),
        };
        let client_list = match intern(&conn, b"_NET_CLIENT_LIST") {
            Some(a) => a,
            None => return diag("no _NET_CLIENT_LIST atom"),
        };
        let wm_state = match intern(&conn, b"_NET_WM_STATE") {
            Some(a) => a,
            None => return diag("no _NET_WM_STATE atom"),
        };
        let above = match intern(&conn, b"_NET_WM_STATE_ABOVE") {
            Some(a) => a,
            None => return diag("no _NET_WM_STATE_ABOVE atom"),
        };
        let skip_taskbar = intern(&conn, b"_NET_WM_STATE_SKIP_TASKBAR");
        let skip_pager = intern(&conn, b"_NET_WM_STATE_SKIP_PAGER");

        let my_pid = std::process::id();

        // Find the top level window that belongs to this process.
        let reply = match conn
            .get_property(false, root, client_list, AtomEnum::WINDOW, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(r) => r,
            None => return diag("cannot read _NET_CLIENT_LIST"),
        };
        let windows: Vec<u32> = reply.value32().map(|v| v.collect()).unwrap_or_default();
        if windows.is_empty() {
            return diag("_NET_CLIENT_LIST is empty");
        }

        let mut target = None;
        for &window in &windows {
            let pid = conn
                .get_property(false, window, pid_atom, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()));
            if pid == Some(my_pid) {
                target = Some(window);
                break;
            }
        }
        let window = match target {
            Some(w) => w,
            None => {
                return diag(&format!(
                    "no window with pid {} in {} candidates",
                    my_pid,
                    windows.len()
                ))
            }
        };

        // Skip if the compositor already reports the state.
        if let Some(reply) = conn
            .get_property(false, window, wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            let current: Vec<u32> = reply.value32().map(|v| v.collect()).unwrap_or_default();
            if current.contains(&above) {
                return;
            }
        }

        let mut properties = vec![above];
        if let Some(a) = skip_taskbar {
            properties.push(a);
        }
        if let Some(a) = skip_pager {
            properties.push(a);
        }

        let mut data = [0u32; 5];
        data[0] = 1; // _NET_WM_STATE_ADD
        for (i, atom) in properties.iter().take(2).enumerate() {
            data[1 + i] = *atom;
        }
        data[3] = 1; // source indication: application

        let event = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window,
            type_: wm_state,
            data: ClientMessageData::from(data),
        };

        match conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        ) {
            Ok(cookie) => match cookie.check() {
                Ok(()) => {}
                Err(err) => diag(&format!("send_event reply error: {err}")),
            },
            Err(err) => diag(&format!("send_event failed: {err}")),
        }
        let _ = conn.flush();
    }

    fn diag(msg: &str) {
        eprintln!("xbox360_overlay: [ewmh] {msg}");
    }
}
