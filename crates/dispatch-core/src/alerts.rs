//! Turns each cycle's alert list into a stream of changes.
//!
//! Dispatchers lose trust in a tool that flickers, so the book adds
//! hysteresis: an alert has to be missing for `clear_after` cycles in a row
//! before it clears, and an ETA that drifts by a minute or two is not news.
//! An acknowledged alert stays quiet until it escalates to a higher level,
//! which re-opens it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engine::{Alert, AlertLevel};
use crate::model::Timestamp;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ack {
    pub by: String,
    pub note: Option<String>,
    pub at: Timestamp,
    /// The level that was acknowledged. Escalating past it re-opens the alert.
    pub level: AlertLevel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveAlert {
    #[serde(flatten)]
    pub alert: Alert,
    pub first_seen: Timestamp,
    pub updated_at: Timestamp,
    pub ack: Option<Ack>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AlertEvent {
    Raised {
        alert: ActiveAlert,
    },
    Updated {
        alert: ActiveAlert,
        escalated: bool,
    },
    Cleared {
        id: String,
        hex: String,
        callsign: Option<String>,
    },
    Acknowledged {
        alert: ActiveAlert,
    },
}

impl AlertEvent {
    pub fn id(&self) -> &str {
        match self {
            Self::Raised { alert } | Self::Updated { alert, .. } | Self::Acknowledged { alert } => {
                &alert.alert.id
            }
            Self::Cleared { id, .. } => id,
        }
    }
}

/// Alerts are held as `Arc`s: publishing the sorted list every cycle shares
/// them with readers instead of copying, and only an alert that actually
/// changed is cloned (copy-on-write via `Arc::make_mut`).
#[derive(Clone, Debug)]
pub struct AlertBook {
    active: BTreeMap<String, Arc<ActiveAlert>>,
    /// Consecutive cycles each alert was not produced. Kept apart from the
    /// alert so counting a miss doesn't force a copy of a shared alert.
    misses: HashMap<String, u32>,
    /// Cycles an alert must be absent before it clears.
    pub clear_after: u32,
    /// ETA changes smaller than this are folded into the next real update.
    pub eta_slack_min: u32,
}

impl Default for AlertBook {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            misses: HashMap::new(),
            clear_after: 3,
            eta_slack_min: 3,
        }
    }
}

impl AlertBook {
    pub fn new(clear_after: u32, eta_slack_min: u32) -> Self {
        Self {
            active: BTreeMap::new(),
            misses: HashMap::new(),
            clear_after,
            eta_slack_min,
        }
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ActiveAlert> {
        self.active.get(id).map(|a| &**a)
    }

    /// Active alerts, most urgent first.
    pub fn sorted(&self) -> Vec<Arc<ActiveAlert>> {
        let mut v: Vec<Arc<ActiveAlert>> = self.active.values().cloned().collect();
        v.sort_by(|a, b| {
            a.alert
                .urgency()
                .cmp(&b.alert.urgency())
                .then_with(|| a.alert.id.cmp(&b.alert.id))
        });
        v
    }

    /// Feeds one cycle of engine output through the book and returns what changed.
    pub fn reconcile<'a>(
        &mut self,
        fresh: impl IntoIterator<Item = &'a Alert>,
        now: Timestamp,
    ) -> Vec<AlertEvent> {
        let mut events = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();

        for alert in fresh {
            seen.insert(alert.id.as_str());
            match self.active.get_mut(&alert.id) {
                None => {
                    let a = ActiveAlert {
                        alert: alert.clone(),
                        first_seen: now,
                        updated_at: now,
                        ack: None,
                    };
                    events.push(AlertEvent::Raised { alert: a.clone() });
                    self.active.insert(alert.id.clone(), Arc::new(a));
                }
                Some(cur) => {
                    let old = &cur.alert;
                    let escalated = alert.level > old.level || alert.severity > old.severity;
                    let changed = escalated
                        || alert.level != old.level
                        || alert.severity != old.severity
                        || alert.eta_min.abs_diff(old.eta_min) >= self.eta_slack_min
                        || (alert.eta_min == 0) != (old.eta_min == 0)
                        || alert.cause != old.cause
                            && !matches!(alert.cause, crate::engine::AlertCause::Pireps { .. });
                    let reopen =
                        escalated && cur.ack.as_ref().is_some_and(|a| alert.level > a.level);
                    if changed || reopen {
                        let c = Arc::make_mut(cur);
                        if reopen {
                            c.ack = None;
                        }
                        c.alert = alert.clone();
                        c.updated_at = now;
                        events.push(AlertEvent::Updated {
                            alert: c.clone(),
                            escalated,
                        });
                    }
                }
            }
        }

        let mut gone = Vec::new();
        for id in self.active.keys() {
            if seen.contains(id.as_str()) {
                self.misses.remove(id);
            } else {
                let m = self.misses.entry(id.clone()).or_insert(0);
                *m += 1;
                if *m >= self.clear_after {
                    gone.push(id.clone());
                }
            }
        }
        for id in gone {
            self.misses.remove(&id);
            if let Some(a) = self.active.remove(&id) {
                events.push(AlertEvent::Cleared {
                    id,
                    hex: a.alert.hex.clone(),
                    callsign: a.alert.callsign.clone(),
                });
            }
        }
        events
    }

    pub fn acknowledge(
        &mut self,
        id: &str,
        by: &str,
        note: Option<String>,
        now: Timestamp,
    ) -> Option<AlertEvent> {
        let cur = Arc::make_mut(self.active.get_mut(id)?);
        cur.ack = Some(Ack {
            by: by.to_string(),
            note,
            at: now,
            level: cur.alert.level,
        });
        Some(AlertEvent::Acknowledged { alert: cur.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::AlertCause;
    use crate::geo::LatLon;
    use crate::model::{HazardKind, HazardSource, Severity};

    fn alert(id: &str, level: AlertLevel, eta: u32) -> Alert {
        Alert {
            id: id.into(),
            hex: "abc".into(),
            callsign: Some("SWA1".into()),
            kind: HazardKind::Turbulence,
            severity: Severity::Moderate,
            level,
            eta_min: eta,
            entry: LatLon::new(0.0, 0.0),
            entry_alt_ft: 35_000,
            cause: AlertCause::Area {
                hazard_id: "h".into(),
                source: HazardSource::Airmet,
                label: "x".into(),
            },
            summary: String::new(),
        }
    }

    #[test]
    fn raise_then_quiet_then_clear_after_three_misses() {
        let mut book = AlertBook::default();
        let ev = book.reconcile(&vec![alert("a", AlertLevel::Advisory, 20)], 0);
        assert!(matches!(ev[..], [AlertEvent::Raised { .. }]));
        assert!(
            book.reconcile(&vec![alert("a", AlertLevel::Advisory, 19)], 10)
                .is_empty(),
            "1 min drift is quiet"
        );
        assert!(book.reconcile(&vec![], 20).is_empty());
        assert!(book.reconcile(&vec![], 30).is_empty());
        let ev = book.reconcile(&vec![], 40);
        assert!(matches!(ev[..], [AlertEvent::Cleared { .. }]));
        assert!(book.is_empty());
    }

    #[test]
    fn a_blip_does_not_clear() {
        let mut book = AlertBook::default();
        book.reconcile(&vec![alert("a", AlertLevel::Advisory, 20)], 0);
        book.reconcile(&vec![], 10);
        book.reconcile(&vec![], 20);
        book.reconcile(&vec![alert("a", AlertLevel::Advisory, 20)], 30);
        assert!(book.reconcile(&vec![], 40).is_empty());
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn eta_jump_and_escalation_update() {
        let mut book = AlertBook::default();
        book.reconcile(&vec![alert("a", AlertLevel::Advisory, 20)], 0);
        let ev = book.reconcile(&vec![alert("a", AlertLevel::Advisory, 16)], 10);
        assert!(matches!(
            ev[..],
            [AlertEvent::Updated {
                escalated: false,
                ..
            }]
        ));
        let ev = book.reconcile(&vec![alert("a", AlertLevel::Caution, 15)], 20);
        assert!(matches!(
            ev[..],
            [AlertEvent::Updated {
                escalated: true,
                ..
            }]
        ));
    }

    #[test]
    fn ack_holds_until_escalation() {
        let mut book = AlertBook::default();
        book.reconcile(&vec![alert("a", AlertLevel::Caution, 12)], 0);
        assert!(
            book.acknowledge("a", "dispatch", Some("crew advised".into()), 5)
                .is_some()
        );
        book.reconcile(&vec![alert("a", AlertLevel::Caution, 8)], 10);
        assert!(
            book.get("a").unwrap().ack.is_some(),
            "same level keeps the ack"
        );
        book.reconcile(&vec![alert("a", AlertLevel::Warning, 4)], 20);
        assert!(
            book.get("a").unwrap().ack.is_none(),
            "escalation re-opens it"
        );
        assert!(book.acknowledge("missing", "x", None, 0).is_none());
    }

    #[test]
    fn sorted_is_most_urgent_first() {
        let mut book = AlertBook::default();
        book.reconcile(
            &vec![
                alert("late", AlertLevel::Advisory, 25),
                alert("now", AlertLevel::Warning, 2),
                alert("mid", AlertLevel::Caution, 9),
            ],
            0,
        );
        let ids: Vec<_> = book
            .sorted()
            .into_iter()
            .map(|a| a.alert.id.clone())
            .collect();
        assert_eq!(ids, ["now", "mid", "late"]);
    }
}
