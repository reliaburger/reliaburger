//! Bounded requests to the live leader's scheduling loop.

use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::config::app::AppSpec;
use crate::meat::scheduler::ScheduleError;
use crate::meat::types::AppId;

/// Capacity refusal returned before a benchmark app enters desired state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulingRefusal {
    /// Stable scheduler error, independent of its human-readable wording.
    pub error: ScheduleError,
}

/// Failure to obtain admission from the current leader's scheduler.
#[derive(Debug, thiserror::Error)]
pub enum CapacityAdmissionError {
    /// Missing, stale or interrupted scheduler evidence is not saturation.
    #[error("capacity admission unavailable: {0}")]
    Unavailable(String),
    /// A live planning pass explicitly rejected the requested app.
    #[error("{0}")]
    Rejected(ScheduleError),
}

/// A bounded request handle owned by the API while the scheduler is running.
#[derive(Clone)]
pub struct CapacityAdmission {
    sender: mpsc::Sender<SchedulerRequest>,
}

/// A single observation request consumed by the leader loop.
pub(crate) struct CapacityRequest {
    pub app_id: AppId,
    pub spec: AppSpec,
    pub response: oneshot::Sender<Result<(), CapacityAdmissionError>>,
}

/// One app as a proposal would leave it, for the scheduler's dry run.
#[derive(Debug, Clone, PartialEq)]
pub struct ForecastApp {
    /// The app.
    pub app_id: AppId,
    /// Its spec afterwards; `None` when the proposal deletes it.
    pub spec: Option<AppSpec>,
    /// Whether it's stopped afterwards.
    pub stopped: bool,
}

/// What the scheduler's dry run made of one app (#1682): where the
/// instances it would start go, and how many it couldn't place and why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppForecast {
    /// The node of each new placement.
    pub nodes: Vec<crate::meat::NodeId>,
    /// Instances it couldn't place.
    pub unplaced: u32,
    /// Why not, in words.
    pub reason: Option<String>,
}

/// A dry run of the leader's placement pass with some apps changed, for a
/// proposal's blast radius. Nothing is reserved or committed.
pub(crate) struct ForecastRequest {
    pub apps: Vec<ForecastApp>,
    pub response: oneshot::Sender<Result<Vec<(AppId, AppForecast)>, CapacityAdmissionError>>,
}

/// Whether a move's target can take one more replica of an app (#3099),
/// asked of the leader's scheduler, which alone sees every node's labels,
/// capabilities and capacity.
pub(crate) struct MoveFitRequest {
    pub app_id: AppId,
    pub target: crate::meat::NodeId,
    pub response: oneshot::Sender<Result<(), MoveFitError>>,
}

/// Why the leader's scheduler didn't say a move's target fits.
#[derive(Debug, thiserror::Error)]
pub enum MoveFitError {
    /// The scheduler couldn't judge it now.
    #[error("the leader can't check that the target fits the replica yet: {0}")]
    Unavailable(String),
    /// The app isn't in desired state.
    #[error("app {0} doesn't exist")]
    NoApp(AppId),
    /// The target can't take the replica.
    #[error("node {target} can't take a replica of {app}: {reason}")]
    Unfit {
        /// The app.
        app: AppId,
        /// The target.
        target: crate::meat::NodeId,
        /// Why not.
        reason: Box<crate::meat::filter::NodeRefusal>,
    },
}

/// How long the API waits for the scheduler's resilience assessment.
const RESILIENCE_WAIT: Duration = Duration::from_secs(8);

/// What losing a node would do to every app (#631), asked of the leader's
/// scheduler, which alone holds the capacity and placement it's judged
/// from.
pub(crate) struct ResilienceRequest {
    pub response: oneshot::Sender<crate::cluster::resilience::Assessment>,
}

/// What the API asks the leader's scheduling loop.
pub(crate) enum SchedulerRequest {
    /// Admit one new app.
    Admit(Box<CapacityRequest>),
    /// Forecast a proposal's placements.
    Forecast(ForecastRequest),
    /// Check a move's target fits the replica.
    MoveFit(MoveFitRequest),
    /// Assess what losing a node would do (#631).
    Resilience(ResilienceRequest),
}

/// Build a bounded API-to-scheduler channel.
pub(crate) fn admission_channel() -> (CapacityAdmission, mpsc::Receiver<SchedulerRequest>) {
    let (sender, receiver) = mpsc::channel(8);
    (CapacityAdmission { sender }, receiver)
}

impl CapacityAdmission {
    /// Ask the live scheduling loop to admit one new app, within five seconds.
    ///
    /// This is a planning observation, not a resource reservation or proof that
    /// the runtime launched the app. Callers must observe the eventual workload.
    pub async fn check(
        &self,
        app_id: &AppId,
        spec: &AppSpec,
    ) -> Result<(), CapacityAdmissionError> {
        if spec.replicas != crate::config::Replicas::Fixed(1) {
            return Err(CapacityAdmissionError::Rejected(
                ScheduleError::InvalidSpec {
                    reason: "capacity admission requires one replica".into(),
                },
            ));
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let (response, receiver) = oneshot::channel();
            self.sender
                .send(SchedulerRequest::Admit(Box::new(CapacityRequest {
                    app_id: app_id.clone(),
                    spec: spec.clone(),
                    response,
                })))
                .await
                .map_err(|_| CapacityAdmissionError::Unavailable("scheduler stopped".into()))?;
            receiver.await.map_err(|_| {
                CapacityAdmissionError::Unavailable(
                    "leader, reconstruction or capacity evidence is not ready".into(),
                )
            })?
        })
        .await
        .map_err(|_| CapacityAdmissionError::Unavailable("scheduler response timed out".into()))?
    }

    /// Ask the live scheduling loop where `apps`, as a proposal would
    /// leave them, would place their new instances, within five seconds.
    ///
    /// A forecast, against the capacity the nodes last reported: nothing
    /// is reserved, and the real placement happens when the change
    /// applies. With the channel full it answers "busy" at once rather
    /// than wait, so an agent's dry-run loop can't crowd out admission,
    /// which shares the channel.
    pub async fn forecast(
        &self,
        apps: Vec<ForecastApp>,
    ) -> Result<Vec<(AppId, AppForecast)>, CapacityAdmissionError> {
        let (response, receiver) = oneshot::channel();
        self.sender
            .try_send(SchedulerRequest::Forecast(ForecastRequest {
                apps,
                response,
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => CapacityAdmissionError::Unavailable(
                    "the scheduler is busy; ask again in a moment".into(),
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    CapacityAdmissionError::Unavailable("scheduler stopped".into())
                }
            })?;
        tokio::time::timeout(Duration::from_secs(5), async {
            receiver.await.map_err(|_| {
                CapacityAdmissionError::Unavailable(
                    "the leader is still learning what runs where, or no node has reported its \
                     capacity"
                        .into(),
                )
            })?
        })
        .await
        .map_err(|_| {
            CapacityAdmissionError::Unavailable("the scheduler didn't answer in 5s".into())
        })?
    }
}

impl CapacityAdmission {
    /// Ask the live scheduling loop whether `target` can take one more
    /// replica of `app_id`, within five seconds (#3099). A check against
    /// what the nodes last reported, not a reservation: the move's own
    /// deadlines still cover a target that fills up after it.
    pub async fn move_fit(
        &self,
        app_id: &AppId,
        target: &crate::meat::NodeId,
    ) -> Result<(), MoveFitError> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (response, receiver) = oneshot::channel();
            self.sender
                .send(SchedulerRequest::MoveFit(MoveFitRequest {
                    app_id: app_id.clone(),
                    target: target.clone(),
                    response,
                }))
                .await
                .map_err(|_| MoveFitError::Unavailable("the scheduler stopped".into()))?;
            receiver.await.map_err(|_| {
                MoveFitError::Unavailable(
                    "it is still learning what runs where, or no node has reported its capacity"
                        .into(),
                )
            })?
        })
        .await
        .map_err(|_| MoveFitError::Unavailable("the scheduler didn't answer in 5s".into()))?
    }
}

impl CapacityAdmission {
    /// Ask the live scheduling loop what losing a node would do to every
    /// app (#631), within [`RESILIENCE_WAIT`]. A forecast from what the nodes last
    /// reported: nothing is reserved or committed. Like a forecast, it
    /// answers "busy" at once when the channel is full, so repeated
    /// questions can't crowd out admission.
    pub async fn resilience(
        &self,
    ) -> Result<crate::cluster::resilience::Assessment, CapacityAdmissionError> {
        let (response, receiver) = oneshot::channel();
        self.sender
            .try_send(SchedulerRequest::Resilience(ResilienceRequest { response }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => CapacityAdmissionError::Unavailable(
                    "the scheduler is busy; ask again in a moment".into(),
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    CapacityAdmissionError::Unavailable("scheduler stopped".into())
                }
            })?;
        // Shorter than the 10 s `relish` gives the request, so the caller
        // reads this answer rather than its own timeout.
        tokio::time::timeout(RESILIENCE_WAIT, receiver)
            .await
            .map_err(|_| {
                CapacityAdmissionError::Unavailable(format!(
                    "the scheduler didn't finish the assessment in {}s",
                    RESILIENCE_WAIT.as_secs()
                ))
            })?
            .map_err(|_| {
                CapacityAdmissionError::Unavailable(
                    "the scheduler dropped the question; ask again in a moment".into(),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopped_or_interrupted_scheduler_never_reports_saturation() {
        let config = crate::config::Config::parse("[app.probe]\nimage = \"busybox\"\n").unwrap();
        let app = AppId::new("probe", "default");
        let spec = &config.app["probe"];
        let (admission, receiver) = admission_channel();
        drop(receiver);
        assert!(matches!(
            admission.check(&app, spec).await,
            Err(CapacityAdmissionError::Unavailable(_))
        ));

        let (admission, mut receiver) = admission_channel();
        let server = tokio::spawn(async move {
            drop(receiver.recv().await.unwrap());
        });
        assert!(matches!(
            admission.check(&app, spec).await,
            Err(CapacityAdmissionError::Unavailable(_))
        ));
        server.await.unwrap();
    }

    /// #1682: a full channel answers a forecast "busy" at once, so dry
    /// runs can't queue up in front of capacity admission.
    #[tokio::test]
    async fn a_full_channel_answers_a_forecast_busy_at_once() {
        let (admission, _receiver) = admission_channel();
        let app = AppId::new("web", "shop");
        let mut waiting = Vec::new();
        for _ in 0..8 {
            let admission = admission.clone();
            let app = app.clone();
            waiting.push(tokio::spawn(async move {
                admission
                    .forecast(vec![ForecastApp {
                        app_id: app,
                        spec: None,
                        stopped: false,
                    }])
                    .await
            }));
        }
        tokio::task::yield_now().await;
        let started = tokio::time::Instant::now();
        let busy = admission
            .forecast(vec![ForecastApp {
                app_id: app,
                spec: None,
                stopped: false,
            }])
            .await;
        assert!(
            matches!(&busy, Err(CapacityAdmissionError::Unavailable(why)) if why.contains("busy")),
            "{busy:?}"
        );
        // A forecast that waited would wait out its 5 s reply timeout; 4 s
        // still fails that and leaves a busy host room (#2955).
        assert!(started.elapsed() < Duration::from_secs(4));
        for task in waiting {
            task.abort();
        }
    }

    /// #3099: a scheduler that stops or drops the question never reads as
    /// "the target fits".
    #[tokio::test]
    async fn a_move_fit_the_scheduler_never_answered_is_unavailable() {
        let app = AppId::new("web", "default");
        let target = crate::meat::NodeId::new("b");
        let (admission, receiver) = admission_channel();
        drop(receiver);
        assert!(matches!(
            admission.move_fit(&app, &target).await,
            Err(MoveFitError::Unavailable(_))
        ));
        let (admission, mut receiver) = admission_channel();
        let server = tokio::spawn(async move {
            drop(receiver.recv().await.unwrap());
        });
        assert!(matches!(
            admission.move_fit(&app, &target).await,
            Err(MoveFitError::Unavailable(_))
        ));
        server.await.unwrap();
    }

    /// #631: an assessment the scheduler never answered is unavailable,
    /// never an empty "nothing at risk", and one it answers comes back.
    #[tokio::test]
    async fn an_assessment_the_scheduler_never_answered_is_unavailable() {
        let (admission, receiver) = admission_channel();
        drop(receiver);
        assert!(matches!(
            admission.resilience().await,
            Err(CapacityAdmissionError::Unavailable(_))
        ));
        let (admission, mut receiver) = admission_channel();
        let server = tokio::spawn(async move {
            drop(receiver.recv().await.unwrap());
        });
        assert!(matches!(
            admission.resilience().await,
            Err(CapacityAdmissionError::Unavailable(_))
        ));
        server.await.unwrap();

        let (admission, mut receiver) = admission_channel();
        let server = tokio::spawn(async move {
            if let Some(SchedulerRequest::Resilience(request)) = receiver.recv().await {
                let _ = request
                    .response
                    .send(crate::cluster::resilience::Assessment {
                        unknown: Some("answered".into()),
                        ..Default::default()
                    });
            }
        });
        let answered = admission.resilience().await.unwrap();
        assert_eq!(answered.unknown.as_deref(), Some("answered"));
        server.await.unwrap();
    }
}
