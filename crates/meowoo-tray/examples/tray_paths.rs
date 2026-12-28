//! cargo run --locked --release -p meowoo-tray --example tray_paths -- [active|inactive|ordered|shuffled|diff|glyphs|rgba] [--dump]
//! Compare complete --dump files with cmp. Timings are nanoseconds per call including drop.
use std::{
    fmt::Debug,
    hint::black_box,
    io::{self, Write},
    time::Instant,
};

use meowoo_model::{AppState, OutboundMode, Port, ProxyNode, ThemePreference};
use meowoo_tray::{StatusBarPresentation, TrayMenuSnapshot, rasterize_status_bar_icon};

fn measure<T: Debug>(name: &str, iterations: u32, f: impl Fn() -> T) {
    if std::env::args().any(|arg| arg == "--dump") {
        println!("{name} {:?}", f());
        return;
    }
    for _ in 0..16 {
        drop(black_box(f()));
    }
    let start = Instant::now();
    for _ in 0..iterations {
        drop(black_box(f()));
    }
    println!(
        "{name} {}",
        start.elapsed().as_nanos() / u128::from(iterations)
    );
}

fn menu(shuffled: bool) -> AppState {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.active_port = Some(Port::DEV_MIXED);
    app.mode = OutboundMode::Global;
    app.proxies.proxies.clear();
    let mut names = Vec::with_capacity(512);
    for i in 0..512 {
        let name = format!("香港 {i:03} [1.5x]");
        names.push(name.clone());
        app.proxies.proxies.insert(
            name.clone(),
            ProxyNode {
                name,
                proxy_type: "VLESS".into(),
                delay: Some(((i * 137) % 577 + 1) as u16),
                ..Default::default()
            },
        );
    }
    let selected = names[241].clone();
    app.settings.toggle_favorite_node(&names[380]);
    app.settings.record_recent_node(&selected);
    if shuffled {
        let mut seed = 42u32;
        for i in (1..names.len()).rev() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            names.swap(i, (seed >> 8) as usize % (i + 1));
        }
    }
    assert_eq!(names.is_sorted(), !shuffled);
    app.proxies.proxies.insert(
        "GLOBAL".into(),
        ProxyNode {
            name: "GLOBAL".into(),
            proxy_type: "Selector".into(),
            all: Some(names),
            now: Some(selected),
            ..Default::default()
        },
    );
    let snapshot = TrayMenuSnapshot::from_app(&app);
    assert_eq!(snapshot.groups.groups[0].nodes.len(), 512);
    assert_eq!(snapshot.quick.favorites.choices.len(), 1);
    assert_eq!(snapshot.quick.recent.choices.len(), 1);
    app
}

fn diff() {
    let groups = TrayMenuSnapshot::from_app(&menu(true)).groups;
    let mut next = groups.clone();
    let bench = |name: &str, other: &_, force| {
        measure(name, 50_000, || {
            black_box(&groups).diff_action(black_box(other), force)
        });
    };
    bench("equal", &next, false);
    bench("force", &next, true);
    next.groups[0].nodes[511].label.push('!');
    bench("last", &next, false);
    next.groups[0].nodes[0].label.push('!');
    bench("first", &next, false);
    next.groups[0].nodes.swap(510, 511);
    bench("rebuild", &next, false);
}

// Both baselines and candidates must run the same probe. Pipe rgba to cmp for a byte comparison.
fn glyphs(raw: bool) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    for idle in [true, false] {
        for x in 0..200 {
            for ch in "0123456789.BKMG↑↓".chars() {
                let text = format!("{ch}{}", ".".repeat(x % 11));
                let gap = " ".repeat(6 + x / 11);
                for (up, down) in [(text.clone(), gap.clone()), (gap, text)] {
                    let p = StatusBarPresentation::Active { up, down, idle };
                    let pixels = rasterize_status_bar_icon(&p).rgba;
                    if raw {
                        out.write_all(&pixels)?;
                    } else {
                        let hash = pixels.into_iter().fold(0xcbf29ce484222325_u64, |hash, b| {
                            (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
                        });
                        writeln!(out, "{hash} {p:?}")?;
                    }
                }
            }
        }
    }
    out.flush()
}

fn main() -> io::Result<()> {
    let case = std::env::args().skip(1).find(|s| s != "--dump");
    match case.as_deref() {
        Some("glyphs") => return glyphs(false),
        Some("rgba") => return glyphs(true),
        Some("diff") => {
            diff();
            return Ok(());
        }
        None | Some("active" | "inactive" | "ordered" | "shuffled") => {}
        _ => panic!("unknown tray_paths case {case:?}"),
    }
    let run = |name| case.as_deref().is_none_or(|c| c == name);
    for (name, active, iterations) in [("active", true, 12_000), ("inactive", false, 200_000)] {
        if run(name) {
            let input = StatusBarPresentation::from_rates(active, 786_432, 12_345_678);
            measure(name, iterations, || {
                rasterize_status_bar_icon(black_box(&input))
            });
        }
    }
    for (name, shuffled) in [("ordered", false), ("shuffled", true)] {
        if run(name) {
            let app = menu(shuffled);
            measure(name, 2_000, || TrayMenuSnapshot::from_app(black_box(&app)));
        }
    }
    Ok(())
}
