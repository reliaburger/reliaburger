//! What the agent wakes the reporting worker for (#3374).
//!
//! The worker reports this node's state to the leader on a timer. Waiting
//! for the next tick is most of what a deploy of a fast app takes, so the
//! agent wakes the worker when something the leader acts on *appears*: an
//! instance that starts serving, or that stops being healthy, and a version
//! the node has finished deploying. What goes away by plan (an old instance
//! stopping, a version no longer converged because a deploy began), what is
//! only under way, and every counter wait for the timer.
//!
//! A capacity refusal waits for the timer too, on purpose. The refusal is
//! forgotten once the leader takes the placement away, so on a full cluster
//! the leader tries one node after another, and the report interval is what
//! paces it.
//!
//! Jobs make no news, however many a node runs: the supervisor holds only
//! instances of apps, and the task executor keeps its attempts to itself.

use std::collections::{HashMap, HashSet};

use super::{BunAgent, Grill};
use crate::grill::InstanceId;
use crate::grill::state::ContainerState;
use crate::reporting::types::RolloutReport;

/// How an instance stands, as far as the leader acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// It serves: reported healthy.
    Serving,
    /// It was meant to serve and doesn't.
    Troubled,
}

impl Standing {
    fn of(state: ContainerState) -> Option<Self> {
        match state {
            ContainerState::Running => Some(Self::Serving),
            ContainerState::Unhealthy | ContainerState::Failed => Some(Self::Troubled),
            ContainerState::Pending
            | ContainerState::Preparing
            | ContainerState::Initialising
            | ContainerState::Starting
            | ContainerState::HealthWait
            | ContainerState::Stopping
            | ContainerState::Stopped => None,
        }
    }
}

/// What the agent last saw, to tell news from what the worker was already
/// woken for.
#[derive(Debug, Default)]
pub(super) struct ReportNews {
    standing: HashMap<InstanceId, Standing>,
    /// A version converged since the last turn ended.
    converged: bool,
}

impl ReportNews {
    /// Note the versions this node has converged on, `before` and `after`
    /// the reconciler's latest word. One that wasn't there before is news.
    pub(super) fn note_converged(&mut self, before: &[RolloutReport], after: &[RolloutReport]) {
        self.converged |= after.iter().any(|version| !before.contains(version));
    }

    /// Take the instances as they stand at the end of a turn. Returns
    /// whether the turn brought news.
    fn end_turn<'a>(
        &mut self,
        instances: impl IntoIterator<Item = (&'a InstanceId, ContainerState)>,
    ) -> bool {
        let mut news = std::mem::take(&mut self.converged);
        let mut here = HashSet::new();
        for (id, state) in instances {
            here.insert(id);
            let Some(standing) = Standing::of(state) else {
                self.standing.remove(id);
                continue;
            };
            if self.standing.get(id) != Some(&standing) {
                self.standing.insert(id.clone(), standing);
                news = true;
            }
        }
        self.standing.retain(|id, _| here.contains(id));
        news
    }
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Wake the reporting worker if this turn brought news for the leader.
    /// The wake-up is a hint: the worker reads the state for itself, and its
    /// timer covers a wake-up that leads nowhere.
    pub(super) fn wake_for_report_news(&mut self) {
        if self.cluster.is_none() {
            return;
        }
        // Taken out for the call, which reads the rest of the agent.
        let mut report_news = std::mem::take(&mut self.report_news);
        let instances = self
            .supervisor
            .instances
            .values()
            .map(|instance| (&instance.id, self.reported_state(instance)));
        let news = report_news.end_turn(instances);
        self.report_news = report_news;
        if news && let Some(cluster) = &self.cluster {
            cluster.report_wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> InstanceId {
        InstanceId(name.to_string())
    }

    fn version(app: &str, fingerprint: &str) -> RolloutReport {
        RolloutReport {
            app_name: app.to_string(),
            namespace: "default".to_string(),
            fingerprint: fingerprint.to_string(),
        }
    }

    #[test]
    fn an_instance_that_starts_serving_is_news_once() {
        let mut news = ReportNews::default();
        let web = id("default__web-0");
        for state in [
            ContainerState::Pending,
            ContainerState::Preparing,
            ContainerState::Starting,
            ContainerState::HealthWait,
        ] {
            assert!(!news.end_turn([(&web, state)]), "{state:?}");
        }
        assert!(news.end_turn([(&web, ContainerState::Running)]));
        assert!(!news.end_turn([(&web, ContainerState::Running)]));
    }

    #[test]
    fn an_instance_in_trouble_is_news_and_so_is_its_recovery() {
        let mut news = ReportNews::default();
        let web = id("default__web-0");
        assert!(news.end_turn([(&web, ContainerState::Running)]));
        assert!(news.end_turn([(&web, ContainerState::Unhealthy)]));
        // Its restarts run out: the leader already knows it doesn't serve.
        assert!(!news.end_turn([(&web, ContainerState::Failed)]));
        assert!(news.end_turn([(&web, ContainerState::Running)]));
    }

    /// The leader ordered a planned stop, and nobody waits for it.
    #[test]
    fn a_planned_stop_is_not_news() {
        let mut news = ReportNews::default();
        let (old, new) = (id("default__web-g1-0"), id("default__web-g2-0"));
        assert!(news.end_turn([(&old, ContainerState::Running)]));
        assert!(news.end_turn([
            (&old, ContainerState::Running),
            (&new, ContainerState::Running)
        ]));
        for state in [ContainerState::Stopping, ContainerState::Stopped] {
            assert!(!news.end_turn([(&old, state), (&new, ContainerState::Running)]));
        }
        assert!(!news.end_turn([(&new, ContainerState::Running)]));
        // The same name started again is a new instance to the leader.
        assert!(news.end_turn([
            (&old, ContainerState::Running),
            (&new, ContainerState::Running)
        ]));
    }

    #[test]
    fn a_finished_deploy_is_news_and_a_started_one_is_not() {
        let mut news = ReportNews::default();
        let (v1, v2) = (version("web", "v1"), version("web", "v2"));
        let other = version("api", "v1");
        let before = [v1.clone(), other.clone()];
        // The reconciler repeats what it knows on every poll.
        news.note_converged(&before, &before);
        assert!(!news.end_turn([]));
        // web's deploy starts, so it's pending.
        news.note_converged(&before, std::slice::from_ref(&other));
        assert!(!news.end_turn([]));
        // It finishes, on v2.
        news.note_converged(std::slice::from_ref(&other), &[v2, other.clone()]);
        assert!(news.end_turn([]));
        assert!(!news.end_turn([]));
        // A rollback to v1 is news as well.
        news.note_converged(std::slice::from_ref(&other), &[v1, other.clone()]);
        assert!(news.end_turn([]));
    }
}
