//! What a node knows of another node's placement labels.

use std::collections::BTreeMap;

/// A member's labels as this node has them.
///
/// Gossip spreads the news that a node is alive separately from its labels:
/// any member can relay "`n3` is alive", but only `n3`'s own datagrams carry
/// `n3`'s labels. Between the two, the labels are unknown, and that must
/// never read as "has none" (#3454): the scheduler moves an app off a node
/// that lacks a label it requires. A volume app stays where its data is even
/// then (#3457), but an ordinary replica would restart elsewhere for nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeLabels {
    /// Not heard yet.
    Unheard,
    /// What the node said about itself. Empty when it has no labels.
    Heard(BTreeMap<String, String>),
}

/// How a node's labels compare with the labels a workload requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelMatch {
    /// It carries every one of them.
    Matches,
    /// It has said what its labels are, and one is missing or different.
    Differs,
    /// It hasn't said yet. Never a reason to stop, move or release anything,
    /// and never good enough to place something new.
    Unknown,
}

impl NodeLabels {
    /// The labels, or `None` while they're unheard.
    pub fn heard(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            NodeLabels::Unheard => None,
            NodeLabels::Heard(labels) => Some(labels),
        }
    }

    /// Compare with `required`. A workload that requires no label matches
    /// every node, heard or not.
    pub fn compare(&self, required: &BTreeMap<String, String>) -> LabelMatch {
        if required.is_empty() {
            return LabelMatch::Matches;
        }
        let Some(labels) = self.heard() else {
            return LabelMatch::Unknown;
        };
        if required
            .iter()
            .all(|(key, value)| labels.get(key) == Some(value))
        {
            LabelMatch::Matches
        } else {
            LabelMatch::Differs
        }
    }
}

impl From<BTreeMap<String, String>> for NodeLabels {
    fn from(labels: BTreeMap<String, String>) -> Self {
        NodeLabels::Heard(labels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn unheard_labels_are_unknown_and_empty_ones_differ() {
        let required = labels(&[("disk", "ssd")]);
        assert_eq!(NodeLabels::Unheard.compare(&required), LabelMatch::Unknown);
        assert_eq!(
            NodeLabels::from(labels(&[])).compare(&required),
            LabelMatch::Differs
        );
        assert_eq!(
            NodeLabels::from(labels(&[("disk", "hdd")])).compare(&required),
            LabelMatch::Differs
        );
        assert_eq!(
            NodeLabels::from(labels(&[("disk", "ssd"), ("zone", "a")])).compare(&required),
            LabelMatch::Matches
        );
    }

    #[test]
    fn a_workload_that_requires_no_label_matches_an_unheard_node() {
        assert_eq!(
            NodeLabels::Unheard.compare(&labels(&[])),
            LabelMatch::Matches
        );
    }
}
