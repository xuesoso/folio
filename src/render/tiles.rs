//! Tiled panning for kitty terminals behind a multiplexer (herdr, tmux).
//!
//! Directly in a kitty terminal the whole page is sent once and panning only
//! moves a source rectangle over it (see `kitty::draw_region`). That does not
//! carry over to multiplexers: herdr drops images over a size limit, which a
//! page at fit-width easily exceeds, and tmux placeholder cells cannot select a
//! pixel rectangle. Re-sending the view on every pan is what made them slow
//! over ssh.
//!
//! So the page is cut into tiles that cover whole *cells*. A tile is sent the
//! first time it comes into view and then stays in the terminal; panning places
//! the tiles at their new position and sends only the ones just uncovered.
//!
//! * **tmux**: each tile gets a virtual placement of its full cell grid, and the
//!   placeholder cells on screen name the tile's rows and columns they show.
//! * **herdr**: classic placements with a source rectangle. herdr decodes images
//!   and passes raw pixels on to its client, however well we compressed them. A
//!   PNG becomes RGBA on the way, so tiles go out as plain RGB, a quarter less.
//!   It also forgets all but 16 images that are not on screen, so tiles that
//!   scroll away are *parked* in one cell, hidden beneath the status bar.
//!
//! Terminals aspect-fit an image into its virtual placement, so a tile's pixel
//! size must match its cell grid's proportions *exactly*; a rounded size would
//! show as gaps between tiles. [`TileGrid::new`] picks sizes where that works out.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use crate::Result;
use crate::cache::CacheKey;
use crate::render::kitty::{KittyProtocol, base64_encode, encode_png_rgb};
use crate::render::kitty_diacritics::ROWCOLUMN_DIACRITICS;
use crate::render::rgba::RgbaImage;
use crate::render::{EncodedImage, Placement, SrcRect, move_cursor};

/// Largest tile grid side in cells: within the 297 values the placeholder
/// diacritics can express.
const MAX_TILE_CELLS: u32 = 256;
/// Decoded bytes kept in the terminal. Terminals evict silently past their own
/// limit (320 MB in kitty and Ghostty), which would leave holes, so stay well
/// below it. herdr keeps 64 MB of off-screen images for its client.
const BUDGET: usize = 96 << 20;
const HERDR_BUDGET: usize = 64 << 20;
/// How often placeholder cells in a row spell out their marks; the ones between
/// continue from their left neighbour. tmux redraws a cell once per mark it
/// receives, so marking every cell triples the text of a pan. Marking only the
/// first would let a popup over it garble the rest of the row.
const MARK_EVERY: u16 = 16;
/// Opens a frame for tmux. When more than a screenful of text is waiting for its
/// client, tmux throws output away for 100 ms and then redraws, and that loses
/// image commands for good. Anything passed through suspends this until the
/// client has caught up, so start with something harmless (reset colors).
const TMUX_KEEP: &[u8] = b"\x1bPtmux;\x1b\x1b[0m\x1b\\";
/// Tiles per image-id base: the id's high byte, where 0 means "no tile".
const SLOTS: u8 = u8::MAX;
/// herdr repeats every placement to its client on each frame, about 100 bytes a
/// tile, so hold fewer there. Still more than any view needs (see the tests).
const HERDR_SLOTS: u8 = 96;
/// How long herdr gets to pass new tiles on, still parked, before they are put
/// in place: long enough to land in separate frames. It sends each frame's images
/// in turn, so placing them at once would show them trickling in.
const HERDR_FRAME: Duration = Duration::from_millis(20);
/// z-index of parked tiles. Below -2^30 an image is drawn underneath cells that
/// have a background color, such as the status bar's.
const PARK_Z: i32 = i32::MIN / 2 - 1;

/// How a page is cut up: everything in cells, plus the tile size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileGrid {
    /// Page footprint in cells (the last row/column may be partly covered).
    pub page_cols: u32,
    pub page_rows: u32,
    /// Cells per tile.
    pub tile_cols: u32,
    pub tile_rows: u32,
    /// Pixels per tile, in exactly the proportions of its cells.
    pub tile_w: u32,
    pub tile_h: u32,
    /// Pixel size to rasterize the page at.
    pub page_w: u32,
    pub page_h: u32,
    /// Cells one pan step moves.
    pub step_cols: u32,
    pub step_rows: u32,
}

impl TileGrid {
    /// Cut up a page that is `logical` pixels large at full resolution, to be
    /// rendered at `q` (≤ 1) times that, for a view of `view` cells of `cell`
    /// pixels that pans by `step` cells. The resolution is `q` or very slightly more, unless that would
    /// take the page over `max_pixels`.
    pub fn new(
        logical: (f32, f32),
        q: f32,
        view: (u16, u16),
        step: (u16, u16),
        cell: (u16, u16),
        max_pixels: u64,
    ) -> Self {
        let cell = (cell.0.max(1) as u32, cell.1.max(1) as u32);
        let view = (view.0.max(1) as u32, view.1.max(1) as u32);
        let page_cols = (logical.0.round() as u32).div_ceil(cell.0).max(1);
        let page_rows = (logical.1.round() as u32).div_ceil(cell.1).max(1);

        // A page that fits sideways: full-width bands, two to a step, so a press
        // uncovers exactly two. Otherwise blocks of half a step each way, but not
        // so small that a view takes hundreds.
        let sideways = page_cols > view.0;
        let half_step = (step.1 as u32).div_ceil(2).clamp(1, MAX_TILE_CELLS / 2);
        let step_rows = (half_step * 2).min(view.1);
        let (want_cols, tile_rows) = if sideways {
            ((step.0 as u32).div_ceil(2).max(view.0.div_ceil(5)), half_step.max(view.1.div_ceil(8)).min(MAX_TILE_CELLS / 2))
        } else {
            (page_cols.div_ceil(page_cols.div_ceil(MAX_TILE_CELLS - 32)), half_step)
        };

        // A tile scaled by k/g has whole pixels both ways. A large g means fine
        // steps of resolution, so widen the tile by a few columns if that finds
        // one (the surplus is never shown). Blocks can also be a little taller;
        // bands cannot, as two must make a step.
        let g_for = |(cols, rows): (u32, u32)| gcd(cols * cell.0, rows * cell.1);
        let want_cols = want_cols.min(MAX_TILE_CELLS);
        let (more_cols, more_rows) = if sideways { (23, 4) } else { (63, 0) };
        let sizes = (tile_rows..=tile_rows + more_rows)
            .flat_map(|r| (want_cols..=(want_cols + more_cols).min(MAX_TILE_CELLS)).map(move |c| (c, r)));
        let area = |(c, r): (u32, u32)| std::cmp::Reverse(c * r);
        let (tile_cols, tile_rows) = sizes
            .max_by_key(|&size| (g_for(size).min(64), area(size)))
            .unwrap_or((want_cols, tile_rows));
        let g = g_for((tile_cols, tile_rows));
        let page_px = |k: u32| {
            let s = k as f64 / g as f64;
            let side = |l: f32| ((l as f64 * s).round() as u32).max(1);
            (side(logical.0), side(logical.1))
        };
        // The epsilon keeps a q that is already on a step from going one up.
        let mut k = ((q as f64 * g as f64 - 1e-3).ceil() as u32).clamp(1, g);
        while k > 1 && page_px(k).0 as u64 * page_px(k).1 as u64 > max_pixels {
            k -= 1;
        }
        let (page_w, page_h) = page_px(k);

        TileGrid {
            page_cols,
            page_rows,
            tile_cols,
            tile_rows,
            tile_w: tile_cols * cell.0 / g * k,
            tile_h: tile_rows * cell.1 / g * k,
            page_w,
            page_h,
            step_cols: (step.0 as u32).max(1),
            step_rows,
        }
    }

    /// The tiles showing the page cells from (`col0`, `row0`) in the box `at`.
    pub fn visible(&self, col0: u32, row0: u32, at: &Placement) -> Vec<VisibleTile> {
        let (col1, row1) = (col0 + at.cols as u32, row0 + at.rows as u32);
        let mut out = Vec::new();
        for ty in row0 / self.tile_rows..row1.div_ceil(self.tile_rows) {
            for tx in col0 / self.tile_cols..col1.div_ceil(self.tile_cols) {
                let (left, top) = (tx * self.tile_cols, ty * self.tile_rows);
                let (c0, r0) = (col0.max(left), row0.max(top));
                let (c1, r1) = (col1.min(left + self.tile_cols), row1.min(top + self.tile_rows));
                out.push(VisibleTile {
                    tx,
                    ty,
                    from: (c0 - left, r0 - top),
                    at: Placement {
                        col: at.col + (c0 - col0) as u16,
                        row: at.row + (r0 - row0) as u16,
                        cols: (c1 - c0) as u16,
                        rows: (r1 - r0) as u16,
                    },
                });
            }
        }
        out
    }

    /// Pixel rectangle of a tile in the page render, cut down to the page's cells
    /// when `trim`med (placeholders need the full tile to keep its proportions).
    pub fn rect(&self, tx: u32, ty: u32, trim: bool) -> SrcRect {
        let (mut w, mut h) = (self.tile_w, self.tile_h);
        if trim {
            w = self.px_x((self.page_cols - tx * self.tile_cols).min(self.tile_cols)).max(1);
            h = self.px_y((self.page_rows - ty * self.tile_rows).min(self.tile_rows)).max(1);
        }
        SrcRect { x: tx * self.tile_w, y: ty * self.tile_h, w, h }
    }

    /// Pixel offset within a tile of its `col`-th cell column / `row`-th row.
    fn px_x(&self, col: u32) -> u32 {
        (col * self.tile_w + self.tile_cols / 2) / self.tile_cols
    }

    fn px_y(&self, row: u32) -> u32 {
        (row * self.tile_h + self.tile_rows / 2) / self.tile_rows
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// One tile's part in a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleTile {
    pub tx: u32,
    pub ty: u32,
    /// First cell shown, counted from the tile's top-left.
    pub from: (u32, u32),
    /// Where on screen, and how many of the tile's cells.
    pub at: Placement,
}

struct Resident {
    slot: u8,
    bytes: usize,
    last_used: u64,
}

/// The tiles a terminal currently holds, and what it shows of them.
pub struct TileLayer {
    /// Only used to frame commands; its own image ids stay unused.
    kitty: KittyProtocol,
    base_id: u32,
    tmux: bool,
    budget: usize,
    slots: u8,
    resident: HashMap<CacheKey, Resident>,
    /// Slots with a classic placement in view, and those parked (herdr only).
    placed: HashSet<u8>,
    parked: HashSet<u8>,
    clock: u64,
}

impl TileLayer {
    pub fn new(base_id: u32, tmux: bool) -> Self {
        if let Ok(mut live) = LIVE.lock() {
            *live = Some((base_id, tmux));
        }
        TileLayer {
            kitty: KittyProtocol::new(base_id, tmux),
            base_id,
            tmux,
            budget: if tmux { BUDGET } else { HERDR_BUDGET },
            slots: if tmux { SLOTS } else { HERDR_SLOTS },
            resident: HashMap::new(),
            placed: HashSet::new(),
            parked: HashSet::new(),
            clock: 0,
        }
    }

    /// Whether tiles keep only the pixels of the page's own cells.
    pub fn trims(&self) -> bool {
        !self.tmux
    }

    pub fn is_resident(&self, key: &CacheKey) -> bool {
        self.resident.contains_key(key)
    }

    /// Encode a tile for this terminal. Independent of `self`'s state, so tiles
    /// can be encoded in parallel.
    pub fn encoder(&self) -> fn(&RgbaImage) -> Result<EncodedImage> {
        if self.tmux {
            |img| Ok(EncodedImage { payload: base64_encode(&encode_png_rgb(img)?) })
        } else {
            |img| Ok(EncodedImage { payload: base64_encode(&img.to_rgb()) })
        }
    }

    fn id(&self, slot: u8) -> u32 {
        tile_id(self.base_id, slot)
    }

    /// Show `view`, given as each tile with its key. `fresh` supplies the pixels
    /// of those that are not resident yet. `park` is a cell (column, row) that
    /// always has a background color, to hide parked tiles under.
    pub fn draw(
        &mut self,
        out: &mut dyn Write,
        grid: &TileGrid,
        view: &[(CacheKey, VisibleTile)],
        fresh: &[(CacheKey, Rc<EncodedImage>)],
        park: (u16, u16),
    ) -> Result<()> {
        self.clock += 1;
        for (key, _) in view {
            if let Some(r) = self.resident.get_mut(key) {
                r.last_used = self.clock;
            }
        }
        self.keep(out)?;
        // Pixels first, so that the frame below changes everything at once.
        for (key, enc) in fresh {
            self.transmit(out, grid, key, enc, None)?;
        }
        if !self.tmux && !fresh.is_empty() {
            let mut seq = Vec::new();
            for (key, _) in fresh {
                if let Some(r) = self.resident.get(key) {
                    park_tile(&mut seq, self.id(r.slot), park);
                }
            }
            out.write_all(&seq)?;
            out.flush()?;
            std::thread::sleep(HERDR_FRAME);
        }

        let mut seq = b"\x1b[?2026h".to_vec(); // begin synchronized update
        let mut placed = HashSet::new();
        for (key, tile) in view {
            let Some(r) = self.resident.get(key) else { continue };
            if self.tmux {
                self.emit_cells(&mut seq, r.slot, tile);
            } else {
                let (c, r0) = tile.from;
                let (x, y) = (grid.px_x(c), grid.px_y(r0));
                let src = SrcRect {
                    x,
                    y,
                    w: (grid.px_x(c + tile.at.cols as u32).min(key.win_w) - x).max(1),
                    h: (grid.px_y(r0 + tile.at.rows as u32).min(key.win_h) - y).max(1),
                };
                // Re-using the placement id moves the tile instead of adding one.
                self.kitty.emit_place_region(&mut seq, self.id(r.slot), 1, &src, &tile.at);
                placed.insert(r.slot);
            }
        }
        if !self.tmux {
            // Everything resident is either in view or parked.
            self.parked.retain(|s| !placed.contains(s));
            for r in self.resident.values().filter(|r| !placed.contains(&r.slot)) {
                if self.parked.insert(r.slot) {
                    park_tile(&mut seq, tile_id(self.base_id, r.slot), park);
                }
            }
        }
        self.placed = placed;
        seq.extend_from_slice(b"\x1b[?2026l");
        out.write_all(&seq)?;
        Ok(())
    }

    /// Send a tile that is not in view yet, unless that would push out one of
    /// `wanted`. Returns whether the terminal holds it now.
    pub fn send_ahead(
        &mut self,
        out: &mut dyn Write,
        grid: &TileGrid,
        (key, enc): (&CacheKey, &EncodedImage),
        park: (u16, u16),
        wanted: &HashSet<CacheKey>,
    ) -> Result<bool> {
        self.keep(out)?;
        self.transmit(out, grid, key, enc, Some(wanted))?;
        let Some(r) = self.resident.get(key) else { return Ok(false) };
        if !self.tmux && self.parked.insert(r.slot) {
            let mut seq = Vec::new();
            park_tile(&mut seq, tile_id(self.base_id, r.slot), park);
            out.write_all(&seq)?;
        }
        Ok(true)
    }

    /// Decoded bytes and number of tiles to keep in the terminal at most.
    pub fn capacity(&self) -> (usize, usize) {
        (self.budget, self.slots as usize)
    }

    /// See [`TMUX_KEEP`].
    fn keep(&self, out: &mut dyn Write) -> Result<()> {
        if self.tmux {
            out.write_all(TMUX_KEEP)?;
        }
        Ok(())
    }

    /// Send a tile's pixels, evicting others for it. With `wanted`, only tiles
    /// outside that set; if that is not enough, the tile is not sent.
    fn transmit(
        &mut self,
        out: &mut dyn Write,
        grid: &TileGrid,
        key: &CacheKey,
        enc: &EncodedImage,
        wanted: Option<&HashSet<CacheKey>>,
    ) -> Result<()> {
        if self.resident.contains_key(key) {
            return Ok(());
        }
        let bytes = key.win_w as usize * key.win_h as usize * 4;
        let mut seq = Vec::with_capacity(enc.payload.len() + enc.payload.len() / 64 + 256);
        let slot = self.make_room(&mut seq, bytes, wanted);
        let Some(slot) = slot else {
            out.write_all(&seq)?; // evictions may have happened all the same
            return Ok(());
        };
        let id = self.id(slot);
        let controls = if self.tmux {
            format!("a=T,U=1,f=100,i={id},p=1,c={},r={},q=2", grid.tile_cols, grid.tile_rows)
        } else {
            format!("a=t,f=24,s={},v={},i={id},q=2", key.win_w, key.win_h)
        };
        self.kitty.emit_transmit(&mut seq, &controls, &enc.payload);
        out.write_all(&seq)?;
        // A tile sent ahead ranks just behind the view: next to be used, we hope.
        let last_used = if wanted.is_some() { self.clock.saturating_sub(1) } else { self.clock };
        self.resident.insert(*key, Resident { slot, bytes, last_used });
        Ok(())
    }

    /// Evict the longest unused tiles until `bytes` more fit, and return a free
    /// slot. Tiles of the view last drawn are never evicted, nor any `wanted`.
    fn make_room(&mut self, seq: &mut Vec<u8>, bytes: usize, wanted: Option<&HashSet<CacheKey>>) -> Option<u8> {
        loop {
            let used: usize = self.resident.values().map(|r| r.bytes).sum();
            let free = (1..=self.slots).find(|s| self.resident.values().all(|r| r.slot != *s));
            if used + bytes <= self.budget && free.is_some() {
                return free;
            }
            let oldest = self
                .resident
                .iter()
                .filter(|(k, r)| r.last_used < self.clock && wanted.is_none_or(|w| !w.contains(k)))
                .min_by_key(|(_, r)| (r.last_used, r.slot))
                .map(|(k, _)| *k);
            let Some(key) = oldest else {
                // A view has to be shown whole, whatever the budget.
                return free.filter(|_| wanted.is_none());
            };
            let r = self.resident.remove(&key).expect("key just found");
            self.placed.remove(&r.slot);
            self.parked.remove(&r.slot);
            self.kitty.emit_delete_id(seq, self.id(r.slot));
        }
    }

    /// Placeholder cells for the visible part of a tile, marked with row, column
    /// and id high byte every [`MARK_EVERY`] cells.
    fn emit_cells(&self, seq: &mut Vec<u8>, slot: u8, tile: &VisibleTile) {
        let id = self.base_id;
        let high = ROWCOLUMN_DIACRITICS[slot as usize];
        let mut line = String::with_capacity(tile.at.cols as usize * 5 + 24);
        for r in 0..tile.at.rows {
            move_cursor(seq, tile.at.row + r, tile.at.col);
            line.clear();
            line.push_str(&format!("\x1b[38;2;{};{};{}m", id >> 16 & 0xff, id >> 8 & 0xff, id & 0xff));
            for c in 0..tile.at.cols {
                line.push(super::kitty::PLACEHOLDER);
                if c % MARK_EVERY == 0 {
                    line.push(ROWCOLUMN_DIACRITICS[(tile.from.1 + r as u32) as usize]);
                    line.push(ROWCOLUMN_DIACRITICS[(tile.from.0 + c as u32) as usize]);
                    line.push(high);
                }
            }
            line.push_str("\x1b[39m");
            seq.extend_from_slice(line.as_bytes());
        }
    }

    /// Take the tiles off the screen but keep them in the terminal, for an
    /// overlay. (Placeholder cells go when the caller clears the text.)
    pub fn hide(&mut self, out: &mut dyn Write) -> Result<()> {
        let mut seq = Vec::new();
        for slot in self.placed.drain().chain(self.parked.drain()) {
            self.kitty.emit_delete_placement(&mut seq, tile_id(self.base_id, slot), 1);
        }
        out.write_all(&seq)?;
        Ok(())
    }

    /// Delete every tile, so the next draw sends them again.
    pub fn clear(&mut self, out: &mut dyn Write) -> Result<()> {
        self.keep(out)?;
        let mut seq = Vec::new();
        for r in self.resident.values() {
            self.kitty.emit_delete_id(&mut seq, self.id(r.slot));
        }
        self.resident.clear();
        self.placed.clear();
        self.parked.clear();
        out.write_all(&seq)?;
        Ok(())
    }
}

/// Place a tile in one cell, underneath it.
fn park_tile(seq: &mut Vec<u8>, id: u32, park: (u16, u16)) {
    move_cursor(seq, park.1, park.0);
    seq.extend_from_slice(format!("\x1b_Ga=p,i={id},p=1,c=1,r=1,z={PARK_Z},C=1,q=2\x1b\\").as_bytes());
}

/// Image id of a tile. The viewer's own ids fit in 24 bits, so a nonzero high
/// byte keeps tiles apart from them and from any embedder's or other viewer's.
fn tile_id(base_id: u32, slot: u8) -> u32 {
    (slot as u32) << 24 | base_id
}

/// Base id and tmux wrapping of this process's tiles, for [`panic_cleanup`].
static LIVE: Mutex<Option<(u32, bool)>> = Mutex::new(None);

/// Commands that delete every tile this process may have sent. For the panic
/// hook, which cannot reach the [`TileLayer`]; deleting an unknown id is a no-op.
pub fn panic_cleanup() -> Vec<u8> {
    let Some((base, tmux)) = LIVE.try_lock().ok().and_then(|l| *l) else {
        return Vec::new();
    };
    let kitty = KittyProtocol::new(base, tmux);
    let mut seq = Vec::new();
    for slot in 1..=SLOTS {
        kitty.emit_delete_id(&mut seq, tile_id(base, slot));
    }
    seq
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOX: Placement = Placement { col: 3, row: 0, cols: 200, rows: 50 };

    fn grid(logical: (f32, f32), q: f32, cell: (u16, u16)) -> TileGrid {
        TileGrid::new(logical, q, (200, 50), (60, 15), cell, 16_000_000)
    }

    fn key(page: usize, w: u32, h: u32) -> CacheKey {
        CacheKey { page, render_w: 1, win_x: 0, win_y: 0, win_w: w, win_h: h, theme: 0, rotation: 0 }
    }

    /// The property seamless tmux tiles rest on, over many odd cell sizes.
    #[test]
    fn tile_pixels_match_cell_proportions_exactly() {
        for cw in 6..=24u16 {
            for ch in [cw * 2 - 1, cw * 2, cw * 2 + 1, cw * 2 + 3] {
                for q in [0.31, 0.5591, 0.8, 1.0] {
                    for scale in [0.6, 1.0, 2.3] {
                        let w = 200.0 * cw as f32 * scale;
                        let g = grid((w, w * 1.294), q, (cw, ch));
                        assert_eq!(
                            g.tile_w as u64 * (g.tile_rows * ch as u32) as u64,
                            g.tile_h as u64 * (g.tile_cols * cw as u32) as u64,
                            "{cw}x{ch} q={q} {g:?}"
                        );
                        let at = Placement { cols: g.page_cols.min(200) as u16, ..BOX };
                        let most = g.visible((g.page_cols - at.cols as u32) / 2, 3, &at).len();
                        assert!(most < HERDR_SLOTS as usize, "{most} tiles in one view");
                        assert!(g.tile_cols <= MAX_TILE_CELLS && g.tile_rows <= MAX_TILE_CELLS);
                        // Never softer than asked (short of the page limit), and
                        // sharper by one resolution step at most. Those are fine
                        // except for a few odd cell sizes.
                        let got = g.page_w as f32 / w;
                        let common = ch == cw * 2 || [(8, 17), (9, 19), (10, 21)].contains(&(cw, ch));
                        let slack = if common { 0.035 } else { 0.1 };
                        assert!(got <= q + slack, "{cw}x{ch}: q {q} -> {got}");
                        let steps = gcd(g.tile_cols * cw as u32, g.tile_rows * ch as u32) as f32;
                        let next = (got + 1.0 / steps) * w;
                        assert!(got >= q - 0.002 || next * next * 1.294 > 15_900_000.0, "{cw}x{ch}: q {q} -> {got}");
                    }
                }
            }
        }
    }

    #[test]
    fn visible_tiles_cover_the_view_once() {
        for (logical, off) in [((4000.0, 5176.0), (0, 13)), ((8000.0, 10352.0), (77, 101)), ((1600.0, 2000.0), (0, 0))] {
            let g = grid(logical, 0.56, (20, 40));
            let at = Placement { cols: g.page_cols.min(200) as u16, rows: g.page_rows.min(50) as u16, ..BOX };
            let mut seen = HashSet::new();
            for t in g.visible(off.0, off.1, &at) {
                for r in 0..t.at.rows as u32 {
                    for c in 0..t.at.cols as u32 {
                        let page = (t.tx * g.tile_cols + t.from.0 + c, t.ty * g.tile_rows + t.from.1 + r);
                        let screen = ((t.at.col - at.col) as u32 + c, (t.at.row - at.row) as u32 + r);
                        assert_eq!(page, (off.0 + screen.0, off.1 + screen.1));
                        assert!(seen.insert(screen), "cell {screen:?} covered twice");
                    }
                }
            }
            assert_eq!(seen.len(), at.cols as usize * at.rows as usize);
        }
    }

    #[test]
    fn one_step_uncovers_two_bands() {
        let g = grid((4000.0, 5176.0), 0.559, (20, 40));
        let rows = |row0| g.visible(0, row0, &BOX).iter().map(|t| t.ty).collect::<HashSet<_>>();
        let (a, b) = (rows(0), rows(g.step_rows));
        assert_eq!(g.step_rows, 16); // 15, made even
        assert_eq!(b.difference(&a).count(), 2);
    }

    #[test]
    fn resident_tiles_are_moved_not_resent() {
        for tmux in [false, true] {
            let mut t = TileLayer::new(0x40_0001, tmux);
            let g = grid((4000.0, 5176.0), 0.559, (20, 40));
            let k = key(0, g.tile_w, g.tile_h);
            let enc = Rc::new(EncodedImage { payload: vec![b'A'; 9000] });
            let view = |row0: u32| vec![(k, g.visible(0, row0, &Placement { rows: 2, ..BOX })[0])];
            let mut first = Vec::new();
            t.draw(&mut first, &g, &view(0), &[(k, enc.clone())], (0, 50)).unwrap();
            assert!(first.len() > 9000);
            let mut second = Vec::new();
            t.draw(&mut second, &g, &view(1), &[(k, enc)], (0, 50)).unwrap();
            assert!(!second.windows(4).any(|w| w == b"AAAA"), "tmux={tmux}: pixels sent twice");
        }
    }

    #[test]
    fn eviction_spares_the_view_and_reuses_slots() {
        let mut t = TileLayer::new(0x40_0001, false);
        let g = grid((4000.0, 5176.0), 0.559, (20, 40));
        let enc = Rc::new(EncodedImage { payload: vec![b'A'; 4] });
        let vis = g.visible(0, 0, &BOX)[0];
        let side = 1024; // 4 MB each: 16 fill herdr's budget
        for page in 0..40 {
            let k = key(page, side, side);
            t.draw(&mut Vec::new(), &g, &[(k, vis)], &[(k, enc.clone())], (0, 50)).unwrap();
            assert!(t.is_resident(&k));
            assert!(t.resident.values().map(|r| r.bytes).sum::<usize>() <= HERDR_BUDGET);
        }
        assert!(t.is_resident(&key(38, side, side)) && !t.is_resident(&key(0, side, side)));
        // A view larger than the budget still gets shown whole.
        let all: Vec<_> = (100..120).map(|p| (key(p, side, side), vis)).collect();
        let fresh: Vec<_> = all.iter().map(|(k, _)| (*k, enc.clone())).collect();
        t.draw(&mut Vec::new(), &g, &all, &fresh, (0, 50)).unwrap();
        assert!(all.iter().all(|(k, _)| t.is_resident(k)));
    }

    #[test]
    fn ids_are_nonzero_in_the_high_byte_and_cleanup_covers_them() {
        assert_eq!(tile_id(0x40_0001, 1), 0x0140_0001);
        assert_eq!(tile_id(0x40_0001, 255), 0xff40_0001);
        TileLayer::new(0x40_0001, false);
        let seq = String::from_utf8(panic_cleanup()).unwrap();
        assert!(seq.contains(&format!("i={}\x1b", 0x0140_0001)) && seq.contains(&format!("i={}\x1b", 0xff40_0001u32)));
    }
}
