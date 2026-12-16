//! Pure schedule model: wire types, time formatting, visible-row selection, free slots, QR bitmap.
use serde::Deserialize;

pub const SLOTS_PER_PAGE: usize = 5;
pub const MAX_DURATIONS: usize = 5;
pub const URGENT_SECS: i64 = 600;
const SLOT_STEP: i64 = 900;
const SLOT_HORIZON: i64 = 12 * 3600;
const MAX_ROWS: usize = 3;

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Event {
    pub id: i64,
    pub start: i64,
    pub end: i64,
    pub title: String,
    pub owner: String,
    #[serde(default)]
    pub participants: Vec<String>,
    #[serde(default)]
    pub checked_in: bool,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Room {
    pub id: i64,
    pub name: String,
    pub location: String,
    #[serde(default)]
    pub capacity: i64,
    #[serde(default)]
    pub durations: Vec<i64>,
    #[serde(default)]
    pub events: Vec<Event>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Schedule {
    pub now: i64,
    pub offset: i64,
    pub rooms: Vec<Room>,
}

#[derive(Deserialize, Debug)]
pub struct Started {
    pub id: String,
    pub qr: String,
    pub interval: u64,
    pub expires_in: u64,
}

#[derive(Deserialize, Debug)]
pub struct Status {
    pub status: String,
}

#[derive(Deserialize, Debug)]
pub struct Exchange {
    pub exchange: String,
    pub command: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub summary: String,
    pub title: String,
    pub participants: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Visible {
    pub rows: Vec<Row>,
    pub ids: Vec<i64>,
    pub more: String,
    /// Window start to use when the overflow row is tapped.
    pub next_from: usize,
    pub urgent: bool,
}

fn civil(ts: i64, offset: i64) -> (i64, u32, u32, u32, u32) {
    let t = ts + offset;
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (secs / 3600) as u32, (secs % 3600 / 60) as u32)
}

pub fn hm(ts: i64, offset: i64) -> String {
    let (_, _, _, h, m) = civil(ts, offset);
    format!("{h:02}:{m:02}")
}

pub fn clock(ts: i64, offset: i64) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let (_, mo, d, h, m) = civil(ts, offset);
    format!("{d} {} {h:02}:{m:02}", MONTHS[(mo - 1) as usize])
}

/// "30m", "1h", "2h 39m".
pub fn span(secs: i64) -> String {
    let mins = (secs.max(0) + 59) / 60;
    match (mins / 60, mins % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

pub fn duration_label(minutes: i64) -> String {
    match minutes {
        60 => "1 hour".into(),
        m if m > 60 && m % 60 == 0 => format!("{} hours", m / 60),
        m => format!("{m} min"),
    }
}

pub fn slot_label(start: i64, minutes: i64, offset: i64) -> String {
    format!(
        "{}\n{}",
        hm(start, offset),
        hm(start + minutes * 60, offset)
    )
}

pub fn upcoming(room: &Room, now: i64) -> Vec<&Event> {
    let mut v: Vec<&Event> = room.events.iter().filter(|e| e.end > now).collect();
    v.sort_by_key(|e| (e.start, e.id));
    v
}

fn people(e: &Event) -> String {
    let mut all: Vec<&str> = vec![e.owner.as_str()];
    for p in &e.participants {
        if !all.contains(&p.as_str()) {
            all.push(p);
        }
    }
    let shown = all.iter().take(3).copied().collect::<Vec<_>>().join(", ");
    match all.len() {
        0..=3 => format!("Participants: {shown}"),
        n => format!("Participants: {shown} and {} others", n - 3),
    }
}

fn row(e: &Event, now: i64, offset: i64) -> Row {
    let range = format!("{}-{}", hm(e.start, offset), hm(e.end, offset));
    let summary = if e.start <= now {
        format!("now, until {}", hm(e.end, offset))
    } else {
        format!("in {} for {range}", span(e.start - now))
    };
    let state = if e.checked_in {
        "Checked in"
    } else {
        "Not checked in"
    };
    Row {
        summary,
        title: e.title.clone(),
        participants: people(e),
        detail: format!("{range}, {} - {state}", span(e.end - e.start)),
    }
}

/// At most 3 rows. With more than 3 upcoming events two are shown from `from` and the rest
/// collapse into one overflow row.
pub fn visible(room: &Room, now: i64, offset: i64, from: usize) -> Visible {
    let up = upcoming(room, now);
    let n = up.len();
    let urgent = up.first().is_some_and(|e| e.start - now <= URGENT_SECS);
    let (from, take) = if n <= MAX_ROWS {
        (0, n)
    } else {
        (if from < n { from } else { 0 }, MAX_ROWS - 1)
    };
    let shown = &up[from..(from + take).min(n)];
    let mut v = Visible {
        rows: shown.iter().map(|e| row(e, now, offset)).collect(),
        ids: shown.iter().map(|e| e.id).collect(),
        urgent,
        ..Visible::default()
    };
    if n > MAX_ROWS {
        let rest = from + take;
        if rest >= n {
            v.more = "Back to the earliest bookings".into();
            v.next_from = 0;
        } else {
            let list = up[rest..]
                .iter()
                .take(3)
                .map(|e| format!("{}-{}", hm(e.start, offset), hm(e.end, offset)))
                .collect::<Vec<_>>()
                .join(", ");
            let dots = if n - rest > 3 { ", ..." } else { "" };
            v.more = format!("Other bookings: {list}{dots}");
            v.next_from = rest;
        }
    }
    v
}

/// Free quarter-hour aligned starts (local time) for `minutes` within the next 12 hours.
pub fn free_slots(room: &Room, now: i64, offset: i64, minutes: i64) -> Vec<i64> {
    let len = minutes * 60;
    let first = (now + offset + SLOT_STEP - 1).div_euclid(SLOT_STEP) * SLOT_STEP - offset;
    let mut out = Vec::new();
    let mut s = first;
    while s < now + SLOT_HORIZON {
        if !room.events.iter().any(|e| e.start < s + len && e.end > s) {
            out.push(s);
        }
        s += SLOT_STEP;
    }
    out
}

/// One pixel per module plus a 4-module quiet zone, error correction H, RGB8. Returns (side, pixels).
pub fn qr_bitmap(text: &str) -> Result<(u32, Vec<u8>), String> {
    use qrcode::{Color, EcLevel, QrCode};
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::H)
        .map_err(|e| e.to_string())?;
    let w = code.width();
    let side = w + 8;
    let mut px = vec![255u8; side * side * 3];
    for (i, c) in code.to_colors().into_iter().enumerate() {
        if c == Color::Dark {
            let (x, y) = (i % w + 4, i / w + 4);
            let o = (y * side + x) * 3;
            px[o..o + 3].fill(0);
        }
    }
    Ok((side as u32, px))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: i64, start: i64, end: i64) -> Event {
        Event {
            id,
            start,
            end,
            title: format!("e{id}"),
            owner: "alice".into(),
            participants: vec!["alice".into(), "bob".into()],
            checked_in: false,
        }
    }

    fn room(events: Vec<Event>) -> Room {
        Room {
            id: 1,
            name: "MR1".into(),
            location: "Floor 2".into(),
            capacity: 8,
            durations: vec![15, 30, 60],
            events,
        }
    }

    // 2025-07-25 10:21:00 UTC
    const NOW: i64 = 1753438860;

    #[test]
    fn formats_time_with_offset() {
        assert_eq!(clock(NOW, 0), "25 July 10:21");
        assert_eq!(clock(NOW, 3 * 3600), "25 July 13:21");
        assert_eq!(clock(NOW + 15 * 3600, -3600), "26 July 00:21");
        assert_eq!(hm(0, 0), "00:00");
        assert_eq!(span(9540), "2h 39m");
        assert_eq!(span(1800), "30m");
    }

    #[test]
    fn parses_contract_schedule() {
        let js = r#"{"now":10,"offset":3600,"rooms":[{"id":2,"name":"A","location":"L","capacity":4,"durations":[15,30],"events":[{"id":9,"start":1,"end":2,"title":"t","owner":"o","participants":["p"],"checked_in":true}]}]}"#;
        let s: Schedule = serde_json::from_str(js).unwrap();
        assert_eq!(s.rooms[0].events[0].id, 9);
        assert!(s.rooms[0].events[0].checked_in);
    }

    #[test]
    fn small_schedule_has_no_overflow_and_urgency_uses_ten_minutes() {
        let r = room(vec![
            ev(2, NOW + 3600, NOW + 5400),
            ev(1, NOW + 600, NOW + 1800),
            ev(3, NOW - 3600, NOW - 60),
        ]);
        let v = visible(&r, NOW, 0, 0);
        assert_eq!(v.ids, vec![1, 2]);
        assert!(v.more.is_empty());
        assert!(v.urgent);
        assert!(v.rows[0].summary.starts_with("in 10m for 10:31-10:51"));
        let r = room(vec![ev(1, NOW + 601, NOW + 1800)]);
        assert!(!visible(&r, NOW, 0, 0).urgent);
    }

    #[test]
    fn ongoing_event_is_urgent_and_overflow_pages_cycle() {
        let evs: Vec<Event> = (0..6)
            .map(|i| ev(i, NOW - 60 + i * 3600, NOW + 1800 + i * 3600))
            .collect();
        let r = room(evs);
        let v = visible(&r, NOW, 0, 0);
        assert!(v.urgent);
        assert_eq!(v.ids, vec![0, 1]);
        assert!(v.rows[0].summary.starts_with("now, until"));
        assert!(v.more.starts_with("Other bookings: "));
        assert!(v.more.ends_with(", ..."));
        assert_eq!(v.next_from, 2);
        let v = visible(&r, NOW, 0, 2);
        assert_eq!(v.ids, vec![2, 3]);
        let v = visible(&r, NOW, 0, 4);
        assert_eq!(v.ids, vec![4, 5]);
        assert_eq!(v.next_from, 0);
        assert!(v.more.starts_with("Back"));
    }

    #[test]
    fn free_slots_skip_busy_times_and_respect_length() {
        let mut r = room(vec![ev(1, NOW + 540, NOW + 2340)]); // 10:30-11:00
        let s = free_slots(&r, NOW, 0, 15);
        assert_eq!(hm(s[0], 0), "11:00");
        r.events.clear();
        let s = free_slots(&r, NOW, 0, 15);
        assert_eq!(hm(s[0], 0), "10:30");
        assert!(s.len() >= 40);
        // 30-minute booking cannot start 15 minutes before an event
        let r = room(vec![ev(1, NOW + 1440, NOW + 3000)]); // 10:45-11:11
        assert!(!free_slots(&r, NOW, 0, 30).contains(&(NOW + 540)));
        assert_eq!(slot_label(NOW + 540, 15, 0), "10:30\n10:45");
    }

    #[test]
    fn free_slots_align_to_local_quarter_hours() {
        let r = room(vec![]);
        let s = free_slots(&r, NOW, 19800 + 2700 /* +06:15 */, 15);
        assert_eq!(hm(s[0], 19800 + 2700), "16:45");
    }

    #[test]
    fn labels() {
        assert_eq!(duration_label(15), "15 min");
        assert_eq!(duration_label(60), "1 hour");
        assert_eq!(duration_label(120), "2 hours");
    }

    #[test]
    fn qr_is_square_with_quiet_zone() {
        let (side, px) = qr_bitmap("https://example.org/device?user_code=ABCD-EFGH").unwrap();
        assert_eq!(px.len() as u32, side * side * 3);
        assert!(px[..(side as usize * 4 * 3)].iter().all(|&b| b == 255));
        assert!(px.contains(&0));
    }
}
