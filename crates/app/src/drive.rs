//! Runs a script against the real window, to check the app by hand or by a
//! machine without touching the mouse. Only with `--features drive`:
//!
//! `DB_MANAGER_SCRIPT=steps.txt cargo run --features drive`
//!
//! One step per line: `click 100 200`, `double`, `right`, `drag x y x2 y2`,
//! `wheel x y dy`, `key ctrl+s`, `type some text`, `wait 300`,
//! `shot name.png`, `grid copy`, `tree drop`, `theme dark`, `open path`,
//! `echo text`, `status`, `scroll n`, `frames n rows`, `quit`.

use crate::state::with;
use crate::*;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, SharedString};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Frames still to scroll, when they were drawn, and rows per frame.
#[derive(Default)]
struct Frames {
    left: i32,
    rows: i32,
    times: Vec<Instant>,
}

thread_local! {
    static FRAMES: std::cell::RefCell<Frames> = Default::default();
}

/// Every frame drawn asks for the next one, so this is as fast as it gets.
fn drawn() {
    let next = FRAMES.with_borrow_mut(|f| {
        if f.left == 0 {
            return None;
        }
        f.left -= 1;
        f.times.push(Instant::now());
        if f.left == 0 {
            let gaps: Vec<f64> = f.times.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
            let mut sorted = gaps.clone();
            sorted.sort_by(f64::total_cmp);
            let at = |p: f64| sorted[((sorted.len() - 1) as f64 * p) as usize];
            let average = gaps.iter().sum::<f64>() / gaps.len() as f64;
            println!(
                "{} frames: {average:.1} ms on average, median {:.1}, 99% {:.1}, slowest {:.1}",
                gaps.len(),
                at(0.5),
                at(0.99),
                at(1.0)
            );
            return None;
        }
        Some((f.left, f.rows))
    });
    if let Some((left, rows)) = next {
        slint::Timer::single_shot(Duration::ZERO, move || {
            let g = with(|a| a.ui());
            let g = g.global::<GridState>();
            g.invoke_scroll_rows(rows);
            g.invoke_scroll_left((left % 100) as f32 * 60.0);
        });
    }
}

pub fn start(started: Instant) {
    let ui = with(|a| a.ui());
    let mut first = true;
    let _ = ui.window().set_rendering_notifier(move |state, _| {
        if matches!(state, slint::RenderingState::AfterRendering) {
            if std::mem::take(&mut first) {
                println!("first frame {:.0} ms after main began", started.elapsed().as_secs_f64() * 1000.0);
            }
            drawn();
        }
    });
    let Ok(path) = std::env::var("DB_MANAGER_SCRIPT") else { return };
    let steps = std::fs::read_to_string(path).expect("the script can be read");
    next(steps.lines().map(str::to_string).collect(), 400);
}

fn next(mut steps: VecDeque<String>, wait: u64) {
    slint::Timer::single_shot(Duration::from_millis(wait), move || {
        let Some(step) = steps.pop_front() else { return };
        // The script runs outside the app's state, as real events do.
        let wait = run(&step);
        next(steps, wait);
    });
}

fn press(w: &slint::Window, text: SharedString) {
    let _ = w.dispatch_event_with_result(WindowEvent::KeyPressed { text: text.clone() });
    let _ = w.dispatch_event_with_result(WindowEvent::KeyReleased { text });
}

fn key(w: &slint::Window, keys: &str) {
    let mut held = Vec::new();
    for part in keys.split('+') {
        let k = match part {
            "ctrl" => Key::Control,
            "shift" => Key::Shift,
            "alt" => Key::Alt,
            "enter" => Key::Return,
            "esc" => Key::Escape,
            "tab" => Key::Tab,
            "backtab" => Key::Backtab,
            "del" => Key::Delete,
            "ins" => Key::Insert,
            "back" => Key::Backspace,
            "up" => Key::UpArrow,
            "down" => Key::DownArrow,
            "left" => Key::LeftArrow,
            "right" => Key::RightArrow,
            "home" => Key::Home,
            "end" => Key::End,
            "pgup" => Key::PageUp,
            "pgdn" => Key::PageDown,
            "f2" => Key::F2,
            "f5" => Key::F5,
            "f10" => Key::F10,
            other => {
                press(w, other.into());
                continue;
            }
        };
        if matches!(k, Key::Control | Key::Shift | Key::Alt) {
            let _ = w.dispatch_event_with_result(WindowEvent::KeyPressed { text: k.into() });
            held.push(k);
        } else {
            press(w, k.into());
        }
    }
    for k in held.into_iter().rev() {
        let _ = w.dispatch_event_with_result(WindowEvent::KeyReleased { text: k.into() });
    }
}

fn run(step: &str) -> u64 {
    let ui = with(|a| a.ui());
    let w = ui.window();
    let (what, rest) = step.split_once(' ').unwrap_or((step, ""));
    let n: Vec<f32> = rest.split(' ').filter_map(|n| n.parse().ok()).collect();
    let at = |i: usize| LogicalPosition::new(n[i], n[i + 1]);
    let send = |e: WindowEvent| {
        let _ = w.dispatch_event_with_result(e);
    };
    let click = |p: LogicalPosition, button: PointerEventButton| {
        send(WindowEvent::PointerMoved { position: p });
        send(WindowEvent::PointerPressed { position: p, button });
        send(WindowEvent::PointerReleased { position: p, button });
    };
    match what {
        "click" => click(at(0), PointerEventButton::Left),
        "right" => click(at(0), PointerEventButton::Right),
        "double" => {
            click(at(0), PointerEventButton::Left);
            click(at(0), PointerEventButton::Left);
        }
        "move" => send(WindowEvent::PointerMoved { position: at(0) }),
        "drag" => {
            let button = PointerEventButton::Left;
            send(WindowEvent::PointerMoved { position: at(0) });
            send(WindowEvent::PointerPressed { position: at(0), button });
            for i in 1..=5 {
                let t = i as f32 / 5.0;
                let position = LogicalPosition::new(n[0] + (n[2] - n[0]) * t, n[1] + (n[3] - n[1]) * t);
                send(WindowEvent::PointerMoved { position });
            }
            send(WindowEvent::PointerReleased { position: at(2), button });
        }
        "wheel" => send(WindowEvent::PointerScrolled { position: at(0), delta_x: 0.0, delta_y: n[2] }),
        "key" => key(w, rest),
        "type" => rest.replace("\\n", "\n").replace("\\t", "\t").chars().for_each(|c| press(w, SharedString::from(c))),
        "wait" => return rest.parse().unwrap_or(100),
        "grid" => with(|a| table_ui::action(a, rest)),
        "tree" => with(|a| tree_ui::action(a, rest)),
        "menu" => with(|a| menu::action(a, rest)),
        "open" => with(|a| tree_ui::open_path(a, Path::new(rest))),
        // Its file dialog cannot be driven.
        "import" => with(|a| import_ui::current_from(a, Path::new(rest))),
        "theme" => ui.invoke_apply_theme(if rest == "dark" { 2 } else { 1 }),
        "echo" => println!("{rest}"),
        "status" => {
            let s = ui.global::<AppState>();
            println!("{} | {} | notice: {}", s.get_status(), s.get_status_right(), s.get_notice());
        }
        "frames" => {
            FRAMES.set(Frames { left: n[0] as i32, rows: n[1] as i32, times: Vec::new() });
            ui.global::<GridState>().invoke_scroll_rows(1);
            w.request_redraw();
        }
        // The app's own work for each scroll step, without the drawing.
        "scroll" => {
            let mut slowest = Duration::ZERO;
            let start = Instant::now();
            for i in 0..n[0] as i32 {
                let t = Instant::now();
                ui.global::<GridState>().invoke_scroll_rows(if n.len() > 1 { n[1] as i32 } else { 3 });
                if i % 2 == 0 {
                    ui.global::<GridState>().invoke_scroll_left((i % 60) as f32 * 40.0);
                }
                slowest = slowest.max(t.elapsed());
            }
            println!("scroll: {:?} per step, slowest {slowest:?}", start.elapsed() / n[0] as u32);
        }
        "shot" => shot(w, rest),
        "close" => send(WindowEvent::CloseRequested),
        "quit" => {
            let _ = slint::quit_event_loop();
        }
        "" | "#" => return 0,
        _ => println!("unknown step: {step}"),
    }
    60
}

fn shot(w: &slint::Window, path: &str) {
    match w.take_snapshot() {
        Ok(p) => {
            let file = std::fs::File::create(path).expect("the picture can be written");
            let mut e = png::Encoder::new(std::io::BufWriter::new(file), p.width(), p.height());
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().and_then(|mut w| w.write_image_data(p.as_bytes())).expect("the picture can be written");
        }
        Err(e) => println!("shot {path}: {e}"),
    }
}
