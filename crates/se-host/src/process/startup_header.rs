//! Compact live startup header for managed agent launches.
//!
//! Reads unread mail and open/blocked project assignments from one bounded
//! snapshot before the provider starts. Unreadable, absent, scope-restricted,
//! or truncated reads are surfaced honestly and never collapsed into zero.
use crate::client::lease::Deadline;
use se_core::ops::agent_launch::LaunchPlan;
use se_mcp::prompt::{ManagedStartupHeader, StartupAssignments, StartupCount};
use se_store::{
    Actor, Admission, EventBody, ProjectionRecord, ReadBudget, Snapshot,
    assignment::AssignmentTransition,
};
use se_types::{AgentId, Page, PageRequest, Read};
use std::{num::NonZeroU32, time::Duration};

const ASSIGNMENT_LIMIT: NonZeroU32 = match NonZeroU32::new(100) {
    Some(n) => n,
    None => NonZeroU32::MIN,
};
const ASSIGNMENT_MAX_BYTES: NonZeroU32 = match NonZeroU32::new(192 * 1024) {
    Some(n) => n,
    None => NonZeroU32::MIN,
};

impl super::LaunchCoordinator {
    pub(super) async fn startup_header(
        &self,
        plan: &LaunchPlan,
        admission: &Admission,
        deadline: &Deadline,
    ) -> ManagedStartupHeader {
        let timeout = match deadline.remaining() {
            Ok(remaining) => remaining.min(Duration::from_secs(2)),
            Err(err) => return unavailable_header(plan, err.body.message()),
        };
        let agent_id = plan.agent.id.clone();
        match self
            .store
            .read(admission.clone(), deadline, move |cx| {
                Ok(read_live_counts(cx.read, &agent_id, timeout))
            })
            .await
        {
            Ok((unread_mail, assignments)) => ManagedStartupHeader {
                seat_name: plan.agent.name.clone(),
                agent_id: plan.agent.id.clone(),
                project_name: plan.project.name.clone(),
                project_id: plan.project.id.clone(),
                unread_mail,
                assignments,
            },
            Err(err) => unavailable_header(plan, err.body.message()),
        }
    }
}

fn unavailable_header(plan: &LaunchPlan, reason: String) -> ManagedStartupHeader {
    ManagedStartupHeader {
        seat_name: plan.agent.name.clone(),
        agent_id: plan.agent.id.clone(),
        project_name: plan.project.name.clone(),
        project_id: plan.project.id.clone(),
        unread_mail: StartupCount::Unavailable(reason.clone()),
        assignments: StartupAssignments::Unavailable(reason),
    }
}

fn read_live_counts<R: Snapshot>(
    read: &mut R,
    agent_id: &AgentId,
    timeout: Duration,
) -> (StartupCount, StartupAssignments) {
    let unread_mail = match read.resume_head(Actor::Agent(agent_id.clone())) {
        Ok(Read::Present { value }) => StartupCount::Exact(value.unread),
        Ok(Read::Absent { .. }) => StartupCount::Unavailable("resume head absent".into()),
        Ok(Read::Unknown { what }) => StartupCount::Unavailable(what),
        Ok(Read::Unreadable { reason, .. }) => StartupCount::Unavailable(reason),
        Err(err) => {
            StartupCount::Unavailable(se_core::store_error::store_error(&err).body.message())
        }
    };
    let budget = ReadBudget {
        page: PageRequest {
            after: None,
            limit: ASSIGNMENT_LIMIT,
            max_bytes: ASSIGNMENT_MAX_BYTES,
        },
        deadline: timeout,
    };
    let assignments = match read.open_assignments(budget) {
        Ok(page) => summarize_assignments(&page, agent_id),
        Err(err) => {
            StartupAssignments::Unavailable(se_core::store_error::store_error(&err).body.message())
        }
    };
    (unread_mail, assignments)
}

fn summarize_assignments(page: &Page<ProjectionRecord>, agent_id: &AgentId) -> StartupAssignments {
    let (mut mine_open, mut mine_working, mut mine_blocked) = (0usize, 0usize, 0usize);
    for record in page.items() {
        let original = record.original.as_deref().unwrap_or(&record.current);
        let EventBody::AssignmentOpened { assignee, .. } = &original.body else {
            return StartupAssignments::Unavailable(
                "assignment opening event has unexpected kind".into(),
            );
        };
        let is_mine = assignee == agent_id;
        match &record.current.body {
            EventBody::AssignmentOpened { .. } => {
                if is_mine {
                    mine_open += 1;
                }
            }
            EventBody::AssignmentTransitioned {
                action: AssignmentTransition::Accept,
                ..
            } => {
                if is_mine {
                    mine_working += 1;
                }
            }
            EventBody::AssignmentTransitioned {
                action: AssignmentTransition::Block,
                ..
            } => {
                if is_mine {
                    mine_blocked += 1;
                }
            }
            _ => {
                return StartupAssignments::Unavailable(
                    "open assignment projection has unexpected event".into(),
                );
            }
        }
    }
    StartupAssignments::Observed {
        mine_open,
        mine_working,
        mine_blocked,
        project_total: page.items().len(),
        complete: page.window().complete(),
    }
}
