//! JSON-over-HTTP client for the backend. Bearer device token; HTTPS with certificate validation on
//! the device (needs Wi-Fi and a synced clock), loopback-only plain HTTP on the host.
//!
//! Configuration (never in source): device reads NVS namespace "smart" keys ssid, pass, url, token,
//! falling back to build-time env SMART_WIFI_SSID, SMART_WIFI_PASS, SMART_API_URL, SMART_DEVICE_TOKEN.
//! Optional SMART_CA_PEM (build-time path) pins a private LAN CA for https; certificates are always verified.
//! Host reads runtime env SMART_API_URL and SMART_DEVICE_TOKEN.

use std::sync::OnceLock;

const MAX_BODY: usize = 1 << 20;

struct Config {
    url: String,
    token: String,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

fn check(method: &str, path: &str) -> Result<(), String> {
    if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err(format!("unsupported method {method}"));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b <= b' ' || b == 0x7F) {
        return Err("invalid path".into());
    }
    Ok(())
}

fn config() -> Result<&'static Config, String> {
    CONFIG
        .get()
        .ok_or_else(|| "network not initialised".to_string())
}

fn clean_url(url: &str, token: &str) -> Result<Config, String> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() || token.is_empty() {
        return Err("API URL or device token not configured".into());
    }
    if url.bytes().any(|b| b <= b' ') || token.bytes().any(|b| b <= b' ' || b == 0x7F) {
        return Err("invalid API configuration".into());
    }
    Ok(Config {
        url: url.to_string(),
        token: token.to_string(),
    })
}

/// Perform a request; `Ok` is the body of a 2xx response, anything else is `Err("HTTP <status>")` or a transport error.
pub fn request(method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    check(method, path)?;
    platform::request(config()?, method, path, body)
}

#[cfg(target_os = "espidf")]
pub use platform::heap;
pub use platform::init;

#[cfg(target_os = "espidf")]
mod platform {
    use super::*;
    use esp_idf_svc::http::client::{Configuration as HttpConfig, EspHttpConnection};
    use esp_idf_svc::http::Method;
    use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs};
    use esp_idf_svc::sntp::{EspSntp, SyncStatus};
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    extern "C" {
        /// Board C layer: initializes esp-netif and the default event loop, starts Wi-Fi station. 0 = ok.
        fn terminal_wifi_start(ssid: *const c_char, password: *const c_char) -> c_int;
        fn terminal_wifi_up() -> bool;
    }

    static ONLINE: AtomicBool = AtomicBool::new(false);
    static WIFI_FAIL_LOGGED: AtomicBool = AtomicBool::new(false);
    static HTTPS_OK: AtomicBool = AtomicBool::new(false);

    pub fn online() -> bool {
        ONLINE.load(Ordering::Relaxed)
    }

    /// Log free and largest contiguous internal RAM for a boot phase.
    pub fn heap(phase: &str) {
        use esp_idf_svc::sys::{
            heap_caps_get_free_size, heap_caps_get_largest_free_block, MALLOC_CAP_INTERNAL,
        };
        let (free, largest) = unsafe {
            (
                heap_caps_get_free_size(MALLOC_CAP_INTERNAL),
                heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL),
            )
        };
        println!("status heap[{phase}]: internal free={free} largest={largest}");
    }

    fn nvs_get(
        nvs: &Option<EspNvs<esp_idf_svc::nvs::NvsDefault>>,
        key: &str,
        fallback: Option<&str>,
    ) -> String {
        let mut buf = [0u8; 256];
        if let Some(n) = nvs {
            if let Ok(Some(v)) = n.get_str(key, &mut buf) {
                return v.to_string();
            }
        }
        fallback.unwrap_or("").to_string()
    }

    /// Start Wi-Fi + SNTP in the background. Takes the chip's `Peripherals` (the board layer is raw C and must not).
    pub fn init() -> Result<(), String> {
        let e = |x: esp_idf_svc::sys::EspError| x.to_string();
        let nvs_part = EspDefaultNvsPartition::take().map_err(e)?;
        let nvs = EspNvs::new(nvs_part.clone(), "smart", false).ok();
        let ssid = nvs_get(&nvs, "ssid", option_env!("SMART_WIFI_SSID"));
        let pass = nvs_get(&nvs, "pass", option_env!("SMART_WIFI_PASS"));
        let url = nvs_get(&nvs, "url", option_env!("SMART_API_URL"));
        let token = nvs_get(&nvs, "token", option_env!("SMART_DEVICE_TOKEN"));
        if ssid.is_empty() {
            return Err("Wi-Fi SSID not configured".into());
        }
        let cfg = clean_url(&url, &token)?;
        if !cfg.url.starts_with("https://") {
            return Err("API URL must be https://".into());
        }
        let _ = CONFIG.set(cfg);

        let c_ssid = CString::new(ssid).map_err(|_| "SSID contains NUL".to_string())?;
        let c_pass = CString::new(pass).map_err(|_| "Wi-Fi password contains NUL".to_string())?;
        // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
        let rc = unsafe { terminal_wifi_start(c_ssid.as_ptr(), c_pass.as_ptr()) };
        if rc != 0 {
            return Err(format!("Wi-Fi start failed ({rc})"));
        }
        heap("wifi driver up");
        std::thread::Builder::new()
            .name("net".into())
            .stack_size(12 * 1024)
            .spawn(move || supervise(nvs_part))
            .map_err(|x| x.to_string())?;
        Ok(())
    }

    fn supervise(_nvs_part: EspDefaultNvsPartition) {
        // _nvs_part keeps the NVS partition initialized for the Wi-Fi driver's lifetime.
        let mut sntp: Option<EspSntp> = None;
        let (mut was_up, mut was_synced) = (false, false);
        loop {
            let up = unsafe { terminal_wifi_up() };
            if !up {
                ONLINE.store(false, Ordering::Relaxed);
                if was_up {
                    println!("status wifi: association lost, C layer reconnecting");
                }
            }
            if up && !was_up {
                WIFI_FAIL_LOGGED.store(false, Ordering::Relaxed);
                println!("status wifi: connected, network up");
            }
            was_up = up;
            if up && sntp.is_none() {
                sntp = EspSntp::new_default().ok();
            }
            // get_sync_status() resets Completed on read, so latch it.
            let synced = was_synced
                || sntp
                    .as_ref()
                    .is_some_and(|s| s.get_sync_status() == SyncStatus::Completed);
            if synced && !was_synced {
                println!("status time: network time synced");
            }
            was_synced = synced;
            ONLINE.store(up && synced, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(if up && synced { 5 } else { 2 }));
        }
    }

    pub fn request(
        cfg: &Config,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<String, String> {
        let r = request_inner(cfg, method, path, body);
        if let Err(x) = &r {
            if path == "/v1/schedule" && !HTTPS_OK.load(Ordering::Relaxed) {
                // Error text only: never URL, headers, token or body.
                println!("status https: schedule request failed: {x}");
            }
        }
        r
    }

    fn request_inner(
        cfg: &Config,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<String, String> {
        if !online() {
            return Err("offline".into());
        }
        let e = |x: esp_idf_svc::sys::EspError| x.to_string();
        let m = match method {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            _ => Method::Delete,
        };
        // A private LAN CA (SMART_CA_PEM) replaces the public bundle; verification stays on.
        const CA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/smart-ca.pem"));
        let (server_certificate, crt_bundle_attach) = if CA.is_empty() {
            (None, Some(esp_idf_svc::sys::esp_crt_bundle_attach as _))
        } else {
            (Some(esp_idf_svc::tls::X509::pem_until_nul(CA)), None)
        };
        let mut conn = EspHttpConnection::new(&HttpConfig {
            server_certificate,
            crt_bundle_attach,
            timeout: Some(Duration::from_secs(10)),
            buffer_size: Some(2048),
            buffer_size_tx: Some(2048),
            ..Default::default()
        })
        .map_err(e)?;
        let auth = format!("Bearer {}", cfg.token);
        let len = body.map(|b| b.len().to_string());
        let mut headers = vec![
            ("Authorization", auth.as_str()),
            ("Accept", "application/json"),
        ];
        if let Some(l) = &len {
            headers.push(("Content-Type", "application/json"));
            headers.push(("Content-Length", l.as_str()));
        }
        let url = format!("{}{}", cfg.url, path);
        conn.initiate_request(m, &url, &headers).map_err(e)?;
        if let Some(b) = body {
            conn.write_all(b.as_bytes()).map_err(e)?;
        }
        conn.initiate_response().map_err(e)?;
        let status = conn.status();
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = conn.read(&mut buf).map_err(e)?;
            if n == 0 {
                break;
            }
            if out.len() + n > MAX_BODY {
                return Err("response too large".into());
            }
            out.extend_from_slice(&buf[..n]);
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status}"));
        }
        if path == "/v1/schedule" && !HTTPS_OK.swap(true, Ordering::Relaxed) {
            println!("status https: first schedule request succeeded");
        }
        String::from_utf8(out).map_err(|_| "response is not UTF-8".to_string())
    }
}

#[cfg(not(target_os = "espidf"))]
mod platform {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    pub fn init() -> Result<(), String> {
        let url = std::env::var("SMART_API_URL").unwrap_or_default();
        let token = std::env::var("SMART_DEVICE_TOKEN").unwrap_or_default();
        let _ = CONFIG.set(clean_url(&url, &token)?);
        Ok(())
    }

    /// (host:port for connect, Host header, path prefix) for loopback http:// URLs only.
    fn target(url: &str) -> Result<(String, String, String), String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or("host builds only support http://localhost")?;
        let (auth, prefix) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (host, port) = match auth.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => {
                (h, p.parse::<u16>().map_err(|_| "bad port")?)
            }
            _ => (auth, 80),
        };
        if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return Err("host builds only allow http to localhost".into());
        }
        let h = host.trim_start_matches('[').trim_end_matches(']');
        Ok((format!("{h}:{port}"), auth.to_string(), prefix.to_string()))
    }

    pub fn request(
        cfg: &Config,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<String, String> {
        let (addr, host, prefix) = target(&cfg.url)?;
        let sa = addr
            .to_socket_addrs()
            .map_err(|e| e.to_string())?
            .next()
            .ok_or("cannot resolve")?;
        let mut s =
            TcpStream::connect_timeout(&sa, Duration::from_secs(5)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        s.set_write_timeout(Some(Duration::from_secs(10))).ok();
        let mut req = format!(
            "{method} {prefix}{path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\n",
            cfg.token
        );
        match body {
            Some(b) => req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
                b.len()
            )),
            None => req.push_str("\r\n"),
        }
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        s.take(MAX_BODY as u64 + 8192)
            .read_to_end(&mut raw)
            .map_err(|e| e.to_string())?;
        parse_response(&raw)
    }

    pub(super) fn parse_response(raw: &[u8]) -> Result<String, String> {
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("malformed response")?;
        let head = std::str::from_utf8(&raw[..split]).map_err(|_| "malformed response")?;
        let mut lines = head.split("\r\n");
        let status: u16 = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|c| c.parse().ok())
            .ok_or("malformed status line")?;
        let chunked = lines.any(|l| {
            let l = l.to_ascii_lowercase();
            l.starts_with("transfer-encoding:") && l.contains("chunked")
        });
        let body = &raw[split + 4..];
        let body = if chunked {
            dechunk(body)?
        } else {
            body.to_vec()
        };
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status}"));
        }
        if body.len() > MAX_BODY {
            return Err("response too large".into());
        }
        String::from_utf8(body).map_err(|_| "response is not UTF-8".to_string())
    }

    fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            let eol = b.windows(2).position(|w| w == b"\r\n").ok_or("bad chunk")?;
            let size = usize::from_str_radix(
                std::str::from_utf8(&b[..eol])
                    .map_err(|_| "bad chunk")?
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim(),
                16,
            )
            .map_err(|_| "bad chunk")?;
            b = &b[eol + 2..];
            if size == 0 {
                return Ok(out);
            }
            if b.len() < size + 2 {
                return Err("truncated chunk".into());
            }
            out.extend_from_slice(&b[..size]);
            b = &b[size + 2..];
        }
    }
}

#[cfg(all(test, not(target_os = "espidf")))]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_input() {
        assert!(check("GET", "v1/x").is_err());
        assert!(check("GET", "/v1/x\r\nX: y").is_err());
        assert!(check("TRACE", "/x").is_err());
        assert!(check("POST", "/v1/actions").is_ok());
    }

    #[test]
    fn parses_responses() {
        assert_eq!(
            platform::parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap(),
            "{}"
        );
        assert_eq!(
            platform::parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(),
            "abcde"
        );
        assert_eq!(
            platform::parse_response(b"HTTP/1.1 409 Conflict\r\n\r\n{}").unwrap_err(),
            "HTTP 409"
        );
    }
}
