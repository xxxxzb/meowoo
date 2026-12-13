//! On-demand Rune UI window binary (`meowoo-window`).
//!
//! - In interactive mode (spawned by the resident `meowoo` daemon), connects over `ui.sock`,
//!   hydrates its initial [`AppState`] snapshot, renders the GPU-accelerated main window, and
//!   exits cleanly (`0`) as soon as the window closes so 100% of GPU/Rune memory is reclaimed.
//! - Pressing `Cmd+Q` inside the window (Option 2B) forwards `UiCommand::Quit` over `ui.sock`
//!   before exiting so the entire Meowoo application shuts down cleanly.
//! - In headless tooling mode (`--scene`, `--script`, `--snap`, `--tree`, `--trace`, `--strip`,
//!   `--video`, `--first-pixels`, `--list-scenes`), drives Rune's deterministic offscreen harness
//!   without connecting to a live daemon (unless `--socket` is explicitly provided, as in `live-e2e`).

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
compile_error!(
    "Meowoo only supports Apple Silicon macOS (aarch64-apple-darwin); Intel Mac (x86_64) is not supported."
);

mod ipc_bridge;

use std::ffi::OsStr;
use std::path::PathBuf;

use meowoo_ipc::resolve_ui_socket_path;
use meowoo_model::{AppState, Page, ThemePreference};
use meowoo_ui::run_window_app_with_args;
use tracing::error;

#[derive(Debug, Default, PartialEq, Eq)]
struct WindowCli {
    socket: Option<PathBuf>,
    page: Option<Page>,
    list_page_scenes: bool,
    rune_args: Vec<String>,
}

fn parse_cli_args<I, S>(args: I) -> WindowCli
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    let mut cli = WindowCli::default();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--socket" => {
                if let Some(val) = raw.get(i + 1) {
                    cli.socket = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
            }
            "--page" => {
                if let Some(val) = raw.get(i + 1) {
                    cli.page = Page::from_scene_name(val);
                    i += 2;
                    continue;
                }
            }
            "--list-page-scenes" => {
                cli.list_page_scenes = true;
                i += 1;
                continue;
            }
            other => {
                if let Some(val) = other.strip_prefix("--socket=") {
                    cli.socket = Some(PathBuf::from(val));
                    i += 1;
                    continue;
                }
                if let Some(val) = other.strip_prefix("--page=") {
                    cli.page = Page::from_scene_name(val);
                    i += 1;
                    continue;
                }
            }
        }
        cli.rune_args.push(raw[i].clone());
        i += 1;
    }
    cli
}

fn has_rune_headless_flag(rune_args: &[String]) -> bool {
    rune_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--snap"
                | "--tree"
                | "--scene"
                | "--list-scenes"
                | "--script"
                | "--trace"
                | "--trace-all"
                | "--strip"
                | "--video"
                | "--out"
                | "--first-pixels"
                | "--playground"
                | "--realtime"
                | "--help"
                | "-h"
        )
    })
}

fn resolve_default_data_dir(env_data_dir: Option<&OsStr>) -> PathBuf {
    if let Some(dir) = env_data_dir
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME") {
        #[cfg(target_os = "macos")]
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Meowoo");
        }
        #[cfg(not(target_os = "macos"))]
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("meowoo");
        }
    }
    PathBuf::from(".meowoo")
}

fn init_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "meowoo_window=info,meowoo_ipc=info".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

fn main() {
    init_tracing();

    let cli = parse_cli_args(std::env::args().skip(1));
    if cli.list_page_scenes {
        for page in Page::ALL {
            println!("{}", page.scene_name());
        }
        return;
    }
    let headless = has_rune_headless_flag(&cli.rune_args);

    // Pure headless Rune tooling (`--scene`, `--snap`, `--tree`, `--list-scenes`, etc.) without
    // an explicit `--socket` runs deterministically offscreen without contacting any live daemon.
    if headless && cli.socket.is_none() {
        run_window_app_with_args(AppState::default(), None, None, cli.rune_args);
        return;
    }

    if !headless && cli.socket.is_none() && std::env::var_os("MEOWOO_DEMO").is_some() {
        let mut demo = AppState::demo_fixture(ThemePreference::Dark, false);
        if let Some(page) = cli.page {
            demo.page = page;
        }
        run_window_app_with_args(demo, None, None, cli.rune_args);
        return;
    }

    let socket_path = cli.socket.unwrap_or_else(|| {
        let data_dir = resolve_default_data_dir(std::env::var_os("MEOWOO_DATA_DIR").as_deref());
        resolve_ui_socket_path(&data_dir)
    });

    let conn = match ipc_bridge::connect_ui_bridge(&socket_path) {
        Ok(conn) => conn,
        Err(err) => {
            error!(
                socket = %socket_path.display(),
                error = %err,
                "failed to connect meowoo-window to resident meowoo daemon"
            );
            eprintln!(
                "meowoo-window: failed to connect to resident daemon at {}: {err}",
                socket_path.display()
            );
            std::process::exit(1);
        }
    };

    let (mut initial_state, bridge, control_rx, shutdown) = conn.into_parts();
    if let Some(page) = cli.page {
        initial_state.page = page;
    }

    run_window_app_with_args(initial_state, Some(bridge), Some(control_rx), cli.rune_args);
    shutdown.disconnect_and_join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_socket_and_page_while_preserving_rune_flags() {
        let cli = parse_cli_args([
            "--socket",
            "/tmp/test/ui.sock",
            "--page",
            "settings",
            "--realtime",
            "--script",
            "/tmp/s.json",
            "--tree",
            "/tmp/out.tree.json",
            "--snap",
            "/tmp/out.png",
            "--chrome",
        ]);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/test/ui.sock")));
        assert_eq!(cli.page, Some(Page::Settings));
        assert!(has_rune_headless_flag(&cli.rune_args));
        assert_eq!(
            cli.rune_args,
            vec![
                "--realtime",
                "--script",
                "/tmp/s.json",
                "--tree",
                "/tmp/out.tree.json",
                "--snap",
                "/tmp/out.png",
                "--chrome",
            ]
        );
    }

    #[test]
    fn parses_equals_syntax_and_non_headless_launch() {
        let cli = parse_cli_args(["--socket=/tmp/ui.sock", "--page=proxies"]);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/ui.sock")));
        assert_eq!(cli.page, Some(Page::Proxies));
        assert!(!cli.list_page_scenes);
        assert!(!has_rune_headless_flag(&cli.rune_args));
        assert!(cli.rune_args.is_empty());
    }

    #[test]
    fn parses_list_page_scenes_and_all_pages() {
        let cli = parse_cli_args(["--list-page-scenes"]);
        assert!(cli.list_page_scenes);
        assert!(cli.rune_args.is_empty());

        for page in Page::ALL {
            let parsed = parse_cli_args(["--page", page.scene_name()]);
            assert_eq!(parsed.page, Some(page));
        }
    }
}
