//! Standalone on-device settings: first-boot PIN, Wi-Fi, API key, backend URL and paired cameras.
//!
//! Persistence: ESP = NVS namespace "smart" (same keys as `network`: ssid, pass, url, token, plus
//! "pin", "pin_fails", "cams"); host = a JSON file ($SMART_SETTINGS_FILE, default in the temp dir).
//! Every write is read back before success is reported, and Wi-Fi/key/backend changes restart the
//! device only after that. The PIN is stored as salted PBKDF2-HMAC-SHA256; failed attempts are counted
//! in storage *before* the check so a power cut cannot buy free guesses. Secrets are never logged.

use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const NS: &str = "smart";
const AUTO_LOCK: Duration = Duration::from_secs(180);
const PBKDF2_ROUNDS: u32 = 6000;
const MAX_CAMERAS: usize = 8;
const FREE_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------- storage

trait Store {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn remove(&self, key: &str) -> Result<(), String>;
}

/// Write and confirm by reading back.
fn put(s: &dyn Store, key: &str, value: &str) -> Result<(), String> {
    s.set(key, value)?;
    match s.get(key)? {
        Some(v) if v == value => Ok(()),
        _ => Err("could not save settings".into()),
    }
}

#[cfg(target_os = "espidf")]
mod nvs {
    use super::{Store, NS};
    use esp_idf_svc::sys;
    use std::ffi::{c_char, CString};

    pub struct Nvs;

    struct Handle(sys::nvs_handle_t);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: handle came from a successful nvs_open and is closed once.
            unsafe { sys::nvs_close(self.0) };
        }
    }

    fn open() -> Result<Handle, String> {
        let ns = CString::new(NS).unwrap();
        let mut h: sys::nvs_handle_t = 0;
        // SAFETY: ns is NUL-terminated; h is a valid out pointer. NVS is initialised by network::init.
        let rc = unsafe { sys::nvs_open(ns.as_ptr(), sys::nvs_open_mode_t_NVS_READWRITE, &mut h) };
        if rc != 0 {
            return Err(format!("storage unavailable ({rc})"));
        }
        Ok(Handle(h))
    }

    fn key(k: &str) -> Result<CString, String> {
        CString::new(k).map_err(|_| "bad key".to_string())
    }

    impl Store for Nvs {
        fn get(&self, k: &str) -> Result<Option<String>, String> {
            let h = open()?;
            let k = key(k)?;
            let mut len: usize = 0;
            // SAFETY: a null buffer asks NVS for the required length only.
            let rc = unsafe { sys::nvs_get_str(h.0, k.as_ptr(), std::ptr::null_mut(), &mut len) };
            if rc == sys::ESP_ERR_NVS_NOT_FOUND as i32 {
                return Ok(None);
            }
            if rc != 0 {
                return Err(format!("storage read failed ({rc})"));
            }
            let mut buf = vec![0u8; len];
            // SAFETY: buf holds `len` bytes as reported by NVS.
            let rc = unsafe {
                sys::nvs_get_str(h.0, k.as_ptr(), buf.as_mut_ptr() as *mut c_char, &mut len)
            };
            if rc != 0 {
                return Err(format!("storage read failed ({rc})"));
            }
            while buf.last() == Some(&0) {
                buf.pop();
            }
            String::from_utf8(buf)
                .map(Some)
                .map_err(|_| "corrupt setting".to_string())
        }

        fn set(&self, k: &str, v: &str) -> Result<(), String> {
            let h = open()?;
            let (k, v) = (
                key(k)?,
                CString::new(v).map_err(|_| "bad value".to_string())?,
            );
            // SAFETY: both are valid NUL-terminated strings.
            let rc = unsafe { sys::nvs_set_str(h.0, k.as_ptr(), v.as_ptr()) };
            if rc != 0 {
                return Err(format!("storage write failed ({rc})"));
            }
            // SAFETY: valid open handle.
            let rc = unsafe { sys::nvs_commit(h.0) };
            if rc != 0 {
                return Err(format!("storage commit failed ({rc})"));
            }
            Ok(())
        }

        fn remove(&self, k: &str) -> Result<(), String> {
            let h = open()?;
            let k = key(k)?;
            // SAFETY: valid handle and key.
            let rc = unsafe { sys::nvs_erase_key(h.0, k.as_ptr()) };
            if rc != 0 && rc != sys::ESP_ERR_NVS_NOT_FOUND as i32 {
                return Err(format!("storage erase failed ({rc})"));
            }
            // SAFETY: valid open handle.
            let rc = unsafe { sys::nvs_commit(h.0) };
            if rc != 0 {
                return Err(format!("storage commit failed ({rc})"));
            }
            Ok(())
        }
    }
}

#[cfg(not(target_os = "espidf"))]
mod file {
    use super::Store;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub struct FileStore(pub PathBuf);

    impl FileStore {
        pub fn default_path() -> PathBuf {
            match std::env::var_os("SMART_SETTINGS_FILE") {
                Some(p) if !p.is_empty() => PathBuf::from(p),
                _ => std::env::temp_dir().join("smart-terminal-settings.json"),
            }
        }

        fn load(&self) -> Result<BTreeMap<String, String>, String> {
            match std::fs::read(&self.0) {
                Ok(b) => {
                    serde_json::from_slice(&b).map_err(|_| "corrupt settings file".to_string())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
                Err(e) => Err(format!("settings read failed: {}", e.kind())),
            }
        }

        fn save(&self, m: &BTreeMap<String, String>) -> Result<(), String> {
            use std::io::Write;
            let tmp = self.0.with_extension("tmp");
            let data = serde_json::to_vec(m).map_err(|e| e.to_string())?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&tmp)
                .map_err(|e| format!("settings write failed: {}", e.kind()))?;
            f.write_all(&data)
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("settings write failed: {}", e.kind()))?;
            std::fs::rename(&tmp, &self.0)
                .map_err(|e| format!("settings write failed: {}", e.kind()))
        }
    }

    impl Store for FileStore {
        fn get(&self, k: &str) -> Result<Option<String>, String> {
            Ok(self.load()?.remove(k))
        }
        fn set(&self, k: &str, v: &str) -> Result<(), String> {
            let mut m = self.load()?;
            m.insert(k.to_string(), v.to_string());
            self.save(&m)
        }
        fn remove(&self, k: &str) -> Result<(), String> {
            let mut m = self.load()?;
            if m.remove(k).is_some() {
                self.save(&m)?;
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "espidf")]
fn platform_store() -> impl Store {
    nvs::Nvs
}
#[cfg(not(target_os = "espidf"))]
fn platform_store() -> impl Store {
    file::FileStore(file::FileStore::default_path())
}

// ---------------------------------------------------------------- crypto

fn random(buf: &mut [u8]) -> Result<(), String> {
    #[cfg(target_os = "espidf")]
    {
        // SAFETY: fills exactly buf.len() writable bytes.
        unsafe { esp_idf_svc::sys::esp_fill_random(buf.as_mut_ptr() as *mut _, buf.len()) };
        Ok(())
    }
    #[cfg(not(target_os = "espidf"))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .map_err(|_| "no random source".to_string())
    }
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(Sha256::digest(key).as_slice());
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    for p in parts {
        inner.update(p);
    }
    let ih = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(ih.as_slice());
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.finalize().as_slice());
    out
}

/// PBKDF2-HMAC-SHA256, single 32-byte block.
fn kdf(pin: &[u8], salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut u = hmac(pin, &[salt, &1u32.to_be_bytes()]);
    let mut t = u;
    for _ in 1..rounds {
        u = hmac(pin, &[&u]);
        for (a, b) in t.iter_mut().zip(u) {
            *a ^= b;
        }
    }
    t
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// "rounds$salt$hash" (hex), one key so it is written atomically.
fn make_pin_record(pin: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    random(&mut salt)?;
    Ok(format!(
        "{PBKDF2_ROUNDS}${}${}",
        hex(&salt),
        hex(&kdf(pin.as_bytes(), &salt, PBKDF2_ROUNDS))
    ))
}

fn check_pin_record(record: &str, pin: &str) -> bool {
    let mut it = record.split('$');
    let (Some(r), Some(s), Some(h), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return false;
    };
    let (Ok(rounds), Some(salt), Some(want)) = (r.parse::<u32>(), unhex(s), unhex(h)) else {
        return false;
    };
    if rounds == 0 || rounds > 1_000_000 {
        return false;
    }
    ct_eq(&kdf(pin.as_bytes(), &salt, rounds), &want)
}

fn backoff(fails: u32) -> Duration {
    if fails < FREE_ATTEMPTS {
        return Duration::ZERO;
    }
    let shift = (fails - FREE_ATTEMPTS).min(7);
    Duration::from_secs((30u64 << shift).min(3600))
}

// ---------------------------------------------------------------- validation

fn valid_pin(p: &str) -> bool {
    p.len() == 6 && p.bytes().all(|b| b.is_ascii_digit())
}

fn valid_ssid(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 32 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("Wi-Fi name must be 1-32 characters".into());
    }
    Ok(())
}

fn valid_wifi_pass(p: &str) -> Result<(), String> {
    if p.is_empty() {
        return Ok(()); // open network
    }
    if !(8..=63).contains(&p.len()) || p.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err("Wi-Fi password must be 8-63 characters".into());
    }
    Ok(())
}

fn valid_token(t: &str) -> Result<(), String> {
    if !(8..=255).contains(&t.len()) || t.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return Err("API key must be 8-255 visible characters".into());
    }
    Ok(())
}

/// https://host[:port][/path]; no credentials, query or fragment. Returns it without a trailing slash.
fn clean_backend(u: &str) -> Result<String, String> {
    let bad = || "Backend must be https://host[:port][/path]".to_string();
    let u = u.trim().trim_end_matches('/');
    let rest = u.strip_prefix("https://").ok_or_else(bad)?;
    if u.len() > 255 {
        return Err(bad());
    }
    let (auth, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (auth, None),
    };
    if let Some(p) = port {
        if p.is_empty()
            || p.len() > 5
            || !p.bytes().all(|b| b.is_ascii_digit())
            || !matches!(p.parse::<u32>(), Ok(1..=65535))
        {
            return Err(bad());
        }
    }
    let host_ok = !host.is_empty()
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let path_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._~-".contains(&b));
    if !host_ok || !path_ok {
        return Err(bad());
    }
    Ok(u.to_string())
}

#[derive(Clone, Debug, PartialEq)]
struct Cam {
    id: String,
    h: u8,
    v: u8,
}

fn valid_cam_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn percent(s: &str) -> Result<u8, String> {
    match s.trim().parse::<u8>() {
        Ok(n @ 10..=100) => Ok(n),
        _ => Err("Camera horizontal/vertical must be 10-100".into()),
    }
}

fn parse_cams(s: &str) -> Vec<Cam> {
    s.split(',')
        .filter_map(|e| {
            let mut p = e.split(':');
            let (id, h, v) = (p.next()?, p.next()?, p.next()?);
            if p.next().is_some() || !valid_cam_id(id) {
                return None;
            }
            Some(Cam {
                id: id.to_string(),
                h: percent(h).ok()?,
                v: percent(v).ok()?,
            })
        })
        .take(MAX_CAMERAS)
        .collect()
}

fn join_cams(c: &[Cam]) -> String {
    c.iter()
        .map(|c| format!("{}:{}:{}", c.id, c.h, c.v))
        .collect::<Vec<_>>()
        .join(",")
}

// ---------------------------------------------------------------- core

pub struct Reply {
    pub page: &'static str,
    pub message: String,
    /// Settings are saved and read back; restart so Wi-Fi/network pick them up.
    pub restart: bool,
    pub close: bool,
}

fn reply(page: &'static str, message: impl Into<String>) -> Reply {
    Reply {
        page,
        message: message.into(),
        restart: false,
        close: false,
    }
}

struct Core<S: Store> {
    store: S,
    /// Last interaction while the overlay is open.
    active: Option<Instant>,
    authed: bool,
    fails: u32,
    locked_until: Instant,
}

impl<S: Store> Core<S> {
    fn new(store: S, now: Instant) -> Self {
        // A reboot restarts the wait but never clears the count.
        let fails = store
            .get("pin_fails")
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Core {
            store,
            active: None,
            authed: false,
            fails,
            locked_until: now + backoff(fails),
        }
    }

    fn has_pin(&self) -> bool {
        matches!(self.store.get("pin"), Ok(Some(_)))
    }

    /// Overlay opened: first boot goes to PIN creation, otherwise the public page.
    fn open(&mut self, now: Instant) -> &'static str {
        self.authed = false;
        self.active = Some(now);
        if self.has_pin() {
            "public"
        } else {
            "setup"
        }
    }

    fn close(&mut self) {
        self.authed = false;
        // Without a PIN the setup page cannot be dismissed.
        if self.has_pin() {
            self.active = None;
        }
    }

    /// True when the idle limit passed: the session is dropped and the overlay must close.
    fn tick(&mut self, now: Instant) -> bool {
        match self.active {
            Some(t) if self.has_pin() && now.duration_since(t) >= AUTO_LOCK => {
                self.close();
                true
            }
            _ => false,
        }
    }

    fn set_pin(&mut self, pin: &str, now: Instant) -> Result<(), String> {
        if self.has_pin() {
            return Err("PIN is already set".into());
        }
        if !valid_pin(pin) {
            return Err("PIN must be exactly 6 digits".into());
        }
        put(&self.store, "pin", &make_pin_record(pin)?)?;
        self.authed = true;
        self.active = Some(now);
        Ok(())
    }

    fn unlock(&mut self, pin: &str, now: Instant) -> Result<(), String> {
        let record = self.store.get("pin")?.ok_or("PIN not set")?;
        if now < self.locked_until {
            return Err(format!(
                "Too many attempts, wait {}s",
                (self.locked_until - now).as_secs() + 1
            ));
        }
        // Count the attempt durably before checking it.
        let next = self.fails + 1;
        put(&self.store, "pin_fails", &next.to_string())?;
        self.fails = next;
        if valid_pin(pin) && check_pin_record(&record, pin) {
            self.fails = 0;
            self.locked_until = now;
            self.store.remove("pin_fails")?;
            self.authed = true;
            self.active = Some(now);
            return Ok(());
        }
        self.locked_until = now + backoff(self.fails);
        if self.fails >= FREE_ATTEMPTS {
            Err(format!(
                "Wrong PIN, wait {}s",
                backoff(self.fails).as_secs()
            ))
        } else {
            Err(format!(
                "Wrong PIN ({} tries left)",
                FREE_ATTEMPTS - self.fails
            ))
        }
    }

    fn is_authed(&mut self, now: Instant) -> bool {
        if self.authed
            && self
                .active
                .is_some_and(|t| now.duration_since(t) < AUTO_LOCK)
        {
            self.active = Some(now);
            true
        } else {
            self.close();
            false
        }
    }

    fn cams(&self) -> Vec<Cam> {
        parse_cams(&self.store.get("cams").ok().flatten().unwrap_or_default())
    }

    fn apply(&mut self, op: &str, a: &str, b: &str, c: &str, now: Instant) -> Reply {
        if self.active.is_some() && op != "close" {
            // Any activity keeps a not-yet-authenticated overlay open too.
            if !self.authed {
                self.active = Some(now);
            }
        }
        match op {
            "close" | "lock" if !self.has_pin() => reply("setup", "Create a PIN to continue"),
            "close" => {
                self.close();
                Reply {
                    close: true,
                    ..reply("public", "")
                }
            }
            "lock" => {
                self.authed = false;
                reply("public", "Locked")
            }
            "pin" => match self.set_pin(a, now) {
                Ok(()) => reply("admin", "PIN saved"),
                Err(e) => reply(if self.has_pin() { "public" } else { "setup" }, e),
            },
            "unlock" => match self.unlock(a, now) {
                Ok(()) => reply("admin", ""),
                Err(e) => reply("unlock", e),
            },
            _ if !self.has_pin() => reply("setup", "Create a PIN first"),
            _ if !self.is_authed(now) => Reply {
                close: true,
                ..reply("unlock", "Locked, enter PIN")
            },
            "wifi" => match valid_ssid(a).and_then(|_| valid_wifi_pass(b)) {
                Ok(()) => self.save(&[("ssid", a), ("pass", b)], true, "Wi-Fi saved, restarting"),
                Err(e) => reply("admin", e),
            },
            "token" => match valid_token(a) {
                Ok(()) => self.save(&[("token", a)], true, "API key saved, restarting"),
                Err(e) => reply("admin", e),
            },
            "backend" => match clean_backend(a) {
                Ok(u) => self.save(&[("url", &u)], true, "Backend saved, restarting"),
                Err(e) => reply("admin", e),
            },
            "add" => {
                let parsed = if valid_cam_id(a) {
                    percent(b).and_then(|h| {
                        percent(c).map(|v| Cam {
                            id: a.to_string(),
                            h,
                            v,
                        })
                    })
                } else {
                    Err("Camera id: 1-32 letters, digits, _ . -".to_string())
                };
                let cam = match parsed {
                    Ok(c) => c,
                    Err(e) => return reply("admin", e),
                };
                let mut list = self.cams();
                match list.iter().position(|x| x.id == cam.id) {
                    Some(i) => list[i] = cam,
                    None if list.len() >= MAX_CAMERAS => {
                        return reply("admin", format!("At most {MAX_CAMERAS} cameras"))
                    }
                    None => list.push(cam),
                }
                self.save(&[("cams", &join_cams(&list))], false, "Camera saved")
            }
            "remove" => {
                let mut list = self.cams();
                let before = list.len();
                list.retain(|x| x.id != a);
                if list.len() == before {
                    return reply("admin", "No such camera");
                }
                self.save(&[("cams", &join_cams(&list))], false, "Camera removed")
            }
            _ => reply("admin", "Unknown action"),
        }
    }

    fn save(&mut self, items: &[(&str, &str)], restart: bool, ok: &str) -> Reply {
        for (k, v) in items {
            if let Err(e) = put(&self.store, k, v) {
                return reply("admin", e);
            }
        }
        Reply {
            restart,
            ..reply("admin", ok)
        }
    }

    fn get_or(&self, key: &str, fallback: Option<&str>) -> String {
        self.store
            .get(key)
            .ok()
            .flatten()
            .unwrap_or_else(|| fallback.unwrap_or("").to_string())
    }
}

// ---------------------------------------------------------------- public API

/// Paired cameras for the network layer, as `{"id","horizontal","vertical"}`.
pub fn cameras() -> Vec<serde_json::Value> {
    let raw = platform_store()
        .get("cams")
        .ok()
        .flatten()
        .unwrap_or_default();
    parse_cams(&raw)
        .into_iter()
        .map(|c| serde_json::json!({ "id": c.id, "horizontal": c.h, "vertical": c.v }))
        .collect()
}

fn qr_image(text: &str) -> slint::Image {
    use qrcode::{Color, QrCode};
    const QUIET: usize = 4;
    let Ok(code) = QrCode::new(text.as_bytes()) else {
        return slint::Image::default();
    };
    let w = code.width();
    let side = w + 2 * QUIET;
    let mut px = vec![255u8; side * side * 3];
    for (i, c) in code.to_colors().into_iter().enumerate() {
        if c == Color::Dark {
            let o = ((i / w + QUIET) * side + i % w + QUIET) * 3;
            px[o..o + 3].fill(0);
        }
    }
    let buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
        &px,
        side as u32,
        side as u32,
    );
    slint::Image::from_rgb8(buf)
}

fn refresh(ui: &crate::Terminal, core: &Core<impl Store>) {
    use slint::ComponentHandle;
    let s = ui.global::<crate::Setup>();
    s.set_version(env!("CARGO_PKG_VERSION").into());
    s.set_ssid(core.get_or("ssid", option_env!("SMART_WIFI_SSID")).into());
    s.set_backend(core.get_or("url", option_env!("SMART_API_URL")).into());
    s.set_cameras(join_cams(&core.cams()).into());
}

fn restart() {
    #[cfg(target_os = "espidf")]
    // SAFETY: plain reboot; settings were committed and read back before this is scheduled.
    unsafe {
        esp_idf_svc::sys::esp_restart()
    };
}

/// Wire the settings overlay into the terminal window.
pub fn install(ui: &crate::Terminal) {
    use slint::ComponentHandle;
    use std::cell::RefCell;
    use std::rc::Rc;

    let core = Rc::new(RefCell::new(Core::new(platform_store(), Instant::now())));
    {
        let s = ui.global::<crate::Setup>();
        s.set_github(qr_image("https://github.com/21id/smart-device"));
        s.set_telegram(qr_image("https://t.me/id_21bot"));
    }
    // A device without a PIN shows setup right away and keeps it until the PIN is confirmed.
    if !core.borrow().has_pin() {
        let page = core.borrow_mut().open(Instant::now());
        refresh(ui, &core.borrow());
        let s = ui.global::<crate::Setup>();
        s.set_page(page.into());
        ui.set_settings_visible(true);
    }

    let weak = ui.as_weak();
    let c = core.clone();
    ui.on_open_settings(move || {
        let Some(ui) = weak.upgrade() else { return };
        let page = c.borrow_mut().open(Instant::now());
        refresh(&ui, &c.borrow());
        let s = ui.global::<crate::Setup>();
        s.set_message("".into());
        s.set_page(page.into());
        ui.set_settings_visible(true);
    });

    ui.global::<crate::Setup>().on_pop(|text| {
        let mut t = text.to_string();
        t.pop();
        t.into()
    });

    let weak = ui.as_weak();
    let c = core.clone();
    ui.global::<crate::Setup>().on_submit(move |op, a, b, cc| {
        let Some(ui) = weak.upgrade() else { return };
        let r = c.borrow_mut().apply(&op, &a, &b, &cc, Instant::now());
        refresh(&ui, &c.borrow());
        let s = ui.global::<crate::Setup>();
        s.set_message(r.message.into());
        s.set_page(r.page.into());
        if r.close {
            ui.set_settings_visible(false);
        }
        if r.restart {
            slint::Timer::single_shot(Duration::from_millis(1500), restart);
        }
    });

    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_settings_visible() && core.borrow_mut().tick(Instant::now()) {
                ui.set_settings_visible(false);
            }
        },
    );
    // Lives for the whole program, like the window.
    std::mem::forget(timer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Mem(RefCell<BTreeMap<String, String>>);
    impl Store for Mem {
        fn get(&self, k: &str) -> Result<Option<String>, String> {
            Ok(self.0.borrow().get(k).cloned())
        }
        fn set(&self, k: &str, v: &str) -> Result<(), String> {
            self.0.borrow_mut().insert(k.into(), v.into());
            Ok(())
        }
        fn remove(&self, k: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(k);
            Ok(())
        }
    }

    fn core(now: Instant) -> Core<Mem> {
        let mut c = Core::new(Mem::default(), now);
        c.open(now);
        c
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn pbkdf2_matches_rfc7914_vector() {
        // PBKDF2-HMAC-SHA256("passwd","salt",1) first bytes, RFC 7914 section 11.
        let d = kdf(b"passwd", b"salt", 1);
        assert_eq!(hex(&d[..8]), "55ac046e56e3089f");
    }

    #[test]
    fn first_boot_requires_pin_before_any_change() {
        let t = Instant::now();
        let mut c = core(t);
        assert_eq!(c.open(t), "setup");
        let r = c.apply("wifi", "net", "password1", "", t);
        assert_eq!(r.page, "setup");
        assert!(c.store.get("ssid").unwrap().is_none());
        assert_eq!(c.apply("pin", "12", "", "", t).page, "setup");
        assert_eq!(c.apply("pin", "1234", "", "", t).page, "setup");
        let r = c.apply("close", "", "", "", t);
        assert!(!r.close && r.page == "setup");
        assert!(!c.tick(t + AUTO_LOCK + secs(1)));
        assert_eq!(c.open(t), "setup");
        assert_eq!(c.apply("pin", "123456", "", "", t).page, "admin");
        assert_eq!(c.open(t), "public");
        // A second pin cannot overwrite the first.
        assert_eq!(c.apply("pin", "999999", "", "", t).page, "public");
        assert!(c.unlock("123456", t).is_ok());
    }

    #[test]
    fn pin_is_salted() {
        let a = make_pin_record("123456").unwrap();
        let b = make_pin_record("123456").unwrap();
        assert_ne!(a, b);
        assert!(check_pin_record(&a, "123456") && !check_pin_record(&a, "123457"));
    }

    #[test]
    fn throttle_persists_across_restart_and_blocks_correct_pin() {
        let t = Instant::now();
        let mut c = core(t);
        c.set_pin("654321", t).unwrap();
        c.close();
        for _ in 0..3 {
            assert!(c.unlock("000000", t).is_err());
        }
        assert!(c
            .unlock("654321", t + secs(1))
            .unwrap_err()
            .contains("wait"));
        // "Reboot": fresh core on the same storage still counts the failures.
        let store = Mem(RefCell::new(c.store.0.borrow().clone()));
        let mut c2 = Core::new(store, t);
        assert!(c2.unlock("654321", t + secs(1)).is_err());
        assert!(c2.unlock("654321", t + secs(31)).is_ok());
        assert!(c2.store.get("pin_fails").unwrap().is_none());
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(2), Duration::ZERO);
        assert_eq!(backoff(3), secs(30));
        assert_eq!(backoff(4), secs(60));
        assert_eq!(backoff(40), secs(3600));
    }

    #[test]
    fn auto_lock_drops_session_and_blocks_changes() {
        let t = Instant::now();
        let mut c = core(t);
        c.set_pin("123456", t).unwrap();
        assert!(!c.tick(t + secs(100)));
        assert_eq!(
            c.apply("backend", "https://example.com", "", "", t + secs(100))
                .page,
            "admin"
        );
        assert!(c.tick(t + secs(100) + AUTO_LOCK));
        let r = c.apply(
            "backend",
            "https://other.example",
            "",
            "",
            t + secs(100) + AUTO_LOCK,
        );
        assert!(r.close);
        assert_eq!(c.store.get("url").unwrap().unwrap(), "https://example.com");
    }

    #[test]
    fn unauthenticated_cannot_change_settings() {
        let t = Instant::now();
        let mut c = core(t);
        c.set_pin("123456", t).unwrap();
        c.apply("lock", "", "", "", t);
        let r = c.apply("token", "abcdefgh1234", "", "", t);
        assert!(r.close && !r.restart);
        assert!(c.store.get("token").unwrap().is_none());
    }

    #[test]
    fn saves_and_requests_restart_only_after_write() {
        let t = Instant::now();
        let mut c = core(t);
        c.set_pin("123456", t).unwrap();
        let r = c.apply("wifi", "School21", "longpassword", "", t);
        assert!(r.restart);
        assert_eq!(c.store.get("ssid").unwrap().unwrap(), "School21");
        assert_eq!(c.store.get("pass").unwrap().unwrap(), "longpassword");
        let r = c.apply("wifi", "School21", "short", "", t);
        assert!(!r.restart);
        assert_eq!(c.store.get("pass").unwrap().unwrap(), "longpassword");
    }

    #[test]
    fn backend_validation() {
        assert_eq!(
            clean_backend(" https://a.example:8443/api/ ").unwrap(),
            "https://a.example:8443/api"
        );
        for bad in [
            "http://a.example",
            "https://",
            "https://u:p@a.example",
            "https://a.example?x=1",
            "https://a.example#f",
            "https://a.example:0",
            "https://a.example:99999",
            "https://-a.example",
            "https://a b.example",
            "a.example",
        ] {
            assert!(clean_backend(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn credential_validation() {
        assert!(
            valid_ssid("").is_err()
                && valid_ssid(&"x".repeat(33)).is_err()
                && valid_ssid("ok").is_ok()
        );
        assert!(
            valid_wifi_pass("").is_ok()
                && valid_wifi_pass("1234567").is_err()
                && valid_wifi_pass(&"x".repeat(64)).is_err()
        );
        assert!(
            valid_token("short").is_err()
                && valid_token("has space 1234").is_err()
                && valid_token(&"a".repeat(255)).is_ok()
        );
        assert!(valid_token(&"a".repeat(256)).is_err());
        assert!(
            valid_pin("123456")
                && !valid_pin("1234")
                && !valid_pin("12345")
                && !valid_pin("1234567")
                && !valid_pin("12345a")
                && !valid_pin("١٢٣٤٥٦")
        );
    }

    #[test]
    fn cameras_add_update_remove_and_limits() {
        let t = Instant::now();
        let mut c = core(t);
        c.set_pin("123456", t).unwrap();
        assert!(c.apply("add", "door-1", "60", "60", t).message == "Camera saved");
        assert!(c.apply("add", "door-1", "100", "10", t).message == "Camera saved");
        assert_eq!(c.store.get("cams").unwrap().unwrap(), "door-1:100:10");
        for bad in [
            ("bad id", "60", "60"),
            ("x", "9", "60"),
            ("x", "60", "101"),
            ("x", "6.5", "60"),
            ("a:b", "60", "60"),
        ] {
            assert_ne!(
                c.apply("add", bad.0, bad.1, bad.2, t).message,
                "Camera saved",
                "{bad:?}"
            );
        }
        for i in 0..MAX_CAMERAS {
            c.apply("add", &format!("c{i}"), "60", "60", t);
        }
        assert_eq!(c.cams().len(), MAX_CAMERAS);
        assert_eq!(
            c.apply("remove", "door-1", "", "", t).message,
            "Camera removed"
        );
        assert_eq!(c.cams().len(), MAX_CAMERAS - 1);
        assert_eq!(
            c.apply("remove", "nope", "", "", t).message,
            "No such camera"
        );
    }

    #[test]
    fn camera_list_round_trip_ignores_garbage() {
        let l = parse_cams("a:60:60,bad,b:5:60,c:10:100,d:1:2:3");
        assert_eq!(join_cams(&l), "a:60:60,c:10:100");
    }

    #[test]
    fn file_store_persists_and_is_isolated() {
        let dir = std::env::temp_dir().join(format!("smart-settings-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = file::FileStore(dir.join("s.json"));
        assert_eq!(s.get("k").unwrap(), None);
        put(&s, "k", "v").unwrap();
        assert_eq!(
            file::FileStore(dir.join("s.json"))
                .get("k")
                .unwrap()
                .as_deref(),
            Some("v")
        );
        s.remove("k").unwrap();
        assert_eq!(s.get("k").unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
