//! A fake kitty-graphics terminal.
//!
//! It plays the *outer* terminal: answers the startup probes, follows just
//! enough of the text grid to know which Unicode-placeholder cells are where,
//! and keeps the images and placements it was sent. That is what a test needs to
//! count the bytes an action cost, to tell when the visible picture stopped
//! changing, and to rebuild that picture ([`FakeTerm::composite`]).
//!
//! Pixel payloads are kept encoded and only decoded by `composite`, so parsing
//! never becomes the thing a latency benchmark measures.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use super::pty::Win;

#[path = "../../src/render/kitty_diacritics.rs"]
mod kitty_diacritics;
use kitty_diacritics::ROWCOLUMN_DIACRITICS;

const PLACEHOLDER: char = '\u{10EEEE}';
/// Images below this z-index are drawn underneath cells that have a background.
const Z_UNDER_BG: i64 = i32::MIN as i64 / 2;

#[derive(Debug, Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// kitty `f`: 24 (RGB), 32 (RGBA) or 100 (PNG).
    pub format: u32,
    /// Base64, exactly as transmitted.
    payload: Vec<u8>,
}

impl Image {
    fn rgba(&self) -> image::RgbaImage {
        let raw = base64_decode(&self.payload);
        match self.format {
            100 => image::load_from_memory(&raw).expect("decode transmitted png").to_rgba8(),
            24 => {
                let rgb = image::RgbImage::from_raw(self.width, self.height, raw).expect("rgb size");
                image::DynamicImage::ImageRgb8(rgb).to_rgba8()
            }
            _ => image::RgbaImage::from_raw(self.width, self.height, raw).expect("rgba size"),
        }
    }
}

/// A classic placement: part of an image shown over a box of cells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub col: u16,
    pub row: u16,
    pub cols: u32,
    pub rows: u32,
    /// Source rectangle in image pixels (x, y, w, h); zero w/h means "the rest".
    pub src: [u32; 4],
    pub z: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Cell {
    ch: Option<char>,
    fg: u32,
    bg: Option<[u8; 3]>,
    /// Placeholder row, column and image-id high byte.
    marks: [u16; 3],
    n_marks: u8,
}

/// Everything received since [`FakeTerm::take_stats`].
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub bytes: u64,
    /// The same after the simulated link's compression, if any.
    pub wire_bytes: u64,
    /// Bytes inside kitty graphics commands (the rest is text and framing).
    pub graphics_bytes: u64,
    /// (image id, width, height, format) of each completed transmission.
    pub uploads: Vec<(u32, u32, u32, u32)>,
    /// Bytes herdr sends on to its client for those uploads: it decodes a PNG to
    /// RGBA and re-encodes raw pixels as base64.
    pub herdr_bytes: u64,
}

struct Incoming {
    ctl: HashMap<u8, String>,
    payload: Vec<u8>,
}

pub struct FakeTerm {
    pub win: Win,
    pending: Vec<u8>,
    cells: Vec<Cell>,
    cur: (u16, u16),
    fg: u32,
    bg: Option<[u8; 3]>,
    last_cell: Option<usize>,
    pub images: HashMap<u32, Image>,
    pub placements: BTreeMap<(u32, u32), Placement>,
    /// Virtual placements: image id -> (cols, rows).
    virtuals: HashMap<u32, (u32, u32)>,
    incoming: Option<Incoming>,
    pub stats: Stats,
    /// When the visible picture last changed.
    pub last_visible_change: Option<Instant>,
    /// When it first changed since this was last reset.
    pub first_visible_change: Option<Instant>,
    /// Replies to write back to the program.
    pub replies: Vec<u8>,
}

impl FakeTerm {
    pub fn new(win: Win) -> Self {
        FakeTerm {
            win,
            pending: Vec::new(),
            cells: vec![Cell::default(); win.cols as usize * win.rows as usize],
            cur: (0, 0),
            fg: 0,
            bg: None,
            last_cell: None,
            images: HashMap::new(),
            placements: BTreeMap::new(),
            virtuals: HashMap::new(),
            incoming: None,
            stats: Stats::default(),
            last_visible_change: None,
            first_visible_change: None,
            replies: Vec::new(),
        }
    }

    /// Take on a new window size, with an empty screen and no images: what a
    /// program finds after being reattached from another terminal.
    pub fn replace(&mut self, win: Win) {
        let stats = self.take_stats();
        *self = FakeTerm { stats, ..FakeTerm::new(win) };
    }

    pub fn take_stats(&mut self) -> Stats {
        std::mem::take(&mut self.stats)
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.stats.bytes += bytes.len() as u64;
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(bytes);
        let used = self.parse(&buf);
        buf.drain(..used);
        self.pending = buf;
    }

    /// Consume complete sequences, returning how many bytes were used.
    fn parse(&mut self, b: &[u8]) -> usize {
        let mut i = 0;
        while i < b.len() {
            let rest = &b[i..];
            let used = match rest[0] {
                0x1b => self.escape(rest),
                0x00..=0x1f | 0x7f => {
                    match rest[0] {
                        b'\r' => self.cur.0 = 0,
                        b'\n' => self.cur.1 = (self.cur.1 + 1).min(self.win.rows - 1),
                        0x08 => self.cur.0 = self.cur.0.saturating_sub(1),
                        _ => {}
                    }
                    Some(1)
                }
                _ => self.text(rest),
            };
            match used {
                Some(n) => i += n,
                None => break, // incomplete: wait for more
            }
        }
        i
    }

    fn escape(&mut self, b: &[u8]) -> Option<usize> {
        match *b.get(1)? {
            b'[' => {
                let end = 2 + b[2..].iter().position(|c| (0x40..=0x7e).contains(c))?;
                self.csi(&b[2..end], b[end]);
                Some(end + 1)
            }
            b']' => {
                let (body, used) = string_body(b)?;
                if let Some(q) = body.strip_suffix(b";?").filter(|q| [&b"10"[..], &b"11"[..]].contains(q)) {
                    let rgb = if q == b"11" { "ffff/ffff/ffff" } else { "0000/0000/0000" };
                    let code = String::from_utf8_lossy(q).into_owned();
                    self.reply(&format!("\x1b]{code};rgb:{rgb}\x1b\\"));
                }
                Some(used)
            }
            b'_' => {
                let (body, used) = string_body(b)?;
                if let Some(cmd) = body.strip_prefix(b"G") {
                    self.stats.graphics_bytes += used as u64;
                    self.graphics(cmd);
                }
                Some(used)
            }
            b'P' if b.len() < 7 => None,
            b'P' if b.starts_with(b"\x1bPtmux;") => {
                // folio run as if inside tmux, without one: do tmux's unwrapping.
                let mut inner = Vec::with_capacity(b.len().min(8192));
                let mut i = 7;
                loop {
                    match (*b.get(i)?, b.get(i + 1)) {
                        (0x1b, Some(0x1b)) => {
                            inner.push(0x1b);
                            i += 2;
                        }
                        (0x1b, Some(b'\\')) => break,
                        (0x1b, None) => return None,
                        (c, _) => {
                            inner.push(c);
                            i += 1;
                        }
                    }
                }
                self.parse(&inner);
                Some(i + 2)
            }
            b'P' | b'X' | b'^' => string_body(b).map(|(_, used)| used),
            b'(' | b')' | b'*' | b'+' | b'#' | b' ' => b.get(2).map(|_| 3),
            _ => Some(2),
        }
    }

    fn reply(&mut self, s: &str) {
        self.replies.extend_from_slice(s.as_bytes());
    }

    fn csi(&mut self, params: &[u8], fin: u8) {
        let p = std::str::from_utf8(params).unwrap_or("");
        let nums: Vec<u32> = p.split([';', ':']).map(|n| n.parse().unwrap_or(0)).collect();
        let arg = |i: usize| nums.get(i).copied().unwrap_or(0).max(1) as u16;
        let (cols, rows) = (self.win.cols, self.win.rows);
        match (fin, p) {
            (b'c', "" | "0") => self.reply("\x1b[?62;22c"),
            (b'c', ">" | ">0") => self.reply("\x1b[>1;10;0c"),
            (b'q', ">" | ">0") => self.reply("\x1bP>|ghostty 1.3.1\x1b\\"),
            (b'u', "?") => self.reply("\x1b[?0u"),
            (b'n', "5") => self.reply("\x1b[0n"),
            (b'n', "6") => self.reply(&format!("\x1b[{};{}R", self.cur.1 + 1, self.cur.0 + 1)),
            (b't', "16") => self.reply(&format!("\x1b[6;{};{}t", self.win.cell_h, self.win.cell_w)),
            (b't', "14") => {
                let (h, w) = (rows as u32 * self.win.cell_h as u32, cols as u32 * self.win.cell_w as u32);
                self.reply(&format!("\x1b[4;{h};{w}t"));
            }
            (b't', "18") => self.reply(&format!("\x1b[8;{rows};{cols}t")),
            (b'H' | b'f', _) => self.cur = (arg(1).min(cols) - 1, arg(0).min(rows) - 1),
            (b'G' | b'`', _) => self.cur.0 = arg(0).min(cols) - 1,
            (b'd', _) => self.cur.1 = arg(0).min(rows) - 1,
            (b'A', _) => self.cur.1 = self.cur.1.saturating_sub(arg(0)),
            (b'B', _) => self.cur.1 = (self.cur.1 + arg(0)).min(rows - 1),
            (b'C', _) => self.cur.0 = (self.cur.0 + arg(0)).min(cols - 1),
            (b'D', _) => self.cur.0 = self.cur.0.saturating_sub(arg(0)),
            (b'X', _) => self.erase(self.index(), arg(0) as usize),
            (b'K', _) => {
                let start = self.cur.1 as usize * cols as usize;
                let here = self.index();
                match nums[0] {
                    0 => self.erase(here, cols as usize - self.cur.0 as usize),
                    1 => self.erase(start, self.cur.0 as usize + 1),
                    _ => self.erase(start, cols as usize),
                }
            }
            (b'J', _) => {
                let (here, all) = (self.index(), self.cells.len());
                match nums[0] {
                    0 => self.erase(here, all - here),
                    1 => self.erase(0, here + 1),
                    _ => {
                        self.erase(0, all);
                        // Clearing the screen takes classic placements with it.
                        self.placements.clear();
                    }
                }
            }
            (b'h' | b'l', "?1049") => {
                self.erase(0, self.cells.len());
                self.placements.clear();
            }
            (b'm', _) => self.sgr(&nums),
            _ => {}
        }
    }

    fn sgr(&mut self, n: &[u32]) {
        let mut i = 0;
        while i < n.len() {
            match n[i] {
                0 => (self.fg, self.bg) = (0, None),
                39 => self.fg = 0,
                49 => self.bg = None,
                k @ (38 | 48) if n.get(i + 1) == Some(&2) && i + 4 < n.len() => {
                    let c = [n[i + 2] as u8, n[i + 3] as u8, n[i + 4] as u8];
                    if k == 38 {
                        self.fg = u32::from_be_bytes([0, c[0], c[1], c[2]]);
                    } else {
                        self.bg = Some(c);
                    }
                    i += 4;
                }
                k @ (38 | 48) if n.get(i + 1) == Some(&5) => {
                    if k == 38 {
                        self.fg = n.get(i + 2).copied().unwrap_or(0);
                    } else {
                        self.bg = Some([0x80; 3]);
                    }
                    i += 2;
                }
                40..=47 | 100..=107 => self.bg = Some([0x80; 3]),
                _ => {}
            }
            i += 1;
        }
    }

    fn index(&self) -> usize {
        self.cur.1 as usize * self.win.cols as usize + self.cur.0 as usize
    }

    fn erase(&mut self, from: usize, n: usize) {
        let end = (from + n).min(self.cells.len());
        let blank = Cell { bg: self.bg, ..Cell::default() };
        if self.cells[from..end].iter().any(|c| c.ch == Some(PLACEHOLDER)) {
            self.touch();
        }
        self.cells[from..end].fill(blank);
    }

    fn touch(&mut self) {
        let now = Instant::now();
        self.last_visible_change = Some(now);
        self.first_visible_change.get_or_insert(now);
    }

    fn text(&mut self, b: &[u8]) -> Option<usize> {
        let len = match b[0] {
            0xf0.. => 4,
            0xe0.. => 3,
            0xc0.. => 2,
            _ => 1,
        };
        let ch = std::str::from_utf8(b.get(..len)?).ok().and_then(|s| s.chars().next());
        let Some(ch) = ch else { return Some(1) };
        if len > 1
            && let Some(at) = self.last_cell
            && self.cells[at].ch == Some(PLACEHOLDER)
            && self.cells[at].n_marks < 3
            && let Some(v) = ROWCOLUMN_DIACRITICS.iter().position(|&d| d == ch)
        {
            let c = &mut self.cells[at];
            c.marks[c.n_marks as usize] = v as u16;
            c.n_marks += 1;
            return Some(len);
        }
        let at = self.index();
        self.cells[at] = Cell { ch: Some(ch), fg: self.fg, bg: self.bg, ..Cell::default() };
        self.last_cell = Some(at);
        if ch == PLACEHOLDER {
            self.touch();
        }
        self.cur.0 = (self.cur.0 + 1).min(self.win.cols - 1);
        Some(len)
    }

    // ---- kitty graphics -----------------------------------------------------

    fn graphics(&mut self, cmd: &[u8]) {
        let (ctl, payload) = match cmd.iter().position(|&c| c == b';') {
            Some(at) => (&cmd[..at], &cmd[at + 1..]),
            None => (cmd, &[][..]),
        };
        let ctl: HashMap<u8, String> = String::from_utf8_lossy(ctl)
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .filter_map(|(k, v)| Some((*k.as_bytes().first()?, v.to_string())))
            .collect();
        let more = ctl.get(&b'm').is_some_and(|m| m == "1");

        // Later chunks of a transmission carry only `m` (and maybe `q`).
        if let Some(inc) = &mut self.incoming
            && !ctl.contains_key(&b'a')
        {
            inc.payload.extend_from_slice(payload);
            if !more {
                let done = self.incoming.take().unwrap();
                self.finish_transmit(done);
            }
            return;
        }

        let id = num(&ctl, b'i');
        match ctl.get(&b'a').map_or("t", String::as_str) {
            "q" => self.reply(&format!("\x1b_Gi={id};OK\x1b\\")),
            "t" | "T" => {
                let inc = Incoming { ctl, payload: payload.to_vec() };
                if more {
                    self.incoming = Some(inc);
                } else {
                    self.finish_transmit(inc);
                }
            }
            "p" => self.put(&ctl),
            "d" => {
                let pid = num(&ctl, b'p');
                match ctl.get(&b'd').map_or("a", String::as_str) {
                    "I" => {
                        self.images.remove(&id);
                        self.virtuals.remove(&id);
                        self.placements.retain(|k, _| k.0 != id);
                    }
                    "i" if pid > 0 => {
                        self.placements.remove(&(id, pid));
                    }
                    "i" => {
                        self.virtuals.remove(&id);
                        self.placements.retain(|k, _| k.0 != id);
                    }
                    _ => {
                        self.placements.clear();
                    }
                }
            }
            _ => {}
        }
    }

    fn finish_transmit(&mut self, inc: Incoming) {
        let id = num(&inc.ctl, b'i');
        let format = inc.ctl.get(&b'f').and_then(|f| f.parse().ok()).unwrap_or(32);
        let (width, height) = if format == 100 {
            let head = base64_decode(&inc.payload[..inc.payload.len().min(44)]);
            let be = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
            (be(16), be(20))
        } else {
            (num(&inc.ctl, b's'), num(&inc.ctl, b'v'))
        };
        self.stats.uploads.push((id, width, height, format));
        let channels = if format == 24 { 3 } else { 4 };
        self.stats.herdr_bytes += width as u64 * height as u64 * channels * 4 / 3;
        self.images.insert(id, Image { width, height, format, payload: inc.payload });
        // New data for an id drops what was showing the old data.
        self.placements.retain(|k, _| k.0 != id);
        if inc.ctl.get(&b'a').is_some_and(|a| a == "T") {
            self.put(&inc.ctl);
        } else if self.visible_ids().contains(&id) {
            self.touch();
        }
    }

    fn put(&mut self, ctl: &HashMap<u8, String>) {
        let (id, pid) = (num(ctl, b'i'), num(ctl, b'p'));
        let (cols, rows) = (num(ctl, b'c'), num(ctl, b'r'));
        if num(ctl, b'U') == 1 {
            self.virtuals.insert(id, (cols, rows));
            if self.visible_ids().contains(&id) {
                self.touch();
            }
            return;
        }
        let z = ctl.get(&b'z').and_then(|z| z.parse().ok()).unwrap_or(0);
        let src = [num(ctl, b'x'), num(ctl, b'y'), num(ctl, b'w'), num(ctl, b'h')];
        let p = Placement { col: self.cur.0, row: self.cur.1, cols, rows, src, z };
        // herdr replays unchanged placements on every frame; that is not a change.
        if self.placements.insert((id, pid), p) != Some(p) && z >= Z_UNDER_BG {
            self.touch();
        }
    }

    /// Placeholder cells as (cell index, image id, image row, image column).
    fn placeholder_cells(&self) -> Vec<(usize, u32, u32, u32)> {
        let mut out = Vec::new();
        let mut prev: Option<(usize, u32, [u16; 3])> = None;
        for (i, c) in self.cells.iter().enumerate() {
            if c.ch != Some(PLACEHOLDER) {
                prev = None;
                continue;
            }
            let mut m = c.marks;
            // Marks left out are continued from the cell to the left.
            if let Some((pi, fg, pm)) = prev
                && pi + 1 == i
                && i % self.win.cols as usize != 0
                && fg == c.fg
            {
                match c.n_marks {
                    0 => m = [pm[0], pm[1] + 1, pm[2]],
                    1 if m[0] == pm[0] => m = [m[0], pm[1] + 1, pm[2]],
                    2 if m[0] == pm[0] && m[1] == pm[1] + 1 => m[2] = pm[2],
                    _ => {}
                }
            }
            prev = Some((i, c.fg, m));
            out.push((i, (m[2] as u32) << 24 | c.fg, m[0] as u32, m[1] as u32));
        }
        out
    }

    /// Ids the screen currently refers to.
    pub fn visible_ids(&self) -> HashSet<u32> {
        let placed = self.placements.iter().filter(|(_, p)| p.z >= Z_UNDER_BG).map(|(k, _)| k.0);
        self.placeholder_cells().iter().map(|c| c.1).chain(placed).collect()
    }

    /// Ids the screen refers to whose pixels never arrived: holes in the picture.
    pub fn missing_ids(&self) -> Vec<u32> {
        self.visible_ids().into_iter().filter(|id| !self.images.contains_key(id)).collect()
    }

    /// The text of one row, e.g. to read folio's status bar.
    pub fn row_text(&self, row: u16) -> String {
        let cols = self.win.cols as usize;
        let start = row as usize * cols;
        self.cells[start..start + cols].iter().map(|c| c.ch.unwrap_or(' ')).collect()
    }

    /// Rebuild the visible picture. Cells without an image are transparent.
    pub fn composite(&self) -> image::RgbaImage {
        let (cw, ch) = (self.win.cell_w as u32, self.win.cell_h as u32);
        let mut out = image::RgbaImage::new(self.win.cols as u32 * cw, self.win.rows as u32 * ch);
        let mut decoded: HashMap<u32, image::RgbaImage> = HashMap::new();

        let mut placed: Vec<_> = self.placements.iter().filter(|(_, p)| p.z >= Z_UNDER_BG).collect();
        placed.sort_by_key(|(k, p)| (p.z, k.0));
        for (&(id, _), p) in placed {
            let Some(img) = self.images.get(&id) else { continue };
            let img = decoded.entry(id).or_insert_with(|| img.rgba());
            let [x, y, w, h] = p.src;
            let w = if w == 0 { img.width() - x } else { w } as f64;
            let h = if h == 0 { img.height() - y } else { h } as f64;
            let (bw, bh) = (p.cols * cw, p.rows * ch);
            for oy in 0..bh {
                for ox in 0..bw {
                    let sx = x as f64 + (ox as f64 + 0.5) * w / bw as f64;
                    let sy = y as f64 + (oy as f64 + 0.5) * h / bh as f64;
                    let (dx, dy) = (p.col as u32 * cw + ox, p.row as u32 * ch + oy);
                    put_sample(&mut out, img, dx, dy, sx, sy);
                }
            }
        }

        for (i, id, row, col) in self.placeholder_cells() {
            let (Some(img), Some(&(gc, gr))) = (self.images.get(&id), self.virtuals.get(&id)) else { continue };
            let img = decoded.entry(id).or_insert_with(|| img.rgba());
            // Aspect-fit into the grid, centered (what kitty and Ghostty do).
            let (gw, gh) = ((gc * cw) as f64, (gr * ch) as f64);
            let s = (gw / img.width() as f64).min(gh / img.height() as f64);
            let off_x = (gw - img.width() as f64 * s) / 2.0;
            let off_y = (gh - img.height() as f64 * s) / 2.0;
            let (dx0, dy0) = (i as u32 % self.win.cols as u32 * cw, i as u32 / self.win.cols as u32 * ch);
            for oy in 0..ch {
                for ox in 0..cw {
                    let sx = ((col * cw + ox) as f64 + 0.5 - off_x) / s;
                    let sy = ((row * ch + oy) as f64 + 0.5 - off_y) / s;
                    put_sample(&mut out, img, dx0 + ox, dy0 + oy, sx, sy);
                }
            }
        }
        out
    }
}

/// Nearest-neighbour sample of `img` at (sx, sy) into `out`.
fn put_sample(out: &mut image::RgbaImage, img: &image::RgbaImage, dx: u32, dy: u32, sx: f64, sy: f64) {
    if sx >= 0.0 && sy >= 0.0 && dx < out.width() && dy < out.height() {
        let (sx, sy) = (sx as u32, sy as u32);
        if sx < img.width() && sy < img.height() {
            out.put_pixel(dx, dy, *img.get_pixel(sx, sy));
        }
    }
}

/// Body of an OSC/APC/DCS string starting at `b[0]`, and its total length.
fn string_body(b: &[u8]) -> Option<(&[u8], usize)> {
    let osc = b[1] == b']';
    let mut i = 2;
    loop {
        match *b.get(i)? {
            0x1b => {
                b.get(i + 1)?;
                return Some((&b[2..i], i + 2));
            }
            0x07 if osc => return Some((&b[2..i], i + 1)),
            _ => i += 1,
        }
    }
}

fn num(ctl: &HashMap<u8, String>, key: u8) -> u32 {
    ctl.get(&key).and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// Standard base64; tolerates each chunk being padded on its own.
fn base64_decode(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    for q in b.chunks(4) {
        let mut n = 0u32;
        let mut have = 0;
        for &c in q {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => break,
            };
            n = n << 6 | v as u32;
            have += 1;
        }
        n <<= 6 * (4 - have);
        out.extend_from_slice(&n.to_be_bytes()[1..][..(have * 3 / 4) as usize]);
    }
    out
}
