//! loadgen's `SCHEDULE`: a compressed day as a rate over time.
//!
//! The grammar is a list of steps separated by `;`, read in order with a
//! cursor that starts at 0 s:
//!
//! - `60rps` (or `back to 60rps`): the rate from the cursor on.
//! - `at 120s`: move the cursor to 120 s after loadgen started. It may only
//!   move forward. It can lead another step: `at 120s ramp to 200rps over
//!   30s`.
//! - `ramp to 200rps over 30s` (or `back to 60rps over 30s`): change
//!   linearly from the current rate, moving the cursor on by 30 s.
//! - `hold 180s`: keep the rate, moving the cursor on by 180 s.
//! - `repeat every 1800s`: the last step. The whole schedule starts again
//!   every 1800 s, for a day that comes round more than once.
//!
//! So the design's curve, `60rps; at 120s ramp to 200rps over 30s; hold
//! 180s; back to 60rps`, is two minutes at 60 rps, a 30-second ramp, three
//! minutes at 200 rps and then 60 rps for good.

use std::time::Duration;

/// A point where the rate is known; between two points it changes linearly,
/// and a step is two points at the same time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Point {
    at: f64,
    rps: f64,
}

/// A parsed `SCHEDULE`.
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    points: Vec<Point>,
    repeat: Option<f64>,
}

/// Why a `SCHEDULE` didn't parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("schedule is empty")]
    Empty,
    #[error("schedule must start with a rate, like 60rps, not {0:?}")]
    NoStartingRate(String),
    #[error("can't read schedule step {0:?}")]
    Step(String),
    #[error("schedule step {0:?} moves back in time")]
    Backwards(String),
    #[error("`repeat every` must be the last step and longer than the schedule")]
    Repeat,
}

fn parse_rps(text: &str) -> Option<f64> {
    let rate: f64 = text.trim().strip_suffix("rps")?.trim().parse().ok()?;
    (rate.is_finite() && rate >= 0.0).then_some(rate)
}

fn parse_seconds(text: &str) -> Option<f64> {
    let seconds: f64 = text.trim().strip_suffix('s')?.trim().parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

impl Schedule {
    /// A schedule that sends `rps` for ever.
    pub fn constant(rps: f64) -> Self {
        Self {
            points: vec![Point { at: 0.0, rps }],
            repeat: None,
        }
    }

    /// Parse a `SCHEDULE` value (see the module docs for the grammar).
    pub fn parse(text: &str) -> Result<Self, ScheduleError> {
        let steps: Vec<&str> = text
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let Some((first, rest)) = steps.split_first() else {
            return Err(ScheduleError::Empty);
        };
        let start =
            parse_rps(first).ok_or_else(|| ScheduleError::NoStartingRate(first.to_string()))?;
        let mut points = vec![Point {
            at: 0.0,
            rps: start,
        }];
        let mut cursor = 0.0;
        let mut repeat = None;
        for (index, step) in rest.iter().enumerate() {
            let bad = || ScheduleError::Step(step.to_string());
            if repeat.is_some() {
                return Err(ScheduleError::Repeat);
            }
            let mut words = *step;
            if let Some(after_at) = words.strip_prefix("at ") {
                let (time, remainder) = after_at
                    .trim()
                    .split_once(' ')
                    .unwrap_or((after_at.trim(), ""));
                let at = parse_seconds(time).ok_or_else(bad)?;
                if at < cursor {
                    return Err(ScheduleError::Backwards(step.to_string()));
                }
                cursor = at;
                words = remainder.trim();
                if words.is_empty() {
                    continue;
                }
            }
            let current = points.last().map(|p| p.rps).unwrap_or(start);
            if let Some(rest) = words.strip_prefix("repeat every ") {
                let period = parse_seconds(rest).ok_or_else(bad)?;
                if index + 1 != steps.len() - 1 || period <= cursor || period == 0.0 {
                    return Err(ScheduleError::Repeat);
                }
                repeat = Some(period);
            } else if let Some(rest) = words.strip_prefix("hold ") {
                cursor += parse_seconds(rest).ok_or_else(bad)?;
            } else if let Some(rest) = words
                .strip_prefix("ramp to ")
                .or_else(|| words.strip_prefix("back to "))
            {
                match rest.split_once(" over ") {
                    Some((rate, over)) => {
                        let rate = parse_rps(rate).ok_or_else(bad)?;
                        let over = parse_seconds(over).ok_or_else(bad)?;
                        points.push(Point {
                            at: cursor,
                            rps: current,
                        });
                        cursor += over;
                        points.push(Point {
                            at: cursor,
                            rps: rate,
                        });
                    }
                    None if words.starts_with("back to ") => {
                        let rate = parse_rps(rest).ok_or_else(bad)?;
                        points.push(Point {
                            at: cursor,
                            rps: current,
                        });
                        points.push(Point {
                            at: cursor,
                            rps: rate,
                        });
                    }
                    None => return Err(bad()),
                }
            } else {
                let rate = parse_rps(words).ok_or_else(bad)?;
                points.push(Point {
                    at: cursor,
                    rps: current,
                });
                points.push(Point {
                    at: cursor,
                    rps: rate,
                });
            }
        }
        Ok(Self { points, repeat })
    }

    /// The target rate `elapsed` after loadgen started, before any cap.
    pub fn rate_at(&self, elapsed: Duration) -> f64 {
        let mut t = elapsed.as_secs_f64();
        if let Some(period) = self.repeat {
            t %= period;
        }
        // The last point at or before t, and the next one after it.
        let mut rate = self.points[0].rps;
        for pair in self.points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if t < a.at {
                break;
            }
            rate = if t >= b.at {
                b.rps
            } else {
                a.rps + (b.rps - a.rps) * (t - a.at) / (b.at - a.at)
            };
        }
        rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(schedule: &Schedule, seconds: f64) -> f64 {
        schedule.rate_at(Duration::from_secs_f64(seconds))
    }

    #[test]
    fn the_designs_compressed_day_has_its_peak_where_it_says() {
        let day =
            Schedule::parse("60rps; at 120s ramp to 200rps over 30s; hold 180s; back to 60rps")
                .unwrap();
        assert_eq!(at(&day, 0.0), 60.0);
        assert_eq!(at(&day, 119.9), 60.0);
        assert!((at(&day, 135.0) - 130.0).abs() < 1e-9);
        assert_eq!(at(&day, 150.0), 200.0);
        assert_eq!(at(&day, 329.9), 200.0);
        assert_eq!(at(&day, 330.0), 60.0);
        assert_eq!(at(&day, 100_000.0), 60.0);
    }

    #[test]
    fn a_repeating_day_comes_round_again() {
        let day = Schedule::parse("10rps; at 10s 50rps; hold 5s; back to 10rps; repeat every 60s")
            .unwrap();
        assert_eq!(at(&day, 12.0), 50.0);
        assert_eq!(at(&day, 20.0), 10.0);
        assert_eq!(at(&day, 72.0), 50.0);
    }

    #[test]
    fn a_ramp_down_and_a_bare_rate_both_work() {
        let day = Schedule::parse("200rps; at 10s back to 0rps over 10s; 30rps").unwrap();
        assert!((at(&day, 15.0) - 100.0).abs() < 1e-9);
        // The bare rate applies at the cursor, which the ramp left at 20 s.
        assert_eq!(at(&day, 19.0), 20.0);
        assert_eq!(at(&day, 20.0), 30.0);
    }

    #[test]
    fn bad_schedules_say_what_is_wrong() {
        assert_eq!(Schedule::parse(" ; "), Err(ScheduleError::Empty));
        assert!(matches!(
            Schedule::parse("at 10s 60rps"),
            Err(ScheduleError::NoStartingRate(_))
        ));
        assert!(matches!(
            Schedule::parse("60rps; at 20s hold 5s; at 10s 30rps"),
            Err(ScheduleError::Backwards(_))
        ));
        assert!(matches!(
            Schedule::parse("60rps; ramp to 100rps"),
            Err(ScheduleError::Step(_))
        ));
        assert!(matches!(
            Schedule::parse("60rps; fast"),
            Err(ScheduleError::Step(_))
        ));
        assert_eq!(
            Schedule::parse("60rps; hold 100s; repeat every 50s"),
            Err(ScheduleError::Repeat)
        );
        assert_eq!(
            Schedule::parse("60rps; repeat every 50s; hold 10s"),
            Err(ScheduleError::Repeat)
        );
        assert!(matches!(
            Schedule::parse("-5rps"),
            Err(ScheduleError::NoStartingRate(_))
        ));
    }
}
