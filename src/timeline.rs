//! Scheduled config changes: the `timeline` config section and the task that plays it.

use crate::AppState;
use crate::config::{Config, merge};
use crate::metrics::TimelineGauges;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Timeline {
    /// Start when chokepoint starts. If false, start with POST /__admin/timeline/start.
    pub autostart: bool,
    pub steps: Vec<TimelineStep>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self { autostart: true, steps: vec![] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineStep {
    /// Time since the timeline started: `90s`, `1500ms`, `2m`, `1h`, or a number of seconds.
    pub at: Dur,
    /// Changes to apply, like a PATCH to /__admin/config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<serde_json::Value>,
    /// Go back to the config the timeline started with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

/// A duration written as `90s`, `1500ms`, `2m`, `1h` or a number of seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "DurRepr", into = "String")]
pub struct Dur(pub std::time::Duration);

#[derive(Deserialize)]
#[serde(untagged)]
enum DurRepr {
    Seconds(f64),
    Text(String),
}

impl TryFrom<DurRepr> for Dur {
    type Error = String;
    fn try_from(r: DurRepr) -> Result<Self, String> {
        let secs = match r {
            DurRepr::Seconds(s) => s,
            DurRepr::Text(t) => {
                let t = t.trim();
                let split = t.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(t.len());
                let (num, unit) = t.split_at(split);
                let n: f64 = num.trim().parse().map_err(|_| format!("bad duration '{t}'"))?;
                let scale = match unit {
                    "ms" => 0.001,
                    "s" | "" => 1.0,
                    "m" => 60.0,
                    "h" => 3600.0,
                    _ => return Err(format!("bad duration unit in '{t}'; use ms, s, m or h")),
                };
                n * scale
            }
        };
        if !secs.is_finite() || !(0.0..=7.0 * 86_400.0).contains(&secs) {
            return Err(format!("duration must be between 0 and 7 days, got {secs}s"));
        }
        Ok(Dur(std::time::Duration::from_millis((secs * 1000.0).round() as u64)))
    }
}

impl From<Dur> for String {
    fn from(d: Dur) -> String {
        d.to_string()
    }
}

impl std::fmt::Display for Dur {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let ms = self.0.as_millis();
        if ms % 1000 == 0 { write!(f, "{}s", ms / 1000) } else { write!(f, "{ms}ms") }
    }
}

impl Timeline {
    /// Checks each step's shape, then plays the timeline on a copy of this config so a
    /// step that would produce an invalid config is caught now, not mid-test.
    /// `config` is the config this timeline belongs to, without the timeline itself.
    pub(crate) fn check(&mut self, config: &Config) -> Result<(), String> {
        if self.steps.is_empty() {
            return Ok(());
        }
        self.steps.sort_by_key(|s| s.at);
        let base = serde_json::to_value(config).map_err(|e| e.to_string())?;
        let mut current = base.clone();
        for (i, step) in self.steps.iter().enumerate() {
            let what = format!("timeline step {} (at {})", i + 1, step.at);
            match (&step.patch, step.reset) {
                (Some(_), true) => return Err(format!("{what}: use either 'patch' or 'reset', not both")),
                (None, false) => return Err(format!("{what}: needs 'patch' or 'reset: true'")),
                (None, true) => current = base.clone(),
                (Some(p), false) => {
                    let Some(obj) = p.as_object() else {
                        return Err(format!("{what}: patch must be an object"));
                    };
                    if let Some(k) = ["timeline", "listen"].iter().find(|k| obj.contains_key(**k)) {
                        return Err(format!("{what}: a step cannot change '{k}'"));
                    }
                    merge(&mut current, p.clone());
                }
            }
            serde_json::from_value::<Config>(current.clone())
                .map_err(|e| e.to_string())
                .and_then(Config::validate)
                .map_err(|e| format!("{what}: {e}"))?;
        }
        Ok(())
    }
}

/// What became of one step of the running timeline.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepResult {
    Pending,
    Applied,
    /// The step no longer applied to the config of that moment, e.g. after a manual change.
    Skipped {
        error: String,
    },
}

/// The running (or last) timeline.
#[derive(Default)]
pub struct Run {
    task: Option<tokio::task::JoinHandle<()>>,
    started: Option<Instant>,
    steps: Vec<TimelineStep>,
    results: Arc<Mutex<Vec<StepResult>>>,
}

impl Run {
    fn running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }
}

/// (Re)starts the timeline of the current config from zero. The config at this moment
/// is what `reset` steps go back to.
pub fn start(st: &Arc<AppState>) {
    let base = (**st.cfg.load()).clone();
    let steps = base.timeline.steps.clone();
    let mut run = st.timeline.lock().unwrap();
    if let Some(t) = run.task.take() {
        t.abort();
    }
    let started = Instant::now();
    let results = Arc::new(Mutex::new(vec![StepResult::Pending; steps.len()]));
    eprintln!("timeline started: {} steps", steps.len());
    let task = {
        let (st, steps, results) = (st.clone(), steps.clone(), results.clone());
        tokio::spawn(async move {
            for (i, step) in steps.iter().enumerate() {
                tokio::time::sleep_until(started + step.at.0).await;
                let how = format!("by timeline step {}/{} at {}", i + 1, steps.len(), step.at);
                let outcome = st.change(&how, |current| match &step.patch {
                    Some(p) if !step.reset => current.patched(p.clone()),
                    _ => Ok(base.clone()),
                });
                results.lock().unwrap()[i] = match outcome {
                    Ok(_) => StepResult::Applied,
                    Err(error) => {
                        eprintln!("timeline step {} at {} skipped: {error}", i + 1, step.at);
                        StepResult::Skipped { error }
                    }
                };
            }
            eprintln!("timeline finished");
        })
    };
    *run = Run { task: Some(task), started: Some(started), steps, results };
}

pub fn stop(st: &AppState) {
    if let Some(t) = st.timeline.lock().unwrap().task.take() {
        t.abort();
        eprintln!("timeline stopped");
    }
}

pub fn gauges(st: &AppState) -> TimelineGauges {
    let run = st.timeline.lock().unwrap();
    let results = run.results.lock().unwrap();
    TimelineGauges {
        running: run.running(),
        applied: results.iter().filter(|r| matches!(r, StepResult::Applied)).count(),
        skipped: results.iter().filter(|r| matches!(r, StepResult::Skipped { .. })).count(),
    }
}

pub fn status(st: &AppState) -> serde_json::Value {
    let g = gauges(st);
    let run = st.timeline.lock().unwrap();
    let results = run.results.lock().unwrap();
    let steps: Vec<_> = run
        .steps
        .iter()
        .zip(results.iter())
        .map(|(s, r)| {
            let mut v = serde_json::to_value(r).unwrap_or_default();
            v["at"] = serde_json::json!(s.at);
            v["reset"] = serde_json::json!(s.reset);
            v["patch"] = serde_json::json!(s.patch);
            v
        })
        .collect();
    serde_json::json!({
        "running": g.running,
        "elapsed_s": run.started.map(|s| s.elapsed().as_secs_f64()),
        "applied": g.applied,
        "skipped": g.skipped,
        "total": run.steps.len(),
        "steps": steps,
        "configured_steps": st.cfg.load().timeline.steps.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        let d = |y: &str| yaml_serde::from_str::<Dur>(y).map(|d| d.0.as_millis());
        assert_eq!(d("90s").unwrap(), 90_000);
        assert_eq!(d("1500ms").unwrap(), 1500);
        assert_eq!(d("2m").unwrap(), 120_000);
        assert_eq!(d("1h").unwrap(), 3_600_000);
        assert_eq!(d("2.5").unwrap(), 2500);
        assert_eq!(d("'7'").unwrap(), 7000);
        for bad in ["abc", "5d", "-1", "9999999", "1x"] {
            assert!(d(bad).is_err(), "{bad}");
        }
        assert_eq!(String::from(Dur(std::time::Duration::from_millis(1500))), "1500ms");
        assert_eq!(String::from(Dur(std::time::Duration::from_secs(60))), "60s");
    }
}
