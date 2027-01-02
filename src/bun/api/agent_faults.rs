//! The fault-only grant on an agent token (#2845): the one carve-out from
//! built-in rule 1, "an agent never changes the cluster directly".
//!
//! `token_context` lowers every agent token to `read-only` on every request,
//! and that doesn't change. The fault routes alone ask a second question:
//! is this an agent token a person minted with `--faults`, and does this
//! request stay inside the rails an agent's fault must? If so, the route
//! judges the request with the token's granted role, `deployer`, for that
//! one request, and every fence a person's fault passes applies unchanged:
//! the token's namespace scope and `[permission]` block, the node's
//! `[testing]` policy, the acknowledgement and Smoker's replica rail. The
//! agent's own rails come first, here, and nothing can override them:
//!
//! - the token must be scoped to namespaces;
//! - no node faults, no council partitions, no `--include-leader` or
//!   `--override-safety`, and no clear of a node fault;
//! - the node must list `inject_agent_workload_faults` as well as
//!   `inject_workload_faults`;
//! - five minutes when no duration is asked for, fifteen at most, never past
//!   the token's expiry, and a longer request is refused, not shortened;
//! - the agent must hold a lease on the app or its namespace.
//!
//! The same checks run on every node a fault is routed to, because each
//! repeats the handler with the caller's own credential.

use std::time::{Duration, SystemTime};

use super::*;
use crate::sesame::auth::AuthContext;
use crate::sesame::types::{ApiRole, ApiToken, TokenKind};
use crate::smoker::types::{
    AGENT_FAULT_DEFAULT_DURATION, AGENT_FAULT_MAX_DURATION, FaultAuthor, FaultRequest,
};
use crate::testkit::safety::{OperationAuthorisation, OperationPermission};

/// The stored token behind `context`, when it's an agent token holding the
/// fault grant. `None` for a person, and for an agent without the grant.
pub(super) async fn granted_agent_token(
    state: &ApiState,
    context: &AuthContext,
) -> Option<ApiToken> {
    if context.kind != TokenKind::Agent {
        return None;
    }
    let store = state.token_store.as_ref()?;
    let tokens = store.read().await;
    tokens
        .iter()
        .find(|token| {
            token.name == context.token_name
                && crate::sesame::auth::context_for_principal(
                    &context.principal_id,
                    std::slice::from_ref(*token),
                )
                .is_some()
        })
        .filter(|token| token.fault_grant.is_some())
        .cloned()
}

/// `context` judged with the role its token was granted, for one request on
/// a fault route. It stays an agent's context: the audit says an agent did
/// it.
fn elevated(context: &AuthContext) -> AuthContext {
    AuthContext {
        role: ApiRole::Deployer,
        ..context.clone()
    }
}

fn forbidden(reason: impl Into<String>) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": reason.into() })),
    )
        .into_response()
}

fn bad_request(reason: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": reason.into() })),
    )
        .into_response()
}

/// The rails that don't depend on the request's target: a namespace scope
/// and the node's opt-in for agents.
#[allow(clippy::result_large_err)]
fn check_grant(
    state: &ApiState,
    context: &AuthContext,
    token: &ApiToken,
    acknowledged: bool,
    reversal: bool,
) -> Result<(), Response> {
    if token
        .scope
        .namespaces
        .as_ref()
        .is_none_or(|namespaces| namespaces.is_empty())
    {
        return Err(forbidden(format!(
            "agent token {} has the fault grant but no namespaces: an agent injects faults only \
             in the namespaces its token names",
            token.name
        )));
    }
    let caller = OperationAuthorisation {
        principal: &context.principal_id,
        role: ApiRole::Deployer,
        acknowledged,
    };
    let policy = &state.static_capabilities.test_policy;
    let decision = if reversal {
        policy.authorise_reversal(OperationPermission::InjectAgentWorkloadFaults, &caller)
    } else {
        policy.authorise(OperationPermission::InjectAgentWorkloadFaults, &caller)
    };
    decision
        .map(|_| ())
        .map_err(|error| forbidden(error.to_string()))
}

/// Admit an agent token's fault injection, or refuse it: the grant's rails,
/// then the lease. On success `request.duration` is the one the fault runs
/// for, and the answer is the context to judge the rest of the route with.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
pub(super) async fn admit_agent_injection(
    state: &ApiState,
    context: &AuthContext,
    token: &ApiToken,
    request: &mut FaultRequest,
) -> Result<AuthContext, Response> {
    if request.fault_type.is_node_targeted() {
        return Err(forbidden(
            "an agent token never injects node faults (node-drain, node-kill, node-pressure, \
             council partitions): those are a person's",
        ));
    }
    if request.include_leader || request.override_safety {
        return Err(forbidden(
            "an agent token can't override Smoker's safety rails (--include-leader, \
             --override-safety)",
        ));
    }
    check_grant(state, context, token, request.acknowledged, false)?;
    let namespace = request
        .namespace
        .clone()
        .unwrap_or_else(|| "default".to_string());
    if !token.scope.allows(&request.target_service, &namespace) {
        return Err(crate::sesame::auth::scope_refusal(format!(
            "token scope does not allow {} in namespace {namespace}",
            request.target_service
        )));
    }
    request.duration =
        agent_fault_duration(request, token.expires_at, SystemTime::now()).map_err(bad_request)?;
    check_lease(state, context, &request.target_service, &namespace).await?;
    Ok(elevated(context))
}

/// Admit an agent token's clear, or refuse it. Clearing gives capacity
/// back, so it needs no lease or acknowledgement.
///
/// This says nothing about which fault: a clear by id names a number, and
/// `?node=` only says which node to ask. The node that holds the fault
/// refuses a node fault with [`refuse_agent_node_fault_clear`].
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
pub(super) fn admit_agent_clear(
    state: &ApiState,
    context: &AuthContext,
    token: &ApiToken,
) -> Result<AuthContext, Response> {
    check_grant(state, context, token, false, true)?;
    Ok(elevated(context))
}

/// Refuse an agent token the clear of fault `id` when this node holds it
/// and it's a node fault (a node kill or drain, a council partition, node
/// pressure): those are a person's to clear. The answer comes from the
/// fault itself, so it's the same however the request was routed.
/// An id this node doesn't hold is left to the agent, which answers that
/// it doesn't exist.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
pub(super) async fn refuse_agent_node_fault_clear(
    state: &ApiState,
    id: u64,
) -> Result<(), Response> {
    let faults = ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await?;
    let node_fault = faults
        .iter()
        .any(|fault| fault.id == id && fault.kind.requires_admin_reversal());
    if node_fault {
        return Err(forbidden(
            "an agent token never clears a node fault: that's a person's",
        ));
    }
    Ok(())
}

/// How long an agent's fault runs: the asked-for duration, or five minutes
/// when none is asked for. Refused when it's over fifteen minutes or would
/// outlive the token. A kill is instantaneous and passes as it is.
fn agent_fault_duration(
    request: &FaultRequest,
    token_expires_at: Option<SystemTime>,
    now: SystemTime,
) -> Result<Duration, String> {
    if request.fault_type.is_instantaneous() {
        return Ok(request.duration);
    }
    let duration = if request.duration.is_zero() {
        AGENT_FAULT_DEFAULT_DURATION
    } else {
        request.duration
    };
    if duration > AGENT_FAULT_MAX_DURATION {
        return Err(format!(
            "an agent's fault runs at most 15 minutes; {}s was asked for",
            duration.as_secs()
        ));
    }
    if let Some(expires_at) = token_expires_at {
        let left = expires_at.duration_since(now).unwrap_or_default();
        if duration > left {
            return Err(format!(
                "a {}s fault would outlive this agent token, which expires in {}s; ask for a \
                 shorter one",
                duration.as_secs(),
                left.as_secs()
            ));
        }
    }
    Ok(duration)
}

/// Refuse unless the caller holds a live lease on `app` in `namespace`, or
/// on the whole namespace. Read from this node's replica of the council's
/// leases, so a person's `--break-lease` stops the next injection.
///
/// A lease lasts two minutes unless taken with `--ttl`, so the likeliest
/// refusal mid game day is the agent's own lease lapsing between two
/// experiments. A lapsed lease stays in the council's set until the reaper
/// removes it; while it's there, the refusal names it and says how to take
/// it again and keep it.
#[allow(clippy::result_large_err)]
async fn check_lease(
    state: &ApiState,
    context: &AuthContext,
    app: &str,
    namespace: &str,
) -> Result<(), Response> {
    let refusal = |lapsed: Option<crate::proposal::lease::LeaseTarget>| {
        let advice = match lapsed {
            Some(target) => {
                let (kind, name, flag) = match &target {
                    crate::proposal::lease::LeaseTarget::Namespace { namespace } => {
                        ("namespace", namespace.clone(), String::new())
                    }
                    crate::proposal::lease::LeaseTarget::App { namespace, app } => {
                        ("app", app.clone(), format!(" --namespace {namespace}"))
                    }
                };
                format!(
                    "your lease on {target} lapsed: take it again for the whole game day with \
                     `relish agent lease take {kind} {name}{flag} --ttl 15m --purpose \"game day\"`, \
                     and before it lapses renew it with \
                     `relish agent lease renew {kind} {name}{flag} --ttl 15m`"
                )
            }
            None => format!(
                "`relish agent lease take namespace {namespace} --purpose \"game day\"`, or \
                 `relish agent lease take app {app} --namespace {namespace}`"
            ),
        };
        forbidden(format!(
            "an agent injects faults only while it holds a lease on the app or its namespace: \
             {advice}"
        ))
    };
    let Some(council) = &state.council else {
        return Err(refusal(None));
    };
    let now = crate::testkit::lease::now_unix_millis();
    let target = crate::meat::AppId::new(app, namespace);
    let principal = context.principal_id.clone();
    let (held, lapsed) = council
        .read_desired(|desired| {
            let leases = &desired.agent_leases;
            let mine = |lease: &&crate::proposal::lease::AgentLease| {
                lease.holder.principal_id == principal && lease.target.covers(&target)
            };
            let held = leases.live(now).any(|lease| mine(&lease));
            let lapsed = leases
                .leases
                .values()
                .filter(mine)
                .find(|lease| !lease.is_live_at(now))
                .map(|lease| lease.target.clone());
            (held, lapsed)
        })
        .await;
    if held { Ok(()) } else { Err(refusal(lapsed)) }
}

/// Who a fault's credential belongs to, for its record: the kind of token,
/// and for an agent token with the grant, the person who minted it.
pub(super) async fn fault_author(
    state: &ApiState,
    auth: Option<&AuthContext>,
) -> Option<FaultAuthor> {
    let context = auth?;
    let sponsor = granted_agent_token(state, context)
        .await
        .and_then(|token| token.fault_grant)
        .map(|grant| grant.sponsor);
    Some(FaultAuthor {
        kind: context.kind,
        sponsor,
    })
}

/// The audit facts an agent's fault action carries: `author_kind` and
/// `sponsor`. Nothing for a person's.
pub(super) async fn agent_audit_details(
    state: &ApiState,
    auth: Option<&AuthContext>,
) -> Vec<(String, String)> {
    let Some(context) = auth.filter(|context| context.kind == TokenKind::Agent) else {
        return Vec::new();
    };
    let mut details = vec![("author_kind".to_string(), "agent".to_string())];
    if let Some(grant) = granted_agent_token(state, context)
        .await
        .and_then(|token| token.fault_grant)
    {
        details.push(("sponsor".to_string(), grant.sponsor));
        details.push(("sponsor_principal".to_string(), grant.sponsor_principal));
    }
    details
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoker::types::FaultType;

    fn request(fault_type: FaultType, seconds: u64) -> FaultRequest {
        FaultRequest {
            fault_type,
            target_service: "web".to_string(),
            namespace: Some("shop-staging".to_string()),
            target_instance: None,
            workload: Default::default(),
            task_index: None,
            target_node: None,
            duration: Duration::from_secs(seconds),
            injected_by: String::new(),
            author: None,
            reason: None,
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        }
    }

    #[test]
    fn an_agent_fault_with_no_duration_runs_five_minutes() {
        let now = SystemTime::now();
        assert_eq!(
            agent_fault_duration(&request(FaultType::DnsNxdomain, 0), None, now),
            Ok(Duration::from_secs(300))
        );
    }

    #[test]
    fn an_agent_fault_over_fifteen_minutes_is_refused_not_shortened() {
        let now = SystemTime::now();
        assert_eq!(
            agent_fault_duration(&request(FaultType::DnsNxdomain, 900), None, now),
            Ok(Duration::from_secs(900))
        );
        let refusal =
            agent_fault_duration(&request(FaultType::DnsNxdomain, 901), None, now).unwrap_err();
        assert!(refusal.contains("15 minutes"), "{refusal}");
    }

    #[test]
    fn an_agent_fault_never_outlives_its_token() {
        let now = SystemTime::now();
        let expires = Some(now + Duration::from_secs(120));
        assert_eq!(
            agent_fault_duration(&request(FaultType::DnsNxdomain, 120), expires, now),
            Ok(Duration::from_secs(120))
        );
        let refusal =
            agent_fault_duration(&request(FaultType::DnsNxdomain, 121), expires, now).unwrap_err();
        assert!(refusal.contains("expires in 120s"), "{refusal}");
    }

    #[test]
    fn a_kill_is_instantaneous_and_passes_as_it_is() {
        let now = SystemTime::now();
        let expires = Some(now + Duration::from_secs(1));
        assert_eq!(
            agent_fault_duration(&request(FaultType::Kill { count: 1 }, 0), expires, now),
            Ok(Duration::ZERO)
        );
    }
}
