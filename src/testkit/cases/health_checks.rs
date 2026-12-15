//! Health-check behaviour cases.

use std::time::Duration;

use crate::bun::capabilities::Capability;
use crate::testkit::TestContext;
use crate::testkit::context::BUN_BINARY_PATH;
use crate::testkit::lease::LeaseScope;
use crate::testkit::registry::TestCase;
use crate::testkit::report::TestGroup;
use crate::testkit_case;

/// An app that turns unhealthy is restarted — and the restarted instance is a
/// live, re-created one, not a counter bump on a wedged instance (guards H1).
async fn unhealthy_app_is_restarted(ctx: TestContext) -> Result<(), String> {
    let app = "unhealthy";
    // Healthy for three requests, then 500 forever → the health check trips.
    ctx.apply(&ctx.testapp_spec_args(app, "unhealthy-after", 1, &["--count", "3"]))
        .await?;
    ctx.wait_for_cluster(app, "a restart into a live state", |instances| {
        let restarted = instances.iter().any(|i| i.restart_count >= 1);
        let live = instances
            .iter()
            .any(|i| matches!(i.state.as_str(), "ready" | "starting" | "not-ready"));
        // Both: the count rose AND something is genuinely re-created and
        // driving, never stuck in `preparing` (the H1 failure mode).
        restarted && live
    })
    .await
}

/// An app whose check fails, with `restart = false`, leaves traffic and
/// stays up: it's not ready, never restarted (#634). Withdraw early,
/// restart late, and here never.
async fn a_failing_check_withdraws_without_a_restart(ctx: TestContext) -> Result<(), String> {
    let app = "notready";
    let spec = ctx
        .testapp_spec_args(app, "unhealthy-after", 1, &["--count", "3"])
        .replace("restart_after = 3\n", "restart = false\n");
    ctx.apply(&spec).await?;
    ctx.wait_for_cluster(app, "not ready", |instances| {
        instances.iter().any(|i| i.state == "not-ready")
    })
    .await?;
    // Well past the 3 s every other testapp case restarts after.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let instances = ctx.cluster_instances(app).await?;
    if instances.iter().any(|i| i.restart_count > 0) {
        return Err("a check with restart = false restarted its instance".to_string());
    }
    if !instances.iter().any(|i| i.state == "not-ready") {
        return Err(format!("the instance left not ready: {instances:?}"));
    }
    Ok(())
}

/// `testapp` in healthy mode whose readiness is an `exec` check running the
/// node's own `bun` with `arguments` (#634). `bun` is the one binary every
/// node that runs a testapp case allows, so the check's program passes
/// `allowed_binaries` wherever the app does. Exec checks run at most every
/// 5 s, and `restart = false` keeps a failing one from restarting the app,
/// so the case sees readiness alone.
fn exec_checked_spec(ctx: &TestContext, app: &str, arguments: &[&str]) -> String {
    let command = std::iter::once(BUN_BINARY_PATH)
        .chain(arguments.iter().copied())
        .map(|argument| format!("\"{argument}\""))
        .collect::<Vec<_>>()
        .join(", ");
    ctx.testapp_spec(app, "healthy", 1)
        .replace(
            "path = \"/\"\ninterval = 1\n",
            &format!("protocol = \"exec\"\ncommand = [{command}]\ninterval = 5\n"),
        )
        .replace("restart_after = 3\n", "restart = false\n")
}

/// An `exec` check decides readiness on the process runtime (#634): one
/// whose command exits 0 makes its app ready; one whose command exits
/// non-zero keeps its app starting, out of traffic, and doesn't restart it,
/// and its status names the exit (`exited 2`) as the last failure.
/// On the process runtime the check runs on the host beside its app, so
/// this is the case the process-runtime lane (#2646) has for it.
async fn an_exec_check_decides_readiness(ctx: TestContext) -> Result<(), String> {
    let (passing, failing) = ("execready", "execstarting");
    ctx.apply(&exec_checked_spec(&ctx, passing, &["--version"]))
        .await?;
    ctx.apply(&exec_checked_spec(&ctx, failing, &["--no-such-flag"]))
        .await?;
    ctx.wait_running_cluster(passing, 1).await?;
    // Three of the failing check's 5 s intervals: long enough for a pass to
    // have shown, far short of its 300 s startup window.
    tokio::time::sleep(Duration::from_secs(15)).await;
    let instances = ctx.cluster_instances(failing).await?;
    if instances.is_empty() {
        return Err(format!("{failing} has no instance"));
    }
    if let Some(instance) = instances
        .iter()
        .find(|instance| instance.is_ready() || instance.restart_count > 0)
    {
        return Err(format!(
            "an exec check that exits non-zero left {failing} {} with {} restarts",
            instance.state, instance.restart_count
        ));
    }
    let Some(instance) = instances
        .iter()
        .find(|instance| instance.state == "starting")
    else {
        return Err(format!("{failing} should still be starting: {instances:?}"));
    };
    // The check's own evidence: `bun --no-such-flag` is a usage error,
    // which clap ends with status 2.
    let last_failure = instance
        .health
        .as_ref()
        .and_then(|health| health.last_failure.as_deref());
    if last_failure != Some("exited 2") {
        return Err(format!(
            "{failing}'s last failure should be `exited 2`, the check's exit status: {:?}",
            instance.health
        ));
    }
    Ok(())
}

/// `testapp` in hang mode with a 10 s startup window. A hanging app never
/// passes a probe, so it never leaves `starting`, and since #634 a startup
/// failure isn't counted towards a restart: only the window ends it. The
/// default window is 300 s, as long as the process-runtime lane's whole
/// case deadline, so the case gives it a short one.
fn hang_spec(ctx: &TestContext, app: &str) -> String {
    ctx.testapp_spec(app, "hang", 1).replace(
        "restart_after = 3\n",
        "restart_after = 3\nstartup_timeout = 10\n",
    )
}

/// A health check against a hanging app marks it not-healthy without hanging
/// the agent — `/v1/health` still answers throughout (guards H3).
async fn hanging_health_check_marks_instance_unhealthy(ctx: TestContext) -> Result<(), String> {
    let app = "hang";
    ctx.apply(&hang_spec(&ctx, app)).await?;
    ctx.wait_for_cluster(app, "unhealthy, failed, or restarted", |instances| {
        instances
            .iter()
            .any(|i| matches!(i.state.as_str(), "not-ready" | "failed") || i.restart_count >= 1)
    })
    .await?;
    ctx.client
        .health()
        .await
        .map_err(|error| format!("agent stopped answering /v1/health (guards H3): {error}"))
}

/// An app that responds slowly but within the probe timeout keeps running and
/// does not flap.
async fn slow_but_within_timeout_app_stays_running(ctx: TestContext) -> Result<(), String> {
    let app = "slow";
    // Responds after 500 ms; the probe timeout is 1 s, so every probe passes.
    ctx.apply(&ctx.testapp_spec_args(app, "slow", 1, &["--delay", "500"]))
        .await?;
    ctx.wait_running_cluster(app, 1).await?;

    // Watch a while: a within-timeout app must not restart.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let instances = ctx.cluster_instances(app).await?;
    if instances.iter().any(|i| i.restart_count > 0) {
        return Err("a slow-but-within-timeout app flapped (restarted)".to_string());
    }
    if !instances.iter().any(|i| i.is_ready()) {
        return Err("slow app is not running".to_string());
    }
    Ok(())
}

pub fn cases() -> Vec<TestCase> {
    vec![
        TestCase {
            name: "unhealthy_app_is_restarted",
            group: TestGroup::HealthChecks,
            requires: &[Capability::ProcessRuntime],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(unhealthy_app_is_restarted),
        },
        TestCase {
            name: "a_failing_check_withdraws_without_a_restart",
            group: TestGroup::HealthChecks,
            requires: &[Capability::ProcessRuntime],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(a_failing_check_withdraws_without_a_restart),
        },
        TestCase {
            name: "hanging_health_check_marks_instance_unhealthy",
            group: TestGroup::HealthChecks,
            requires: &[Capability::ProcessRuntime],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(hanging_health_check_marks_instance_unhealthy),
        },
        TestCase {
            name: "an_exec_check_decides_readiness",
            group: TestGroup::HealthChecks,
            requires: &[Capability::ProcessRuntime],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(an_exec_check_decides_readiness),
        },
        TestCase {
            name: "slow_but_within_timeout_app_stays_running",
            group: TestGroup::HealthChecks,
            requires: &[Capability::ProcessRuntime],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(slow_but_within_timeout_app_stays_running),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::config::app::HealthProtocol;

    /// The exec case's spec is one the cluster admits: it parses and
    /// validates, its check is `exec` on the node's `bun` (so a node that
    /// runs the app allows the check's program too), at the 5 s minimum,
    /// and it never restarts.
    #[test]
    fn the_exec_case_spec_is_an_exec_check_on_bun_that_validates() {
        let ctx = TestContext::offline("rbtest-abc-00");
        let toml = exec_checked_spec(&ctx, "execready", &["--version"]);
        let config = Config::parse(&toml).expect("valid TOML");
        config.validate().expect("the spec validates");
        let app = &config.app["execready"];
        let health = app.health.as_ref().expect("a health check");
        assert_eq!(health.protocol, HealthProtocol::Exec);
        assert_eq!(
            health.command.as_deref(),
            Some(&[BUN_BINARY_PATH.to_string(), "--version".to_string()][..])
        );
        assert_eq!(health.interval, Some(5));
        assert_eq!(health.restart, Some(false));
        assert_eq!(
            crate::meat::filter::host_health_binary(app),
            Some(std::path::Path::new(BUN_BINARY_PATH))
        );
    }

    /// The hanging app is given up well inside a case's deadline: its
    /// startup window is 10 s, not the 300 s default the lane's whole case
    /// deadline equals.
    #[test]
    fn the_hanging_app_has_a_startup_window_far_shorter_than_a_case() {
        let ctx = TestContext::offline("rbtest-abc-00");
        let config = Config::parse(&hang_spec(&ctx, "hang")).expect("valid TOML");
        config.validate().expect("the spec validates");
        let health = config.app["hang"].health.as_ref().expect("a health check");
        assert_eq!(health.startup_timeout, Some(10));
    }
}
