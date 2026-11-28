//! Resolve terminal presentation before reserving or starting any native work.
//!
//! - Windows: `WindowSpec::WindowsConsole` (respects Windows 11 Default Terminal App).
//! - Linux (Wayland & X11): `[launch].terminal` -> `$TERMINAL` -> `xdg-terminal-exec` ->
//!   `gsettings org.gnome.desktop.default-applications.terminal` / `x-terminal-emulator` ->
//!   modern installed terminals -> `xterm` last fallback.
//!   Explicit `xterm` (or final fallback) keeps native `TerminalAdapter::Xterm`;
//!   all other terminals launch the contained PTY viewer bridge (`se __pty-attach <dir>`).
//! - macOS: `[launch].terminal` -> `$TERM_PROGRAM` -> `Terminal.app`, all using
//!   the exact same contained PTY viewer bridge.
use super::*;
use se_core::ops::agent_launch::LaunchPlan;
#[cfg(target_os = "linux")]
use se_proc::TerminalAdapter;
use se_proc::WindowSpec;
#[cfg(unix)]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(super) struct SelectedWindow {
    pub spec: WindowSpec,
    #[cfg(unix)]
    pub viewer: Option<TerminalViewer>,
}

#[cfg(unix)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TerminalViewer {
    /// Direct CLI terminal executable with its exact exec/title convention.
    Cli {
        executable: PathBuf,
        kind: TerminalKind,
    },
    /// macOS GUI app opened via `/usr/bin/open -a <app_name> <dir>/run.command`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacOsApp { app_name: String },
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalKind {
    XdgTerminalExec,
    Ptyxis,
    Kgx,
    GnomeTerminal,
    Konsole,
    Ghostty,
    Kitty,
    Alacritty,
    WezTerm,
    Foot,
    Xfce4Terminal,
    Tilix,
    Xterm,
    GenericDashE,
}

#[cfg(unix)]
impl TerminalKind {
    pub(crate) fn from_executable(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match name.as_str() {
            "xdg-terminal-exec" => Self::XdgTerminalExec,
            "ptyxis" => Self::Ptyxis,
            "kgx" => Self::Kgx,
            "gnome-terminal" | "gnome-terminal.wrapper" => Self::GnomeTerminal,
            "konsole" => Self::Konsole,
            "ghostty" => Self::Ghostty,
            "kitty" => Self::Kitty,
            "alacritty" => Self::Alacritty,
            "wezterm" | "wezterm-gui" => Self::WezTerm,
            "foot" | "footclient" => Self::Foot,
            "xfce4-terminal" => Self::Xfce4Terminal,
            "tilix" => Self::Tilix,
            "xterm" => Self::Xterm,
            _ => Self::GenericDashE,
        }
    }
}

#[cfg(unix)]
impl TerminalViewer {
    pub(crate) fn display_name(&self) -> &str {
        match self {
            Self::Cli { executable, .. } => executable
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("terminal"),
            Self::MacOsApp { app_name } => app_name.as_str(),
        }
    }

    /// Construct `(program, args)` to launch `se __pty-attach <bridge_dir>` inside
    /// the viewer. Never includes any secret token in argv or script files.
    pub(crate) fn build_command(
        &self,
        se_exe: &Path,
        bridge_dir: &Path,
        title: &str,
    ) -> Result<(PathBuf, Vec<OsString>)> {
        match self {
            Self::Cli { executable, kind } => Ok((
                executable.clone(),
                build_cli_args(*kind, se_exe, bridge_dir, title),
            )),
            Self::MacOsApp { app_name } => build_macos_app_command(app_name, se_exe, bridge_dir),
        }
    }
}

#[cfg(unix)]
fn build_cli_args(
    kind: TerminalKind,
    se_exe: &Path,
    bridge_dir: &Path,
    title: &str,
) -> Vec<OsString> {
    let attach = [
        se_exe.as_os_str().to_os_string(),
        OsString::from("__pty-attach"),
        bridge_dir.as_os_str().to_os_string(),
    ];
    let mut args: Vec<OsString> = Vec::new();
    match kind {
        TerminalKind::XdgTerminalExec => {
            args.push("--".into());
            args.extend(attach);
        }
        TerminalKind::Ptyxis | TerminalKind::Kgx | TerminalKind::Kitty | TerminalKind::Foot => {
            args.extend([OsString::from("--title"), title.into(), "--".into()]);
            args.extend(attach);
        }
        TerminalKind::GnomeTerminal => {
            args.extend([format!("--title={title}").into(), "--".into()]);
            args.extend(attach);
        }
        TerminalKind::Konsole => {
            args.extend([
                OsString::from("-p"),
                format!("tabtitle={title}").into(),
                "-e".into(),
            ]);
            args.extend(attach);
        }
        TerminalKind::Ghostty => {
            args.extend([format!("--title={title}").into(), "-e".into()]);
            args.extend(attach);
        }
        TerminalKind::Alacritty => {
            args.extend([OsString::from("--title"), title.into(), "-e".into()]);
            args.extend(attach);
        }
        TerminalKind::WezTerm => {
            args.extend([OsString::from("start"), "--".into()]);
            args.extend(attach);
        }
        TerminalKind::Xfce4Terminal => {
            args.extend([OsString::from("--title"), title.into(), "-x".into()]);
            args.extend(attach);
        }
        TerminalKind::Tilix => {
            let quoted = format!(
                "{} __pty-attach {}",
                shell_single_quote(&se_exe.to_string_lossy()),
                shell_single_quote(&bridge_dir.to_string_lossy()),
            );
            args.extend([
                OsString::from("-t"),
                title.into(),
                "-e".into(),
                quoted.into(),
            ]);
        }
        TerminalKind::Xterm => {
            args.extend([OsString::from("-title"), title.into(), "-e".into()]);
            args.extend(attach);
        }
        TerminalKind::GenericDashE => {
            args.push("-e".into());
            args.extend(attach);
        }
    }
    args
}

#[cfg(unix)]
fn build_macos_app_command(
    app_name: &str,
    se_exe: &Path,
    bridge_dir: &Path,
) -> Result<(PathBuf, Vec<OsString>)> {
    use std::{fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt};
    let script_path = bridge_dir.join("run.command");
    let script = format!(
        "#!/bin/sh\nexec {} __pty-attach {}\n",
        shell_single_quote(&se_exe.to_string_lossy()),
        shell_single_quote(&bridge_dir.to_string_lossy()),
    );
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&script_path)
        .map_err(|e| se_core::scope::unreadable("macOS terminal launcher", &e.to_string()))?;
    f.write_all(script.as_bytes())
        .map_err(|e| se_core::scope::unreadable("macOS terminal launcher", &e.to_string()))?;
    drop(f);
    Ok((
        PathBuf::from("/usr/bin/open"),
        vec![
            OsString::from("-a"),
            OsString::from(app_name),
            script_path.into_os_string(),
        ],
    ))
}

#[cfg(unix)]
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(super) fn select(
    plan: &LaunchPlan,
    configuration: &ConfigFile,
) -> Result<Option<SelectedWindow>> {
    if plan.input.detach {
        return Ok(None);
    }
    #[cfg(windows)]
    if plan.profile.provider == se_store::Provider::Codex {
        return Err(se_types::SeError::new(
            se_types::Detail::ProviderIncompatible(se_types::details::ProviderIncompatible {
                subject: "codex".into(),
                reason: "this build cannot open an attended Codex window on Windows".into(),
                next_step:
                    "For an attended Windows console, initialize a project with Claude Code.".into(),
            }),
        ));
    }
    #[cfg(windows)]
    {
        let _ = configuration;
        Ok(Some(SelectedWindow {
            spec: WindowSpec::WindowsConsole,
        }))
    }
    #[cfg(target_os = "linux")]
    {
        select_linux(plan, configuration).map(Some)
    }
    #[cfg(target_os = "macos")]
    {
        select_macos(plan, configuration).map(Some)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = configuration;
        Err(unavailable(vec![
            "no qualified native terminal adapter on this platform".into(),
        ]))
    }
}

#[cfg(target_os = "linux")]
const LINUX_MODERN_TERMINALS: &[&str] = &[
    "ptyxis",
    "kgx",
    "gnome-terminal",
    "konsole",
    "ghostty",
    "kitty",
    "alacritty",
    "wezterm",
    "foot",
    "xfce4-terminal",
    "tilix",
];

#[cfg(target_os = "linux")]
fn select_linux(plan: &LaunchPlan, configuration: &ConfigFile) -> Result<SelectedWindow> {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let env_terminal = std::env::var("TERMINAL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let gsettings_term =
        if configuration.launch.terminal.trim().is_empty() && env_terminal.is_none() {
            query_gnome_default_terminal()
        } else {
            None
        };
    select_linux_with_resolver(
        plan.profile.provider == se_store::Provider::Codex,
        configuration.launch.terminal.trim(),
        env_terminal.as_deref(),
        gsettings_term.as_deref(),
        has_wayland,
        has_x11,
        |cmd| super::launch_util::resolve_command(cmd).ok(),
    )
}

#[cfg(target_os = "linux")]
fn select_linux_with_resolver(
    is_codex: bool,
    config_terminal: &str,
    env_terminal: Option<&str>,
    gsettings_terminal: Option<&str>,
    has_wayland: bool,
    has_x11: bool,
    mut resolve: impl FnMut(&str) -> Option<PathBuf>,
) -> Result<SelectedWindow> {
    if !has_wayland && !has_x11 {
        return Err(unavailable(vec![
            "no graphical display session (neither WAYLAND_DISPLAY nor DISPLAY is set)".into(),
        ]));
    }

    let mut tried = Vec::new();
    let mut candidates: Vec<(String, bool)> = Vec::new();
    if !config_terminal.is_empty() {
        candidates.push((config_terminal.to_owned(), true));
    } else {
        if let Some(term) = env_terminal {
            candidates.push((term.to_owned(), false));
        }
        candidates.push(("xdg-terminal-exec".into(), false));
        if let Some(term) = gsettings_terminal {
            candidates.push((term.to_owned(), false));
        }
        candidates.push(("x-terminal-emulator".into(), false));
        for &term in LINUX_MODERN_TERMINALS {
            candidates.push((term.into(), false));
        }
        candidates.push(("xterm".into(), false));
    }

    for (cmd, explicit) in candidates {
        let Some(executable) = resolve(&cmd) else {
            tried.push(format!("{cmd}: not found on PATH"));
            if explicit {
                return Err(unavailable(tried));
            }
            continue;
        };
        let kind = TerminalKind::from_executable(&executable);
        if kind == TerminalKind::Xterm {
            if !has_x11 {
                tried.push("xterm requires DISPLAY (not set under Wayland-only session)".into());
                if explicit {
                    return Err(unavailable(tried));
                }
                continue;
            }
            let spec = if is_codex {
                WindowSpec::UnixTerminalWithBackend {
                    executable,
                    adapter: TerminalAdapter::Xterm,
                }
            } else {
                WindowSpec::UnixTerminal {
                    executable,
                    adapter: TerminalAdapter::Xterm,
                }
            };
            return Ok(SelectedWindow { spec, viewer: None });
        }
        let spec = if is_codex {
            WindowSpec::UnixPtyBridgeWithBackend {
                slave_path: PathBuf::new(),
            }
        } else {
            WindowSpec::UnixPtyBridge
        };
        return Ok(SelectedWindow {
            spec,
            viewer: Some(TerminalViewer::Cli { executable, kind }),
        });
    }

    Err(unavailable(tried))
}

#[cfg(target_os = "linux")]
fn query_gnome_default_terminal() -> Option<String> {
    let output = std::process::Command::new("gsettings")
        .args([
            "get",
            "org.gnome.desktop.default-applications.terminal",
            "exec",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim().trim_matches('\'').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(target_os = "macos")]
fn select_macos(_plan: &LaunchPlan, configuration: &ConfigFile) -> Result<SelectedWindow> {
    let term_program = std::env::var("TERM_PROGRAM")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    select_macos_with_resolver(
        configuration.launch.terminal.trim(),
        term_program.as_deref(),
        |cmd| super::launch_util::resolve_command(cmd).ok(),
    )
}

#[cfg(any(target_os = "macos", all(test, unix)))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn select_macos_with_resolver(
    config_terminal: &str,
    term_program: Option<&str>,
    mut resolve: impl FnMut(&str) -> Option<PathBuf>,
) -> Result<SelectedWindow> {
    let chosen = if !config_terminal.is_empty() {
        config_terminal
    } else {
        term_program.unwrap_or("Terminal")
    };
    let lower = chosen.to_ascii_lowercase();
    let viewer = match lower.as_str() {
        "terminal" | "terminal.app" | "apple_terminal" => TerminalViewer::MacOsApp {
            app_name: "Terminal".into(),
        },
        "iterm" | "iterm2" | "iterm.app" => TerminalViewer::MacOsApp {
            app_name: "iTerm".into(),
        },
        "ghostty" => resolve("ghostty").map_or_else(
            || TerminalViewer::MacOsApp {
                app_name: "Ghostty".into(),
            },
            |executable| TerminalViewer::Cli {
                executable,
                kind: TerminalKind::Ghostty,
            },
        ),
        "kitty" => resolve("kitty").map_or_else(
            || TerminalViewer::MacOsApp {
                app_name: "kitty".into(),
            },
            |executable| TerminalViewer::Cli {
                executable,
                kind: TerminalKind::Kitty,
            },
        ),
        "wezterm" => resolve("wezterm").map_or_else(
            || TerminalViewer::MacOsApp {
                app_name: "WezTerm".into(),
            },
            |executable| TerminalViewer::Cli {
                executable,
                kind: TerminalKind::WezTerm,
            },
        ),
        "alacritty" => resolve("alacritty").map_or_else(
            || TerminalViewer::MacOsApp {
                app_name: "Alacritty".into(),
            },
            |executable| TerminalViewer::Cli {
                executable,
                kind: TerminalKind::Alacritty,
            },
        ),
        _ => {
            if let Some(executable) = resolve(chosen) {
                let kind = TerminalKind::from_executable(&executable);
                TerminalViewer::Cli { executable, kind }
            } else if !config_terminal.is_empty() {
                return Err(unavailable(vec![format!(
                    "{config_terminal}: not found on PATH"
                )]));
            } else {
                TerminalViewer::MacOsApp {
                    app_name: "Terminal".into(),
                }
            }
        }
    };
    Ok(SelectedWindow {
        spec: WindowSpec::UnixPtyBridge,
        viewer: Some(viewer),
    })
}

#[cfg(not(windows))]
fn unavailable(tried: Vec<String>) -> se_types::SeError {
    se_types::SeError::new(se_types::Detail::WindowUnavailable(
        se_types::details::WindowUnavailable { tried },
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_discovery_priority_and_wayland_without_display() -> Result<()> {
        // 1. Wayland-only (no DISPLAY) succeeds with ptyxis (modern terminal).
        let sel = select_linux_with_resolver(false, "", None, None, true, false, |cmd| {
            (cmd == "ptyxis").then(|| PathBuf::from("/usr/bin/ptyxis"))
        })?;
        assert_eq!(sel.spec, WindowSpec::UnixPtyBridge);
        assert_eq!(
            sel.viewer,
            Some(TerminalViewer::Cli {
                executable: PathBuf::from("/usr/bin/ptyxis"),
                kind: TerminalKind::Ptyxis,
            })
        );

        // 2. Config override takes precedence over $TERMINAL and xdg-terminal-exec.
        let sel = select_linux_with_resolver(
            false,
            "ghostty",
            Some("kitty"),
            Some("gnome-terminal"),
            true,
            true,
            |cmd| Some(PathBuf::from(format!("/usr/bin/{cmd}"))),
        )?;
        assert_eq!(
            sel.viewer,
            Some(TerminalViewer::Cli {
                executable: PathBuf::from("/usr/bin/ghostty"),
                kind: TerminalKind::Ghostty,
            })
        );

        // 3. Explicit xterm keeps native TerminalAdapter::Xterm on X11.
        let sel = select_linux_with_resolver(false, "xterm", None, None, false, true, |cmd| {
            (cmd == "xterm").then(|| PathBuf::from("/usr/bin/xterm"))
        })?;
        assert_eq!(
            sel.spec,
            WindowSpec::UnixTerminal {
                executable: PathBuf::from("/usr/bin/xterm"),
                adapter: TerminalAdapter::Xterm,
            }
        );
        assert!(sel.viewer.is_none());

        // 4. Neither WAYLAND_DISPLAY nor DISPLAY refuses cleanly.
        let err = select_linux_with_resolver(false, "", None, None, false, false, |_| {
            Some(PathBuf::from("/usr/bin/ptyxis"))
        })
        .err()
        .ok_or_else(|| se_types::SeError::invalid("test", "missing display must refuse"))?;
        assert_eq!(err.code(), se_types::Code::WindowUnavailable);

        // 5. xdg-terminal-exec beats gsettings and modern list when $TERMINAL is unset.
        let sel = select_linux_with_resolver(
            true,
            "",
            None,
            Some("gnome-terminal"),
            true,
            true,
            |cmd| Some(PathBuf::from(format!("/usr/bin/{cmd}"))),
        )?;
        assert!(matches!(
            sel.spec,
            WindowSpec::UnixPtyBridgeWithBackend { .. }
        ));
        assert_eq!(
            sel.viewer,
            Some(TerminalViewer::Cli {
                executable: PathBuf::from("/usr/bin/xdg-terminal-exec"),
                kind: TerminalKind::XdgTerminalExec,
            })
        );
        Ok(())
    }

    #[test]
    fn terminal_exec_flags_and_zero_secret_in_argv() -> Result<()> {
        let se = Path::new("/usr/local/bin/se");
        let dir = Path::new("/tmp/se-pty-0123456789abcdef");
        let cases: &[(&str, TerminalKind, &[&str])] = &[
            ("xdg-terminal-exec", TerminalKind::XdgTerminalExec, &["--"]),
            ("ptyxis", TerminalKind::Ptyxis, &["--title", "agent", "--"]),
            (
                "gnome-terminal",
                TerminalKind::GnomeTerminal,
                &["--title=agent", "--"],
            ),
            (
                "konsole",
                TerminalKind::Konsole,
                &["-p", "tabtitle=agent", "-e"],
            ),
            ("ghostty", TerminalKind::Ghostty, &["--title=agent", "-e"]),
            ("kitty", TerminalKind::Kitty, &["--title", "agent", "--"]),
            (
                "alacritty",
                TerminalKind::Alacritty,
                &["--title", "agent", "-e"],
            ),
            ("wezterm", TerminalKind::WezTerm, &["start", "--"]),
            ("foot", TerminalKind::Foot, &["--title", "agent", "--"]),
            (
                "xfce4-terminal",
                TerminalKind::Xfce4Terminal,
                &["--title", "agent", "-x"],
            ),
        ];
        for &(name, kind, expected_prefix) in cases {
            let viewer = TerminalViewer::Cli {
                executable: PathBuf::from(format!("/usr/bin/{name}")),
                kind,
            };
            let (prog, args) = viewer.build_command(se, dir, "agent")?;
            assert_eq!(prog, PathBuf::from(format!("/usr/bin/{name}")));
            let strs: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            for (i, exp) in expected_prefix.iter().enumerate() {
                assert_eq!(&strs[i], exp, "flag mismatch for {name}");
            }
            assert_eq!(strs[strs.len() - 3], "/usr/local/bin/se");
            assert_eq!(strs[strs.len() - 2], "__pty-attach");
            assert_eq!(strs[strs.len() - 1], "/tmp/se-pty-0123456789abcdef");
        }
        Ok(())
    }

    #[test]
    fn macos_discovery_selects_default_or_configured_terminal() -> Result<()> {
        let def = select_macos_with_resolver("", None, |_| None)?;
        assert_eq!(
            def.viewer,
            Some(TerminalViewer::MacOsApp {
                app_name: "Terminal".into(),
            })
        );
        let iterm = select_macos_with_resolver("", Some("iTerm.app"), |_| None)?;
        assert_eq!(
            iterm.viewer,
            Some(TerminalViewer::MacOsApp {
                app_name: "iTerm".into(),
            })
        );
        let ghostty = select_macos_with_resolver("ghostty", Some("Apple_Terminal"), |cmd| {
            (cmd == "ghostty").then(|| PathBuf::from("/opt/homebrew/bin/ghostty"))
        })?;
        assert_eq!(
            ghostty.viewer,
            Some(TerminalViewer::Cli {
                executable: PathBuf::from("/opt/homebrew/bin/ghostty"),
                kind: TerminalKind::Ghostty,
            })
        );
        Ok(())
    }
}
