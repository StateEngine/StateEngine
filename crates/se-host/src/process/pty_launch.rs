//! Cohesive PTY-bridge launch startup orchestration extracted from `launch.rs`.
//! Handles allocating the private PTY pair, binding the slave onto the prepared
//! scope, starting the desktop terminal viewer bridge, and executing the final
//! native `begin_launch` step.
use super::{LaunchCoordinator, error, owned::Work, window::SelectedWindow};
use crate::{ProviderTransport, client::lease::Deadline};
use se_proc::{LaunchStart, LaunchTicket, PreparedLaunch, ProcessRuntime as _};
use se_types::Result;
#[cfg(unix)]
use std::fs::File;

pub(super) fn set_window_term_env(
    environment: &mut se_proc::Environment,
    mode: se_proc::LaunchMode,
) {
    if mode == se_proc::LaunchMode::Window && cfg!(unix) {
        environment.entries.retain(|(k, _)| k != "TERM");
        environment
            .entries
            .push(("TERM".into(), "xterm-256color".into()));
    }
}

pub(super) fn empty_stdio() -> se_proc::StandardIo {
    se_proc::StandardIo {
        stdin: None,
        stdout: None,
        stderr: None,
    }
}

pub(super) struct ResolvedWindow {
    pub spec: Option<se_proc::WindowSpec>,
    #[cfg(unix)]
    pub pty: Option<(super::window::TerminalViewer, super::pty_bridge::PtyPair)>,
}

pub(super) fn resolve_window(selected: Option<SelectedWindow>) -> Result<ResolvedWindow> {
    let Some(sel) = selected else {
        return Ok(ResolvedWindow {
            spec: None,
            #[cfg(unix)]
            pty: None,
        });
    };
    #[cfg(not(unix))]
    {
        Ok(ResolvedWindow {
            spec: Some(sel.spec),
        })
    }
    #[cfg(unix)]
    {
        let Some(viewer) = sel.viewer else {
            return Ok(ResolvedWindow {
                spec: Some(sel.spec),
                pty: None,
            });
        };
        let pair = super::pty_bridge::open_pty_pair()?;
        let spec = match sel.spec {
            se_proc::WindowSpec::UnixPtyBridgeWithBackend { .. } => {
                se_proc::WindowSpec::UnixPtyBridgeWithBackend {
                    slave_path: pair.slave_path.clone(),
                }
            }
            other => other,
        };
        Ok(ResolvedWindow {
            spec: Some(spec),
            pty: Some((viewer, pair)),
        })
    }
}

#[cfg(unix)]
fn bind_and_start_bridge(
    native: &se_proc::NativeProcessRuntime,
    prepared: &PreparedLaunch,
    provider_pipes: bool,
    viewer: &super::window::TerminalViewer,
    pair: super::pty_bridge::PtyPair,
    agent_name: &str,
    deadline: std::time::Instant,
) -> Result<(super::pty_bridge::PtyBridgeHandle, Option<File>)> {
    let hold = if !provider_pipes {
        let dup = || {
            pair.slave
                .try_clone()
                .map_err(|e| se_core::scope::unreadable("PTY slave dup", &e.to_string()))
        };
        let stdio = se_proc::StandardIo {
            stdin: Some(dup()?),
            stdout: Some(dup()?),
            stderr: Some(dup()?),
        };
        native
            .bind_stdio(prepared, stdio)
            .map_err(|e| error("PTY slave binding", e))?;
        None
    } else {
        Some(pair.slave)
    };
    let title = format!("StateEngine: {agent_name}");
    let se_exe = std::env::current_exe()
        .map_err(|e| se_core::scope::unreadable("current executable", &e.to_string()))?;
    let handle = super::pty_bridge::start_bridge(pair.master, viewer, &title, &se_exe, deadline)?;
    Ok((handle, hold))
}

#[cfg(unix)]
async fn start_pty_for_launch(
    coordinator: &LaunchCoordinator,
    work: &mut Work,
    prepared: PreparedLaunch,
    pty: Option<(super::window::TerminalViewer, super::pty_bridge::PtyPair)>,
    provider_pipes: bool,
    agent_name: String,
    deadline: &Deadline,
) -> Result<(PreparedLaunch, Option<File>)> {
    let Some((viewer, pair)) = pty else {
        return Ok((prepared, None));
    };
    let (native_ref, at) = (coordinator.native.clone(), deadline.at());
    let (prepared, handle, hold) = coordinator
        .on_pool(deadline, move || {
            let (handle, hold) = bind_and_start_bridge(
                &native_ref,
                &prepared,
                provider_pipes,
                &viewer,
                pair,
                &agent_name,
                at,
            )?;
            Ok((prepared, handle, hold))
        })
        .await?;
    work.pty_bridge = Some(handle);
    Ok((prepared, hold))
}

pub(super) struct BeginInput {
    pub prepared: PreparedLaunch,
    #[cfg(unix)]
    pub pty: Option<(super::window::TerminalViewer, super::pty_bridge::PtyPair)>,
    pub io: crate::ProviderIo,
    pub provider_pipes: bool,
    pub argv_sha256: [u8; 32],
    #[cfg(unix)]
    pub agent_name: String,
}

pub(super) async fn start_and_begin(
    coordinator: &LaunchCoordinator,
    work: &mut Work,
    input: BeginInput,
    deadline: &Deadline,
) -> Result<(LaunchTicket, ProviderTransport, [u8; 32])> {
    let BeginInput {
        prepared,
        #[cfg(unix)]
        pty,
        io,
        provider_pipes,
        argv_sha256,
        #[cfg(unix)]
        agent_name,
    } = input;
    #[cfg(unix)]
    let (prepared, pty_slave_hold) = start_pty_for_launch(
        coordinator,
        work,
        prepared,
        pty,
        provider_pipes,
        agent_name,
        deadline,
    )
    .await?;
    #[cfg(not(unix))]
    let _ = work;
    let native = coordinator.native.clone();
    let result = coordinator
        .on_pool(deadline, move || {
            if provider_pipes {
                native
                    .bind_stdio(&prepared, io.child)
                    .map_err(|e| error("provider stream binding", e))?;
            }
            match native.begin_launch(prepared) {
                LaunchStart::Pending { ticket, .. } => Ok((ticket, io.host, argv_sha256)),
                LaunchStart::Failed(failure) => Err(error("native launch", failure.error)),
            }
        })
        .await;
    #[cfg(unix)]
    drop(pty_slave_hold);
    result
}
