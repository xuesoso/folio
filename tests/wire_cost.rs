//! What panning costs in bytes, which is what it costs in time on a slow link.
//!
//! folio runs against a fake terminal as if directly in one, in herdr and in
//! tmux. Bytes are deterministic, so these are budgets, not benchmarks; for
//! latency see `examples/panbench.rs`.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::time::Duration;

use common::driver::{Cost, Env, Link, Scratch, Session, folio_cmd};
use common::fixtures;
use common::pty::Win;

/// A wide hi-dpi window, where a portrait page at fit-width is far taller than
/// the view and larger than herdr's per-image limit.
const WIN: Win = Win { cols: 200, rows: 51, cell_w: 20, cell_h: 40 };
const QUIET: Duration = Duration::from_millis(250);

/// Opens the sample with sending ahead turned off, so that what an action sends
/// is what it needs.
fn open(env: Env, scratch: &Path) -> Session {
    open_in(env, scratch, WIN, false)
}

fn open_in(env: Env, scratch: &Path, win: Win, prefetch: bool) -> Session {
    let conf = scratch.join("config/folio");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(conf.join("config.toml"), format!("prefetch = {}\n", if prefetch { "on" } else { "off" })).unwrap();
    let folio = Path::new(env!("CARGO_BIN_EXE_folio"));
    let cmd = folio_cmd(folio, &fixtures::text_pdf(), env, scratch);
    let mut s = Session::start(cmd, win, Link::LOCAL);
    // Debug builds take a while to open and draw the first page.
    for _ in 0..100 {
        s.settle(QUIET, Duration::from_secs(20));
        if s.term.row_text(win.rows - 1).contains("PDF") {
            break;
        }
    }
    assert!(s.term.row_text(win.rows - 1).contains("PDF"), "folio never drew its status bar");
    assert!(!s.term.visible_ids().is_empty(), "no image on screen");
    s
}

fn act(s: &mut Session, key: &str) -> Cost {
    let c = s.act(key.as_bytes(), QUIET);
    s.settle(QUIET, Duration::from_secs(20)); // let idle work finish
    assert_eq!(c.missing, 0, "{key}: cells refer to an image that was never sent");
    c
}

/// Outside a multiplexer the page is resident: a pan is one placement command.
#[test]
fn direct_pan_sends_no_pixels() {
    let dir = Scratch::new("wire-direct");
    let mut s = open(Env::Direct, &dir.0);
    act(&mut s, "_");
    let c = act(&mut s, "j");
    assert!(c.stats.uploads.is_empty(), "{:?}", c.stats.uploads);
    assert!(c.stats.bytes < 2_000, "{} bytes", c.stats.bytes);
}

/// Behind a multiplexer a pan sends the uncovered part of the page, and nothing
/// for a part that was already shown.
#[test]
fn multiplexer_pan_sends_only_what_is_new() {
    // (first pan, as bytes a client of herdr receives; panning back, as written)
    for (env, new, back) in [(Env::Herdr, 5_000_000, 2_000), (Env::Tmux, u64::MAX, 60_000)] {
        let dir = Scratch::new(&format!("wire-{env:?}"));
        let mut s = open(env, &dir.0);
        let view = act(&mut s, "_").stats;
        let c = act(&mut s, "j");
        assert!(c.latency > Duration::ZERO, "{env:?}: the pan changed nothing");
        let pixels = |u: &[(u32, u32, u32, u32)]| u.iter().map(|u| u.1 as u64 * u.2 as u64).sum::<u64>();
        assert!(
            pixels(&c.stats.uploads) * 2 < pixels(&view.uploads),
            "{env:?}: {:?} after {:?}",
            c.stats.uploads,
            view.uploads
        );
        assert!(c.stats.herdr_bytes < new, "{env:?}: {} raw bytes", c.stats.herdr_bytes);
        let c = act(&mut s, "k");
        assert!(c.latency > Duration::ZERO, "{env:?}: panning back changed nothing");
        assert!(c.stats.uploads.is_empty(), "{env:?}: {:?} sent again", c.stats.uploads);
        assert!(c.stats.bytes < back, "{env:?}: {} bytes to pan back", c.stats.bytes);
    }
}

/// Mean difference per color channel between two pictures.
fn difference(a: &image::RgbaImage, b: &image::RgbaImage) -> f64 {
    assert_eq!(a.dimensions(), b.dimensions());
    let sum: u64 = a.as_raw().iter().zip(b.as_raw()).map(|(a, b)| a.abs_diff(*b) as u64).sum();
    sum as f64 / a.as_raw().len() as f64
}

/// Tiles put together show what one image shows.
#[test]
fn tiles_show_the_same_picture_as_one_image() {
    let dirs = ["direct", "herdr", "tmux"].map(|n| Scratch::new(&format!("wire-same-{n}")));
    let mut direct = open(Env::Direct, &dirs[0].0);
    let mut herdr = open(Env::Herdr, &dirs[1].0);
    let mut tmux = open(Env::Tmux, &dirs[2].0);
    // Pan steps round differently, so compare with `direct` only where the view
    // is at a page edge; the tiled ones must agree everywhere.
    for (key, at_edge) in [("", true), ("_", true), ("j", false), ("+", false), ("l", false), ("g", false), ("=", true), ("i", true), ("L", true)] {
        for s in [&mut direct, &mut herdr, &mut tmux] {
            act(s, key);
        }
        let (d, h, t) = (direct.term.composite(), herdr.term.composite(), tmux.term.composite());
        assert!(difference(&h, &t) < 0.5, "after {key:?}: herdr and tmux differ by {:.2}", difference(&h, &t));
        if at_edge {
            // A view one step off differs by about 14.
            assert!(difference(&d, &t) < 4.0, "after {key:?}: direct and tiled differ by {:.2}", difference(&d, &t));
        }
    }
}

/// No hairline between tiles, at cell sizes that do not divide nicely.
#[test]
fn tiles_leave_no_gaps() {
    for (cell_w, cell_h, cols, rows) in [(9, 19, 171, 41), (7, 13, 230, 60), (19, 41, 133, 37), (8, 17, 301, 70)] {
        let win = Win { cols, rows, cell_w, cell_h };
        for env in [Env::Herdr, Env::Tmux] {
            let dir = Scratch::new(&format!("wire-gaps-{env:?}-{cell_w}"));
            let mut s = open_in(env, &dir.0, win, false);
            // Keys pressed between looks: fit-width, then zoomed both ways.
            for key in ["_j", "++jl"] {
                for k in key.chars() {
                    act(&mut s, &k.to_string());
                }
                let pic = s.term.composite();
                let page = (cols as u32 * cell_w as u32, (rows as u32 - 1) * cell_h as u32);
                let holes = (0..page.1).flat_map(|y| (0..page.0).map(move |x| (x, y)));
                let n = holes.filter(|&(x, y)| pic.get_pixel(x, y)[3] == 0).count();
                assert_eq!(n, 0, "{env:?} {win:?} after {key:?}: {n} uncovered pixels");
            }
        }
    }
}

/// Overlays keep the tiles, a redraw or resize sends them again, and quitting
/// leaves nothing behind in the terminal.
#[test]
fn tiles_follow_the_session() {
    for env in [Env::Herdr, Env::Tmux] {
        let dir = Scratch::new(&format!("wire-life-{env:?}"));
        let mut s = open(env, &dir.0);
        act(&mut s, "_");
        let before = s.term.composite();

        act(&mut s, "?");
        assert!(s.term.visible_ids().is_empty(), "{env:?}: page still visible under help");
        let c = act(&mut s, "x");
        assert!(c.stats.uploads.is_empty(), "{env:?}: closing help sent the page again");
        assert_eq!(difference(&before, &s.term.composite()), 0.0);

        let c = act(&mut s, "\x0c"); // Ctrl+L
        assert!(!c.stats.uploads.is_empty(), "{env:?}: Ctrl+L sent nothing");
        assert_eq!(difference(&before, &s.term.composite()), 0.0);

        let smaller = Win { cols: 150, ..WIN };
        s.term.replace(smaller);
        s.pty.resize(smaller);
        let c = act(&mut s, "");
        assert!(!c.stats.uploads.is_empty(), "{env:?}: resize sent nothing");
        assert!(!s.term.visible_ids().is_empty());

        s.pty.send(b"q");
        s.settle(Duration::from_millis(500), Duration::from_secs(5));
        assert!(s.term.images.is_empty(), "{env:?}: {} images left behind", s.term.images.len());
    }
}

/// With sending ahead on, the tiles for the next pan and the next page are in the
/// terminal before the key is pressed, and quitting halfway leaves none there.
#[test]
fn what_comes_next_is_already_there() {
    for env in [Env::Herdr, Env::Tmux] {
        let dir = Scratch::new(&format!("wire-ahead-{env:?}"));
        // A smaller window, as pacing spreads the tiles over several seconds.
        let win = Win { cols: 120, rows: 41, cell_w: 10, cell_h: 20 };
        let mut s = open_in(env, &dir.0, win, true);
        for key in ["_", "j", "j", "k"] {
            s.act(key.as_bytes(), QUIET);
            s.settle(Duration::from_millis(2000), Duration::from_secs(30));
        }
        assert!(s.term.missing_ids().is_empty());
        for key in ["j", "n", "p"] {
            let held: std::collections::HashSet<u32> = s.term.images.keys().copied().collect();
            let before = s.term.visible_ids();
            s.act(key.as_bytes(), QUIET);
            let now = s.term.visible_ids();
            assert_ne!(before, now, "{env:?} {key}: nothing moved");
            let late: Vec<_> = now.difference(&held).collect();
            assert!(late.is_empty(), "{env:?} {key}: {} tiles were not there yet", late.len());
            s.settle(Duration::from_millis(2000), Duration::from_secs(60));
        }
        s.act(b"\x0c", Duration::from_millis(50)); // start over, then quit at once
        s.pty.send(b"q");
        s.settle(Duration::from_millis(500), Duration::from_secs(5));
        assert!(s.term.images.is_empty(), "{env:?}: {} images left behind", s.term.images.len());
    }
}

/// Turned off, an idle viewer sends nothing.
#[test]
fn prefetch_off_stays_quiet() {
    let dir = Scratch::new("wire-quiet");
    let mut s = open(Env::Herdr, &dir.0);
    act(&mut s, "_");
    let c = s.act(b"", Duration::from_millis(1200));
    assert_eq!(c.stats.bytes, 0);
}
