//! What to do about an app whose node died while it has a standby: the
//! failover first, and what writing the node off would cost. `relish wtf`'s
//! findings all take their words from here, so none of them advises what
//! another warns against.

use super::evidence::{StandbyEvidence, short_duration};
use crate::moves::writer_lease::FAILOVER_AFTER;

/// The first thing to do for an app with a standby whose node is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WayOut {
    /// The leader fails it over by itself: wait.
    ByItself(String),
    /// A person can fail it over.
    ByHand(String),
    /// Nothing can be failed over now; the words say why.
    None(String),
}

impl WayOut {
    /// The advice, in words.
    pub fn words(&self) -> &str {
        match self {
            WayOut::ByItself(words) | WayOut::ByHand(words) | WayOut::None(words) => words,
        }
    }
}

/// The way out for `app` in `namespace`, whose node `home` is gone, as the
/// leader judged its standby.
pub fn way_out(standby: &StandbyEvidence, app: &str, namespace: &str, home: &str) -> WayOut {
    let Some(copy) = &standby.whole_copy else {
        return WayOut::None(format!(
            "app {app}/{namespace} has a standby, but no copy to start from: {}",
            standby.describe()
        ));
    };
    let holder = &copy.node;
    if let Some(why) = &standby.no_failover {
        return WayOut::None(format!(
            "app {app}/{namespace} has a standby copy on {holder}, but can't be failed over onto \
             it now, by itself or by hand: {why}"
        ));
    }
    let loss = short_duration(copy.may_lose_secs);
    if standby.withheld.is_none() {
        return WayOut::ByItself(format!(
            "nothing to do for app {app}/{namespace}: the leader starts it from its standby copy \
             on {holder} by itself, once it hasn't heard from {home} for about {}, which may \
             lose up to {loss} of writes",
            short_duration(FAILOVER_AFTER.as_secs())
        ));
    }
    let cost = match standby
        .new_volume
        .as_ref()
        .and_then(|new| new.in_place_volume.as_ref())
    {
        // The copy is older than the volume the app ran on.
        Some(volume) => format!("which throws away what it wrote since {volume} was made again"),
        None => format!("which may lose up to {loss} of writes"),
    };
    WayOut::ByHand(format!(
        "make sure {home} is powered off (not paused or cut off), then `relish volumes failover \
         {app} -n {namespace} --yes` starts app {app}/{namespace} from its standby copy on \
         {holder}, {cost}"
    ))
}

/// The command that writes `node` off.
pub fn retire_command(node: &str) -> String {
    format!("`relish decommission-node {node} --workloads-stopped --reason <why>`")
}

/// What becomes of the apps whose copies `holders` keep once their node is
/// written off: each starts empty, and a failover onto its copy is refused
/// from then on. `None` when there's no copy to lose.
pub fn after_retiring(holders: &[&str]) -> Option<String> {
    match holders {
        [] => None,
        [holder] => Some(format!(
            "the app then starts empty and without a standby; {}",
            by_hand_only(holder)
        )),
        _ => Some(format!(
            "those apps then start empty and without a standby; for each, {}",
            by_hand_only("the node holding it")
        )),
    }
}

/// How to get an old volume's data out of a standby copy on `holder` that
/// no failover will use any more, and how long it's there.
pub fn by_hand_only(holder: &str) -> String {
    format!(
        "its standby copy can only be taken out by hand, with root on {holder}, and stays there \
         until you drop `[standby]` from the app"
    )
}

/// What a held-back copy means for the volume the app runs on meanwhile.
pub const NO_STANDBY_MEANWHILE: &str = "The volume the app runs on now has no standby: if that \
     node dies, neither copy takes over by itself";

/// How to get the app's new volume copied while its standby on `holder`
/// keeps the old one's last copy. Dropping `[standby]` deletes that copy, so
/// no text may name it without the step before it.
pub fn start_over(holder: &str) -> String {
    format!(
        "first copy the old volume's files out, with root on {holder}, and only then drop \
         `[standby]` from the app, which deletes the copy, and apply it again"
    )
}
