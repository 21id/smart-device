//! The terminal protocol (docs/screen/protocol): pairing, heartbeat, the view loop, the session and
//! its warning, pictures. One worker thread owns it; all I/O goes through `Backend`, so it is tested.
use crate::view::{self, Card, Tap};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const FIRMWARE: &str = env!("CARGO_PKG_VERSION");
const RETRY_MS: u64 = 5_000;
const TOUCH_MS: u64 = 5_000;
const TOAST_MS: u64 = 3_500;
const IDLE_S: u64 = 60;
const MAX_PICTURES: usize = 8;

pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
    /// `X-Width` and `X-Height` of a picture.
    pub size: (u32, u32),
}

pub trait Backend {
    fn request(&mut self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<Answer, String>;
    fn token(&mut self) -> Option<String>;
    /// Keeps the token of the pairing, or forgets it.
    fn set_token(&mut self, token: Option<&str>) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mode {
    #[default]
    Starting,
    Pairing,
    View,
    Offline,
    Blocked,
    Broken,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Little-endian RGB565.
    pub pixels: std::sync::Arc<Vec<u8>>,
}

/// Everything the panel draws.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screen {
    pub mode: Mode,
    pub title: String,
    /// The app's own words under the approved name.
    pub subtitle: String,
    pub clock: String,
    pub code: String,
    pub card: std::sync::Arc<Card>,
    /// Changes with every other view, so that the panel scrolls back to the top.
    pub page: u32,
    pub pictures: BTreeMap<String, Picture>,
    pub toast: String,
    pub signed_in: bool,
    /// Seconds left, once the warning is due.
    pub warning: Option<u64>,
}

struct Session {
    token: String,
    ends_ms: u64,
    warn_s: u64,
}

struct Pairing {
    code: String,
    secret: String,
    interval_ms: u64,
    next_ms: u64,
    ends_ms: u64,
}

enum Fail {
    Offline,
    Status(u16, String),
}

pub struct Flow<B: Backend> {
    pub be: B,
    lang: String,
    token: Option<String>,
    beat: String,
    next_beat: u64,
    beat_ms: u64,
    pairing: Option<Pairing>,
    /// UTC seconds at `ms == 0`, and the offset of the campus.
    epoch: Option<(u64, Option<i64>)>,
    mode: Mode,
    title: String,
    subtitle: String,
    state: Option<String>,
    card: std::sync::Arc<Card>,
    page: u32,
    refresh_at: Option<u64>,
    session: Option<Session>,
    touched_ms: Option<u64>,
    toast: String,
    toast_until: u64,
    pictures: BTreeMap<String, Picture>,
    retry_at: u64,
}

impl<B: Backend> Flow<B> {
    pub fn new(mut be: B, lang: &str) -> Self {
        let token = be.token();
        Flow {
            be,
            lang: lang.to_string(),
            token,
            beat: String::new(),
            next_beat: 0,
            beat_ms: 30_000,
            pairing: None,
            epoch: None,
            mode: Mode::Starting,
            title: String::new(),
            subtitle: String::new(),
            state: None,
            card: Default::default(),
            page: 0,
            refresh_at: None,
            session: None,
            touched_ms: None,
            toast: String::new(),
            toast_until: 0,
            pictures: BTreeMap::new(),
            retry_at: 0,
        }
    }

    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Answer, Fail> {
        let agent = format!("21ID-Terminal/{FIRMWARE} (panel-480)");
        let auth = self.token.as_deref().map(|t| format!("Bearer {t}"));
        let mut headers: Vec<(&str, &str)> = vec![("User-Agent", &agent)];
        if let Some(a) = &auth {
            headers.push(("Authorization", a));
        }
        let heartbeat = path == "/api/terminal/heartbeat";
        if self.token.is_some() && !heartbeat {
            headers.push(("X-Terminal-Beat", &self.beat));
        }
        if let Some(s) = &self.session {
            headers.push(("X-Terminal-Session", &s.token));
        }
        let text = body.map(Value::to_string);
        let answer = self.be.request(method, path, &headers, text.as_deref()).map_err(|_| Fail::Offline)?;
        match answer.status {
            200..=299 => Ok(answer),
            500.. => Err(Fail::Offline),
            status => {
                let code = serde_json::from_slice::<Value>(&answer.body).ok().and_then(|v| v["code"].as_str().or(v["error"].as_str()).map(String::from));
                Err(Fail::Status(status, code.unwrap_or_default()))
            }
        }
    }

    /// `send` with the protocol's own recoveries.
    fn call(&mut self, ms: u64, method: &str, path: &str, body: Option<&Value>) -> Option<Answer> {
        let mut result = self.send(method, path, body);
        if matches!(&result, Err(Fail::Status(409, code)) if code == "stale_beat") && self.heartbeat(ms) {
            result = self.send(method, path, body);
        }
        match result {
            Ok(a) => Some(a),
            Err(f) => {
                self.failed(ms, f);
                None
            }
        }
    }

    fn failed(&mut self, ms: u64, fail: Fail) {
        match fail {
            Fail::Status(401, code) if code == "terminal_cloned" => {
                self.clear_session();
                self.mode = Mode::Blocked;
                self.retry_at = ms + 60_000;
            }
            Fail::Status(401, code) if code == "terminal_revoked" => {
                self.clear_session();
                let _ = self.be.set_token(None);
                self.token = None;
                self.beat.clear();
                self.mode = Mode::Starting;
                self.retry_at = ms;
            }
            Fail::Status(401, code) if code == "session_ended" => {
                self.clear_session();
                self.refresh_at = Some(ms);
            }
            Fail::Status(429, _) => {
                self.refresh_at = Some(ms + RETRY_MS);
            }
            _ => {
                self.mode = Mode::Offline;
                self.retry_at = ms + RETRY_MS;
            }
        }
    }

    /// Nothing of the person stays: not the view, not its pictures.
    fn clear_session(&mut self) {
        if self.session.take().is_some() {
            self.card = Default::default();
            self.pictures.clear();
            self.state = None;
            self.title.clear();
            self.subtitle.clear();
            self.page += 1;
        }
    }

    fn heartbeat(&mut self, ms: u64) -> bool {
        let body = json!({"beat": self.beat, "firmware": FIRMWARE});
        let answer = match self.send("POST", "/api/terminal/heartbeat", Some(&body)) {
            Ok(a) => a,
            Err(f) => {
                self.next_beat = ms + RETRY_MS;
                self.failed(ms, f);
                return false;
            }
        };
        let Ok(v) = serde_json::from_slice::<Value>(&answer.body) else { return false };
        self.beat = v["beat"].as_str().unwrap_or("").to_string();
        self.beat_ms = v["interval_s"].as_u64().unwrap_or(30).clamp(5, 300) * 1000;
        self.next_beat = ms + self.beat_ms;
        if matches!(self.mode, Mode::Offline | Mode::Blocked) {
            self.mode = Mode::Starting;
            self.refresh_at = Some(ms);
        }
        if let Some(t) = v["server_time"].as_u64() {
            self.epoch = Some((t.saturating_sub(ms / 1000), v["offset_s"].as_i64()));
        }
        if self.session.is_some() && v["expires_in"].is_null() {
            self.clear_session();
            self.refresh_at = Some(ms);
        } else if let (Some(s), Some(left)) = (&mut self.session, v["expires_in"].as_u64()) {
            s.ends_ms = ms + left * 1000;
        }
        true
    }

    fn pair(&mut self, ms: u64) {
        if self.pairing.as_ref().is_some_and(|p| ms >= p.ends_ms) {
            self.pairing = None;
        }
        let Some(p) = &mut self.pairing else {
            if ms < self.retry_at {
                return;
            }
            let body = json!({"kind": "panel-480", "firmware": FIRMWARE});
            let Some(a) = self.call(ms, "POST", "/api/terminal/pair", Some(&body)) else { return };
            let v: Value = serde_json::from_slice(&a.body).unwrap_or_default();
            let (Some(code), Some(secret)) = (v["code"].as_str(), v["pairing"].as_str()) else {
                self.retry_at = ms + RETRY_MS;
                return;
            };
            let interval_ms = v["interval_s"].as_u64().unwrap_or(3).clamp(1, 30) * 1000;
            self.pairing = Some(Pairing { code: code.to_string(), secret: secret.to_string(), interval_ms, next_ms: ms + interval_ms, ends_ms: ms + v["expires_in"].as_u64().unwrap_or(600) * 1000 });
            self.mode = Mode::Pairing;
            return;
        };
        if ms < p.next_ms {
            return;
        }
        p.next_ms = ms + p.interval_ms;
        let body = json!({"pairing": p.secret});
        match self.send("POST", "/api/terminal/pair/poll", Some(&body)) {
            Ok(a) => {
                let v: Value = serde_json::from_slice(&a.body).unwrap_or_default();
                self.mode = Mode::Pairing;
                if let (Some("paired"), Some(token)) = (v["status"].as_str(), v["token"].as_str()) {
                    // Without a kept token the panel would be lost after a power cut: pair again instead.
                    if self.be.set_token(Some(token)).is_ok() {
                        self.token = Some(token.to_string());
                        self.next_beat = ms;
                        self.refresh_at = Some(ms);
                        self.mode = Mode::Starting;
                    }
                    self.pairing = None;
                }
            }
            Err(Fail::Status(410, _)) => {
                self.pairing = None;
                self.retry_at = ms;
            }
            Err(f) => self.failed(ms, f),
        }
    }

    /// `POST /view`: a tapped action, the chrome's buttons, or nothing (a refresh).
    fn view(&mut self, ms: u64, event: Option<&str>, values: Option<Map<String, Value>>) {
        let mut body = Map::new();
        body.insert("lang".into(), json!(self.lang));
        if let Some(s) = &self.state {
            body.insert("state".into(), json!(s));
        }
        if let Some(e) = event {
            body.insert("event".into(), json!(e));
        }
        if let Some(v) = values {
            body.insert("values".into(), Value::Object(v));
        }
        self.refresh_at = None;
        let Some(a) = self.call(ms, "POST", "/api/terminal/view", Some(&Value::Object(body))) else {
            if self.refresh_at.is_none() {
                self.refresh_at = Some(ms + RETRY_MS);
            }
            return;
        };
        let v: Value = serde_json::from_slice(&a.body).unwrap_or_default();
        self.refresh_at = v["refresh_s"].as_u64().map(|s| ms + s.clamp(1, 300) * 1000);
        match &v["session"] {
            Value::Object(s) => {
                let token = s.get("token").and_then(Value::as_str).map(String::from).or_else(|| self.session.as_ref().map(|s| s.token.clone()));
                let left = s.get("expires_in").and_then(Value::as_u64).unwrap_or(IDLE_S);
                let warn_s = s.get("warn_s").and_then(Value::as_u64).unwrap_or(15);
                self.session = token.map(|token| Session { token, ends_ms: ms + left * 1000, warn_s });
            }
            _ => self.clear_session(),
        }
        if let Some(t) = v["toast"].as_str() {
            self.toast = t.chars().take(160).collect();
            self.toast_until = ms + TOAST_MS;
        }
        self.title = v["title"].as_str().unwrap_or("").chars().take(60).collect();
        self.subtitle = v["subtitle"].as_str().unwrap_or("").chars().take(60).collect();
        let state = v["state"].as_str().map(String::from);
        match view::parse(&v["view"]) {
            Ok(mut card) => {
                let same = state.is_some() && state == self.state;
                if same {
                    // A refresh keeps what the person has chosen.
                    for (id, value) in &self.card.inputs {
                        if let Some(slot) = card.inputs.get_mut(id) {
                            let offered = card.taps.iter().any(|t| matches!(t, Tap::Choose { id: i, value: v, .. } if i == id && v == value));
                            if offered || !card.taps.iter().any(|t| matches!(t, Tap::Choose { id: i, .. } if i == id)) {
                                slot.clone_from(value);
                            }
                        }
                    }
                } else {
                    self.page += 1;
                }
                self.card = std::sync::Arc::new(card);
                self.mode = Mode::View;
            }
            Err(_) => {
                self.card = Default::default();
                self.mode = Mode::Broken;
                self.retry_at = ms + 30_000;
            }
        }
        self.state = state;
        self.load_pictures(ms);
    }

    fn load_pictures(&mut self, ms: u64) {
        let wanted: Vec<(String, i32)> = self
            .card
            .blocks
            .iter()
            .flat_map(|b| &b.cells)
            .flat_map(|c| &c.leaves)
            .filter(|l| l.kind == view::Kind::Image)
            .map(|l| (l.extra.clone(), l.size))
            .take(MAX_PICTURES)
            .collect();
        self.pictures.retain(|url, _| wanted.iter().any(|(w, _)| w == url));
        for (url, size) in wanted {
            if self.pictures.contains_key(&url) {
                continue;
            }
            // The panel has 432 pixels of height: nothing wider than 300 is useful as a square.
            let width = if size == 0 || size > 300 { 300 } else { size };
            let path = format!("{url}?w={width}&format=rgb565");
            let Some(a) = self.call(ms, "GET", &path, None) else { return };
            let (w, h) = a.size;
            if w > 0 && w <= 480 && h > 0 && h <= 2048 && a.body.len() == (w * h * 2) as usize {
                self.pictures.insert(url, Picture { width: w, height: h, pixels: a.body.into() });
            }
        }
    }

    pub fn tick(&mut self, ms: u64) {
        if ms >= self.toast_until {
            self.toast.clear();
        }
        // The 60 seconds are enforced by 21ID; the panel forgets the person at the same moment, online or not.
        if self.session.as_ref().is_some_and(|s| ms >= s.ends_ms) {
            self.clear_session();
            self.mode = Mode::Starting;
            self.refresh_at = Some(ms);
        }
        if self.token.is_none() {
            self.pair(ms);
            return;
        }
        if self.mode == Mode::Blocked {
            if ms >= self.retry_at && self.heartbeat(ms) {
                self.refresh_at = Some(ms);
            }
            return;
        }
        if ms >= self.next_beat || (self.mode == Mode::Offline && ms >= self.retry_at) {
            if !self.heartbeat(ms) {
                self.retry_at = ms + RETRY_MS;
                return;
            }
            if self.mode == Mode::Starting {
                self.refresh_at = Some(ms);
            }
        }
        if self.mode == Mode::Offline {
            return;
        }
        if self.mode == Mode::Broken && ms >= self.retry_at {
            self.state = None;
            self.view(ms, None, None);
        } else if self.refresh_at.is_some_and(|at| ms >= at) {
            self.view(ms, None, None);
        }
    }

    pub fn tap(&mut self, index: usize, ms: u64) {
        let Some(tap) = self.card.taps.get(index).cloned() else { return };
        self.touched(ms);
        let card = std::sync::Arc::make_mut(&mut self.card);
        match tap {
            Tap::Send { event, data, inputs } => {
                let mut values = data;
                if inputs {
                    for (id, value) in &card.inputs {
                        values.entry(id.clone()).or_insert_with(|| json!(value));
                    }
                }
                self.view(ms, Some(&event), Some(values));
            }
            Tap::Choose { id, value, many } => {
                if let Some(slot) = card.inputs.get_mut(&id) {
                    if many {
                        let mut chosen: Vec<&str> = slot.split(',').filter(|s| !s.is_empty()).collect();
                        match chosen.iter().position(|c| *c == value) {
                            Some(i) => {
                                chosen.remove(i);
                            }
                            None => chosen.push(&value),
                        }
                        *slot = chosen.join(",");
                    } else {
                        *slot = value;
                    }
                }
            }
            Tap::Step { id, by, min, max } => {
                if let Some(slot) = card.inputs.get_mut(&id) {
                    *slot = (slot.parse::<i64>().unwrap_or(min) + by).clamp(min, max).to_string();
                }
            }
            Tap::Toggle { id } => {
                if let Some(slot) = card.inputs.get_mut(&id) {
                    *slot = if slot == "true" { "false" } else { "true" }.to_string();
                }
            }
        }
    }

    pub fn home(&mut self, ms: u64) {
        if self.token.is_some() {
            self.view(ms, Some("21id.home"), None);
        }
    }

    pub fn retry(&mut self, ms: u64) {
        self.retry_at = ms;
        self.state = None;
        self.refresh_at = Some(ms);
        if self.mode == Mode::Broken {
            self.mode = Mode::Starting;
        }
    }

    pub fn signout(&mut self, ms: u64) {
        if self.session.is_none() {
            return;
        }
        // Forgotten here first; 21ID ends the session by itself if this does not arrive.
        let _ = self.send("DELETE", "/api/terminal/session", None);
        self.clear_session();
        self.view(ms, None, None);
    }

    /// Any touch of the panel, also scrolling and "Stay".
    pub fn touched(&mut self, ms: u64) {
        if self.session.is_none() || self.touched_ms.is_some_and(|t| ms < t + TOUCH_MS && !self.warning(ms)) {
            return;
        }
        self.touched_ms = Some(ms);
        let Some(a) = self.call(ms, "POST", "/api/terminal/session/touch", None) else { return };
        let left = serde_json::from_slice::<Value>(&a.body).ok().and_then(|v| v["expires_in"].as_u64()).unwrap_or(IDLE_S);
        if let Some(s) = &mut self.session {
            s.ends_ms = ms + left * 1000;
        }
    }

    fn warning(&self, ms: u64) -> bool {
        self.session.as_ref().is_some_and(|s| s.ends_ms.saturating_sub(ms) <= s.warn_s * 1000)
    }

    pub fn screen(&self, ms: u64) -> Screen {
        let clock = match self.epoch {
            Some((epoch, Some(offset))) => {
                let local = (epoch + ms / 1000) as i64 + offset;
                format!("{:02}:{:02}", local.rem_euclid(86_400) / 3600, local.rem_euclid(3600) / 60)
            }
            _ => String::new(),
        };
        Screen {
            mode: self.mode,
            title: self.title.clone(),
            subtitle: self.subtitle.clone(),
            clock,
            code: self.pairing.as_ref().map_or(String::new(), |p| p.code.clone()),
            card: self.card.clone(),
            page: self.page,
            pictures: self.pictures.clone(),
            toast: self.toast.clone(),
            signed_in: self.session.is_some(),
            warning: self.session.as_ref().filter(|_| self.warning(ms)).map(|s| (s.ends_ms.saturating_sub(ms)).div_ceil(1000)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    #[derive(Default)]
    struct Mock {
        log: Vec<String>,
        headers: Vec<String>,
        replies: HashMap<String, VecDeque<(u16, String)>>,
        token: Option<String>,
        down: bool,
    }

    impl Mock {
        fn on(&mut self, key: &str, status: u16, body: &str) {
            self.replies.entry(key.into()).or_default().push_back((status, body.into()));
        }
    }

    impl Backend for Mock {
        fn request(&mut self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<Answer, String> {
            if self.down {
                return Err("down".into());
            }
            let key = format!("{method} {}", path.trim_start_matches("/api/terminal"));
            self.log.push(format!("{key} {}", body.unwrap_or("")));
            self.headers = headers.iter().map(|(n, v)| format!("{n}: {v}")).collect();
            let (status, body) = self.replies.get_mut(&key).and_then(|q| q.pop_front()).unwrap_or((404, "{}".into()));
            Ok(Answer { status, body: body.into_bytes(), size: (0, 0) })
        }
        fn token(&mut self) -> Option<String> {
            self.token.clone()
        }
        fn set_token(&mut self, token: Option<&str>) -> Result<(), String> {
            self.token = token.map(String::from);
            Ok(())
        }
    }

    const BEAT: &str = r#"{"beat":"b1","interval_s":30,"server_time":1800000000,"offset_s":18000,"expires_in":null}"#;
    const BEAT_IN: &str = r#"{"beat":"b2","interval_s":30,"server_time":1800000000,"expires_in":60}"#;

    fn view(state: &str, session: &str) -> String {
        format!(
            r#"{{"state":"{state}","title":"Rooms","refresh_s":30,"session":{session},"view":{{"type":"AdaptiveCard","version":"1.5","body":[
              {{"type":"Input.ChoiceSet","id":"start","value":"1","choices":[{{"title":"A","value":"1"}},{{"title":"B","value":"2"}}]}}],
              "actions":[{{"type":"Action.Execute","verb":"confirm","title":"Book","data":{{"room":3}}}}]}}}}"#
        )
    }
    const SIGNED: &str = r#"{"token":"s1","nickname":"alice","expires_in":60,"warn_s":15}"#;

    fn paired(session: &str) -> Flow<Mock> {
        let mut m = Mock { token: Some("21term_x".into()), ..Default::default() };
        m.on("POST /heartbeat", 200, BEAT);
        m.on("POST /view", 200, &view("v1", session));
        let mut f = Flow::new(m, "en");
        f.tick(0);
        f
    }

    #[test]
    fn pairs_and_keeps_the_token() {
        let mut m = Mock::default();
        m.on("POST /pair", 200, r#"{"code":"K7QM-2F9D","pairing":"p","expires_in":600,"interval_s":3}"#);
        m.on("POST /pair/poll", 200, r#"{"status":"pending"}"#);
        m.on("POST /pair/poll", 200, r#"{"status":"paired","token":"21term_new"}"#);
        let mut f = Flow::new(m, "en");
        f.tick(0);
        assert_eq!((f.screen(0).mode, f.screen(0).code.as_str()), (Mode::Pairing, "K7QM-2F9D"));
        f.tick(3_000);
        f.tick(4_000);
        f.tick(6_000);
        assert_eq!(f.be.token.as_deref(), Some("21term_new"));
        assert_eq!(f.be.log.iter().filter(|l| l.starts_with("POST /pair/poll")).count(), 2);
    }

    #[test]
    fn headers_carry_token_beat_and_session_and_the_tap_sends_inputs() {
        let mut f = paired(SIGNED);
        assert_eq!(f.screen(0).mode, Mode::View);
        assert_eq!(f.screen(0).clock, "13:00");
        f.be.on("POST /session/touch", 200, r#"{"expires_in":60}"#);
        f.tap(1, 100);
        assert_eq!(f.card.inputs["start"], "2");
        f.be.on("POST /view", 200, &view("v2", r#"{"nickname":"alice","expires_in":60,"warn_s":15}"#));
        f.tap(2, 200);
        assert!(f.be.log.last().unwrap().contains(r#""event":"confirm""#));
        assert!(f.be.log.last().unwrap().contains(r#""values":{"room":3,"start":"2"}"#));
        assert!(f.be.headers.iter().any(|h| h == "X-Terminal-Session: s1"));
        assert!(f.be.headers.iter().any(|h| h == "X-Terminal-Beat: b1"));
        assert!(f.be.headers.iter().any(|h| h.starts_with("User-Agent: 21ID-Terminal/")));
    }

    #[test]
    fn warns_for_15_seconds_and_then_forgets_the_person() {
        let mut f = paired(SIGNED);
        assert_eq!(f.screen(44_000).warning, None);
        assert_eq!(f.screen(45_000).warning, Some(15));
        assert_eq!(f.screen(59_001).warning, Some(1));
        // "Stay": the warning goes.
        f.be.on("POST /session/touch", 200, r#"{"expires_in":60}"#);
        f.touched(50_000);
        assert_eq!(f.screen(50_000).warning, None);
        // Offline at the end: the view of the person still goes.
        f.be.down = true;
        f.tick(110_000);
        let s = f.screen(110_000);
        assert!(!s.signed_in && s.card.blocks.is_empty() && s.mode == Mode::Offline);
    }

    #[test]
    fn sign_out_ends_the_session_at_once() {
        let mut f = paired(SIGNED);
        f.be.on("DELETE /session", 204, "");
        f.be.on("POST /view", 200, &view("v9", "null"));
        f.signout(1_000);
        assert!(!f.screen(1_000).signed_in);
        assert!(f.be.log.iter().any(|l| l.starts_with("DELETE /session")));
        assert!(!f.be.headers.iter().any(|h| h.starts_with("X-Terminal-Session")));
    }

    #[test]
    fn stale_beat_is_repaired_revoked_forgets_cloned_blocks() {
        let mut f = paired("null");
        f.be.on("POST /heartbeat", 200, BEAT);
        f.be.on("POST /view", 409, r#"{"code":"stale_beat"}"#);
        f.be.on("POST /heartbeat", 200, BEAT_IN);
        f.be.on("POST /view", 200, &view("v2", "null"));
        f.tick(30_000);
        assert_eq!(f.screen(30_000).mode, Mode::View);
        f.be.on("POST /view", 401, r#"{"code":"terminal_cloned"}"#);
        f.home(31_000);
        assert_eq!(f.screen(31_000).mode, Mode::Blocked);
        let mut f = paired("null");
        f.be.on("POST /view", 401, r#"{"code":"terminal_revoked"}"#);
        f.home(1_000);
        assert_eq!(f.be.token, None);
    }

    #[test]
    fn offline_comes_back_and_a_broken_view_is_an_error_not_a_blank() {
        let mut f = paired("null");
        f.be.down = true;
        f.tick(30_000);
        assert_eq!(f.screen(30_000).mode, Mode::Offline);
        f.be.down = false;
        f.be.on("POST /heartbeat", 200, BEAT);
        f.be.on("POST /view", 200, r#"{"state":"v3","view":{"type":"AdaptiveCard","body":"x"}}"#);
        f.tick(36_000);
        assert_eq!(f.screen(36_000).mode, Mode::Broken);
        f.be.on("POST /view", 200, &view("v4", "null"));
        f.retry(37_000);
        f.tick(37_000);
        assert_eq!(f.screen(37_000).mode, Mode::View);
    }

    #[test]
    fn a_refresh_keeps_what_was_chosen() {
        let mut f = paired("null");
        f.tap(1, 100);
        f.be.on("POST /view", 200, &view("v1", "null"));
        f.tick(30_000);
        assert_eq!(f.card.inputs["start"], "2");
    }
}
