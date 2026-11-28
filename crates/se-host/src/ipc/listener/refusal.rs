//! Preserve native peer proof until a refused client consumes its reply.
use super::*;

pub(super) async fn send_refusal(
    stream: &NativeStream,
    frame: &wire::WireBytes,
    deadline: &Deadline,
) -> Result<()> {
    send(stream, frame, deadline).await?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsFd;
        // Half-close only: LOCAL_PEERPID needs the server socket to remain open.
        let socket = std::os::unix::net::UnixStream::from(
            stream
                .as_fd()
                .try_clone_to_owned()
                .map_err(|error| wire::io_failure("retain refused IPC socket", error))?,
        );
        match socket.shutdown(std::net::Shutdown::Write) {
            Ok(()) => (),
            // The client may consume the refusal and close before half-close.
            Err(error) if error.kind() == std::io::ErrorKind::NotConnected => return Ok(()),
            Err(error) => return Err(wire::io_failure("finish IPC refusal write", error)),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let until = tokio::time::Instant::from_std(deadline.at())
            .min(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
        let _ = tokio::time::timeout_at(until, async {
            let mut bytes = [0; 1024];
            loop {
                if stream.readable().await.is_err() {
                    break;
                }
                match stream.try_read(&mut bytes) {
                    Ok(0) => break,
                    Err(error)
                        if !matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        break;
                    }
                    _ => tokio::task::yield_now().await,
                }
            }
        })
        .await;
    }
    // Linux SO_PEERCRED and the named-pipe server PID survive ordinary peer
    // close. The pipe reactor also completes pending writes before handle close.
    Ok(())
}

/// Project a host-side pre-challenge failure into a fixed allowlist of
/// peer-safe refusal bodies so unauthenticated peers never see raw host
/// diagnostics, paths, or internal error strings.
fn peer_safe_prechallenge_error(error: &SeError) -> SeError {
    use se_proc::native_ipc::{IpcNativeError, IpcNativeErrorCode};
    use std::error::Error as _;

    if let Some(native) = error
        .source()
        .and_then(|src| src.downcast_ref::<IpcNativeError>())
    {
        const WINDOWS_ERROR_ACCESS_DENIED: i32 = 5;
        const WINDOWS_STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
        let access_denied = native.source.kind() == std::io::ErrorKind::PermissionDenied
            || (cfg!(windows)
                && matches!(
                    native.source.raw_os_error(),
                    Some(WINDOWS_ERROR_ACCESS_DENIED | WINDOWS_STATUS_ACCESS_DENIED)
                ));
        return match native.code {
            IpcNativeErrorCode::Unreadable if access_denied => {
                SeError::new(se_types::Detail::IpcUnavailable(
                    se_types::details::IpcUnavailable {
                        endpoint: "protected local endpoint".into(),
                        reason: "peer process inspection was denied by the OS; match the runtime's Windows account and privilege level (for example, use a non-elevated session when the runtime was started as a standard user) and retry".into(),
                    },
                ))
            }
            IpcNativeErrorCode::UnsafeEndpoint => SeError::new(se_types::Detail::IpcUnavailable(
                se_types::details::IpcUnavailable {
                    endpoint: "protected local endpoint".into(),
                    reason: "peer does not match the runtime's native OS account; connect from the same user account and session as the runtime".into(),
                },
            )),
            IpcNativeErrorCode::PeerChanged => {
                let mut err = SeError::new(se_types::Detail::IpcUnavailable(
                    se_types::details::IpcUnavailable {
                        endpoint: "protected local endpoint".into(),
                        reason: "peer process identity changed during handshake verification; reconnect and retry the original request key".into(),
                    },
                ));
                err.body = err.body.with_retry(se_types::Retry::AfterReread);
                err
            }
            IpcNativeErrorCode::TimedOut => SeError::new(se_types::Detail::IpcUnavailable(
                se_types::details::IpcUnavailable {
                    endpoint: "protected local endpoint".into(),
                    reason: "native peer verification timed out before challenge; reconnect and retry".into(),
                },
            )),
            IpcNativeErrorCode::Cancelled => {
                SeError::new(se_types::Detail::Cancelled(se_types::details::Cancelled {
                    op: "local IPC handshake".into(),
                }))
            }
            IpcNativeErrorCode::AlreadyExists
            | IpcNativeErrorCode::Unreadable
            | IpcNativeErrorCode::Unsupported => SeError::new(se_types::Detail::IpcUnavailable(
                se_types::details::IpcUnavailable {
                    endpoint: "protected local endpoint".into(),
                    reason: "native peer verification failed before challenge; reconnect from a supported local client running as the same user account".into(),
                },
            )),
        };
    }

    match error.body.detail() {
        se_types::Detail::Cancelled(_) => {
            SeError::new(se_types::Detail::Cancelled(se_types::details::Cancelled {
                op: "local IPC handshake".into(),
            }))
        }
        se_types::Detail::DeadlineExceeded(d) => SeError::new(se_types::Detail::DeadlineExceeded(
            se_types::details::DeadlineExceeded {
                op: "local IPC handshake".into(),
                deadline_ms: d.deadline_ms,
            },
        )),
        se_types::Detail::StoreBusy(_) => capacity_error("IPC pre-authentication capacity is occupied"),
        _ => SeError::new(se_types::Detail::IpcUnavailable(
            se_types::details::IpcUnavailable {
                endpoint: "protected local endpoint".into(),
                reason: "native peer verification failed before challenge; reconnect from a supported local client running as the same user account".into(),
            },
        )),
    }
}

/// Best-effort typed `HelloRefusal` before challenge send so clients see an
/// actionable, redacted error instead of a silent 0-byte EOF when peer
/// verification fails. Delivery is best-effort if the peer disconnected or the
/// handshake deadline already expired.
pub(super) async fn send_prechallenge_refusal(
    stream: &NativeStream,
    error: &SeError,
    deadline: &Deadline,
) {
    let public = peer_safe_prechallenge_error(error);
    let frame = se_types::ErrorEnvelope::new(public.body, &se_types::RenderCx::default())
        .ok()
        .and_then(|envelope| auth::encode_hello_refusal(&envelope).ok());
    if let Some(frame) = frame {
        let _ = send_refusal(stream, &frame, deadline).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::client::{ClientOptions, wire};
    use std::sync::{Arc, atomic::AtomicBool};

    fn dummy_endpoint() -> Result<EndpointRecord> {
        let owner = se_types::ProcessInstance::from_observation(se_types::ProcessFields {
            machine: se_types::MachineId::new("machine-test")?,
            boot: se_types::BootId::new("boot-test")?,
            pid: std::num::NonZeroU32::new(1).ok_or_else(|| SeError::invalid("pid", "nonzero"))?,
            started: se_types::StartIdentity::Linux { start_ticks: 1 },
            executable: se_types::NativePath::from_encoded(se_types::PathEncoding::UnixBytes(
                b"/usr/bin/se".to_vec(),
            ))?,
            argv_sha256: se_types::Sha256::from_bytes([1; 32]),
        })?;
        Ok(EndpointRecord {
            schema: 1,
            address: crate::IpcEndpoint::UnixSocket(se_types::NativePath::from_encoded(
                se_types::PathEncoding::UnixBytes(b"/tmp/se-test.sock".to_vec()),
            )?),
            epoch: se_types::HostEpoch {
                owner,
                generation: se_types::HostGeneration::new(1)?,
            },
            generation: se_types::Generation::new(1)?,
            kind: crate::HostKind::Standalone,
            listener_port: None,
            api: se_types::API_VERSION,
            package_version: "0.1.3".into(),
            image_sha256: se_types::Sha256::from_bytes([7; 32]),
        })
    }

    #[tokio::test]
    async fn prechallenge_refusal_decodes_instead_of_eof_on_unix() -> Result<()> {
        let (server, mut client) = std::os::unix::net::UnixStream::pair()
            .map_err(|e| wire::io_failure("create unix socket pair", e))?;
        server
            .set_nonblocking(true)
            .map_err(|e| wire::io_failure("set nonblocking", e))?;
        let server = tokio::net::UnixStream::from_std(server)
            .map_err(|e| wire::io_failure("wrap tokio unix stream", e))?;
        let deadline = Deadline::from_options(&ClientOptions {
            expected_generation: None,
            timeout: std::time::Duration::from_secs(5),
            cancelled: Arc::new(AtomicBool::new(false)),
        })?;
        let peer_error = crate::client::lease::native_error(se_proc::native_ipc::IpcNativeError {
            code: se_proc::native_ipc::IpcNativeErrorCode::Unreadable,
            operation: "pin IPC peer process",
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "secret-internal-path: access denied",
            ),
        });
        let send_task = tokio::spawn({
            let deadline = deadline.clone();
            async move {
                send_prechallenge_refusal(&server, &peer_error, &deadline).await;
            }
        });
        let endpoint = dummy_endpoint()?;
        let received = tokio::task::spawn_blocking(move || {
            let payload =
                wire::read_payload_bounded(&mut client, wire::MAX_ENDPOINT_BYTES, &deadline)?;
            auth::decode_challenge(payload.as_bytes(), &endpoint)
        })
        .await
        .map_err(|_| SeError::invalid("join", "client read"))?;
        let _ = send_task.await;
        let Err(err) = received else {
            return Err(SeError::invalid(
                "prechallenge refusal",
                "a typed refusal error instead of a challenge",
            ));
        };
        assert!(matches!(
            err.body.detail(),
            se_types::Detail::IpcUnavailable(_)
        ));
        let rendered = err.to_string();
        assert!(rendered.contains("match the runtime's Windows account and privilege level"));
        assert!(
            !rendered.contains("secret-internal-path"),
            "raw host error must not leak to unauthenticated peer: {rendered}"
        );
        Ok(())
    }
}
