//! Judge: external waits (`ClaimWait`, `MailWait`) run past the 30s ordinary
//! call cap, and only waits get the longer budget. Before the long-poll path,
//! both waits failed at 30s with a transport read timeout.
#![cfg(feature = "listener")]
#[path = "support/wave2_host_fixture.rs"]
mod host;
use host::{fixture::*, *};
use se_host::{
    client::{
        BlockingConnection, BlockingIpcClient, ClientOptions, lease::ClientCredential,
        presence::OwnerPresence, wire::DEFAULT_REPLY_BYTES,
    },
    external::{
        ExternalClaimApproved, ExternalClaimBootstrap, ExternalClaimOpenOutput,
        ExternalMailWaitOutput, ExternalRequest,
    },
    *,
};
use se_store::*;
use se_types::{AgentId, NativePath, Secret};
use std::{
    num::NonZeroU32,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

fn reply_limit() -> se_types::Result<NonZeroU32> {
    NonZeroU32::new(DEFAULT_REPLY_BYTES)
        .ok_or_else(|| se_types::SeError::invalid("reply_limit", "reply limit must be non-zero"))
}

struct LiveHost {
    rt: tokio::runtime::Runtime,
    endpoint: EndpointRecord,
    stop: LocalStop,
    task: Option<tokio::task::JoinHandle<HostServeExit>>,
    home: Fixture,
    external_agent: AgentId,
}

impl LiveHost {
    fn start_fresh() -> Result<Self, Box<dyn std::error::Error>> {
        let f = Fixture::new()?;
        seed(&f)?;
        let external_agent = f.a.clone();
        let regular_agent = f.b.clone();
        {
            let (mut direct, lease) = direct(&f)?;
            let mut events = vec![EventBody::PrincipalRegistered {
                principal: Actor::Human(f.owner.clone()),
                kind: PrincipalKind::Human,
                owner: f.owner.clone(),
                created_by: None,
                name: "owner".into(),
                role: String::new(),
                ephemeral: None,
                expected: Expected::Absent,
            }];
            for (agent, external) in [(&external_agent, true), (&regular_agent, false)] {
                events.push(EventBody::ProfileSaved {
                    agent: agent.clone(),
                    profile: Profile {
                        provider_settings: Default::default(),
                        provider: Provider::Claude,
                        harness: None,
                        model: None,
                        permission: PermissionProfile::WorkspaceWrite,
                        named_profile: "default".into(),
                        effort: None,
                        external,
                    },
                    expected: Expected::Absent,
                });
            }
            direct.append(
                f.batch(
                    f.owner_project(),
                    Some(request("seed-external-profiles")?),
                    events,
                )?,
                &*lease,
            )?;
            direct.close()?;
        }
        Self::boot(f, external_agent)
    }

    fn boot(f: Fixture, external_agent: AgentId) -> Result<Self, Box<dyn std::error::Error>> {
        let initialized = initialize_host_process()?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let mut cfg = start(&f)?;
        cfg.limits.active_connections = positive(16)?;
        cfg.limits.preauth_connections = positive(8)?;
        cfg.limits.parked_mail_waits = positive(8)?;
        cfg.limits.blocking_jobs = positive(8)?;
        let (endpoint, stop, task) = rt.block_on(async {
            let mut runtime =
                HostedRuntime::prepare(initialized, cfg, rt.handle().clone(), &bound()?).await?;
            let stop = runtime.local_stop();
            let listener = runtime.listen(rt.handle().clone(), &bound()?).await?;
            let endpoint = listener.endpoint().clone();
            let task = tokio::spawn(runtime.serve(listener));
            Ok::<_, Box<dyn std::error::Error>>((endpoint, stop, task))
        })?;
        Ok(Self {
            rt,
            endpoint,
            stop,
            task: Some(task),
            home: f,
            external_agent,
        })
    }

    fn shutdown(mut self) -> Check {
        self.stop.request();
        if let Some(task) = self.task.take() {
            let exit = self.rt.block_on(task)?;
            let mut report = self.rt.block_on(exit.finish(&bound()?));
            let _ = self.rt.block_on(report.runtime.drain_storage(&bound()?));
        }
        Ok(())
    }

    fn owner_presence(&self) -> Result<OwnerPresence, Box<dyn std::error::Error>> {
        let peer = se_proc::native_ipc::observe_ipc_self()?;
        let owner = match peer.principal() {
            se_proc::native_ipc::IpcPrincipal::Unix { uid } => uid.to_string(),
            se_proc::native_ipc::IpcPrincipal::Windows { sid } => sid.clone(),
        };
        Ok(serde_json::from_value(serde_json::json!({
            "os_owner": owner,
            "stdin_console": true,
            "stdout_console": true,
            "session_present": false,
            "provider_marker_present": false,
            "outside_agent_tree": true,
        }))?)
    }

    fn owner_external(&self, req: ExternalRequest) -> Result<OperationOutput, se_types::SeError> {
        let mut conn = BlockingIpcClient::connect_authenticated(
            &self.endpoint,
            ClientCredential::Machine(Secret::new(vec![23; 32])?),
            reply_limit()?,
            &ClientOptions {
                expected_generation: Some(self.endpoint.generation),
                timeout: Duration::from_secs(15),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        )?;
        let presence = self
            .owner_presence()
            .map_err(|e| se_types::SeError::invalid("presence", &e.to_string()))?;
        conn.exchange(
            IpcEnvelope {
                version: se_types::API_VERSION,
                request_id: 1,
                generation: self.endpoint.generation,
                authority: None,
                presence: Some(presence),
                cli_selections: None,
                request: IpcRequest::External(Box::new(req)),
            },
            &ClientOptions {
                expected_generation: Some(self.endpoint.generation),
                timeout: Duration::from_secs(15),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        )
    }

    fn open_claim(
        &self,
        agent: &str,
    ) -> Result<(BlockingConnection, ExternalClaimOpenOutput), se_types::SeError> {
        let bootstrap = ExternalClaimBootstrap {
            project: Some(self.home.project.clone()),
            cwd: NativePath::from_local(self.home.options.state_directory.clone())?,
            agent: agent.to_owned(),
            connection_nonce: se_host::client::auth::fresh_nonce()?,
        };
        let opts = ClientOptions {
            expected_generation: Some(self.endpoint.generation),
            timeout: Duration::from_secs(15),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut conn = BlockingIpcClient::connect_authenticated(
            &self.endpoint,
            ClientCredential::ExternalClaim(Box::new(bootstrap)),
            reply_limit()?,
            &opts,
        )?;
        let out = conn.exchange(
            IpcEnvelope {
                version: se_types::API_VERSION,
                request_id: 1,
                generation: self.endpoint.generation,
                authority: None,
                presence: None,
                cli_selections: None,
                request: IpcRequest::External(Box::new(ExternalRequest::ClaimOpen)),
            },
            &opts,
        )?;
        let opened: ExternalClaimOpenOutput = serde_json::from_value(out.value)
            .map_err(|e| se_types::SeError::invalid("claim open", &e.to_string()))?;
        Ok((conn, opened))
    }
}

/// The long-poll path under judgement. A base run swaps this for `exchange`.
fn long_poll(
    conn: &mut BlockingConnection,
    call: IpcEnvelope,
    opts: &ClientOptions,
) -> se_types::Result<OperationOutput> {
    conn.exchange_long_poll(call, opts)
}

fn envelope(generation: se_types::Generation, request: ExternalRequest) -> IpcEnvelope {
    IpcEnvelope {
        version: se_types::API_VERSION,
        request_id: 2,
        generation,
        authority: None,
        presence: None,
        cli_selections: None,
        request: IpcRequest::External(Box::new(request)),
    }
}

fn wait_options(generation: se_types::Generation, secs: u64) -> ClientOptions {
    ClientOptions {
        expected_generation: Some(generation),
        timeout: Duration::from_secs(secs),
        cancelled: Arc::new(AtomicBool::new(false)),
    }
}

/// Approval arriving 35s after `ClaimWait` started still reaches the bridge.
#[test]
fn claim_wait_outlives_the_ordinary_call_cap() -> Check {
    let h = LiveHost::start_fresh()?;
    let (mut conn, opened) = h.open_claim(h.external_agent.as_str())?;
    let generation = h.endpoint.generation;
    let claim_id = opened.claim_id.clone();
    let waiter = std::thread::spawn(move || {
        let started = Instant::now();
        let out = long_poll(
            &mut conn,
            envelope(generation, ExternalRequest::ClaimWait { claim_id }),
            &wait_options(generation, 60),
        );
        (
            out.map(|o| o.value).map_err(|e| e.to_string()),
            started.elapsed(),
        )
    });
    std::thread::sleep(Duration::from_secs(35));
    let approve = h.owner_external(ExternalRequest::Approve {
        claim_id: opened.claim_id,
    });
    let (out, elapsed) = waiter.join().map_err(|_| "claim waiter panicked")?;
    eprintln!(
        "JUDGE claim wait after {elapsed:?}: approve={:?} wait={:?}",
        approve.as_ref().map(|_| ()),
        out.as_ref().map(|_| ())
    );
    let approved: ExternalClaimApproved = serde_json::from_value(
        out.map_err(|e| format!("ClaimWait failed after {elapsed:?}: {e}"))?,
    )?;
    assert!(!approved.capability.is_empty());
    assert!(elapsed >= Duration::from_secs(34), "approval came at 35s");
    h.shutdown()
}

/// A 35s mail wait with nothing to deliver ends by its own timeout, not the
/// 30s ordinary call cap.
#[test]
fn mail_wait_outlives_the_ordinary_call_cap() -> Check {
    let h = LiveHost::start_fresh()?;
    let (mut conn, opened) = h.open_claim(h.external_agent.as_str())?;
    let generation = h.endpoint.generation;
    let claim_id = opened.claim_id.clone();
    let waiter = std::thread::spawn(move || {
        long_poll(
            &mut conn,
            envelope(generation, ExternalRequest::ClaimWait { claim_id }),
            &wait_options(generation, 30),
        )
        .map(|o| (o.value, conn))
        .map_err(|e| e.to_string())
    });
    std::thread::sleep(Duration::from_millis(100));
    h.owner_external(ExternalRequest::Approve {
        claim_id: opened.claim_id,
    })?;
    let (value, _held) = waiter.join().map_err(|_| "claim waiter panicked")??;
    let approved: ExternalClaimApproved = serde_json::from_value(value)?;
    let mut mail = BlockingIpcClient::connect_authenticated(
        &h.endpoint,
        ClientCredential::ExternalSession(Secret::new(approved.capability.into_bytes())?),
        reply_limit()?,
        &wait_options(generation, 15),
    )?;
    let started = Instant::now();
    let out = long_poll(
        &mut mail,
        envelope(
            generation,
            ExternalRequest::MailWait {
                project: None,
                agent: None,
                after: None,
                timeout_ms: Some(35_000),
            },
        ),
        &wait_options(generation, 45),
    );
    let elapsed = started.elapsed();
    eprintln!(
        "JUDGE mail wait after {elapsed:?}: {:?}",
        out.as_ref()
            .map(|o| o.value.clone())
            .map_err(|e| e.to_string())
    );
    let waited: ExternalMailWaitOutput = serde_json::from_value(
        out.map_err(|e| format!("MailWait failed after {elapsed:?}: {e}"))?
            .value,
    )?;
    assert!(waited.ids.is_empty());
    assert!(
        elapsed >= Duration::from_secs(34),
        "the wait ran to its own 35s timeout"
    );
    h.shutdown()
}

/// Only waits get the long budget: any other request is refused before sending.
#[test]
fn long_poll_refuses_ordinary_requests() -> Check {
    let h = LiveHost::start_fresh()?;
    let (mut conn, _opened) = h.open_claim(h.external_agent.as_str())?;
    let generation = h.endpoint.generation;
    let refused = conn.exchange_long_poll(
        envelope(generation, ExternalRequest::ClaimOpen),
        &wait_options(generation, 60),
    );
    assert!(
        refused.is_err(),
        "ClaimOpen must not get the long-poll budget"
    );
    h.shutdown()
}
