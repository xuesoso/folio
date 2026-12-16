//! Measure how fast folio's view follows the keyboard.
//!
//!     cargo run --release --example panbench -- [options] [-- COMMAND...]
//!
//! A fake terminal runs folio, types a script of keys and reports, per action,
//! the time until the visible picture stopped changing and the bytes it took.
//!
//!   --via direct|herdr-env|tmux-env   folio alone, told it runs there (default direct)
//!   --via tmux|herdr                  a real, private tmux / herdr around folio
//!   --doc text|plot|photo|PATH        what to open (default text; repeatable)
//!   --folio PATH                      binary to test (default target/release/folio)
//!   --size COLSxROWS  --cell WxH      window (default 200x51, 20x40)
//!   --rate MBIT  --rtt MS             simulate a link (default unlimited, 0)
//!   --compress on                     compress the link like `ssh -C`
//!   --quiet MS                        "settled" after this long (default 400)
//!   --prefetch on|off                 folio's `prefetch` setting (default on)
//!   --save DIR                        write the final picture of each run there
//!
//! With `-- COMMAND...` that command runs instead, e.g. to measure a real link:
//!
//!     panbench --type 'folio paper.pdf' -- ssh -t host herdr --session bench
//!
//!   --type TEXT                       typed (plus Enter) once its output settles
//!
//! The command must end up showing folio, and folio is quit with `q` at the end.

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::driver::{Cost, Env, Link, Scratch, Session, folio_cmd, isolate};
use common::fixtures;
use common::pty::Win;

struct Opts {
    via: String,
    docs: Vec<String>,
    folio: PathBuf,
    win: Win,
    link: Link,
    quiet: Duration,
    prefetch: String,
    save: Option<PathBuf>,
    typed: Option<String>,
    command: Vec<String>,
}

fn pair(v: &str) -> (u16, u16) {
    let (a, b) = v.split_once('x').expect("expected AxB");
    (a.parse().expect("number"), b.parse().expect("number"))
}

fn parse() -> Opts {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut o = Opts {
        via: "direct".into(),
        docs: Vec::new(),
        folio: root.join("target/release/folio"),
        win: Win { cols: 200, rows: 51, cell_w: 20, cell_h: 40 },
        link: Link::LOCAL,
        quiet: Duration::from_millis(400),
        prefetch: "on".into(),
        save: None,
        typed: None,
        command: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--" {
            o.command = args.by_ref().collect();
            break;
        }
        let v = args.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--via" => o.via = v,
            "--doc" => o.docs.push(v),
            "--folio" => o.folio = v.into(),
            "--size" => (o.win.cols, o.win.rows) = pair(&v),
            "--cell" => (o.win.cell_w, o.win.cell_h) = pair(&v),
            "--rate" => o.link.rate = Some(v.parse::<f64>().expect("Mbit/s") * 1e6 / 8.0),
            "--rtt" => o.link.rtt = Duration::from_millis(v.parse().expect("ms")),
            "--compress" => o.link.compress = v == "on",
            "--quiet" => o.quiet = Duration::from_millis(v.parse().expect("ms")),
            "--prefetch" => o.prefetch = v,
            "--save" => o.save = Some(v.into()),
            "--type" => o.typed = Some(v),
            _ => panic!("unknown option {a}"),
        }
    }
    if o.docs.is_empty() {
        o.docs.push("text".into());
    }
    o
}

/// A private tmux or herdr server, stopped when dropped.
struct Mux {
    stop: Option<Command>,
}

impl Drop for Mux {
    fn drop(&mut self) {
        if let Some(c) = &mut self.stop {
            let _ = c.stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

/// The command that shows `doc`, plus text to type once it is up.
fn launch(o: &Opts, doc: &Path, scratch: &Path) -> (Command, Option<String>, Mux) {
    let outer = |cmd: &mut Command| {
        isolate(cmd, scratch);
        cmd.env("TERM", "xterm-ghostty").env("TERM_PROGRAM", "ghostty").env("SHELL", "/bin/sh");
    };
    let run_folio = format!("'{}' '{}'", o.folio.display(), doc.display());
    match o.via.as_str() {
        _ if !o.command.is_empty() => {
            let mut c = Command::new(&o.command[0]);
            c.args(&o.command[1..]);
            for k in ["TMUX", "HERDR_ENV", "HERDR_SOCKET_PATH", "HERDR_PANE_ID"] {
                c.env_remove(k);
            }
            c.env("TERM", "xterm-ghostty").env("TERM_PROGRAM", "ghostty");
            (c, o.typed.clone(), Mux { stop: None })
        }
        "tmux" => {
            let conf = scratch.join("tmux.conf");
            std::fs::write(&conf, "set -g allow-passthrough on\nset -g escape-time 25\nset -g default-terminal tmux-256color\n").unwrap();
            let sock = scratch.join("tmux.sock");
            let mut c = Command::new("tmux");
            c.arg("-S").arg(&sock).arg("-f").arg(&conf).args(["new-session", &run_folio]);
            outer(&mut c);
            c.env("TERM", "xterm-256color"); // terminfo every host has
            let mut stop = Command::new("tmux");
            stop.arg("-S").arg(&sock).arg("kill-server");
            (c, None, Mux { stop: Some(stop) })
        }
        "herdr" => {
            let conf = scratch.join("config/herdr");
            std::fs::create_dir_all(&conf).unwrap();
            std::fs::write(conf.join("config.toml"), "onboarding = false\n[update]\nversion_check = false\nmanifest_check = false\n").unwrap();
            let mut c = Command::new("herdr");
            outer(&mut c);
            let mut stop = Command::new("herdr");
            stop.args(["server", "stop"]);
            outer(&mut stop);
            (c, Some(run_folio), Mux { stop: Some(stop) })
        }
        via => {
            let env = match via {
                "direct" => Env::Direct,
                "herdr-env" => Env::Herdr,
                "tmux-env" => Env::Tmux,
                _ => panic!("unknown --via {via}"),
            };
            (folio_cmd(&o.folio, doc, env, scratch), None, Mux { stop: None })
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn report(name: &str, costs: &[Cost], model_herdr: bool) {
    let mut ms: Vec<f64> = costs.iter().map(|c| c.latency.as_secs_f64() * 1e3).collect();
    ms.sort_by(f64::total_cmp);
    let n = costs.len() as f64;
    let kb = |f: fn(&Cost) -> u64| costs.iter().map(f).sum::<u64>() as f64 / n / 1e3;
    let uploads: usize = costs.iter().map(|c| c.stats.uploads.len()).sum();
    let missing: usize = costs.iter().map(|c| c.missing).max().unwrap_or(0);
    print!(
        "  {name:<14} p50 {:>7.1} ms  p95 {:>7.1} ms  piecemeal {:>6.1} ms  {:>9.1} KB/action  {:>4.1} images",
        percentile(&ms, 0.5),
        percentile(&ms, 0.95),
        costs.iter().map(|c| c.spread.as_secs_f64() * 1e3).fold(0.0, f64::max),
        kb(|c| c.stats.wire_bytes),
        uploads as f64 / n,
    );
    if model_herdr {
        print!("  herdr forwards {:>8.1} KB", kb(|c| c.stats.herdr_bytes));
    }
    println!("{}", if missing > 0 { format!("  !! {missing} images never arrived") } else { String::new() });
}

fn main() {
    let o = parse();
    let scratch = Scratch::new("panbench");
    let docs = if o.command.is_empty() { o.docs.clone() } else { vec!["(command)".into()] };
    for name in &docs {
        let doc = match name.as_str() {
            "text" => fixtures::text_pdf(),
            "plot" => fixtures::plot_pdf(&scratch.0),
            "photo" => fixtures::photo_png(&scratch.0),
            path => PathBuf::from(path),
        };
        let home = scratch.0.join(name.replace('/', "_"));
        std::fs::create_dir_all(&home).unwrap();
        let conf = home.join("config/folio");
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::write(conf.join("config.toml"), format!("prefetch = {}\n", o.prefetch)).unwrap();
        let (cmd, typed, _mux) = launch(&o, &doc, &home);
        let rate = o.link.rate.map_or("unlimited".into(), |r| format!("{:.0} Mbit/s", r * 8.0 / 1e6));
        let rate = if o.link.compress { format!("{rate}, compressed") } else { rate };
        println!("\n{name} via {} ({rate}, rtt {} ms)", if o.command.is_empty() { &o.via } else { "command" }, o.link.rtt.as_millis());

        let mut s = Session::start(cmd, o.win, o.link);
        let limit = Duration::from_secs(60);
        s.settle(Duration::from_millis(1500), limit);
        let open = match typed {
            Some(t) => s.act(format!("{t}\r").as_bytes(), Duration::from_millis(1500)),
            None => s.since_start(),
        };
        s.settle(Duration::from_millis(1000), limit);
        if s.term.visible_ids().is_empty() {
            println!("  no image on screen. Last lines:");
            for r in 0..o.win.rows {
                let t = s.term.row_text(r);
                if !t.trim().is_empty() {
                    println!("    {}", t.trim_end());
                }
            }
            continue;
        }
        let bar = (0..o.win.rows).rev().map(|r| s.term.row_text(r)).find(|t| t.contains("sharp:"));
        println!("  status: {}", bar.as_deref().map_or("(not found)", |b| b.split('|').next().unwrap().trim()));
        if open.latency > Duration::ZERO {
            report("open", &[open], o.via == "herdr-env");
        }

        let script: &[(&str, &str, usize)] = &[
            ("fit-width", "_", 1),
            ("pan down", "j", 8),
            ("pan back", "k", 8),
            ("zoom in", "+", 3),
            ("zoomed down", "j", 6),
            ("zoomed right", "l", 4),
            ("zoomed left", "h", 4),
            ("zoomed up", "k", 6),
            ("page flip", "n", 1),
            ("page back", "p", 1),
        ];
        for (label, key, times) in script {
            let costs: Vec<Cost> = (0..*times)
                .map(|_| s.act(key.as_bytes(), o.quiet))
                .filter(|c| c.latency > Duration::ZERO)
                .collect();
            if costs.is_empty() {
                println!("  {label:<14} (nothing changed)");
            } else {
                report(label, &costs, o.via == "herdr-env");
            }
        }
        // Reading on at a steady pace, not waiting for anything: what matters is
        // whether the next part is there in time.
        for (label, pace) in [("steady 1/s", 1000), ("steady 2/s", 500)] {
            s.act(b"=", o.quiet);
            s.act(b"_", o.quiet);
            s.act(b"\x0c", o.quiet); // Ctrl+L: forget the tiles of earlier runs
            let costs: Vec<Cost> = (0..12)
                .map(|_| s.act_for(b"j", Duration::from_millis(pace)))
                .filter(|c| c.latency > Duration::ZERO)
                .collect();
            if !costs.is_empty() {
                report(label, &costs, o.via == "herdr-env");
            }
            s.settle(o.quiet, limit);
        }
        // Back and forth over tiles that are there already, while others are being
        // sent ahead: those must not get in the way.
        for key in ["=", "_", "+", "+", "j", "j", "\x0c", "k"] {
            s.act(key.as_bytes(), o.quiet); // zoomed in, there is much to send
        }
        let costs: Vec<Cost> = (0..30)
            .map(|n| s.act_for(if n % 2 == 0 { b"j" } else { b"k" }, Duration::from_millis(570)))
            .filter(|c| c.latency > Duration::ZERO)
            .collect();
        if !costs.is_empty() {
            report("while sending", &costs, o.via == "herdr-env");
        }
        s.act(b"=", o.quiet);
        s.act(b"_", o.quiet);
        let held = s.hold(&[b"j", b"k"], Duration::from_secs(2), Duration::from_millis(33), o.quiet);
        report("held 2s", &[held], o.via == "herdr-env");
        if let Some(dir) = &o.save {
            std::fs::create_dir_all(dir).unwrap();
            let file = dir.join(format!("{}-{}.png", o.via, name.replace('/', "_")));
            s.term.composite().save(&file).expect("save picture");
            println!("  saved {}", file.display());
        }
        s.pty.send(b"q");
        s.settle(Duration::from_millis(300), Duration::from_secs(5));
        if !s.term.images.is_empty() {
            println!("  !! {} images left in the terminal after quitting", s.term.images.len());
        }
    }
}
