//! UI controller: a worker thread owns all state and I/O (`Flow`), the Slint thread only forwards
//! callbacks and renders `View` snapshots.
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use slint::{
    ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel,
};

#[path = "model.rs"]
mod model;
use model::{Exchange, Row, Schedule, Started, Status, MAX_DURATIONS, SLOTS_PER_PAGE};

const REFRESH_MS: u64 = 20_000;
const BOOK_IDLE_MS: u64 = 60_000;
const RESULT_MS: u64 = 4_000;
const SCAN_RETRY_MS: u64 = 1_500;
const SLOWDOWN_MS: u64 = 5_000;
const MAX_POLL_FAILS: u32 = 5;
const MIN_INTERVAL_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Room(usize),
    Select(usize),
    Duration(usize),
    Slot(usize),
    Action(String),
}

pub trait Backend {
    fn request(&mut self, method: &str, path: &str, body: Option<&str>) -> Result<String, String>;
    fn scan(&mut self) -> Result<Option<(String, String)>, String>;
    fn finish(&mut self, command: &str) -> Result<String, String>;
    /// Configured camera entries `{id, horizontal, vertical}` sent with new actions.
    fn cameras(&mut self) -> Vec<Value> {
        Vec::new()
    }
}

struct Device;

impl Backend for Device {
    fn cameras(&mut self) -> Vec<Value> {
        crate::settings::cameras()
    }

    fn request(&mut self, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
        crate::network::request(method, path, body)
    }

    #[cfg(target_os = "espidf")]
    fn scan(&mut self) -> Result<Option<(String, String)>, String> {
        // nfc::scan re-initialises the reader itself (retry every 5 s).
        crate::nfc::scan()
    }

    #[cfg(target_os = "espidf")]
    fn finish(&mut self, command: &str) -> Result<String, String> {
        crate::nfc::finish(command)
    }

    #[cfg(not(target_os = "espidf"))]
    fn scan(&mut self) -> Result<Option<(String, String)>, String> {
        Ok(None)
    }

    #[cfg(not(target_os = "espidf"))]
    fn finish(&mut self, _command: &str) -> Result<String, String> {
        Err("no NFC reader on this target".into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Page {
    Schedule,
    Book,
    Auth,
    Result,
}

impl Page {
    fn as_str(self) -> &'static str {
        match self {
            Page::Schedule => "schedule",
            Page::Book => "book",
            Page::Auth => "auth",
            Page::Result => "result",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    page: &'static str,
    room_names: Vec<String>,
    room_index: i32,
    clock: String,
    rows: Vec<Row>,
    selected: i32,
    urgent: bool,
    location: String,
    durations: Vec<String>,
    duration_index: i32,
    slots: Vec<String>,
    slot_index: i32,
    message: String,
    qr: Option<(u32, Vec<u8>)>,
    more: String,
}

struct Act {
    id: String,
    kind: &'static str,
    interval_ms: u64,
    next_poll: u64,
    next_scan: u64,
    deadline: u64,
    fails: u32,
    prompt: String,
    qr: Option<(u32, Vec<u8>)>,
}

pub struct Flow<B: Backend> {
    be: B,
    sched: Option<Schedule>,
    fetched_ms: u64,
    last_refresh: Option<u64>,
    offline: bool,
    room: usize,
    sel: usize,
    from: usize,
    page: Page,
    dur: usize,
    slot_page: usize,
    act: Option<Act>,
    notice: Option<String>,
    message: String,
    since: u64,
}

fn kind_of(a: &str) -> Option<&'static str> {
    match a {
        "checkin" => Some("checkin"),
        "cancel" => Some("cancel"),
        "report" => Some("report"),
        _ => None,
    }
}

impl<B: Backend> Flow<B> {
    pub fn new(be: B) -> Self {
        Flow {
            be,
            sched: None,
            fetched_ms: 0,
            last_refresh: None,
            offline: false,
            room: 0,
            sel: 0,
            from: 0,
            page: Page::Schedule,
            dur: 0,
            slot_page: 0,
            act: None,
            notice: None,
            message: String::new(),
            since: 0,
        }
    }

    fn now(&self, ms: u64) -> i64 {
        self.sched.as_ref().map_or(0, |s| {
            s.now + ((ms.saturating_sub(self.fetched_ms)) / 1000) as i64
        })
    }

    fn room_ref(&self) -> Option<&model::Room> {
        self.sched.as_ref().and_then(|s| s.rooms.get(self.room))
    }

    fn visible(&self, ms: u64) -> model::Visible {
        match (&self.sched, self.room_ref()) {
            (Some(s), Some(r)) => model::visible(r, self.now(ms), s.offset, self.from),
            _ => model::Visible::default(),
        }
    }

    fn durations(&self) -> Vec<i64> {
        self.room_ref()
            .map(|r| r.durations.iter().copied().take(MAX_DURATIONS).collect())
            .unwrap_or_default()
    }

    fn slots(&self, ms: u64) -> Vec<i64> {
        let (Some(s), Some(r)) = (&self.sched, self.room_ref()) else {
            return vec![];
        };
        match self.durations().get(self.dur) {
            Some(&m) => model::free_slots(r, self.now(ms), s.offset, m),
            None => vec![],
        }
    }

    fn refresh(&mut self, ms: u64) {
        self.last_refresh = Some(ms);
        let res = self
            .be
            .request("GET", "/v1/schedule", None)
            .and_then(|b| serde_json::from_str::<Schedule>(&b).map_err(|e| e.to_string()));
        match res {
            Ok(s) => {
                let id = self.room_ref().map(|r| r.id);
                self.room = id
                    .and_then(|id| s.rooms.iter().position(|r| r.id == id))
                    .unwrap_or(0);
                self.sched = Some(s);
                self.fetched_ms = ms;
                self.offline = false;
                let n = self.visible(ms).rows.len();
                if self.sel >= n {
                    self.sel = 0;
                }
                if self.dur >= self.durations().len() {
                    self.dur = 0;
                }
            }
            Err(_) => self.offline = true,
        }
    }

    fn finish_with(&mut self, ms: u64, text: String) {
        self.act = None;
        self.notice = None;
        self.message = text;
        self.page = Page::Result;
        self.since = ms;
        self.last_refresh = None;
    }

    fn start(
        &mut self,
        ms: u64,
        kind: &'static str,
        event_id: Option<i64>,
        slot: Option<(i64, i64)>,
        prompt: String,
    ) {
        let Some(room_id) = self.room_ref().map(|r| r.id) else {
            return;
        };
        let mut body = Map::new();
        body.insert("room_id".into(), json!(room_id));
        body.insert("action".into(), json!(kind));
        if let Some(id) = event_id {
            body.insert("event_id".into(), json!(id));
        }
        if let Some((start, minutes)) = slot {
            body.insert("start".into(), json!(start));
            body.insert("duration".into(), json!(minutes));
        }
        // Cameras only ever accompany a check-in; every other action is QR-only.
        let cams = if kind == "checkin" {
            self.be.cameras()
        } else {
            Vec::new()
        };
        let had_cams = !cams.is_empty();
        let send = |be: &mut B, body: &Map<String, Value>| {
            be.request("POST", "/v1/actions", Some(&Value::Object(body.clone()).to_string()))
                .and_then(|b| serde_json::from_str::<Started>(&b).map_err(|e| e.to_string()))
        };
        if had_cams {
            body.insert("cameras".into(), Value::Array(cams));
        }
        let mut res = send(&mut self.be, &body);
        // Only a definite 4xx rejection means the backend created no action; timeouts, 5xx and
        // transport errors are ambiguous, so a retry could start a second action.
        let rejected = matches!(&res, Err(e) if e.strip_prefix("HTTP 4")
            .is_some_and(|r| r.len() == 2 && r.bytes().all(|c| c.is_ascii_digit()) && !r.starts_with("08") && !r.starts_with("29")));
        if had_cams && rejected {
            // A rejected camera must never block ordinary QR verification.
            body.remove("cameras");
            res = send(&mut self.be, &body);
        }
        match res {
            Ok(st) => {
                let qr = model::qr_bitmap(&st.qr).ok();
                let interval_ms = (st.interval * 1000).max(MIN_INTERVAL_MS);
                self.act = Some(Act {
                    id: st.id,
                    kind,
                    interval_ms,
                    next_poll: ms + interval_ms,
                    next_scan: ms,
                    deadline: ms + st.expires_in * 1000,
                    fails: 0,
                    prompt,
                    qr,
                });
                self.notice = None;
                self.page = Page::Auth;
                self.since = ms;
            }
            Err(e) => self.finish_with(ms, format!("Could not start: {e}")),
        }
    }

    fn drop_action(&mut self) {
        if let Some(a) = self.act.take() {
            let _ = self
                .be
                .request("DELETE", &format!("/v1/actions/{}", a.id), None);
        }
    }

    pub fn handle(&mut self, cmd: Cmd, ms: u64) {
        self.since = ms;
        match cmd {
            Cmd::Room(i) => {
                if self.page == Page::Schedule
                    && self.sched.as_ref().is_some_and(|s| i < s.rooms.len())
                {
                    self.room = i;
                    self.sel = 0;
                    self.from = 0;
                    self.dur = 0;
                }
            }
            Cmd::Select(i) => {
                if self.page == Page::Schedule && i < self.visible(ms).rows.len() {
                    self.sel = i;
                }
            }
            Cmd::Duration(i) => {
                if self.page == Page::Book && i < self.durations().len() {
                    self.dur = i;
                    self.slot_page = 0;
                }
            }
            Cmd::Slot(i) => {
                if self.page != Page::Book {
                    return;
                }
                let (Some(&minutes), Some(&start)) = (
                    self.durations().get(self.dur),
                    self.slots(ms).get(self.slot_page * SLOTS_PER_PAGE + i),
                ) else {
                    return;
                };
                let off = self.sched.as_ref().map_or(0, |s| s.offset);
                let name = self.room_ref().map(|r| r.name.clone()).unwrap_or_default();
                let prompt = format!(
                    "Verify and book {name} for {}-{}",
                    model::hm(start, off),
                    model::hm(start + minutes * 60, off)
                );
                self.start(ms, "book", None, Some((start, minutes)), prompt);
            }
            Cmd::Action(a) => self.action(&a, ms),
        }
    }

    fn action(&mut self, a: &str, ms: u64) {
        match a {
            "new" if self.page == Page::Schedule && self.room_ref().is_some() => {
                self.page = Page::Book;
                self.dur = 0;
                self.slot_page = 0;
            }
            "more" if self.page == Page::Schedule => self.from = self.visible(ms).next_from,
            "next" if self.page == Page::Book => {
                if (self.slot_page + 1) * SLOTS_PER_PAGE < self.slots(ms).len() {
                    self.slot_page += 1;
                }
            }
            "prev" if self.page == Page::Book => self.slot_page = self.slot_page.saturating_sub(1),
            "back" => match self.page {
                Page::Schedule => {}
                Page::Auth => {
                    self.drop_action();
                    self.page = Page::Schedule;
                }
                Page::Book => self.page = Page::Schedule,
                Page::Result => {
                    self.page = Page::Schedule;
                    self.last_refresh = None;
                }
            },
            other => {
                let Some(kind) = kind_of(other) else { return };
                if self.page != Page::Schedule {
                    return;
                }
                let vis = self.visible(ms);
                let Some(&id) = vis.ids.get(self.sel) else {
                    return;
                };
                let title = vis.rows[self.sel].title.clone();
                let verb = match kind {
                    "checkin" => "check in to",
                    "cancel" => "cancel",
                    _ => "report",
                };
                self.start(
                    ms,
                    kind,
                    Some(id),
                    None,
                    format!("Verify to {verb} \"{title}\""),
                );
            }
        }
    }

    pub fn tick(&mut self, ms: u64) {
        match self.page {
            Page::Schedule => {
                if self
                    .last_refresh
                    .map_or(true, |t| ms.saturating_sub(t) >= REFRESH_MS)
                {
                    self.refresh(ms);
                }
            }
            Page::Book => {
                if ms.saturating_sub(self.since) >= BOOK_IDLE_MS {
                    self.page = Page::Schedule;
                }
            }
            Page::Result => {
                if ms.saturating_sub(self.since) >= RESULT_MS {
                    self.page = Page::Schedule;
                }
            }
            Page::Auth => self.tick_auth(ms),
        }
    }

    fn tick_auth(&mut self, ms: u64) {
        let Some(a) = self.act.as_ref() else {
            self.page = Page::Schedule;
            return;
        };
        if ms >= a.deadline {
            self.drop_action();
            self.finish_with(ms, "Request expired".into());
            return;
        }
        let (id, poll_due, scan_due) = (a.id.clone(), ms >= a.next_poll, ms >= a.next_scan);
        if scan_due {
            self.try_card(&id, ms);
            if self.page != Page::Auth {
                return;
            }
        }
        if poll_due {
            let res = self
                .be
                .request("POST", &format!("/v1/actions/{id}/poll"), Some("{}"));
            self.on_status(&id, ms, res, true);
        }
    }

    fn try_card(&mut self, id: &str, ms: u64) {
        if let Some(a) = self.act.as_mut() {
            a.next_scan = ms + SCAN_RETRY_MS;
        }
        let (uid, challenge) = match self.be.scan() {
            Ok(Some(c)) => c,
            _ => return,
        };
        let start = json!({"uid": uid, "challenge": challenge}).to_string();
        let res = self
            .be
            .request(
                "POST",
                &format!("/v1/actions/{id}/card/start"),
                Some(&start),
            )
            .and_then(|b| serde_json::from_str::<Exchange>(&b).map_err(|e| e.to_string()));
        let ex = match res {
            Ok(x) => x,
            Err(_) => return self.card_failed(),
        };
        let response = match self.be.finish(&ex.command) {
            Ok(r) => r,
            Err(_) => return self.card_failed(),
        };
        let fin = json!({"exchange": ex.exchange, "response": response}).to_string();
        let res = self
            .be
            .request("POST", &format!("/v1/actions/{id}/card/finish"), Some(&fin));
        self.on_status(id, ms, res, false);
    }

    fn card_failed(&mut self) {
        self.notice = Some("Card not accepted. Hold it on the reader and try again.".into());
    }

    fn on_status(&mut self, id: &str, ms: u64, res: Result<String, String>, polled: bool) {
        // A response for an action that is no longer current is dropped.
        let Some(a) = self.act.as_mut().filter(|a| a.id == id) else {
            return;
        };
        if polled {
            a.next_poll = ms + a.interval_ms;
        }
        let status =
            match res.and_then(|b| serde_json::from_str::<Status>(&b).map_err(|e| e.to_string())) {
                Ok(s) => {
                    a.fails = 0;
                    s.status
                }
                Err(e) => {
                    if polled {
                        if e.contains("429") {
                            a.interval_ms += SLOWDOWN_MS;
                            a.next_poll = ms + a.interval_ms;
                        } else {
                            a.fails += 1;
                            if a.fails >= MAX_POLL_FAILS {
                                self.drop_action();
                                self.finish_with(ms, "Lost connection to the server".into());
                            }
                        }
                    } else {
                        self.card_failed();
                    }
                    return;
                }
            };
        let kind = a.kind;
        let text = match (status.as_str(), kind) {
            ("pending", _) => return,
            ("approved", "book") => "Room booked",
            ("approved", "checkin") => "Checked in",
            ("approved", "cancel") => "Booking cancelled",
            ("approved", _) => "Report sent",
            ("denied", _) => "Not allowed for this account",
            ("expired", _) => "Request expired",
            ("conflict", "book") => "That time is no longer free",
            ("conflict", _) => "The booking has changed",
            _ => "Unexpected response from the server",
        };
        self.finish_with(ms, text.into());
    }

    pub fn view(&self, ms: u64) -> View {
        let s = self.sched.as_ref();
        let off = s.map_or(0, |s| s.offset);
        let vis = self.visible(ms);
        let durs = self.durations();
        let slots = if self.page == Page::Book {
            self.slots(ms)
        } else {
            vec![]
        };
        let minutes = durs.get(self.dur).copied().unwrap_or(0);
        let page_slots: Vec<String> = slots
            .iter()
            .skip(self.slot_page * SLOTS_PER_PAGE)
            .take(SLOTS_PER_PAGE)
            .map(|&t| model::slot_label(t, minutes, off))
            .collect();
        let mut clock = if s.is_some() {
            model::clock(self.now(ms), off)
        } else {
            "Connecting...".into()
        };
        if self.offline && s.is_some() {
            clock.push_str(" (offline)");
        }
        let message = match self.page {
            Page::Schedule if s.is_none() => {
                if self.offline {
                    "Offline: cannot load the schedule.\nRetrying...".to_string()
                } else {
                    "Connecting...".to_string()
                }
            }
            Page::Schedule if self.room_ref().is_none() => "No rooms in the schedule".to_string(),
            Page::Auth => {
                let a = self.act.as_ref();
                let base = a.map_or(String::new(), |a| a.prompt.clone());
                match &self.notice {
                    Some(n) => format!("{base}\n\n{n}"),
                    None => base,
                }
            }
            _ => self.message.clone(),
        };
        View {
            page: self.page.as_str(),
            room_names: s.map_or(vec![], |s| s.rooms.iter().map(|r| r.name.clone()).collect()),
            room_index: self.room as i32,
            clock,
            rows: vis.rows,
            selected: self.sel as i32,
            urgent: vis.urgent && self.page == Page::Schedule,
            location: self.room_ref().map_or(String::new(), |r| {
                format!("{}  -  up to {} people", r.location, r.capacity)
            }),
            durations: durs.iter().map(|&m| model::duration_label(m)).collect(),
            duration_index: self.dur as i32,
            slots: page_slots,
            slot_index: -1,
            message,
            qr: if self.page == Page::Auth {
                self.act.as_ref().and_then(|a| a.qr.clone())
            } else {
                None
            },
            more: vis.more,
        }
    }
}

/// Persistent models, created once on the UI thread and refilled in place.
struct Models {
    rooms: Rc<VecModel<SharedString>>,
    events: Rc<VecModel<crate::EventRow>>,
    durations: Rc<VecModel<SharedString>>,
    slots: Rc<VecModel<SharedString>>,
}

impl Models {
    fn new(ui: &crate::Terminal) -> Self {
        let m = Models {
            rooms: Rc::new(VecModel::default()),
            events: Rc::new(VecModel::default()),
            durations: Rc::new(VecModel::default()),
            slots: Rc::new(VecModel::default()),
        };
        ui.set_room_names(ModelRc::from(m.rooms.clone()));
        ui.set_events(ModelRc::from(m.events.clone()));
        ui.set_durations(ModelRc::from(m.durations.clone()));
        ui.set_slots(ModelRc::from(m.slots.clone()));
        m
    }
}

fn render(ui: &crate::Terminal, m: &Models, v: View) {
    fn strings(v: Vec<String>) -> Vec<SharedString> {
        v.into_iter().map(SharedString::from).collect()
    }
    m.rooms.set_vec(strings(v.room_names));
    ui.set_room_index(v.room_index);
    ui.set_clock(v.clock.into());
    let rows: Vec<crate::EventRow> = v
        .rows
        .into_iter()
        .map(|r| crate::EventRow {
            summary: r.summary.into(),
            title: r.title.into(),
            participants: r.participants.into(),
            detail: r.detail.into(),
        })
        .collect();
    m.events.set_vec(rows);
    ui.set_selected(v.selected);
    ui.set_urgent(v.urgent);
    ui.set_location(v.location.into());
    m.durations.set_vec(strings(v.durations));
    ui.set_duration_index(v.duration_index);
    m.slots.set_vec(strings(v.slots));
    ui.set_slot_index(v.slot_index);
    ui.set_message(v.message.into());
    ui.set_more(v.more.into());
    if let Some((side, px)) = v.qr {
        let buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&px, side, side);
        ui.set_qr(Image::from_rgb8(buf));
    }
    ui.set_page(v.page.into());
}

/// Worker -> UI hand-off. The worker never touches Slint (not even `Weak`/event-loop proxies);
/// the UI thread polls this slot from a timer.
type Slot = Arc<Mutex<Option<View>>>;

/// Commands that block the worker on the network; the UI shows `waiting` and ignores input until done.
fn is_net(c: &Cmd) -> bool {
    match c {
        Cmd::Slot(_) => true,
        Cmd::Action(a) => matches!(a.as_str(), "checkin" | "cancel" | "report" | "back"),
        _ => false,
    }
}

fn worker(rx: mpsc::Receiver<Cmd>, slot: Slot, pending: Arc<AtomicUsize>) {
    let mut flow = Flow::new(Device);
    let t0 = Instant::now();
    // Publish the loading view before any slow hardware/network work so the screen is never blank.
    let first = flow.view(0);
    let mut last: Option<View> = Some(first.clone());
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(first);
    #[cfg(target_os = "espidf")]
    if let Err(e) = crate::nfc::init() {
        log::warn!("NFC init failed at boot, scan will retry: {e}");
    }
    loop {
        let first = rx.recv_timeout(Duration::from_millis(200));
        let ms = t0.elapsed().as_millis() as u64;
        match first {
            Ok(c) => {
                let mut done = usize::from(is_net(&c));
                flow.handle(c, ms);
                while let Ok(c) = rx.try_recv() {
                    done += usize::from(is_net(&c));
                    flow.handle(c, t0.elapsed().as_millis() as u64);
                }
                let v = flow.view(t0.elapsed().as_millis() as u64);
                if last.as_ref() != Some(&v) {
                    last = Some(v.clone());
                    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(v);
                }
                // Cleared after the result view is published so the spinner never hides stale UI.
                if done > 0 {
                    pending.fetch_sub(done, Ordering::SeqCst);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let ms = t0.elapsed().as_millis() as u64;
        flow.tick(ms);
        let v = flow.view(t0.elapsed().as_millis() as u64);
        if last.as_ref() != Some(&v) {
            last = Some(v.clone());
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(v);
        }
    }
}

/// Forward a UI command to the worker. Ignored while a network command is still running
/// (duplicate taps); network commands raise `pending` so the UI shows the waiting overlay.
fn send(tx: &mpsc::Sender<Cmd>, pending: &AtomicUsize, c: Cmd) {
    if pending.load(Ordering::SeqCst) > 0 {
        return;
    }
    let net = is_net(&c);
    if net {
        pending.fetch_add(1, Ordering::SeqCst);
    }
    if tx.send(c).is_err() && net {
        pending.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn run() -> Result<(), String> {
    let ui = crate::Terminal::new().map_err(|e| e.to_string())?;
    crate::settings::install(&ui);
    let (tx, rx) = mpsc::channel::<Cmd>();
    let pending = Arc::new(AtomicUsize::new(0));
    {
        let (tx, p) = (tx.clone(), pending.clone());
        ui.on_room(move |i| send(&tx, &p, Cmd::Room(i.max(0) as usize)));
    }
    {
        let (tx, p) = (tx.clone(), pending.clone());
        ui.on_select_event(move |i| send(&tx, &p, Cmd::Select(i.max(0) as usize)));
    }
    {
        let (tx, p) = (tx.clone(), pending.clone());
        ui.on_duration(move |i| send(&tx, &p, Cmd::Duration(i.max(0) as usize)));
    }
    {
        let (tx, p) = (tx.clone(), pending.clone());
        ui.on_slot(move |i| send(&tx, &p, Cmd::Slot(i.max(0) as usize)));
    }
    {
        let p = pending.clone();
        ui.on_action(move |a| send(&tx, &p, Cmd::Action(a.to_string())));
    }
    let models = Models::new(&ui);
    let slot: Slot = Arc::new(Mutex::new(None));
    let wslot = slot.clone();
    let wpending = pending.clone();
    std::thread::Builder::new()
        .name("flow".into())
        .stack_size(24 * 1024)
        .spawn(move || worker(rx, wslot, wpending))
        .map_err(|e| e.to_string())?;
    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(40),
        move || {
            let v = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            let Some(ui) = weak.upgrade() else { return };
            if let Some(v) = v {
                render(&ui, &models, v);
            }
            ui.set_waiting(pending.load(Ordering::SeqCst) > 0);
        },
    );
    let r = ui.run().map_err(|e| e.to_string());
    drop(timer);
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    #[derive(Default)]
    struct Mock {
        log: Vec<String>,
        replies: HashMap<String, VecDeque<Result<String, String>>>,
        card: Option<(String, String)>,
        cams: Vec<Value>,
    }

    impl Mock {
        fn on(&mut self, key: &str, r: Result<&str, &str>) {
            self.replies
                .entry(key.into())
                .or_default()
                .push_back(r.map(String::from).map_err(String::from));
        }
    }

    impl Backend for Mock {
        fn request(&mut self, m: &str, p: &str, b: Option<&str>) -> Result<String, String> {
            let key = format!("{m} {p}");
            self.log.push(match b {
                Some(b) => format!("{key} {b}"),
                None => key.clone(),
            });
            self.replies
                .get_mut(&key)
                .and_then(|q| q.pop_front())
                .unwrap_or(Err("unexpected".into()))
        }
        fn cameras(&mut self) -> Vec<Value> {
            self.cams.clone()
        }
        fn scan(&mut self) -> Result<Option<(String, String)>, String> {
            Ok(self.card.take())
        }
        fn finish(&mut self, c: &str) -> Result<String, String> {
            Ok(format!("00{c}"))
        }
    }

    const NOW: i64 = 1753438860;

    fn schedule() -> String {
        format!(
            r#"{{"now":{NOW},"offset":0,"rooms":[
              {{"id":7,"name":"MR1","location":"Floor 2","capacity":8,"durations":[15,30],"events":[
                {{"id":42,"start":{},"end":{},"title":"Standup","owner":"alice","participants":["bob"],"checked_in":false}}]}},
              {{"id":8,"name":"MR2","location":"Floor 3","capacity":4,"durations":[30],"events":[]}}]}}"#,
            NOW + 300,
            NOW + 1800
        )
    }

    fn started(id: &str) -> String {
        format!(
            r#"{{"id":"{id}","qr":"https://id.example/d?c=ABCD","interval":2,"expires_in":120}}"#
        )
    }

    fn flow() -> Flow<Mock> {
        let mut m = Mock::default();
        m.on("GET /v1/schedule", Ok(&schedule()));
        let mut f = Flow::new(m);
        f.tick(0);
        f
    }

    #[test]
    fn schedule_view_is_urgent_and_selectable() {
        let mut f = flow();
        let v = f.view(0);
        assert_eq!(v.rows.len(), 1);
        assert!(v.urgent);
        assert_eq!(v.room_names, vec!["MR1", "MR2"]);
        f.handle(Cmd::Select(5), 1);
        assert_eq!(f.view(1).selected, 0);
        f.handle(Cmd::Room(1), 1);
        let v = f.view(1);
        assert!(v.rows.is_empty() && !v.urgent);
        assert_eq!(v.durations, vec!["30 min"]);
    }

    fn cam_flow() -> Flow<Mock> {
        let mut m = Mock::default();
        m.cams = vec![json!({"id":"c1","horizontal":60,"vertical":60})];
        m.on("GET /v1/schedule", Ok(&schedule()));
        let mut f = Flow::new(m);
        f.tick(0);
        f
    }

    #[test]
    fn cameras_sent_only_on_checkin_and_dropped_when_rejected() {
        let mut f = cam_flow();
        f.be.on("POST /v1/actions", Err("HTTP 403"));
        f.be.on("POST /v1/actions", Ok(&started("a1")));
        f.handle(Cmd::Action("checkin".into()), 100);
        let posts: Vec<_> = f.be.log.iter().filter(|l| l.starts_with("POST /v1/actions ")).collect();
        assert_eq!(posts.len(), 2);
        assert!(posts[0].contains(r#""cameras""#));
        assert!(!posts[1].contains(r#""cameras""#));
        assert!(f.act.is_some());

        let mut f = cam_flow();
        f.be.on("POST /v1/actions", Ok(&started("a2")));
        f.handle(Cmd::Action("cancel".into()), 100);
        assert!(f.be.log.iter().filter(|l| l.starts_with("POST /v1/actions ")).all(|l| !l.contains("cameras")));
    }

    #[test]
    fn checkin_selected_event_needs_public_select_then_approves_once() {
        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("a1")));
        f.be.on("POST /v1/actions/a1/poll", Ok(r#"{"status":"pending"}"#));
        f.be.on("POST /v1/actions/a1/poll", Ok(r#"{"status":"approved"}"#));
        f.handle(Cmd::Action("checkin".into()), 100);
        assert!(f
            .be
            .log
            .iter()
            .any(|l| l.contains(r#""event_id":42"#) && l.contains(r#""action":"checkin""#)));
        let v = f.view(100);
        assert_eq!(v.page, "auth");
        assert!(v.qr.is_some());
        f.tick(1_000); // not due
        assert_eq!(f.be.log.iter().filter(|l| l.contains("/poll")).count(), 0);
        f.tick(2_200);
        assert_eq!(f.view(2_200).page, "auth");
        f.tick(4_300);
        let v = f.view(4_300);
        assert_eq!((v.page, v.message.as_str()), ("result", "Checked in"));
        f.tick(4_400);
        assert_eq!(f.be.log.iter().filter(|l| l.contains("/poll")).count(), 2);
        f.tick(4_300 + RESULT_MS);
        assert_eq!(f.view(9_000).page, "schedule");
    }

    #[test]
    fn booking_flow_sends_slot_and_duration() {
        let mut f = flow();
        // MR2 has no events, so the first quarter-hour slot is free.
        f.handle(Cmd::Room(1), 10);
        f.handle(Cmd::Action("new".into()), 10);
        assert_eq!(f.view(10).page, "book");
        f.handle(Cmd::Duration(0), 10);
        let v = f.view(10);
        assert_eq!(v.slots.len(), SLOTS_PER_PAGE);
        f.be.on("POST /v1/actions", Ok(&started("b1")));
        f.handle(Cmd::Slot(0), 10);
        let body = f.be.log.last().unwrap();
        assert!(body.contains(r#""action":"book""#) && body.contains(r#""duration":30"#));
        assert!(body.contains(&format!(r#""start":{}"#, NOW + 540)));
        assert!(body.contains(r#""room_id":8"#));
        assert_eq!(f.view(10).page, "auth");
    }

    #[test]
    fn slowdown_backs_off_and_back_cancels() {
        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("c1")));
        f.be.on("POST /v1/actions/c1/poll", Err("HTTP 429"));
        f.be.on("DELETE /v1/actions/c1", Ok("{}"));
        f.handle(Cmd::Action("cancel".into()), 0);
        f.tick(2_000);
        assert_eq!(f.act.as_ref().unwrap().interval_ms, 2_000 + SLOWDOWN_MS);
        assert_eq!(f.act.as_ref().unwrap().next_poll, 2_000 + 7_000);
        f.handle(Cmd::Action("back".into()), 3_000);
        assert!(f.be.log.contains(&"DELETE /v1/actions/c1".to_string()));
        assert_eq!(f.view(3_000).page, "schedule");
        // late poll result for the cancelled action is ignored
        f.on_status("c1", 4_000, Ok(r#"{"status":"approved"}"#.into()), true);
        assert_eq!(f.view(4_000).page, "schedule");
    }

    #[test]
    fn expiry_conflict_and_repeated_failures_end_with_result() {
        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("d1")));
        f.be.on("DELETE /v1/actions/d1", Ok("{}"));
        f.handle(Cmd::Action("report".into()), 0);
        f.tick(120_000);
        assert_eq!(f.view(120_000).message, "Request expired");

        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("d2")));
        f.be.on("POST /v1/actions/d2/poll", Ok(r#"{"status":"conflict"}"#));
        f.handle(Cmd::Action("report".into()), 0);
        f.tick(2_000);
        assert_eq!(f.view(2_000).message, "The booking has changed");

        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("d3")));
        f.be.on("DELETE /v1/actions/d3", Ok("{}"));
        f.handle(Cmd::Action("report".into()), 0);
        for i in 1..=MAX_POLL_FAILS as u64 {
            f.tick(i * 2_000);
        }
        assert_eq!(f.view(10_000).message, "Lost connection to the server");
    }

    #[test]
    fn card_tap_runs_exchange_and_approves() {
        let mut f = flow();
        f.be.on("POST /v1/actions", Ok(&started("e1")));
        f.be.on(
            "POST /v1/actions/e1/card/start",
            Ok(r#"{"exchange":"x1","command":"AABB"}"#),
        );
        f.be.on(
            "POST /v1/actions/e1/card/finish",
            Ok(r#"{"status":"approved"}"#),
        );
        f.handle(Cmd::Action("cancel".into()), 0);
        f.be.card = Some(("04A1B2C3".into(), "AF0102".into()));
        f.tick(100);
        assert!(f
            .be
            .log
            .iter()
            .any(|l| l.contains("card/start") && l.contains("04A1B2C3")));
        assert!(f
            .be
            .log
            .iter()
            .any(|l| l.contains("card/finish") && l.contains("00AABB") && l.contains("x1")));
        assert_eq!(f.view(100).message, "Booking cancelled");
    }

    #[test]
    fn failed_start_and_offline_refresh_are_visible() {
        let mut f = flow();
        f.be.on("POST /v1/actions", Err("HTTP 503"));
        f.handle(Cmd::Action("checkin".into()), 0);
        assert!(f.view(0).message.contains("HTTP 503"));
        let mut f = flow();
        f.be.on("GET /v1/schedule", Err("down"));
        f.tick(REFRESH_MS + 1);
        assert!(f.view(REFRESH_MS + 1).clock.ends_with("(offline)"));
        assert_eq!(f.view(0).rows.len(), 1);
    }
}
