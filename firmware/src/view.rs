//! A 21ID view (the Adaptive Cards 1.5 subset of docs/screen/view-format) flattened for the panel:
//! a vertical list of blocks, each a row of cells, each a column of leaves. Pure, so the host tests it.
//! 21ID checks views before they arrive; whatever is still wrong here is left out, never a crash.
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const MAX_ELEMENTS: usize = 80;
const MAX_DEPTH: usize = 8;
pub const GAP: i32 = 12;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tone {
    #[default]
    Plain,
    Subtle,
    Accent,
    Good,
    Warning,
    Attention,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Surface {
    #[default]
    None,
    Emphasis,
    Accent,
    Good,
    Warning,
    Attention,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    Text,
    Image,
    Fact,
    Button,
    Choice,
    Stepper,
    Toggle,
    /// Keeps the columns of a half-filled row of choices.
    Blank,
}

/// What a tap on something means.
#[derive(Clone, Debug, PartialEq)]
pub enum Tap {
    Send { event: String, data: Map<String, Value>, inputs: bool },
    Choose { id: String, value: String, many: bool },
    Step { id: String, by: i64, min: i64, max: i64 },
    Toggle { id: String },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Leaf {
    pub kind: Kind,
    pub text: String,
    /// The value of a fact; the address of an image; the input id of a choice, stepper or toggle.
    pub extra: String,
    /// The value a choice stands for.
    pub value: String,
    pub size: i32,
    pub bold: bool,
    pub tone: Tone,
    /// 0 left, 1 centre, 2 right.
    pub align: i32,
    /// 0: as many as needed; -1: one line at its natural width.
    pub lines: i32,
    pub gap: i32,
    pub separator: bool,
    /// "positive", "destructive" or "".
    pub style: &'static str,
    /// Index into `Card::taps`, or -1.
    pub tap: i32,
    /// The "more" tap of a stepper.
    pub tap2: i32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    /// 0: as wide as its content; otherwise its share of the rest.
    pub weight: i32,
    /// 0 top, 1 centre, 2 bottom.
    pub valign: i32,
    pub surface: Surface,
    pub tap: i32,
    pub leaves: Vec<Leaf>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    pub surface: Surface,
    pub tap: i32,
    pub gap: i32,
    pub separator: bool,
    pub cells: Vec<Cell>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub blocks: Vec<Block>,
    pub taps: Vec<Tap>,
    pub inputs: BTreeMap<String, String>,
    pub light: bool,
    pub accent: String,
    pub centred: bool,
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn clipped(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn gap_of(v: &Value) -> i32 {
    match str_of(v, "spacing") {
        "none" => 0,
        "small" => 4,
        "medium" => 20,
        "large" => 28,
        _ => GAP,
    }
}

fn surface(v: &Value) -> Surface {
    match str_of(v, "style") {
        "emphasis" => Surface::Emphasis,
        "accent" => Surface::Accent,
        "good" => Surface::Good,
        "warning" => Surface::Warning,
        "attention" => Surface::Attention,
        _ => Surface::None,
    }
}

fn align(v: &Value) -> i32 {
    match str_of(v, "horizontalAlignment") {
        "center" => 1,
        "right" => 2,
        _ => 0,
    }
}

fn valign(v: &Value) -> i32 {
    match str_of(v, "verticalContentAlignment") {
        "center" => 1,
        "bottom" => 2,
        _ => 0,
    }
}

struct Parser {
    card: Card,
    elements: usize,
}

impl Parser {
    fn tap(&mut self, tap: Tap) -> i32 {
        self.card.taps.push(tap);
        self.card.taps.len() as i32 - 1
    }

    fn action(&mut self, a: &Value) -> i32 {
        let event = match str_of(a, "type") {
            "Action.Execute" => str_of(a, "verb"),
            "Action.Submit" => "submit",
            _ => "",
        };
        if event.is_empty() {
            return -1;
        }
        let data = a.get("data").and_then(Value::as_object).cloned().unwrap_or_default();
        self.tap(Tap::Send { event: event.to_string(), data, inputs: str_of(a, "associatedInputs") != "none" })
    }

    fn select(&mut self, v: &Value) -> i32 {
        v.get("selectAction").map_or(-1, |a| self.action(a))
    }

    /// Buttons share a row while their titles are short enough to fit side by side.
    fn buttons(&mut self, actions: &[Value], gap: i32, out: &mut Vec<Block>) {
        let mut row: Vec<Cell> = Vec::new();
        let mut chars = 0;
        let mut first = true;
        let mut flush = |row: &mut Vec<Cell>, out: &mut Vec<Block>| {
            if !row.is_empty() {
                out.push(Block { tap: -1, gap: if std::mem::take(&mut first) { gap } else { 8 }, cells: std::mem::take(row), ..Default::default() });
            }
        };
        for a in actions.iter().take(6) {
            let title = clipped(str_of(a, "title"), 40);
            let tap = self.action(a);
            if tap < 0 {
                continue;
            }
            let n = title.chars().count();
            if !row.is_empty() && (chars + n > 28 || row.len() == 3) {
                flush(&mut row, out);
                chars = 0;
            }
            chars += n;
            let style = match str_of(a, "style") {
                "positive" => "positive",
                "destructive" => "destructive",
                _ => "",
            };
            row.push(Cell { weight: 1, tap: -1, leaves: vec![Leaf { kind: Kind::Button, text: title, style, tap, ..Default::default() }], ..Default::default() });
        }
        flush(&mut row, out);
    }

    fn label(&self, v: &Value) -> Option<Block> {
        let text = str_of(v, "label");
        (!text.is_empty()).then(|| one(gap_of(v), Leaf { text: clipped(text, 60), size: 16, bold: true, tone: Tone::Subtle, tap: -1, ..Default::default() }))
    }

    fn choices(&mut self, v: &Value, id: &str, out: &mut Vec<Block>) {
        let many = v.get("isMultiSelect").and_then(Value::as_bool).unwrap_or(false);
        let choices: Vec<(String, String)> = list(v, "choices").iter().take(20).map(|c| (clipped(str_of(c, "title"), 60), clipped(str_of(c, "value"), 80))).filter(|c| !c.1.is_empty()).collect();
        let longest = choices.iter().map(|c| c.0.chars().count()).max().unwrap_or(0);
        let across = match longest {
            0..=7 if choices.len() % 3 == 0 => 3,
            0..=7 => 4,
            8..=16 => 2,
            _ => 1,
        };
        let labelled = self.label(v);
        let mut gap = if labelled.is_some() { 6 } else { gap_of(v) };
        out.extend(labelled);
        for chunk in choices.chunks(across) {
            let mut cells: Vec<Cell> = chunk
                .iter()
                .map(|(title, value)| {
                    let tap = self.tap(Tap::Choose { id: id.to_string(), value: value.clone(), many });
                    Cell { weight: 1, tap: -1, leaves: vec![Leaf { kind: Kind::Choice, text: title.clone(), extra: id.to_string(), value: value.clone(), tap, ..Default::default() }], ..Default::default() }
                })
                .collect();
            cells.resize_with(across, || Cell { weight: 1, tap: -1, leaves: vec![Leaf { kind: Kind::Blank, tap: -1, ..Default::default() }], ..Default::default() });
            out.push(Block { tap: -1, gap, cells, ..Default::default() });
            gap = 8;
        }
    }

    /// Elements that are one leaf; `None` for containers and unknown types.
    fn leaf(&mut self, v: &Value) -> Option<Leaf> {
        let base = Leaf { gap: gap_of(v), separator: v.get("separator").and_then(Value::as_bool).unwrap_or(false), align: align(v), tap: -1, ..Default::default() };
        match str_of(v, "type") {
            "TextBlock" => {
                let size = match str_of(v, "size") {
                    "small" => 16,
                    "medium" => 24,
                    "large" => 32,
                    "extraLarge" => 48,
                    _ => 20,
                };
                let tone = match str_of(v, "color") {
                    "accent" => Tone::Accent,
                    "good" => Tone::Good,
                    "warning" => Tone::Warning,
                    "attention" => Tone::Attention,
                    _ if v.get("isSubtle").and_then(Value::as_bool).unwrap_or(false) => Tone::Subtle,
                    _ => Tone::Plain,
                };
                let wrap = v.get("wrap").and_then(Value::as_bool).unwrap_or(false);
                let lines = v.get("maxLines").and_then(Value::as_i64).map_or(if wrap { 0 } else { 1 }, |n| n.clamp(1, 10) as i32);
                Some(Leaf { text: clipped(str_of(v, "text"), 500), size, bold: str_of(v, "weight") == "bolder", tone, lines, ..base })
            }
            "Image" => {
                let size = match str_of(v, "size") {
                    "small" => 48,
                    "medium" => 96,
                    "large" => 192,
                    "stretch" => 448,
                    _ => 0,
                };
                // Only pictures 21ID itself serves are ever asked for.
                let url = str_of(v, "url");
                if !url.starts_with("/api/terminal/images/") || url.len() > 128 || url.contains("..") {
                    return None;
                }
                let style = if str_of(v, "style") == "person" { "person" } else { "" };
                Some(Leaf { kind: Kind::Image, text: clipped(str_of(v, "altText"), 120), extra: url.to_string(), size, style, ..base })
            }
            _ => None,
        }
    }

    fn element(&mut self, v: &Value, depth: usize, out: &mut Vec<Block>) {
        self.elements += 1;
        if self.elements > MAX_ELEMENTS || depth > MAX_DEPTH {
            return;
        }
        let gap = gap_of(v);
        let separator = v.get("separator").and_then(Value::as_bool).unwrap_or(false);
        let id = clipped(str_of(v, "id"), 40);
        match str_of(v, "type") {
            "TextBlock" | "Image" => {
                if let Some(leaf) = self.leaf(v) {
                    out.push(one(gap, Leaf { gap: 0, ..leaf.clone() }).with_separator(separator));
                }
            }
            "FactSet" => {
                for (i, fact) in list(v, "facts").iter().take(8).enumerate() {
                    let leaf = Leaf { kind: Kind::Fact, text: clipped(str_of(fact, "title"), 60), extra: clipped(str_of(fact, "value"), 120), size: 20, tap: -1, ..Default::default() };
                    out.push(one(if i == 0 { gap } else { 6 }, leaf).with_separator(separator && i == 0));
                }
            }
            "Container" => {
                let mut inner = Vec::new();
                for item in list(v, "items") {
                    self.element(item, depth + 1, &mut inner);
                }
                let style = surface(v);
                let tap = self.select(v);
                if style == Surface::None && tap < 0 {
                    if let Some(first) = inner.first_mut() {
                        first.gap = gap;
                        first.separator |= separator;
                    }
                    out.append(&mut inner);
                } else if inner.len() == 1 && inner[0].surface == Surface::None {
                    // A card around one row of columns: the row itself is the card.
                    let row = inner.remove(0);
                    out.push(Block { surface: style, tap, gap, separator, cells: row.cells });
                } else {
                    out.push(Block { surface: style, tap, gap, separator, cells: vec![Cell { weight: 1, tap: -1, leaves: flatten(inner), ..Default::default() }] });
                }
            }
            "ColumnSet" => {
                let cells: Vec<Cell> = list(v, "columns")
                    .iter()
                    .take(4)
                    .map(|column| {
                        let mut inner = Vec::new();
                        for item in list(column, "items") {
                            self.element(item, depth + 1, &mut inner);
                        }
                        let weight = match column.get("width") {
                            Some(Value::String(s)) if s == "auto" => 0,
                            Some(Value::Number(n)) => n.as_i64().map_or(1, |n| n.clamp(1, 12) as i32),
                            _ => 1,
                        };
                        let mut leaves = flatten(inner);
                        if weight == 0 {
                            // A column as wide as its content: its words never break letter by letter.
                            leaves.iter_mut().filter(|l| l.kind == Kind::Text).for_each(|l| l.lines = -1);
                        }
                        Cell { weight, valign: valign(column), surface: surface(column), tap: self.select(column), leaves }
                    })
                    .collect();
                let tap = self.select(v);
                out.push(Block { surface: surface(v), tap, gap, separator, cells });
            }
            "ActionSet" => self.buttons(list(v, "actions"), gap, out),
            "Input.ChoiceSet" if !id.is_empty() => {
                self.card.inputs.insert(id.clone(), clipped(str_of(v, "value"), 200));
                self.choices(v, &id, out);
            }
            "Input.Number" if !id.is_empty() => {
                let min = v.get("min").and_then(Value::as_i64).unwrap_or(0);
                let max = v.get("max").and_then(Value::as_i64).unwrap_or(min).max(min);
                let value = v.get("value").and_then(Value::as_i64).unwrap_or(min).clamp(min, max);
                self.card.inputs.insert(id.clone(), value.to_string());
                // Steps of a size that crosses the range in about a dozen taps.
                let by = [1, 5, 10, 15, 30, 60].into_iter().find(|s| (max - min) / s <= 12).unwrap_or((max - min) / 12);
                let less = self.tap(Tap::Step { id: id.clone(), by: -by, min, max });
                let more = self.tap(Tap::Step { id: id.clone(), by, min, max });
                out.push(one(gap, Leaf { kind: Kind::Stepper, text: clipped(str_of(v, "label"), 60), extra: id, tap: less, tap2: more, ..Default::default() }));
            }
            "Input.Toggle" if !id.is_empty() => {
                self.card.inputs.insert(id.clone(), if str_of(v, "value") == "true" { "true" } else { "false" }.to_string());
                let tap = self.tap(Tap::Toggle { id: id.clone() });
                out.extend(self.label(v));
                out.push(one(gap, Leaf { kind: Kind::Toggle, text: clipped(str_of(v, "title"), 80), extra: id, tap, ..Default::default() }));
            }
            _ => {}
        }
    }
}

fn one(gap: i32, leaf: Leaf) -> Block {
    Block { tap: -1, gap, cells: vec![Cell { weight: 1, tap: -1, leaves: vec![leaf], ..Default::default() }], ..Default::default() }
}

impl Block {
    fn with_separator(mut self, separator: bool) -> Self {
        self.separator = separator;
        self
    }
}

/// Nesting below a cell becomes one column: the panel draws two levels, which is what views use.
fn flatten(blocks: Vec<Block>) -> Vec<Leaf> {
    let mut out = Vec::new();
    for block in blocks {
        let mut gap = block.gap;
        for cell in block.cells {
            for mut leaf in cell.leaves {
                if leaf.tap < 0 {
                    leaf.tap = if cell.tap >= 0 { cell.tap } else { block.tap };
                }
                leaf.gap = std::mem::replace(&mut gap, leaf.gap);
                out.push(leaf);
            }
        }
    }
    if let Some(first) = out.first_mut() {
        first.gap = 0;
    }
    out
}

pub fn parse(view: &Value) -> Result<Card, &'static str> {
    if str_of(view, "type") != "AdaptiveCard" {
        return Err("not a view");
    }
    let body = view.get("body").and_then(Value::as_array).ok_or("no body")?;
    let theme = view.get("21id").cloned().unwrap_or(Value::Null);
    let mut p = Parser { card: Card { light: str_of(&theme, "mode") == "light", accent: str_of(&theme, "accent").to_string(), centred: valign(view) == 1, ..Default::default() }, elements: 0 };
    let mut blocks = Vec::new();
    for item in body {
        p.element(item, 1, &mut blocks);
    }
    p.buttons(list(view, "actions"), 20, &mut blocks);
    if let Some(first) = blocks.first_mut() {
        first.gap = 0;
        first.separator = false;
    }
    if blocks.is_empty() {
        return Err("empty view");
    }
    p.card.blocks = blocks;
    Ok(p.card)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Copies of 21ID's example views (21id/web-app, web21/device_view_examples), the contract this renderer
    // is built against. Copy them again when the view format changes.
    const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/views");

    fn example(name: &str) -> Card {
        let text = std::fs::read_to_string(format!("{EXAMPLES}/{name}.json")).unwrap();
        parse(&serde_json::from_str(&text).unwrap()).unwrap()
    }

    fn texts(card: &Card) -> Vec<&str> {
        card.blocks.iter().flat_map(|b| &b.cells).flat_map(|c| &c.leaves).map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn every_example_view_renders_with_all_its_words_and_taps() {
        let mut seen = 0;
        for file in std::fs::read_dir(EXAMPLES).unwrap() {
            let raw: Value = serde_json::from_str(&std::fs::read_to_string(file.unwrap().path()).unwrap()).unwrap();
            let card = parse(&raw).unwrap();
            let shown = texts(&card).join("\n");
            fn words<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
                match v {
                    Value::Object(o) => o.iter().for_each(|(k, v)| if k == "text" || k == "title" { out.extend(v.as_str()) } else { words(v, out) }),
                    Value::Array(a) => a.iter().for_each(|v| words(v, out)),
                    _ => {}
                }
            }
            let mut wanted = Vec::new();
            words(&raw, &mut wanted);
            for word in wanted {
                assert!(shown.contains(word), "{word} is lost");
            }
            seen += 1;
        }
        assert_eq!(seen, 5);
    }

    #[test]
    fn rows_cards_and_inputs_keep_their_meaning() {
        let rooms = example("rooms");
        let row = &rooms.blocks[2];
        assert_eq!((row.surface, row.cells.len(), row.cells[0].weight, row.cells[1].weight), (Surface::Emphasis, 2, 1, 0));
        assert!(matches!(&rooms.taps[row.tap as usize], Tap::Send { event, data, .. } if event == "room" && data["room"] == "Samarkand"));
        let book = example("book");
        assert_eq!(book.inputs["start"], "15:00");
        assert_eq!(book.inputs["minutes"], "60");
        let tiles = example("tiles");
        assert!(tiles.blocks.iter().any(|b| b.cells.len() == 2 && b.cells[0].tap >= 0));
    }

    #[test]
    fn a_broken_view_is_refused_or_trimmed_never_a_crash() {
        for bad in [json!(null), json!({}), json!({"type": "AdaptiveCard"}), json!({"type": "AdaptiveCard", "body": 3}), json!({"type": "AdaptiveCard", "body": []}), json!({"type": "AdaptiveCard", "body": [{"type": "Video"}]})] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        let odd = json!({"type": "AdaptiveCard", "body": [
            {"type": "TextBlock", "text": 7}, {"type": "Image", "url": "https://elsewhere.example/x.png"},
            {"type": "ColumnSet", "columns": "no"}, {"type": "Input.ChoiceSet", "choices": []},
            {"type": "Input.Number", "id": "n", "min": 9, "max": 1, "value": 100},
            {"type": "TextBlock", "text": "still here"}], "actions": [{"type": "Action.OpenUrl", "url": "x"}]});
        let card = parse(&odd).unwrap();
        assert!(texts(&card).contains(&"still here"));
        assert!(card.blocks.iter().flat_map(|b| &b.cells).flat_map(|c| &c.leaves).all(|l| l.kind != Kind::Image && l.kind != Kind::Button));
        assert_eq!(card.inputs["n"], "9");
        let mut deep = json!({"type": "TextBlock", "text": "deep"});
        for _ in 0..200 {
            deep = json!({"type": "Container", "items": [deep]});
        }
        let many: Vec<Value> = (0..500).map(|i| json!({"type": "TextBlock", "text": i.to_string()})).collect();
        assert!(parse(&json!({"type": "AdaptiveCard", "body": [deep]})).is_err());
        assert_eq!(parse(&json!({"type": "AdaptiveCard", "body": many})).unwrap().blocks.len(), MAX_ELEMENTS);
    }
}
