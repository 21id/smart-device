//! 21ID room terminal. One Slint platform for device and host:
//! device = board::touch()/board::draw(); host = scripted touch + PNG screenshots (no window).

slint::include_modules!();

#[cfg(target_os = "espidf")]
mod board;
mod controller;
mod flow;
mod network;
// Card sign-in has no route in the terminal protocol yet: the reader code is kept and tested.
#[cfg(test)]
mod nfc;
mod settings;
mod strings;
mod view;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType, Rgb565Pixel};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter};
use slint::{PhysicalSize, PlatformError};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const W: usize = 480;
const H: usize = 480;

type Job = Box<dyn FnOnce() + Send>;
static QUEUE: Mutex<Vec<Job>> = Mutex::new(Vec::new());
static QUIT: AtomicBool = AtomicBool::new(false);

struct Proxy;

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        QUIT.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Job) -> Result<(), slint::EventLoopError> {
        QUEUE
            .lock()
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)?
            .push(event);
        Ok(())
    }
}

struct Device {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
    io: std::cell::RefCell<io::Io>,
}

impl Platform for Device {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let mut io = self.io.borrow_mut();
        let mut fb = vec![Rgb565Pixel(0); W * H];
        QUIT.store(false, Ordering::SeqCst);
        while !QUIT.load(Ordering::SeqCst) {
            slint::platform::update_timers_and_animations();
            let jobs = std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|p| p.into_inner()));
            for j in jobs {
                j();
            }
            io.input(&self.window);
            self.window.draw_if_needed(|r| {
                r.render(&mut fb, W);
                io.present(&fb);
            });
            io.after_frame(&fb);
            let nap = if self.window.has_active_animations() {
                Duration::from_millis(8)
            } else {
                slint::platform::duration_until_next_timer_update()
                    .unwrap_or(Duration::from_millis(10))
                    .min(Duration::from_millis(10))
            };
            std::thread::sleep(nap);
        }
        Ok(())
    }
}

fn install(io: io::Io) -> Result<(), String> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    window.set_size(PhysicalSize::new(W as u32, H as u32));
    slint::platform::set_platform(Box::new(Device {
        window,
        start: Instant::now(),
        io: io.into(),
    }))
    .map_err(|e| e.to_string())
}

fn run() -> Result<(), String> {
    #[cfg(target_os = "espidf")]
    {
        esp_idf_svc::sys::link_patches();
        esp_idf_svc::log::EspLogger::initialize_default();
        network::heap("boot");
        // Wi-Fi first: its tasks/buffers need internal RAM that the RGB DMA bounce buffers would fragment.
        // A failure here is not fatal: the UI runs and shows the network as unavailable.
        match network::init() {
            Ok(()) => network::heap("wifi started"),
            Err(e) => {
                println!("status network: unavailable: {e}");
                network::heap("wifi failed");
            }
        }
        board::init()?;
        network::heap("board ready");
    }
    // A blank or partial configuration is not fatal: the UI still starts so settings can fix it.
    #[cfg(not(target_os = "espidf"))]
    if let Err(e) = network::init() {
        eprintln!("network unavailable: {e}");
    }
    install(io::Io::new()?)?;
    controller::run()
}

fn main() {
    if let Err(e) = run() {
        eprintln!("fatal: {e}");
        #[cfg(target_os = "espidf")]
        {
            std::thread::sleep(Duration::from_secs(5));
            unsafe { esp_idf_svc::sys::esp_restart() };
        }
        #[cfg(not(target_os = "espidf"))]
        std::process::exit(1);
    }
}

#[cfg(target_os = "espidf")]
mod io {
    use super::*;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::LogicalPosition;

    pub struct Io {
        down: bool,
        last: (i32, i32),
    }

    impl Io {
        pub fn new() -> Result<Self, String> {
            Ok(Io {
                down: false,
                last: (0, 0),
            })
        }

        pub fn input(&mut self, w: &MinimalSoftwareWindow) {
            let pos = |(x, y): (i32, i32)| LogicalPosition::new(x as f32, y as f32);
            match crate::board::touch() {
                Some(p) if !self.down => {
                    crate::controller::TOUCHED.store(true, Ordering::Relaxed);
                    self.down = true;
                    self.last = p;
                    w.dispatch_event(WindowEvent::PointerPressed {
                        position: pos(p),
                        button: PointerEventButton::Left,
                    });
                }
                Some(p) => {
                    self.last = p;
                    w.dispatch_event(WindowEvent::PointerMoved { position: pos(p) });
                }
                None if self.down => {
                    self.down = false;
                    w.dispatch_event(WindowEvent::PointerReleased {
                        position: pos(self.last),
                        button: PointerEventButton::Left,
                    });
                    w.dispatch_event(WindowEvent::PointerExited);
                }
                None => {}
            }
        }

        pub fn present(&mut self, fb: &[Rgb565Pixel]) {
            crate::board::draw(fb);
        }

        pub fn after_frame(&mut self, _fb: &[Rgb565Pixel]) {}
    }
}

#[cfg(not(target_os = "espidf"))]
mod io {
    //! Host: `smart-terminal --script FILE | --shot OUT.png`. Env SMART_API_URL (http://localhost:PORT)
    //! and optionally SMART_DEVICE_TOKEN configure the server. Script lines (`#` comments):
    //!   wait MS | tap X Y | drag X1 Y1 X2 Y2 | shot OUT.png | quit
    use super::*;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::LogicalPosition;
    use std::collections::VecDeque;
    use std::path::PathBuf;

    enum Step {
        Wait(u64),
        Press(f32, f32),
        Move(f32, f32),
        Release(f32, f32),
        Shot(PathBuf),
        Quit,
    }

    pub struct Io {
        steps: VecDeque<Step>,
        resume: Instant,
        shot: Option<PathBuf>,
    }

    const USAGE: &str = "usage: smart-terminal --script FILE | --shot OUT.png\n\
        script: wait MS | tap X Y | drag X1 Y1 X2 Y2 | shot OUT.png | quit\n\
        env: SMART_API_URL=http://localhost:PORT [SMART_DEVICE_TOKEN=<token>] [SMART_LANG=en|ru|uz|uz_new|tg]";

    fn parse(text: &str) -> Result<VecDeque<Step>, String> {
        let mut out = VecDeque::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let t: Vec<&str> = line.split_whitespace().collect();
            let num = |i: usize| -> Result<f32, String> {
                t.get(i)
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| format!("line {}: bad number", n + 1))
            };
            match t[0] {
                "wait" => out.push_back(Step::Wait(num(1)? as u64)),
                "tap" => {
                    let (x, y) = (num(1)?, num(2)?);
                    out.extend([
                        Step::Press(x, y),
                        Step::Wait(60),
                        Step::Release(x, y),
                        Step::Wait(150),
                    ]);
                }
                "drag" => {
                    let (x1, y1, x2, y2) = (num(1)?, num(2)?, num(3)?, num(4)?);
                    out.push_back(Step::Press(x1, y1));
                    for i in 1..=8 {
                        let f = i as f32 / 8.0;
                        out.extend([
                            Step::Wait(20),
                            Step::Move(x1 + (x2 - x1) * f, y1 + (y2 - y1) * f),
                        ]);
                    }
                    out.extend([Step::Release(x2, y2), Step::Wait(150)]);
                }
                "shot" => out.push_back(Step::Shot(t.get(1).ok_or("shot needs a path")?.into())),
                "quit" => out.push_back(Step::Quit),
                c => return Err(format!("line {}: unknown command {c}", n + 1)),
            }
        }
        out.push_back(Step::Quit);
        Ok(out)
    }

    impl Io {
        pub fn new() -> Result<Self, String> {
            let args: Vec<String> = std::env::args().skip(1).collect();
            let steps = match args
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["--script", f] => {
                    parse(&std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?)?
                }
                ["--shot", f] => parse(&format!("wait 1500\nshot {f}"))?,
                _ => return Err(USAGE.into()),
            };
            Ok(Io {
                steps,
                resume: Instant::now(),
                shot: None,
            })
        }

        pub fn input(&mut self, w: &MinimalSoftwareWindow) {
            let pos = |x, y| LogicalPosition::new(x, y);
            while self.shot.is_none() && Instant::now() >= self.resume {
                match self.steps.pop_front() {
                    Some(Step::Wait(ms)) => {
                        self.resume = Instant::now() + Duration::from_millis(ms)
                    }
                    Some(Step::Press(x, y)) => {
                        crate::controller::TOUCHED.store(true, Ordering::Relaxed);
                        w.dispatch_event(WindowEvent::PointerPressed {
                            position: pos(x, y),
                            button: PointerEventButton::Left,
                        })
                    }
                    Some(Step::Move(x, y)) => w.dispatch_event(WindowEvent::PointerMoved {
                        position: pos(x, y),
                    }),
                    Some(Step::Release(x, y)) => {
                        w.dispatch_event(WindowEvent::PointerReleased {
                            position: pos(x, y),
                            button: PointerEventButton::Left,
                        });
                        w.dispatch_event(WindowEvent::PointerExited);
                    }
                    Some(Step::Shot(p)) => self.shot = Some(p),
                    Some(Step::Quit) | None => {
                        QUIT.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            }
        }

        pub fn present(&mut self, _fb: &[Rgb565Pixel]) {}

        pub fn after_frame(&mut self, fb: &[Rgb565Pixel]) {
            if let Some(p) = self.shot.take() {
                match write_png(&p, fb) {
                    Ok(()) => eprintln!("screenshot {}", p.display()),
                    Err(e) => {
                        eprintln!("screenshot failed: {e}");
                        QUIT.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    // Uncompressed (stored-block) PNG: no dependency, ~690 KB per shot.
    fn crc32(parts: &[&[u8]]) -> u32 {
        let mut c = !0u32;
        for p in parts {
            for &b in *p {
                c ^= b as u32;
                for _ in 0..8 {
                    c = (c >> 1) ^ if c & 1 != 0 { 0xEDB8_8320 } else { 0 };
                }
            }
        }
        !c
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
    }

    pub fn write_png(path: &std::path::Path, fb: &[Rgb565Pixel]) -> Result<(), String> {
        let mut raw = Vec::with_capacity(H * (W * 3 + 1));
        for row in fb.chunks(W) {
            raw.push(0);
            for p in row {
                let v = p.0;
                let (r, g, b) = ((v >> 11) as u8 & 31, (v >> 5) as u8 & 63, v as u8 & 31);
                raw.extend_from_slice(&[r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2]);
            }
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
        let mut z = vec![0x78, 0x01];
        let blocks = raw.chunks(65535).collect::<Vec<_>>();
        for (i, blk) in blocks.iter().enumerate() {
            z.push((i + 1 == blocks.len()) as u8);
            z.extend_from_slice(&(blk.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(blk.len() as u16)).to_le_bytes());
            z.extend_from_slice(blk);
        }
        z.extend_from_slice(&(b << 16 | a).to_be_bytes());
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&(W as u32).to_be_bytes());
        ihdr.extend_from_slice(&(H as u32).to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &z);
        chunk(&mut png, b"IEND", &[]);
        std::fs::write(path, png).map_err(|e| format!("{}: {e}", path.display()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn script_parse_and_crc() {
            let s = parse("tap 10 20\n# c\nwait 5\nshot a.png").unwrap();
            assert_eq!(s.len(), 4 + 1 + 1 + 1);
            assert!(parse("tap x y").is_err() && parse("fly").is_err());
            assert_eq!(crc32(&[b"IEND"]), 0xAE42_6082);
        }
    }
}
