//! Glue between the flow and Slint: a worker thread owns the flow and all I/O, the Slint thread
//! forwards taps and draws `Screen` snapshots.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::flow::{Answer, Backend, Flow, Mode, Picture, Screen};
use crate::view::{Card, Kind, Surface, Tone};

/// Set by the platform on every touch; the flow reports it to 21ID so a reader is not signed out.
pub static TOUCHED: AtomicBool = AtomicBool::new(false);

enum Cmd {
    Tap(usize),
    Home,
    SignOut,
    Stay,
    Retry,
}

struct Device;

impl Backend for Device {
    fn request(&mut self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<Answer, String> {
        crate::network::request(method, path, headers, body)
    }
    fn token(&mut self) -> Option<String> {
        crate::settings::token()
    }
    fn set_token(&mut self, token: Option<&str>) -> Result<(), String> {
        crate::settings::set_token(token)
    }
}

type Slot = Arc<Mutex<Option<Screen>>>;

fn worker(rx: mpsc::Receiver<Cmd>, slot: Slot, pending: Arc<AtomicUsize>, lang: String) {
    let mut flow = Flow::new(Device, &lang);
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut last: Option<Screen> = None;
    loop {
        flow.tick(now());
        let screen = flow.screen(now());
        if last.as_ref() != Some(&screen) {
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(screen.clone());
            last = Some(screen);
        }
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(cmd) => {
                match cmd {
                    Cmd::Tap(i) => flow.tap(i, now()),
                    Cmd::Home => flow.home(now()),
                    Cmd::SignOut => flow.signout(now()),
                    Cmd::Stay => flow.touched(now()),
                    Cmd::Retry => flow.retry(now()),
                }
                pending.fetch_sub(1, Ordering::SeqCst);
                // The touch that made this command is already counted by it.
                TOUCHED.store(false, Ordering::Relaxed);
            }
            Err(RecvTimeoutError::Timeout) => {
                if TOUCHED.swap(false, Ordering::Relaxed) {
                    flow.touched(now());
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn picture(p: &Picture) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(p.width, p.height);
    for (to, from) in buffer.make_mut_slice().iter_mut().zip(p.pixels.chunks_exact(2)) {
        let v = u16::from_le_bytes([from[0], from[1]]);
        let (r, g, b) = ((v >> 11) as u8 & 31, (v >> 5) as u8 & 63, v as u8 & 31);
        *to = Rgb8Pixel { r: r << 3 | r >> 2, g: g << 2 | g >> 4, b: b << 3 | b >> 2 };
    }
    Image::from_rgb8(buffer)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn surface(s: Surface) -> i32 {
    match s {
        Surface::None => 0,
        Surface::Emphasis => 1,
        Surface::Accent => 2,
        Surface::Good => 3,
        Surface::Warning => 4,
        Surface::Attention => 5,
    }
}

fn blocks(card: &Card, pictures: &std::collections::BTreeMap<String, Picture>) -> ModelRc<crate::BlockItem> {
    let value = |id: &str| card.inputs.get(id).map_or("", String::as_str);
    let leaf = |l: &crate::view::Leaf| {
        let mut item = crate::LeafItem {
            kind: l.kind as i32,
            text: l.text.as_str().into(),
            extra: l.extra.as_str().into(),
            size: l.size,
            bold: l.bold,
            tone: match l.tone {
                Tone::Plain => 0,
                Tone::Subtle => 1,
                Tone::Accent => 2,
                Tone::Good => 3,
                Tone::Warning => 4,
                Tone::Attention => 5,
            },
            align: l.align,
            lines: l.lines,
            gap: l.gap,
            separator: l.separator,
            style: match l.style {
                "positive" => 1,
                "destructive" => 2,
                "person" => 3,
                _ => 0,
            },
            tap: l.tap,
            tap2: l.tap2,
            ..Default::default()
        };
        match l.kind {
            Kind::Choice => item.selected = value(&l.extra).split(',').any(|v| v == l.value),
            Kind::Toggle => item.selected = value(&l.extra) == "true",
            Kind::Stepper => item.extra = value(&l.extra).into(),
            Kind::Image => match pictures.get(&l.extra) {
                Some(p) => {
                    // As wide as asked, never taller than fits under a title.
                    let wanted = if l.size == 0 { p.width as i32 } else { l.size };
                    let width = wanted.min(448).min(248 * p.width as i32 / p.height.max(1) as i32);
                    item.img = picture(p);
                    item.img_w = width;
                    item.img_h = width * p.height as i32 / p.width.max(1) as i32;
                    // Codes are enlarged without smoothing.
                    item.selected = l.text == "QR";
                }
                None => item.kind = Kind::Text as i32,
            },
            _ => {}
        }
        item
    };
    model(
        card.blocks
            .iter()
            .map(|b| crate::BlockItem {
                surface: surface(b.surface),
                tap: b.tap,
                gap: b.gap,
                separator: b.separator,
                cells: model(b.cells.iter().map(|c| crate::CellItem { weight: c.weight, valign: c.valign, surface: surface(c.surface), tap: c.tap, leaves: model(c.leaves.iter().map(leaf).collect()) }).collect()),
            })
            .collect(),
    )
}

fn accent(card: &Card) -> (slint::Color, slint::Color) {
    let rgb = |v: u32| slint::Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8);
    let (dark, light) = match card.accent.as_str() {
        "green" => (0x5ee08c, 0x106b37),
        "orange" => (0xffb25c, 0x9a4d00),
        "red" => (0xff9cac, 0x8f1f33),
        "neutral" => (0xf5f6f5, 0x171a19),
        _ => (0x0c8ce9, 0x0a6fbd),
    };
    if card.light {
        (rgb(light), rgb(0xffffff))
    } else {
        (rgb(dark), rgb(0x071523))
    }
}

fn draw(ui: &crate::Terminal, screen: Screen, shown: &mut Option<Screen>) {
    let changed = shown.as_ref().is_none_or(|old| old.card != screen.card || old.pictures != screen.pictures);
    if changed {
        ui.set_blocks(blocks(&screen.card, &screen.pictures));
        let (color, ink) = accent(&screen.card);
        ui.global::<crate::Theme>().set_accent(color);
        ui.global::<crate::Theme>().set_accent_ink(ink);
        ui.global::<crate::Theme>().set_light(screen.card.light);
        ui.set_centred(screen.card.centred);
    }
    ui.set_mode(
        match screen.mode {
            Mode::Starting => "starting",
            Mode::Pairing => "pairing",
            Mode::View => "view",
            Mode::Offline => "offline",
            Mode::Blocked => "blocked",
            Mode::Broken => "broken",
        }
        .into(),
    );
    ui.set_page_title(SharedString::from(screen.title.as_str()));
    ui.set_page_subtitle(screen.subtitle.as_str().into());
    ui.set_clock(screen.clock.as_str().into());
    ui.set_code(screen.code.as_str().into());
    ui.set_toast(screen.toast.as_str().into());
    ui.set_signed_in(screen.signed_in);
    ui.set_warning(screen.warning.map_or(-1, |s| s as i32));
    if shown.as_ref().is_some_and(|old| old.page != screen.page) {
        ui.invoke_scroll_top();
    }
    *shown = Some(screen);
    debug_assert!(ui.get_blocks().row_count() < 1000);
}

pub fn run() -> Result<(), String> {
    let ui = crate::Terminal::new().map_err(|e| e.to_string())?;
    crate::settings::install(&ui);
    let lang = crate::settings::lang();
    let w = crate::strings::words(&lang);
    ui.set_words(crate::Words {
        starting: w.starting.into(),
        pair_title: w.pair_title.into(),
        pair_help: w.pair_help.into(),
        offline: w.offline.into(),
        offline_help: w.offline_help.into(),
        blocked: w.blocked.into(),
        broken: w.broken.into(),
        retry: w.retry.into(),
        still: w.still.into(),
        ends: w.ends.into(),
        stay: w.stay.into(),
        signout: w.signout.into(),
    });
    let (tx, rx) = mpsc::channel();
    let pending = Arc::new(AtomicUsize::new(0));
    let send = {
        let pending = pending.clone();
        Arc::new(move |cmd: Cmd| {
            pending.fetch_add(1, Ordering::SeqCst);
            if tx.send(cmd).is_err() {
                pending.fetch_sub(1, Ordering::SeqCst);
            }
        })
    };
    let s = send.clone();
    ui.on_tap(move |i| {
        if i >= 0 {
            s(Cmd::Tap(i as usize));
        }
    });
    let s = send.clone();
    ui.on_home(move || s(Cmd::Home));
    let s = send.clone();
    ui.on_sign_out(move || s(Cmd::SignOut));
    let s = send.clone();
    ui.on_stay(move || s(Cmd::Stay));
    let s = send.clone();
    ui.on_retry(move || s(Cmd::Retry));

    let slot: Slot = Arc::new(Mutex::new(None));
    let wslot = slot.clone();
    let wpending = pending.clone();
    std::thread::Builder::new()
        .name("flow".into())
        .stack_size(32 * 1024)
        .spawn(move || worker(rx, wslot, wpending, lang))
        .map_err(|e| e.to_string())?;
    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    let mut shown = None;
    let mut busy_since: Option<Instant> = None;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(30), move || {
        let screen = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(ui) = weak.upgrade() else { return };
        if let Some(screen) = screen {
            draw(&ui, screen, &mut shown);
        }
        // A spinner only when an answer is slow enough to be noticed.
        busy_since = (pending.load(Ordering::SeqCst) > 0).then(|| busy_since.unwrap_or_else(Instant::now));
        ui.set_waiting(busy_since.is_some_and(|t| t.elapsed() > Duration::from_millis(250)));
    });
    let r = ui.run().map_err(|e| e.to_string());
    drop(timer);
    r
}
