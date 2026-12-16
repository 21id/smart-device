//! PN532 over HSU driver for the 21ID Original card (NXP MF0ICU2 / Ultralight C) relay.
//!
//! The card is never authenticated locally: `scan` reads the UID and the `AF` challenge frame
//! (answer to `1A 00`), `finish` forwards the server-built follow-up command and returns the
//! full `00` response. The card's RF session is kept alive between the two calls; the field is
//! only reset when a stale session from an earlier scan has to be cleared.
#![cfg_attr(not(target_os = "espidf"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TFI_HOST: u8 = 0xD4;
const TFI_PN532: u8 = 0xD5;
const ACK: [u8; 6] = [0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00];
const T_ACK_MS: u32 = 100;
/// First command after wake: the chip may still be coming out of power-down.
const T_WAKE_ACK_MS: u32 = 500;
const INIT_ATTEMPTS: u32 = 5;
/// Minimum gap between reader recovery attempts when it was missing at boot.
const RETRY_EVERY: Duration = Duration::from_secs(5);
const T_FW_MS: u32 = 300;
const T_LIST_MS: u32 = 400;
const T_THRU_MS: u32 = 600;
const MAX_CMD_BYTES: usize = 64;

pub trait Port {
    fn write(&mut self, data: &[u8]) -> Result<(), String>;
    /// Bytes read; 0 on timeout.
    fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, String>;
}

#[cfg(target_os = "espidf")]
struct Uart;

#[cfg(target_os = "espidf")]
impl Port for Uart {
    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        crate::board::uart_write(data)
    }
    fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, String> {
        crate::board::uart_read(buf, timeout_ms)
    }
}

#[cfg(target_os = "espidf")]
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Reader answered setup; when false `scan` retries setup every `RETRY_EVERY`.
#[cfg(target_os = "espidf")]
static READY: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "espidf")]
static NEXT_RETRY: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

#[cfg(target_os = "espidf")]
fn reader() -> Pn532<'static, Uart> {
    Pn532 {
        port: Uart,
        active: &ACTIVE,
    }
}

/// Wake the chip, verify it is a PN532 and configure it for passive Type A polling.
/// On failure returns `Err` (reader missing) and arms the retry that `scan` performs every
/// `RETRY_EVERY`, so callers must keep calling `scan` even after an `Err` here.
#[cfg(target_os = "espidf")]
pub fn init() -> Result<(), String> {
    let r = reader().init();
    READY.store(r.is_ok(), Ordering::SeqCst);
    if r.is_err() {
        *NEXT_RETRY.lock().unwrap() = Some(Instant::now() + RETRY_EVERY);
    }
    r
}

/// Poll once. `Ok(None)` = no card. `Ok(Some((uid, challenge)))` = uppercase hex UID (14 chars)
/// and the 9-byte `AF` frame (18 chars); the card stays selected for `finish`.
#[cfg(target_os = "espidf")]
pub fn scan() -> Result<Option<(String, String)>, String> {
    if !READY.load(Ordering::SeqCst) {
        let due = {
            let mut next = NEXT_RETRY.lock().unwrap();
            let due = next.map_or(true, |t| Instant::now() >= t);
            if due {
                *next = Some(Instant::now() + RETRY_EVERY);
            }
            due
        };
        if !due {
            return Ok(None);
        }
        match reader().init() {
            Ok(()) => {
                log::info!("NFC reader found");
                READY.store(true, Ordering::SeqCst);
            }
            Err(e) => {
                log::warn!("NFC reader still missing: {e}");
                return Ok(None);
            }
        }
    }
    reader().scan()
}

/// Transceive the server's command (hex) and return the full `00` response frame (hex).
#[cfg(target_os = "espidf")]
pub fn finish(command: &str) -> Result<String, String> {
    reader().finish(command)
}

pub struct Pn532<'a, P: Port> {
    pub port: P,
    pub active: &'a AtomicBool,
}

impl<P: Port> Pn532<'_, P> {
    pub fn init(&mut self) -> Result<(), String> {
        self.active.store(false, Ordering::SeqCst);
        let mut last = String::new();
        for attempt in 0..INIT_ATTEMPTS {
            match self.setup() {
                Ok(()) => return Ok(()),
                Err(e) => {
                    log::debug!("PN532 setup attempt {} failed: {e}", attempt + 1);
                    last = e;
                }
            }
            std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
        }
        Err(format!(
            "PN532 init failed after {INIT_ATTEMPTS} attempts: {last}"
        ))
    }

    fn setup(&mut self) -> Result<(), String> {
        self.wake()?;
        // Cancel any half-received command left from before a reset, then query firmware.
        self.port.write(&ACK)?;
        std::thread::sleep(Duration::from_millis(10));
        let fw = self.command_t(&[0x02], T_WAKE_ACK_MS, T_FW_MS)?;
        if fw.len() < 4 || fw[0] != 0x32 {
            return Err("not a PN532".into());
        }
        self.command(&[0x14, 0x01, 0x14, 0x01], T_FW_MS)?; // SAM normal mode
        self.command(&[0x32, 0x05, 0xFF, 0x01, 0x02], T_FW_MS)?; // short passive retries
        Ok(())
    }

    fn wake(&mut self) -> Result<(), String> {
        let mut w = [0u8; 16];
        w[0] = 0x55;
        w[1] = 0x55;
        self.port.write(&w)?;
        std::thread::sleep(Duration::from_millis(60)); // oscillator start-up
        self.drain()
    }

    fn drain(&mut self) -> Result<(), String> {
        let mut b = [0u8; 64];
        for _ in 0..16 {
            if self.port.read(&mut b, 0)? == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Best-effort return to a known state; errors are reported by the caller's own result.
    fn recover(&mut self) {
        self.active.store(false, Ordering::SeqCst);
        let _ = self.setup();
    }

    pub fn scan(&mut self) -> Result<Option<(String, String)>, String> {
        let r = self.scan_inner();
        if r.is_err() {
            self.recover();
        }
        r
    }

    fn scan_inner(&mut self) -> Result<Option<(String, String)>, String> {
        if self.active.swap(false, Ordering::SeqCst) {
            self.field_reset()?; // previous card is stuck mid-authentication
        }
        let p = self.command(&[0x4A, 0x01, 0x00], T_LIST_MS)?;
        let Some(uid) = parse_target(&p)? else {
            return Ok(None);
        };
        self.active.store(true, Ordering::SeqCst);
        let resp = self.thru(&[0x1A, 0x00])?;
        if resp.len() != 9 || resp[0] != 0xAF {
            return Err("unexpected authentication challenge".into());
        }
        Ok(Some((uid, to_hex(&resp))))
    }

    pub fn finish(&mut self, command: &str) -> Result<String, String> {
        let cmd = from_hex(command)?;
        if cmd.is_empty() || cmd.len() > MAX_CMD_BYTES {
            return Err("invalid card command length".into());
        }
        if !self.active.load(Ordering::SeqCst) {
            return Err("no card session".into());
        }
        let r = self.thru(&cmd).and_then(|resp| {
            if resp.len() == 9 && resp[0] == 0x00 {
                Ok(to_hex(&resp))
            } else {
                Err("card rejected authentication".to_string())
            }
        });
        match r {
            Ok(v) => {
                self.active.store(false, Ordering::SeqCst);
                let _ = self.command(&[0x52, 0x00], T_FW_MS); // InRelease
                Ok(v)
            }
            Err(e) => {
                self.recover();
                Err(e)
            }
        }
    }

    fn field_reset(&mut self) -> Result<(), String> {
        self.command(&[0x32, 0x01, 0x00], T_FW_MS)?;
        std::thread::sleep(Duration::from_millis(10));
        self.command(&[0x32, 0x01, 0x01], T_FW_MS)?;
        Ok(())
    }

    /// InCommunicateThru: PN532 adds/strips CRC. Returns card data.
    fn thru(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
        let mut c = Vec::with_capacity(data.len() + 1);
        c.push(0x42);
        c.extend_from_slice(data);
        let p = self.command(&c, T_THRU_MS)?;
        match p.split_first() {
            Some((0, rest)) => Ok(rest.to_vec()),
            Some((s, _)) => Err(format!("card exchange failed (status 0x{s:02X})")),
            None => Err("empty card response".into()),
        }
    }

    /// Send command, check ACK and response code; returns response payload after `D5 cmd+1`.
    fn command(&mut self, cmd: &[u8], timeout_ms: u32) -> Result<Vec<u8>, String> {
        self.command_t(cmd, T_ACK_MS, timeout_ms)
    }

    fn command_t(&mut self, cmd: &[u8], ack_ms: u32, timeout_ms: u32) -> Result<Vec<u8>, String> {
        self.drain()?;
        self.port.write(&build_frame(cmd)?)?;
        match self.read_frame(ack_ms)? {
            Parsed::Ack => {}
            Parsed::Nack => return Err("PN532 NACK".into()),
            Parsed::Frame(_) => return Err("PN532 missing ACK".into()),
        }
        match self.read_frame(timeout_ms)? {
            Parsed::Frame(f) => {
                if f.len() < 2 || f[0] != TFI_PN532 || f[1] != cmd[0].wrapping_add(1) {
                    return Err("PN532 unexpected response".into());
                }
                Ok(f[2..].to_vec())
            }
            _ => Err("PN532 malformed response".into()),
        }
    }

    fn read_frame(&mut self, timeout_ms: u32) -> Result<Parsed, String> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 64];
        // Partial frames are kept across reads; a timeout reports only how many bytes arrived.
        loop {
            if let Some((p, used)) = parse(&buf)? {
                let _ = used;
                return Ok(p);
            }
            if buf.len() > 300 {
                return Err("PN532 framing overflow".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(if buf.is_empty() {
                    "PN532 timeout (no bytes received, check TX/RX wiring and HSU mode)".into()
                } else {
                    format!("PN532 timeout ({} bytes, incomplete frame)", buf.len())
                });
            }
            let n = self.port.read(&mut tmp, left.as_millis().min(50) as u32)?;
            buf.extend_from_slice(&tmp[..n]);
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Ack,
    Nack,
    /// TFI + payload.
    Frame(Vec<u8>),
}

pub fn build_frame(data: &[u8]) -> Result<Vec<u8>, String> {
    let len = data.len() + 1;
    if len > 0xFE {
        return Err("PN532 frame too long".into());
    }
    let mut f = vec![0x00, 0x00, 0xFF, len as u8, (0x100 - len) as u8, TFI_HOST];
    f.extend_from_slice(data);
    let sum = data.iter().fold(TFI_HOST, |a, b| a.wrapping_add(*b));
    f.push(0u8.wrapping_sub(sum));
    f.push(0x00);
    Ok(f)
}

/// Parse the first complete frame in `buf` (leading noise skipped). `Ok(None)` = need more bytes.
pub fn parse(buf: &[u8]) -> Result<Option<(Parsed, usize)>, String> {
    let Some(i) = buf.windows(3).position(|w| w == [0x00, 0x00, 0xFF]) else {
        return Ok(None);
    };
    let s = &buf[i..];
    if s.len() < 5 {
        return Ok(None);
    }
    let (len, lcs) = (s[3], s[4]);
    if (len, lcs) == (0x00, 0xFF) {
        if s.len() < 6 {
            return Ok(None);
        }
        return if s[5] == 0 {
            Ok(Some((Parsed::Ack, i + 6)))
        } else {
            Err("bad ACK postamble".into())
        };
    }
    if (len, lcs) == (0xFF, 0x00) {
        if s.len() < 6 {
            return Ok(None);
        }
        return Ok(Some((Parsed::Nack, i + 6)));
    }
    if len.wrapping_add(lcs) != 0 {
        return Err("PN532 length checksum".into());
    }
    if len == 0xFF {
        return Err("extended frames unsupported".into());
    }
    let len = len as usize;
    let total = 5 + len + 2;
    if s.len() < total {
        return Ok(None);
    }
    let body = &s[5..5 + len];
    if body.iter().fold(s[5 + len], |a, b| a.wrapping_add(*b)) != 0 || s[6 + len] != 0 {
        return Err("PN532 data checksum".into());
    }
    if len == 1 && body[0] == 0x7F {
        return Err("PN532 application error frame".into());
    }
    if len < 2 {
        return Err("PN532 short frame".into());
    }
    Ok(Some((Parsed::Frame(body.to_vec()), i + total)))
}

/// InListPassiveTarget (106 kbps A) payload -> UID hex, or None when no target.
pub fn parse_target(p: &[u8]) -> Result<Option<String>, String> {
    match p.first() {
        Some(0) => return Ok(None),
        Some(1) => {}
        _ => return Err("unexpected target count".into()),
    }
    if p.len() < 6 {
        return Err("short target record".into());
    }
    let n = p[5] as usize;
    if n != 7 || p.len() < 6 + n || p[6] != 0x04 {
        return Err("unsupported card".into());
    }
    Ok(Some(to_hex(&p[6..6 + n])))
}

pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

pub fn from_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return Err("invalid hex".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "invalid hex".to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn frame_roundtrip_known_bytes() {
        // GetFirmwareVersion per PN532 manual.
        assert_eq!(
            build_frame(&[0x02]).unwrap(),
            [0, 0, 0xFF, 2, 0xFE, 0xD4, 0x02, 0x2A, 0]
        );
        let r = [0, 0, 0xFF, 6, 0xFA, 0xD5, 0x03, 0x32, 1, 6, 7, 0xE8, 0];
        assert_eq!(
            parse(&r).unwrap().unwrap(),
            (Parsed::Frame(vec![0xD5, 3, 0x32, 1, 6, 7]), 13)
        );
    }

    #[test]
    fn parse_variants() {
        assert_eq!(parse(&ACK).unwrap().unwrap(), (Parsed::Ack, 6));
        assert_eq!(
            parse(&[0xAA, 0, 0, 0xFF, 0xFF, 0, 0]).unwrap().unwrap(),
            (Parsed::Nack, 7)
        );
        assert!(parse(&[0, 0, 0xFF, 6, 0xFA, 0xD5]).unwrap().is_none());
        assert!(parse(&[0, 0, 0xFF, 6, 0xFB]).is_err());
        let mut bad = build_frame(&[0x4B, 0]).unwrap();
        bad[5] = 0xD5;
        let n = bad.len();
        bad[n - 2] ^= 0x80;
        assert!(parse(&bad).is_err());
        assert!(parse(&[0, 0, 0xFF, 1, 0xFF, 0x7F, 0x81, 0]).is_err());
    }

    #[test]
    fn target_and_hex() {
        let t = [1, 1, 0, 0x44, 0, 7, 4, 1, 2, 3, 4, 5, 6];
        assert_eq!(parse_target(&t).unwrap().as_deref(), Some("04010203040506"));
        assert_eq!(parse_target(&[0]).unwrap(), None);
        assert!(parse_target(&[1, 1, 0, 4, 8, 4, 1, 2, 3, 4]).is_err());
        assert_eq!(from_hex("AF00ff").unwrap(), [0xAF, 0, 0xFF]);
        assert!(from_hex("A").is_err() && from_hex("ZZ").is_err());
    }

    struct Mock {
        out: VecDeque<Vec<u8>>, // bytes released per read
        sent: Vec<Vec<u8>>,
    }
    impl Port for &mut Mock {
        fn write(&mut self, d: &[u8]) -> Result<(), String> {
            self.sent.push(d.to_vec());
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8], _t: u32) -> Result<usize, String> {
            match self.out.pop_front() {
                Some(v) => {
                    buf[..v.len()].copy_from_slice(&v);
                    Ok(v.len())
                }
                None => Ok(0),
            }
        }
    }

    fn resp(code: u8, payload: &[u8]) -> Vec<u8> {
        let mut d = vec![code];
        d.extend_from_slice(payload);
        let mut f = build_frame(&d).unwrap();
        f[5] = TFI_PN532;
        let n = f.len();
        f[n - 2] = 0u8.wrapping_sub(d.iter().fold(TFI_PN532, |a, b| a.wrapping_add(*b)));
        f
    }

    // drain() reads once before each write; supply an empty chunk first.
    fn exchange(m: &mut Mock, code: u8, payload: &[u8]) {
        m.out.push_back(vec![]);
        m.out.push_back(ACK.to_vec());
        m.out.push_back(resp(code, payload));
    }

    #[test]
    fn scan_then_finish_keeps_session() {
        let mut m = Mock {
            out: VecDeque::new(),
            sent: vec![],
        };
        exchange(&mut m, 0x4B, &[1, 1, 0, 0, 0, 7, 4, 1, 2, 3, 4, 5, 6]);
        let mut ch = vec![0u8];
        ch.extend_from_slice(&[0xAF, 1, 2, 3, 4, 5, 6, 7, 8]);
        exchange(&mut m, 0x43, &ch);
        let active = AtomicBool::new(false);
        let mut r = Pn532 {
            port: &mut m,
            active: &active,
        };
        let (uid, chal) = r.scan().unwrap().unwrap();
        assert_eq!(uid, "04010203040506");
        assert_eq!(chal, "AF0102030405060708");
        assert!(active.load(Ordering::SeqCst));
        let mut cmd = vec![0u8];
        cmd.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 9]);
        exchange(&mut m, 0x43, &cmd);
        exchange(&mut m, 0x53, &[0]);
        let mut r = Pn532 {
            port: &mut m,
            active: &active,
        };
        assert_eq!(
            r.finish("AF000102030405060708090A0B0C0D0E0F10").unwrap(),
            "000000000000000009"
        );
        assert!(!active.load(Ordering::SeqCst));
        // no RF field-off command (32 01 00) was ever sent
        assert!(m.sent.iter().all(|f| f[6] != 0x32));
    }

    #[test]
    fn no_card_and_bad_finish() {
        let mut m = Mock {
            out: VecDeque::new(),
            sent: vec![],
        };
        exchange(&mut m, 0x4B, &[0]);
        let active = AtomicBool::new(false);
        let mut r = Pn532 {
            port: &mut m,
            active: &active,
        };
        assert_eq!(r.scan().unwrap(), None);
        assert!(r.finish("AF00").is_err()); // no session
        active.store(true, Ordering::SeqCst);
        let mut r = Pn532 {
            port: &mut m,
            active: &active,
        };
        assert!(r.finish("xyz").is_err());
    }

    #[test]
    fn timeout_is_error() {
        let mut m = Mock {
            out: VecDeque::new(),
            sent: vec![],
        };
        let active = AtomicBool::new(false);
        let mut r = Pn532 {
            port: &mut m,
            active: &active,
        };
        assert!(r.read_frame(20).is_err());
    }
}
