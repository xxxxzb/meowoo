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

use std::path::PathBuf;

use meowoo_ipc::client::{DEFAULT_HANDSHAKE_TIMEOUT, connect_ui_session_with_controls};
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

fn parse_cli_args(args: impl IntoIterator<Item = impl Into<String>>) -> WindowCli {
    let mut args = args.into_iter().map(Into::into);
    let mut cli = WindowCli::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list-page-scenes" => cli.list_page_scenes = true,
            "--socket" | "--page" => match args.next() {
                Some(value) if arg == "--socket" => cli.socket = Some(value.into()),
                Some(value) => cli.page = Page::from_scene_name(&value),
                None => cli.rune_args.push(arg),
            },
            _ => match arg.split_once('=') {
                Some(("--socket", path)) => cli.socket = Some(path.into()),
                Some(("--page", page)) => cli.page = Page::from_scene_name(page),
                _ => cli.rune_args.push(arg),
            },
        }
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

fn default_socket() -> PathBuf {
    if let Some(dir) = std::env::var_os("MEOWOO_DATA_DIR").filter(|dir| !dir.is_empty()) {
        return resolve_ui_socket_path(dir.as_ref());
    }
    #[cfg(target_os = "macos")]
    let relative = "Library/Application Support/Meowoo";
    #[cfg(not(target_os = "macos"))]
    let relative = ".local/share/meowoo";
    let root = std::env::var_os("HOME").map_or_else(
        || ".meowoo".into(),
        |home| PathBuf::from(home).join(relative),
    );
    resolve_ui_socket_path(&root)
}

fn main() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "meowoo_window=info,meowoo_ipc=info".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();

    let cli = parse_cli_args(std::env::args().skip(1));
    if cli.list_page_scenes {
        for page in Page::ALL {
            println!("{}", page.scene_name());
        }
        return;
    }
    if cli.socket.is_none() && has_rune_headless_flag(&cli.rune_args) {
        return run_window_app_with_args(AppState::default(), None, None, cli.rune_args);
    }
    let run = |mut state: AppState, bridge, controls| {
        if let Some(page) = cli.page {
            state.page = page;
        }
        run_window_app_with_args(state, bridge, controls, cli.rune_args);
    };
    if cli.socket.is_none() && std::env::var_os("MEOWOO_DEMO").is_some() {
        return run(
            AppState::demo_fixture(ThemePreference::Dark, false),
            None,
            None,
        );
    }

    let socket_path = cli.socket.unwrap_or_else(default_socket);
    let session = connect_ui_session_with_controls(
        &socket_path,
        DEFAULT_HANDSHAKE_TIMEOUT,
        ipc_bridge::window_controls(),
    )
    .unwrap_or_else(|err| {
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
    });
    ipc_bridge::with_ui_bridge(session, |state, bridge, controls| {
        run(state, Some(bridge), Some(controls));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_options_preserve_raw_arguments_and_last_value_wins() {
        let cli = parse_cli_args([
            "--page=settings",
            "--socket",
            "first",
            "--other=a=b",
            "--socket=dir=a/ui.sock",
            "--page",
            "invalid",
            "--socket",
        ]);
        assert_eq!(cli.socket, Some("dir=a/ui.sock".into()));
        assert_eq!(cli.page, None);
        assert_eq!(cli.rune_args, ["--other=a=b", "--socket"]);
        let cli = parse_cli_args(["--socket", "--scene", "--page"]);
        assert_eq!(cli.socket, Some("--scene".into()));
        assert_eq!(cli.rune_args, ["--page"]);
        assert!(!has_rune_headless_flag(&cli.rune_args));
    }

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
