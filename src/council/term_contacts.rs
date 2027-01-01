//! What the leader remembers about the renewals it answered, for one term.
//!
//! Two leases rest on this: a failover address's (#2109) and a
//! standby-protected app's writer lease (#2114). Both are renewed through
//! the leader without a Raft write, so only the leader that answered knows
//! when it last did. A new leader doesn't know when its predecessor last
//! answered, so it starts as if it had answered everyone at the moment it
//! took over: [`TermContacts::observe_term`] forgets everything on a new
//! term and remembers when the term began. It can only wait longer than a
//! leader with full memory would, never less.

use std::collections::BTreeMap;
use std::time::Instant;

/// Something the leader recorded when it answered a renewal.
pub trait Answered {
    /// When the leader answered it, after its leadership proof.
    fn answered_at(&self) -> Instant;
}

/// A bare answer time, for a lease whose renewal carries nothing else to
/// keep.
impl Answered for Instant {
    fn answered_at(&self) -> Instant {
        *self
    }
}

/// The renewals a leader answered in its current term, by key.
#[derive(Debug, Clone)]
pub struct TermContacts<K, V> {
    term: Option<u64>,
    leader_since: Option<Instant>,
    answered: BTreeMap<K, V>,
}

impl<K, V> Default for TermContacts<K, V> {
    fn default() -> Self {
        Self {
            term: None,
            leader_since: None,
            answered: BTreeMap::new(),
        }
    }
}

impl<K: Ord, V: Answered> TermContacts<K, V> {
    /// No term yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Note the current Raft term. A new term forgets every renewal and
    /// starts counting silence again from `now`. Returns whether the term
    /// changed, so a caller can forget its own per-term memory too.
    pub fn observe_term(&mut self, term: u64, now: Instant) -> bool {
        if self.term == Some(term) {
            return false;
        }
        self.term = Some(term);
        self.leader_since = Some(now);
        self.answered.clear();
        true
    }

    /// The term last observed, if any.
    pub fn term(&self) -> Option<u64> {
        self.term
    }

    /// When this term began, if one has been observed.
    pub fn leader_since(&self) -> Option<Instant> {
        self.leader_since
    }

    /// Record a renewal answered in this term.
    pub fn record(&mut self, key: K, value: V) {
        self.answered.insert(key, value);
    }

    /// The renewal last answered for `key` in this term.
    pub fn get(&self, key: &K) -> Option<&V> {
        self.answered.get(key)
    }

    /// The renewal last answered for `key`, to change what it says.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.answered.get_mut(key)
    }

    /// Forget `key`'s renewal.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.answered.remove(key)
    }

    /// Every renewal answered this term.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.answered.iter()
    }

    /// The latest moment the leader may count as having answered `key`: its
    /// last renewal, or the start of the term, whichever is later. `None`
    /// before any term.
    pub fn last_heard(&self, key: &K) -> Option<Instant> {
        let answered = self.answered.get(key).map(Answered::answered_at);
        match (answered, self.leader_since) {
            (Some(answered), Some(since)) => Some(answered.max(since)),
            (answered, since) => answered.or(since),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct At(Instant);

    impl Answered for At {
        fn answered_at(&self) -> Instant {
            self.0
        }
    }

    #[test]
    fn nothing_is_heard_before_a_term() {
        let contacts = TermContacts::<&str, At>::new();
        assert_eq!(contacts.last_heard(&"n1"), None);
        assert_eq!(contacts.leader_since(), None);
    }

    #[test]
    fn a_new_term_counts_every_key_as_heard_when_it_began() {
        let start = Instant::now();
        let mut contacts = TermContacts::new();
        assert!(contacts.observe_term(3, start));
        contacts.record("n1", At(start));
        let later = start + Duration::from_secs(4);
        assert!(contacts.observe_term(4, later));
        assert!(contacts.get(&"n1").is_none());
        // n1 hasn't renewed with this leader, but counts as heard at the
        // start of its term, and so does a key never heard at all.
        assert_eq!(contacts.last_heard(&"n1"), Some(later));
        assert_eq!(contacts.last_heard(&"n9"), Some(later));
    }

    #[test]
    fn the_same_term_keeps_its_renewals() {
        let start = Instant::now();
        let mut contacts = TermContacts::new();
        contacts.observe_term(3, start);
        let answered = start + Duration::from_secs(1);
        contacts.record("n1", At(answered));
        assert!(!contacts.observe_term(3, start + Duration::from_secs(2)));
        assert_eq!(contacts.last_heard(&"n1"), Some(answered));
    }

    #[test]
    fn a_renewal_from_before_the_term_began_counts_from_the_term() {
        let start = Instant::now();
        let mut contacts = TermContacts::new();
        contacts.observe_term(1, start + Duration::from_secs(10));
        contacts.record("n1", At(start));
        assert_eq!(
            contacts.last_heard(&"n1"),
            Some(start + Duration::from_secs(10))
        );
    }
}
