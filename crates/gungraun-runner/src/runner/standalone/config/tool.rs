//! The standalone tool schema and its translation to the existing runner configuration.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use super::{manifest_error, validate_nonempty};
use crate::api::{
    CallgrindRegressionConfig, EntryPoint, EventKind, Limit, PerfRegressionConfig, PerfRunMode,
    PerfSpec, RawToolArgs, Tool, ToolRegressionConfig, ToolSpec, ToolSpecOptions, Unit,
};
use crate::error::Error;
use crate::metrics::logic::TypeChecker;
use crate::runner::tool::args::DEFAULT_CACHE_SIM;

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Backend {
    #[default]
    Callgrind,
    Perf,
}

/// TOML numbers remain numbers; percentages belong exclusively in `soft_limits`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(untagged)]
pub(super) enum HardLimit {
    Int(u64),
    Float(f64),
}

/// Unit-less counters accept numbers; measurements with units need an explicit, stable scale.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(untagged)]
pub(super) enum PerfHardLimit {
    Count(HardLimit),
    WithUnit(UnitHardLimit),
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Callgrind {
    pub branch_sim: Option<bool>,
    pub cache_sim: Option<bool>,
    pub collect_bus: Option<bool>,
    pub d1: Option<String>,
    pub entry_point: Option<String>,
    #[serde(default)]
    pub hard_limits: BTreeMap<EventKind, HardLimit>,
    pub i1: Option<String>,
    pub ll: Option<String>,
    #[serde(default)]
    pub soft_limits: BTreeMap<EventKind, String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Perf {
    pub alpha: Option<f64>,
    pub events: Option<String>,
    #[serde(default)]
    pub hard_limits: BTreeMap<String, PerfHardLimit>,
    pub min_pcnt_running: Option<f64>,
    #[serde(default)]
    pub soft_limits: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct UnitHardLimit {
    unit: Unit,
    value: HardLimit,
}

impl Callgrind {
    pub fn inherit(mut self, defaults: &Self) -> Self {
        self.entry_point = self.entry_point.or_else(|| defaults.entry_point.clone());
        self.cache_sim = self.cache_sim.or(defaults.cache_sim);
        self.branch_sim = self.branch_sim.or(defaults.branch_sim);
        self.collect_bus = self.collect_bus.or(defaults.collect_bus);
        self.i1 = self.i1.or_else(|| defaults.i1.clone());
        self.d1 = self.d1.or_else(|| defaults.d1.clone());
        self.ll = self.ll.or_else(|| defaults.ll.clone());
        self.hard_limits = inherit_map(self.hard_limits, &defaults.hard_limits);
        self.soft_limits = inherit_map(self.soft_limits, &defaults.soft_limits);
        self
    }

    pub fn tool_spec(&self, source: &Path, scope: &str) -> Result<ToolSpec, Error> {
        for event in self.hard_limits.keys().chain(self.soft_limits.keys()) {
            self.validate_event(source, scope, *event)?;
        }
        let regression = CallgrindRegressionConfig {
            fail_fast: Some(false),
            hard_limits: self
                .hard_limits
                .iter()
                .map(|(event, limit)| ((*event).into(), (*limit).into()))
                .collect(),
            soft_limits: self
                .soft_limits
                .iter()
                .map(|(event, limit)| {
                    parse_percentage(
                        source,
                        &format!("{scope}.callgrind.soft_limits.{}", event.to_name()),
                        limit,
                    )
                    .map(|limit| ((*event).into(), limit))
                })
                .collect::<Result<_, _>>()?,
        };
        let mut args = Vec::new();
        for (flag, setting) in [
            ("--cache-sim", self.cache_sim),
            ("--branch-sim", self.branch_sim),
            ("--collect-bus", self.collect_bus),
        ] {
            if let Some(enabled) = setting {
                args.push(format!("{flag}={}", if enabled { "yes" } else { "no" }));
            }
        }
        for (flag, setting) in [("--I1", &self.i1), ("--D1", &self.d1), ("--LL", &self.ll)] {
            if let Some(geometry) = setting {
                args.push(format!("{flag}={geometry}"));
            }
        }
        let mut spec = ToolSpec::new(Tool::Callgrind);
        spec.entry_point = Some(
            self.entry_point
                .clone()
                .map_or(EntryPoint::None, EntryPoint::Custom),
        );
        spec.raw_tool_args = RawToolArgs::new(args);
        // Keep an explicit empty config for uncapped captures: no implicit relative Ir limit.
        spec.regression_config = Some(ToolRegressionConfig::Callgrind(regression));
        Ok(spec)
    }

    /// Validate fields before merging, so an override cannot hide an invalid default.
    pub fn validate(&self, source: &Path, scope: &str) -> Result<(), Error> {
        if let Some(entry_point) = &self.entry_point {
            validate_nonempty(
                source,
                &format!("{scope}.callgrind.entry_point"),
                entry_point,
            )?;
        }
        for (name, value) in [("i1", &self.i1), ("d1", &self.d1), ("ll", &self.ll)] {
            if let Some(value) = value {
                validate_cache(source, &format!("{scope}.callgrind.{name}"), value)?;
            }
        }
        for (event, limit) in &self.hard_limits {
            let field = format!("{scope}.callgrind.hard_limits.{}", event.to_name());
            limit.validate(source, &field)?;
            match (event.is_int(), limit) {
                (true, HardLimit::Int(value)) => {
                    if *event == EventKind::Ir && *value == 0 {
                        return Err(manifest_error(
                            source,
                            format!("{field} must be greater than zero"),
                        ));
                    }
                }
                (false, HardLimit::Float(_)) => {}
                (true, HardLimit::Float(_)) => {
                    return Err(manifest_error(
                        source,
                        format!("{field} requires an integer count, not a float"),
                    ));
                }
                (false, HardLimit::Int(_)) => {
                    return Err(manifest_error(
                        source,
                        format!("{field} requires a float rate, for example 5.0"),
                    ));
                }
            }
        }
        for (event, limit) in &self.soft_limits {
            parse_percentage(
                source,
                &format!("{scope}.callgrind.soft_limits.{}", event.to_name()),
                limit,
            )?;
        }
        Ok(())
    }

    fn validate_event(&self, source: &Path, scope: &str, event: EventKind) -> Result<(), Error> {
        let (enabled, required) = match event {
            EventKind::Ir => return Ok(()),
            EventKind::Bc | EventKind::Bcm | EventKind::Bi | EventKind::Bim => {
                (self.branch_sim.unwrap_or(false), "branch_sim = true")
            }
            EventKind::Ge => (self.collect_bus.unwrap_or(false), "collect_bus = true"),
            EventKind::Dr
            | EventKind::Dw
            | EventKind::I1mr
            | EventKind::D1mr
            | EventKind::D1mw
            | EventKind::ILmr
            | EventKind::DLmr
            | EventKind::DLmw
            | EventKind::L1hits
            | EventKind::LLhits
            | EventKind::RamHits
            | EventKind::TotalRW
            | EventKind::EstimatedCycles
            | EventKind::I1MissRate
            | EventKind::LLiMissRate
            | EventKind::D1MissRate
            | EventKind::LLdMissRate
            | EventKind::LLMissRate
            | EventKind::L1HitRate
            | EventKind::LLHitRate
            | EventKind::RamHitRate => (
                self.cache_sim.unwrap_or(DEFAULT_CACHE_SIM),
                "cache_sim = true",
            ),
            _ => {
                return Err(manifest_error(
                    source,
                    format!(
                        "{scope}.callgrind: event '{}' is not supported by the standalone \
                         simulation settings",
                        event.to_name()
                    ),
                ));
            }
        };
        if enabled {
            Ok(())
        } else {
            Err(manifest_error(
                source,
                format!(
                    "{scope}.callgrind: event '{}' requires {required}",
                    event.to_name()
                ),
            ))
        }
    }
}

impl HardLimit {
    fn validate(self, source: &Path, field: &str) -> Result<(), Error> {
        if let Self::Float(value) = self
            && (!value.is_finite() || value < 0.0)
        {
            return Err(manifest_error(
                source,
                format!("{field} must be a finite nonnegative number"),
            ));
        }
        Ok(())
    }
}

impl From<HardLimit> for Limit {
    fn from(value: HardLimit) -> Self {
        match value {
            HardLimit::Int(value) => Self::Int(value),
            HardLimit::Float(value) => Self::Float(value),
        }
    }
}

impl Perf {
    pub fn inherit(mut self, defaults: &Self) -> Self {
        self.events = self.events.or_else(|| defaults.events.clone());
        self.alpha = self.alpha.or(defaults.alpha);
        self.min_pcnt_running = self.min_pcnt_running.or(defaults.min_pcnt_running);
        self.hard_limits = inherit_map(self.hard_limits, &defaults.hard_limits);
        self.soft_limits = inherit_map(self.soft_limits, &defaults.soft_limits);
        self
    }

    pub fn tool_spec(&self, source: &Path, scope: &str) -> Result<ToolSpec, Error> {
        let mut spec = ToolSpec::new(Tool::Perf);
        // External binaries have no generated Rust perf-control callbacks. Measure the native
        // process directly; a Callgrind symbol boundary must never imply perf region scoping.
        spec.entry_point = Some(EntryPoint::None);
        spec.options = ToolSpecOptions::Perf(PerfSpec {
            alpha: self.alpha,
            events: self.events.clone().map(|events| vec![events]),
            min_pcnt_running: self.min_pcnt_running,
            record: Some(false),
            run_mode: Some(PerfRunMode::Direct),
            ..PerfSpec::default()
        });
        spec.regression_config = Some(ToolRegressionConfig::Perf(PerfRegressionConfig {
            alpha: self.alpha,
            fail_fast: Some(false),
            hard_limits: self
                .hard_limits
                .iter()
                .map(|(metric, limit)| {
                    let (unit, value) = limit.parts();
                    (metric.clone(), unit, value)
                })
                .collect(),
            soft_limits: self
                .soft_limits
                .iter()
                .map(|(metric, limit)| {
                    parse_percentage(source, &format!("{scope}.perf.soft_limits.{metric}"), limit)
                        .map(|limit| (metric.clone(), limit))
                })
                .collect::<Result<_, _>>()?,
        }));
        Ok(spec)
    }

    pub fn validate(&self, source: &Path, scope: &str) -> Result<(), Error> {
        if let Some(events) = &self.events {
            validate_nonempty(source, &format!("{scope}.perf.events"), events)?;
            if events.contains(['\n', '\r']) {
                return Err(manifest_error(
                    source,
                    format!("{scope}.perf.events must not contain line breaks"),
                ));
            }
        }
        if self
            .alpha
            .is_some_and(|alpha| !(0.0 < alpha && alpha < 1.0))
        {
            return Err(manifest_error(
                source,
                format!("{scope}.perf.alpha must be finite and strictly between 0 and 1"),
            ));
        }
        if self
            .min_pcnt_running
            .is_some_and(|value| !value.is_finite() || !(0.0..=100.0).contains(&value))
        {
            return Err(manifest_error(
                source,
                format!("{scope}.perf.min_pcnt_running must be finite and between 0 and 100"),
            ));
        }
        for name in self.hard_limits.keys().chain(self.soft_limits.keys()) {
            validate_nonempty(source, &format!("{scope}.perf metric name"), name)?;
            if name.trim() != name || name.contains(['*', '?', '[', ']', '\\', '\n', '\r']) {
                return Err(manifest_error(
                    source,
                    format!(
                        "{scope}.perf limit '{name}' must name an exact metric without wildcards, \
                         line breaks, or surrounding whitespace"
                    ),
                ));
            }
        }
        for (metric, limit) in &self.hard_limits {
            limit.validate(source, &format!("{scope}.perf.hard_limits.{metric}"))?;
        }
        for (metric, limit) in &self.soft_limits {
            parse_percentage(source, &format!("{scope}.perf.soft_limits.{metric}"), limit)?;
        }
        Ok(())
    }
}

impl PerfHardLimit {
    fn parts(&self) -> (Option<Unit>, Limit) {
        match self {
            Self::Count(value) => (None, (*value).into()),
            Self::WithUnit(UnitHardLimit { unit, value }) => (Some(unit.clone()), (*value).into()),
        }
    }

    fn validate(&self, source: &Path, field: &str) -> Result<(), Error> {
        match self {
            Self::Count(value) => value.validate(source, field),
            Self::WithUnit(UnitHardLimit { unit, value }) => {
                value.validate(source, field)?;
                validate_unit(source, field, unit)
            }
        }
    }
}

impl From<Backend> for Tool {
    fn from(value: Backend) -> Self {
        match value {
            Backend::Callgrind => Self::Callgrind,
            Backend::Perf => Self::Perf,
        }
    }
}

fn inherit_map<K: Clone + Ord, V: Clone>(
    values: BTreeMap<K, V>,
    defaults: &BTreeMap<K, V>,
) -> BTreeMap<K, V> {
    let mut inherited = defaults.clone();
    inherited.extend(values);
    inherited
}

fn parse_percentage(source: &Path, field: &str, value: &str) -> Result<f64, Error> {
    let percentage = value
        .trim()
        .strip_suffix('%')
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite());
    percentage.ok_or_else(|| {
        manifest_error(
            source,
            format!("{field} must be a finite percentage string, for example '3%'"),
        )
    })
}

fn validate_cache(source: &Path, field: &str, value: &str) -> Result<(), Error> {
    let invalid = || {
        manifest_error(
            source,
            format!(
                "{field} must be 'size,associativity,line_size' with positive integers, a \
                 power-of-two line size of at least 16 bytes, and a power-of-two number of sets"
            ),
        )
    };
    let parts: Vec<u64> = value
        .split(',')
        .map(str::parse::<u64>)
        .collect::<Result<_, _>>()
        .map_err(|_| invalid())?;
    let [size, associativity, line] = parts.as_slice() else {
        return Err(invalid());
    };
    let Some(set_bytes) = associativity.checked_mul(*line).filter(|size| *size > 0) else {
        return Err(invalid());
    };
    if *size <= *line
        || *size > i32::MAX as u64
        || *line < 16
        || !line.is_power_of_two()
        || size % set_bytes != 0
        || !(size / set_bytes).is_power_of_two()
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_unit(source: &Path, field: &str, unit: &Unit) -> Result<(), Error> {
    match unit {
        Unit::Unknown(value) => Err(manifest_error(
            source,
            format!(
                "{field} has an unknown unit '{value}'; use a recognized unit such as 'ns', 'ms', \
                 or 's'"
            ),
        )),
        Unit::Rate(numerator, denominator) => {
            validate_unit(source, field, numerator)?;
            validate_unit(source, field, denominator)
        }
        _ => Ok(()),
    }
}
