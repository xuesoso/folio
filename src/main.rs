mod app;
mod bookmarks;
mod cache;
mod cli;
mod config;
mod document;
mod error;
mod render;
mod terminal;

pub use error::Result;

use anyhow::Context;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    match cli::parse()? {
        cli::Command::GenConfig => gen_config(),
        cli::Command::Open(args) => run_viewer(args),
        cli::Command::Print(args) => run_print(args),
    }
}

/// `print` subcommand: render one page into a terminal cell box and emit the
/// graphics escapes to stdout, then exit — no interactive viewer, no alternate
/// screen, no capability probing. Lets another TUI (e.g. rustranger) embed a
/// document/image preview inside a sub-rectangle of its own screen.
fn run_print(args: cli::PrintArgs) -> Result<()> {
    use std::io::Write;

    use render::{ImageProtocol, Placement};

    let doc = document::open_document_with_bg(&args.path, None, args.bg)
        .with_context(|| format!("could not open {}", args.path.display()))?;

    let box_w = (args.cols as u32 * args.cell_w as u32).max(1);
    let box_h = (args.rows as u32 * args.cell_h as u32).max(1);
    let info = doc
        .page_info(args.page)
        .with_context(|| format!("reading page {}", args.page + 1))?;
    let aspect = if info.height_pt > 0.0 { info.width_pt / info.height_pt } else { 1.0 };

    // kitty (`c`/`r`) and iTerm2 (`width`/`height` in cells) scale any image into
    // the cell box, so they can be sent fewer pixels; sixel is pixel-exact.
    let cell_scaling = !matches!(args.protocol, cli::PrintProtocol::Sixel);
    // Pixel budget: the sharpness setting, further capped by the terminal's
    // per-image limit (herdr silently drops oversized images) where the image
    // can be downscaled without shrinking on screen.
    let cap = {
        let term_cap = if cell_scaling { render::caps::print_max_image_pixels() } else { None };
        match (args.sharpness.max_display_pixels(), term_cap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    };
    let geo = print_geometry(box_w, box_h, aspect, args.bg.is_some(), cell_scaling, cap);
    let (disp_w, disp_h) = (geo.disp_w, geo.disp_h);

    let req = document::RenderRequest {
        target_width_px: geo.render_w,
        max_height_px: Some(geo.render_h),
    };
    let mut rgba = doc
        .render_page(args.page, &req)
        .with_context(|| format!("rendering page {}", args.page + 1))?;
    args.theme.apply(&mut rgba.data); // Nord recolor (no-op for --theme off)

    // With --bg, pad the (themed) render onto a canvas covering the WHOLE cell
    // box so the box shows the embedder's background, not the terminal's; the
    // footprint is then the full box. The canvas is scaled by the same factor as
    // the render (see `print_geometry`), so the page keeps its share of the box
    // and the transmitted image stays within the pixel budget. Without --bg, the
    // footprint is just the aspect-fit image.
    let (rgba, img_cols, img_rows) = if let Some(bg) = args.bg {
        (rgba.centered_on(geo.canvas_w, geo.canvas_h, bg), args.cols, args.rows)
    } else {
        let img_cols = disp_w.div_ceil(args.cell_w as u32).clamp(1, args.cols as u32) as u16;
        let img_rows = disp_h.div_ceil(args.cell_h as u32).clamp(1, args.rows as u32) as u16;
        (rgba, img_cols, img_rows)
    };

    // Sixel encodes in 6-pixel-tall bands; a height that isn't a multiple of 6
    // gets padded by the encoder with its background register (typically white),
    // leaving a light strip under the image. Trim to the band boundary instead —
    // the (≤5 px) sliver of the bottom cells shows the cell background, which the
    // embedding UI paints in its own theme.
    let rgba = if matches!(args.protocol, cli::PrintProtocol::Sixel) && rgba.height % 6 != 0 {
        rgba.crop(0, 0, rgba.width, rgba.height - rgba.height % 6)
    } else {
        rgba
    };

    let mut proto: Box<dyn ImageProtocol> = match args.protocol {
        cli::PrintProtocol::Sixel => Box::new(render::sixel::SixelProtocol::new()),
        cli::PrintProtocol::Iterm => Box::new(render::iterm::ItermProtocol::new(args.tmux)),
        cli::PrintProtocol::Kitty => Box::new(render::kitty::KittyProtocol::new(args.image_id, args.tmux).with_bg(args.bg)),
    };
    let enc = proto.encode(&rgba)?;
    let place = Placement {
        col: args.col,
        row: args.row,
        cols: img_cols,
        rows: img_rows,
    };

    let mut out = std::io::stdout().lock();
    proto.draw(&mut out, &enc, &place)?;
    out.flush()?;
    Ok(())
}

/// Pixel sizes for one `print` render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrintGeometry {
    /// The aspect-fit page at full box resolution — the on-screen footprint.
    disp_w: u32,
    disp_h: u32,
    /// Rasterizer target for the page.
    render_w: u32,
    render_h: u32,
    /// `--bg` canvas the render is centered on (ignored without `--bg`).
    canvas_w: u32,
    canvas_h: u32,
}

/// Size a `print` render: fit the page (`aspect` = width/height) into the
/// `box_w`×`box_h` pixel box, then shrink so the image actually transmitted —
/// the whole padded canvas with `--bg` (`padded`), else just the page — fits the
/// `cap` pixel budget.
///
/// With `cell_scaling` (kitty / iTerm2: the terminal scales the image into the
/// cell box) the render AND the canvas shrink by one common factor, so the page
/// keeps filling the same share of the box at a lower resolution. A pixel-exact
/// protocol (sixel) can't be upscaled, so only the page render is capped (on its
/// own size) and the canvas stays full-box.
fn print_geometry(
    box_w: u32,
    box_h: u32,
    aspect: f32,
    padded: bool,
    cell_scaling: bool,
    cap: Option<u64>,
) -> PrintGeometry {
    let (disp_w, disp_h) = if box_w as f32 / box_h as f32 > aspect {
        ((box_h as f32 * aspect).round() as u32, box_h) // limited by height
    } else {
        (box_w, (box_w as f32 / aspect).round() as u32) // limited by width
    };
    let (disp_w, disp_h) = (disp_w.clamp(1, box_w), disp_h.clamp(1, box_h));

    let scale_for = |w: u32, h: u32| match cap {
        Some(cap) if (w as u64) * (h as u64) > cap => (cap as f64 / (w as f64 * h as f64)).sqrt(),
        _ => 1.0,
    };
    let scaled = |v: u32, s: f64| ((v as f64 * s) as u32).max(1);

    if cell_scaling {
        let s = if padded { scale_for(box_w, box_h) } else { scale_for(disp_w, disp_h) };
        PrintGeometry {
            disp_w,
            disp_h,
            render_w: scaled(disp_w, s),
            render_h: scaled(disp_h, s),
            canvas_w: scaled(box_w, s),
            canvas_h: scaled(box_h, s),
        }
    } else {
        let s = scale_for(disp_w, disp_h);
        PrintGeometry {
            disp_w,
            disp_h,
            render_w: scaled(disp_w, s),
            render_h: scaled(disp_h, s),
            canvas_w: box_w,
            canvas_h: box_h,
        }
    }
}

/// `gen-config` subcommand: scaffold a default config file (never overwrites).
fn gen_config() -> Result<()> {
    match config::write_default()? {
        config::GenOutcome::Created(path) => {
            println!("Wrote default config to {}", path.display());
            println!("All settings start commented out — edit the file to enable them.");
        }
        config::GenOutcome::Existed(path) => {
            println!("Config already exists at {} — left unchanged.", path.display());
        }
    }
    Ok(())
}

/// How long the hangup watchdog lets the event loop shut down cleanly (saving
/// resume state) before it exits the process itself.
const HANGUP_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Open a document and run the interactive viewer.
fn run_viewer(args: cli::Args) -> Result<()> {
    // The user config is read up front: it supplies both the (opt-in) LaTeX
    // engine used while opening and the view defaults applied in `App::new`.
    let config = config::Config::load();

    // Open the document *before* entering the alternate screen, so any error
    // (missing file, bad PDF, LaTeX compile failure) prints to a normal terminal.
    let doc = document::open_document(&args.path, config.latex_engine.as_deref())
        .with_context(|| format!("could not open {}", args.path.display()))?;

    terminal::install_panic_hook();
    let mut term = terminal::Terminal::new()?;

    // Effective defaults, highest precedence first: CLI flags, then the user
    // config file; both override the remembered per-file state inside `App::new`.
    let defaults = config.with_cli_overrides(args.sharpness, args.theme);

    let size = terminal::geometry::detect()?;
    // `theme = auto` needs the terminal background, asked for in the same probe.
    let want_bg = defaults.theme == Some(app::state::ThemeSetting::Auto);
    let caps = render::detect_caps(&mut term, size, args.backend, want_bg)?;
    // Discard any late-arriving probe replies so they aren't read as keystrokes.
    terminal::query::drain_stdin();
    let proto = render::make_protocol(&caps);

    // The terminal can vanish under us: window closed, emulator quit, ssh
    // dropped. The SIGHUP that accompanies it reaches only the foreground
    // process group, and a parent may catch or ignore it on our behalf, so it is
    // not a shutdown we can count on. The event loop watches for the hangup
    // itself; this is the backstop for when it cannot, so folio never survives as
    // an invisible process spinning on a dead terminal.
    terminal::tty::watch_hangup(HANGUP_GRACE);

    let mut app = app::App::new(term, caps, proto, doc, args.path, defaults);
    app.run()
}

#[cfg(test)]
mod print_geometry_tests {
    use super::*;

    const HERDR: u64 = 5_500_000;
    const MEDIUM: u64 = 2_500_000;

    // rustranger's preview box in a wide herdr pane: 145x67 cells at 20x45 px.
    const BOX: (u32, u32) = (145 * 20, 67 * 45);

    fn px(w: u32, h: u32) -> u64 {
        w as u64 * h as u64
    }

    #[test]
    fn padded_canvas_respects_the_cap() {
        // The bug: with --bg the full-box canvas (8.7 MP) was sent regardless of
        // the sharpness budget, so herdr silently dropped it.
        for aspect in [1.0, 0.75, 1.5, 0.2, 5.0] {
            for cap in [MEDIUM, HERDR] {
                let g = print_geometry(BOX.0, BOX.1, aspect, true, true, Some(cap));
                assert!(px(g.canvas_w, g.canvas_h) <= cap, "aspect {aspect} cap {cap}: {g:?}");
                assert!(g.render_w <= g.canvas_w && g.render_h <= g.canvas_h, "{g:?}");
            }
        }
    }

    #[test]
    fn padded_page_keeps_its_share_of_the_box() {
        // The second symptom: the capped render was pasted 1:1 into a full-box
        // canvas, so the page shrank on screen (~55% of the box width).
        for aspect in [1.0, 0.75, 1.5, 0.2, 5.0] {
            let full = print_geometry(BOX.0, BOX.1, aspect, true, true, None);
            let g = print_geometry(BOX.0, BOX.1, aspect, true, true, Some(MEDIUM));
            let share = |a: u32, b: u32| a as f64 / b as f64;
            let tol = 0.01;
            assert!((share(g.render_w, g.canvas_w) - share(full.disp_w, BOX.0)).abs() < tol, "{g:?}");
            assert!((share(g.render_h, g.canvas_h) - share(full.disp_h, BOX.1)).abs() < tol, "{g:?}");
        }
    }

    #[test]
    fn limiting_side_fills_the_canvas_exactly() {
        let g = print_geometry(BOX.0, BOX.1, 1.0, true, true, Some(HERDR));
        assert_eq!(g.render_w, g.canvas_w); // square page in a taller box: width-limited
    }

    #[test]
    fn unpadded_render_respects_the_cap() {
        let g = print_geometry(BOX.0, BOX.1, 1.0, false, true, Some(HERDR));
        assert!(px(g.render_w, g.render_h) <= HERDR);
        assert_eq!((g.disp_w, g.disp_h), (2900, 2900)); // footprint unchanged
    }

    #[test]
    fn small_box_is_untouched() {
        // Under budget: full resolution, canvas == box (no regression for the
        // common case or plain terminals).
        let g = print_geometry(600, 540, 1.0, true, true, Some(MEDIUM));
        assert_eq!((g.render_w, g.render_h, g.canvas_w, g.canvas_h), (540, 540, 600, 540));
        let g = print_geometry(BOX.0, BOX.1, 1.0, true, true, None); // --sharpness full, no herdr
        assert_eq!((g.canvas_w, g.canvas_h), BOX);
    }

    #[test]
    fn sixel_keeps_full_box_canvas() {
        // Pixel-exact: the canvas must cover the box in real pixels.
        let g = print_geometry(BOX.0, BOX.1, 1.0, true, false, Some(MEDIUM));
        assert_eq!((g.canvas_w, g.canvas_h), BOX);
        assert!(px(g.render_w, g.render_h) <= MEDIUM);
    }
}
