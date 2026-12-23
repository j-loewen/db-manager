//! Runs a script against the real window, to check the app by hand or by a
//! machine without touching the mouse. Only with `--features drive`:
//!
//! `DB_MANAGER_SCRIPT=steps.txt cargo run --features drive`
//!
//! One step per line: `click 100 200`, `double`, `right`, `drag x y x2 y2`,
//! `wheel x y dy`, `key ctrl+s`, `type some text`, `wait 300`,
//! `shot name.png`, `grid copy`, `tree drop`, `theme dark`, `open path`,
//! `echo text`, `status`, `scroll n`, `idle`, `quit`.

use crate::state::with;
use crate::*;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, SharedString};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub fn start() {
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
        "open" => with(|a| tree_ui::open_path(a, Path::new(rest))),
        "theme" => ui.invoke_apply_theme(if rest == "dark" { 2 } else { 1 }),
        "echo" => println!("{rest}"),
        "status" => {
            let s = ui.global::<AppState>();
            println!("{} | {} | notice: {}", s.get_status(), s.get_status_right(), s.get_notice());
        }
        // Frames while scrolling: each step changes every visible row.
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
