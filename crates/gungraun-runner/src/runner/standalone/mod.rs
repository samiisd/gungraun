//! Public standalone commands, translated into the existing binary benchmark runner.
//!
//! Only this front end requires complete, explicitly configured limits. Rust harness invocations
//! keep their existing configuration and execution semantics.

mod baseline;
mod config;

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use self::config::{GROUP_ID, Manifest};
use super::args::CommandLineArgs;
use super::bin_bench;
use super::common::{BaselineKind, BaselineName, BenchmarkSummaries, Config, ModulePath};
use super::format::{OutputFormatKind, print_standalone_status};
use super::meta::Metadata;
use super::tool::path::{ToolOutputPath, ToolOutputPathKind};
use crate::api::{CommandKind, EventKind, Tool, ToolRegressionConfig};
use crate::error::Error;
use crate::metrics::logic::TypeChecker;
use crate::metrics::model::{Metric, MetricResults};
use crate::summary::model::{BenchmarkKind, Profile, ToolMetricResults};
use crate::summary::output::{SummaryFormat, SummaryOutput};
use crate::units::Unit;

const MODULE: &str = "standalone";

#[derive(Debug, Subcommand)]
enum Command {
    /// Capture current measurements, optionally saving an explicitly named reference.
    Run(RunOptions),
    /// Enforce the configured limits for every declared case using fresh measurements.
    Check(Options),
}

/// The intentionally small standalone interface; the private harness CLI is not flattened here.
#[derive(Debug, Parser)]
#[command(
    name = "gungraun-runner",
    version,
    about = "Run external binary benchmarks from a versioned TOML configuration",
    after_help = "Exit codes: 0 success, 1 execution/configuration/measurement error, 2 invalid \
                  CLI, 3 exceeded regression limit. Only 'check' reports an enforced guard pass."
)]
pub(super) struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Options {
    /// Allow ASLR, for example when a container forbids disabling it.
    #[arg(long)]
    allow_aslr: bool,
    /// Compare fresh measurements with an existing named reference. Never creates a reference.
    #[arg(long, value_name = "NAME", value_parser = parse_baseline_name)]
    baseline: Option<BaselineName>,
    /// Versioned TOML manifest. Its directory anchors program, cwd and output paths.
    #[arg(long, value_name = "PATH")]
    config: PathBuf,
    /// Override the manifest output directory (relative to the manifest's directory).
    #[arg(long, value_name = "PATH")]
    output_dir: Option<PathBuf>,
    /// Native terminal report format. A native summary.json is always retained per measured case.
    #[arg(long, value_enum, default_value = "default")]
    output_format: OutputFormatKind,
    /// Perf executable path (relative to the invocation's current directory).
    #[arg(long, value_name = "PATH")]
    perf_bin: Option<PathBuf>,
    /// Valgrind executable path (relative to the invocation's current directory).
    #[arg(long, value_name = "PATH")]
    valgrind_bin: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunOptions {
    #[command(flatten)]
    options: Options,
    /// Explicitly capture or replace a named reference. Percentage comparisons are not applied.
    #[arg(long, value_name = "NAME", value_parser = parse_baseline_name, conflicts_with = "baseline")]
    save_baseline: Option<BaselineName>,
}

impl Cli {
    pub(super) fn run(self) -> Result<()> {
        let (options, strict, save_baseline) = match self.command {
            Command::Run(options) => (options.options, false, options.save_baseline),
            Command::Check(options) => (options, true, None),
        };
        let mut manifest = config::load(&options.config, strict)?;
        if manifest.tool == Tool::Perf && !cfg!(target_os = "linux") {
            return Err(Error::ManifestError(
                manifest.source.clone(),
                "the standalone perf backend requires Linux".into(),
            )
            .into());
        }
        if manifest.requirements.values().any(has_soft_limits)
            && options.baseline.is_none()
            && save_baseline.is_none()
        {
            return Err(Error::ManifestError(
                manifest.source.clone(),
                "percentage limits require --baseline NAME for a fresh comparison, or run \
                 --save-baseline NAME for an explicit reference capture"
                    .into(),
            )
            .into());
        }
        let require_baseline = options.baseline.is_some();
        // Saving a reference is explicit, not an implicit comparison against an older capture.
        // Keep all requirements for presence validation, but enforce only absolute caps while
        // saving.
        if save_baseline.is_some() {
            for bench in &mut manifest.groups.groups[0].binary_benchmarks[0].benches {
                if let CommandKind::Default(command) = &mut bench.command {
                    for spec in &mut command.config.tool_specs.0 {
                        match &mut spec.regression_config {
                            Some(ToolRegressionConfig::Callgrind(config)) => {
                                config.soft_limits.clear();
                            }
                            Some(ToolRegressionConfig::Perf(config)) => config.soft_limits.clear(),
                            _ => {}
                        }
                    }
                }
            }
        }
        if options
            .output_dir
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(Error::ManifestError(
                manifest.source,
                "--output-dir must not be empty".into(),
            )
            .into());
        }
        let output_dir = options.output_dir.map_or_else(
            || manifest.output_dir.clone(),
            |path| manifest.root.join(path),
        );

        let mut args = CommandLineArgs::standalone_defaults()?;
        args.allow_aslr = Some(options.allow_aslr);
        args.output_format = options.output_format;
        args.baseline.clone_from(&options.baseline);
        args.save_baseline = save_baseline;
        args.save_summary = Some(SummaryFormat::PrettyJson);
        args.perf_bin = options
            .perf_bin
            .map(std::path::absolute)
            .transpose()
            .context("Cannot resolve --perf-bin")?;
        args.valgrind_bin = options
            .valgrind_bin
            .map(std::path::absolute)
            .transpose()
            .context("Cannot resolve --valgrind-bin")?;

        let module_path = ModulePath::new(MODULE);
        let config = Config {
            // No setup/teardown callbacks exist in this schema, so the harness path is never
            // executed. Native summaries obtain benchmark_exe from each actual Command.
            bench_bin: manifest.source.clone(),
            bench_file: manifest.source.clone(),
            meta: Metadata::standalone(args, manifest.root.clone(), output_dir),
            module_path,
            package_dir: manifest.root.clone(),
        };

        // Validate references before cleanup or execution. The native baseline runner otherwise
        // creates missing references automatically, which cannot satisfy a strict comparison.
        if let Some(name) = &options.baseline {
            baseline::validate(&manifest, &config, name)?;
        }
        // An interrupted/failed run must not leave a previous summary advertised as current.
        // Historical data can only supply the comparison side, never the current measurement.
        clear_summaries(&manifest, &config)?;
        print_standalone_status(strict, false, manifest.case_ids.len(), &manifest.uncapped);

        let summaries = bin_bench::run(manifest.groups, config)?;
        validate_results(
            &manifest.source,
            &manifest.case_ids,
            &manifest.requirements,
            require_baseline,
            &summaries,
        )?;
        summaries.print(false, options.output_format);
        if summaries.is_regressed() {
            return Err(Error::RegressionError(false).into());
        }
        print_standalone_status(strict, true, manifest.case_ids.len(), &manifest.uncapped);
        Ok(())
    }
}

fn clear_summaries(manifest: &Manifest, config: &Config) -> Result<()> {
    for case in &manifest.case_ids {
        let output = ToolOutputPath::new(
            ToolOutputPathKind::Out,
            manifest.tool,
            &BaselineKind::Old,
            &config.meta.target_dir,
            &config.module_path.join(GROUP_ID),
            case,
            false,
        )?;
        match std::fs::remove_file(SummaryOutput::path(&output.dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Cannot remove previous benchmark summary"),
        }
    }
    Ok(())
}

fn has_soft_limits(requirement: &ToolRegressionConfig) -> bool {
    match requirement {
        ToolRegressionConfig::Callgrind(config) => !config.soft_limits.is_empty(),
        ToolRegressionConfig::Perf(config) => !config.soft_limits.is_empty(),
        _ => false,
    }
}

fn parse_baseline_name(value: &str) -> Result<BaselineName, String> {
    if value.is_empty() {
        return Err("a baseline name must not be empty".into());
    }
    value.parse()
}

fn valid_metric(metric: Metric) -> bool {
    match metric {
        Metric::Int(_) => true,
        Metric::Float(value) => value.is_finite() && value >= 0.0,
    }
}

fn validate_callgrind_metrics(
    metrics: &MetricResults,
    config: &super::callgrind::regression::CallgrindRegressionConfig,
    require_baseline: bool,
) -> Result<(), String> {
    for (kind, needs_old) in std::iter::once((&EventKind::Ir, false))
        .chain(config.hard_limits.iter().map(|(kind, _)| (kind, false)))
        .chain(
            config
                .soft_limits
                .iter()
                .map(|(kind, _)| (kind, require_baseline)),
        )
    {
        let result = metrics
            .0
            .get(kind)
            .ok_or_else(|| format!("missing required Callgrind metric '{kind:?}'"))?;
        let current = result
            .values
            .as_ref()
            .left()
            .ok_or_else(|| format!("missing current Callgrind metric '{kind:?}'"))?;
        if !kind.verify_metric(*current) || !valid_metric(*current) {
            return Err(format!("invalid current Callgrind metric '{kind:?}'"));
        }
        if needs_old {
            let old = result
                .values
                .as_ref()
                .right()
                .ok_or_else(|| format!("missing baseline Callgrind metric '{kind:?}'"))?;
            if !kind.verify_metric(*old) || !valid_metric(*old) {
                return Err(format!("invalid baseline Callgrind metric '{kind:?}'"));
            }
        }
    }
    Ok(())
}

fn validate_perf_unit(
    name: &str,
    measured: Option<&Unit>,
    configured: Option<&Unit>,
) -> Result<(), String> {
    match (measured, configured) {
        (None, None) => Ok(()),
        (Some(measured), Some(configured))
            if measured.scale_factor_metric(configured).is_some() =>
        {
            Ok(())
        }
        (Some(_), None) => Err(format!(
            "perf hard limit '{name}' requires an explicit unit; use {{ value = ..., unit = '...' \
             }}"
        )),
        _ => Err(format!("incompatible unit for perf hard limit '{name}'")),
    }
}

/// Require every declared limit to have valid data. Native regression checking intentionally
/// ignores absent metrics, so the strict frontend must enforce completeness separately.
fn validate_profile(
    profile: &Profile,
    requirement: &ToolRegressionConfig,
    require_baseline: bool,
) -> Result<(), String> {
    let mut current_parts = HashSet::new();
    for part in &profile.data.parts {
        if let Some(run) = part.tool_run.as_ref().left()
            && !current_parts.insert((run.pid, run.part, run.thread))
        {
            return Err("duplicate current process/part/thread result".into());
        }
    }
    if current_parts.is_empty() {
        return Err(
            "missing current profile parts; historical results cannot satisfy a run".into(),
        );
    }
    match (profile.tool, requirement, &profile.data.total.metrics) {
        (
            Tool::Callgrind,
            ToolRegressionConfig::Callgrind(config),
            ToolMetricResults::Callgrind(metrics),
        ) => {
            match metrics
                .0
                .get(&EventKind::Ir)
                .and_then(|result| result.values.as_ref().left())
            {
                Some(Metric::Int(count)) if *count > 0 => {}
                _ => {
                    return Err(
                        "missing or zero current Ir; check that the entry point was executed"
                            .into(),
                    );
                }
            }
            let config =
                super::callgrind::regression::CallgrindRegressionConfig::try_from(config.clone())?;
            validate_callgrind_metrics(metrics, &config, require_baseline)?;
            for part in &profile.data.parts {
                if part.tool_run.has_left() {
                    let ToolMetricResults::Callgrind(metrics) = &part.metrics else {
                        return Err("missing current Callgrind part metrics".into());
                    };
                    validate_callgrind_metrics(metrics, &config, false)?;
                }
            }
        }
        (Tool::Perf, ToolRegressionConfig::Perf(config), _) => {
            // Perf keeps statistical values on parts; it has no synthetic aggregate total.
            for part in &profile.data.parts {
                if !part.tool_run.has_left() {
                    continue;
                }
                let ToolMetricResults::Perf(metrics) = &part.metrics else {
                    return Err("missing current perf part metrics".into());
                };
                if !metrics.0.values().any(|result| {
                    result
                        .values
                        .as_ref()
                        .left()
                        .is_some_and(|m| valid_metric(m.value))
                }) {
                    return Err("missing valid current perf measurements".into());
                }
                for (name, hard_unit, needs_old) in config
                    .hard_limits
                    .iter()
                    .map(|(name, unit, _)| (name, Some(unit), false))
                    .chain(
                        config
                            .soft_limits
                            .iter()
                            .map(|(name, _)| (name, None, require_baseline)),
                    )
                {
                    let mut matched = false;
                    for (kind, result) in &metrics.0 {
                        if !super::perf::pattern::matches(name, &kind.0) {
                            continue;
                        }
                        matched = true;
                        let current = result
                            .values
                            .as_ref()
                            .left()
                            .ok_or_else(|| format!("missing current perf metric '{name}'"))?;
                        if !valid_metric(current.value) {
                            return Err(format!("invalid current perf metric '{name}'"));
                        }
                        if let Some(limit_unit) = hard_unit {
                            validate_perf_unit(name, current.unit.as_ref(), limit_unit.as_ref())?;
                        }
                        if needs_old {
                            let old =
                                result.values.as_ref().right().ok_or_else(|| {
                                    format!("missing baseline perf metric '{name}'")
                                })?;
                            if !valid_metric(old.value) || current.unit != old.unit {
                                return Err(format!(
                                    "invalid or incompatible baseline perf metric '{name}'"
                                ));
                            }
                        }
                    }
                    if !matched {
                        return Err(format!("missing required perf metric '{name}'"));
                    }
                }
            }
        }
        _ => {
            return Err("profile tool or metric type does not match the configured backend".into());
        }
    }
    Ok(())
}

/// Validate identity, completeness and current measurements without evaluating limits a second
/// time. Limit comparison remains exclusively in the native runner's regression machinery.
fn validate_results(
    source: &Path,
    expected: &[String],
    requirements: &BTreeMap<String, ToolRegressionConfig>,
    require_baseline: bool,
    summaries: &BenchmarkSummaries,
) -> Result<()> {
    let invalid = |message: String| Error::ManifestError(source.to_owned(), message);
    if expected.is_empty() || summaries.num_filtered != 0 {
        return Err(invalid(
            "all declared cases must be measured; filtering is unsupported".into(),
        )
        .into());
    }
    let required: HashSet<&str> = expected.iter().map(String::as_str).collect();
    if required.len() != expected.len() {
        return Err(invalid("duplicate required case IDs".into()).into());
    }
    let mut measured = HashSet::new();
    for summary in &summaries.summaries {
        let id = summary.function_name.as_str();
        if !required.contains(id)
            || summary.kind != BenchmarkKind::BinaryBenchmark
            || summary.group != GROUP_ID
            || summary.id.is_some()
            || summary.module_path != format!("{MODULE}::{GROUP_ID}::{id}")
        {
            return Err(invalid(format!("unexpected result identity for case '{id}'")).into());
        }
        if !measured.insert(id) {
            return Err(invalid(format!("duplicate result for case '{id}'")).into());
        }
        let [profile] = summary.profiles.0.as_slice() else {
            return Err(
                invalid(format!("case '{id}' requires exactly one current profile")).into(),
            );
        };
        let requirement = requirements.get(id).ok_or_else(|| {
            invalid(format!(
                "case '{id}' is missing its measurement requirements"
            ))
        })?;
        validate_profile(profile, requirement, require_baseline)
            .map_err(|message| invalid(format!("case '{id}': {message}")))?;
    }
    let missing: Vec<&str> = expected
        .iter()
        .map(String::as_str)
        .filter(|id| !measured.contains(id))
        .collect();
    if !missing.is_empty() {
        return Err(invalid(format!(
            "missing current results for cases: {}",
            missing.join(", ")
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use either_or_both::EitherOrBoth;
    use indexmap::IndexMap;
    use rstest::rstest;

    use super::*;
    use crate::api::{CallgrindRegressionConfig, Limit, PerfMetric, PerfRegressionConfig};
    use crate::metrics::model::{MetricResult, MetricResults, PerfStats, StatisticalMetric};
    use crate::summary::model::{
        BenchmarkSummary, ProfileData, ProfilePart, ProfileTotal, ToolRun,
    };

    #[test]
    fn baseline_cli_cannot_replay_or_save_during_a_check() {
        for args in [
            vec![
                "runner",
                "check",
                "--config",
                "guard.toml",
                "--load-baseline",
                "ref",
            ],
            vec![
                "runner",
                "check",
                "--config",
                "guard.toml",
                "--save-baseline",
                "ref",
            ],
            vec!["runner", "run", "--config", "guard.toml", "--baseline", ""],
            vec![
                "runner",
                "run",
                "--config",
                "guard.toml",
                "--save-baseline",
                "",
            ],
            vec![
                "runner",
                "run",
                "--config",
                "guard.toml",
                "--baseline",
                "ref",
                "--save-baseline",
                "other",
            ],
        ] {
            Cli::try_parse_from(args).unwrap_err();
        }
        Cli::try_parse_from([
            "runner",
            "run",
            "--config",
            "guard.toml",
            "--save-baseline",
            "ref",
        ])
        .unwrap();
        Cli::try_parse_from([
            "runner",
            "check",
            "--config",
            "guard.toml",
            "--baseline",
            "ref",
        ])
        .unwrap();
    }

    #[test]
    fn complete_current_results_pass() {
        let summaries = BenchmarkSummaries {
            summaries: vec![summary("Quote.Single.Owner"), summary("Pending.Quiet.Tick")],
            ..BenchmarkSummaries::default()
        };
        validate_results(
            Path::new("perf.toml"),
            &["Quote.Single.Owner".into(), "Pending.Quiet.Tick".into()],
            &requirements(&["Quote.Single.Owner", "Pending.Quiet.Tick"]),
            false,
            &summaries,
        )
        .unwrap();
    }

    #[test]
    fn duplicate_current_parts_fail_but_distinct_threads_pass() {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        profile.data.parts.push(profile.data.parts[0].clone());
        assert!(validate_profile(profile, &requirement(), false).is_err());
        profile.data.parts[1]
            .tool_run
            .as_mut()
            .left()
            .unwrap()
            .thread = Some(2);
        validate_profile(profile, &requirement(), false).unwrap();
    }

    #[rstest]
    #[case::missing(vec![], 0)]
    #[case::duplicate(vec!["case", "case"], 0)]
    #[case::unexpected(vec!["other"], 0)]
    #[case::filtered(vec!["case"], 1)]
    fn incomplete_results_fail(#[case] ids: Vec<&str>, #[case] num_filtered: usize) {
        let summaries = BenchmarkSummaries {
            summaries: ids.into_iter().map(summary).collect(),
            num_filtered,
            ..BenchmarkSummaries::default()
        };
        assert!(
            validate_results(
                Path::new("perf.toml"),
                &["case".into()],
                &requirements(&["case"]),
                false,
                &summaries
            )
            .is_err()
        );
    }

    #[rstest]
    #[case::zero(Some(EitherOrBoth::Left(Metric::Int(0))))]
    #[case::old_only(Some(EitherOrBoth::Right(Metric::Int(42))))]
    #[case::float(Some(EitherOrBoth::Left(Metric::Float(42.0))))]
    #[case::missing(None)]
    fn invalid_current_ir_fails(#[case] values: Option<EitherOrBoth<Metric>>) {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        let ToolMetricResults::Callgrind(metrics) = &mut profile.data.total.metrics else {
            unreachable!()
        };
        metrics.0.clear();
        if let Some(values) = values {
            metrics.0.insert(
                EventKind::Ir,
                MetricResult {
                    change: None,
                    values,
                },
            );
        }
        assert!(validate_profile(profile, &requirement(), false).is_err());
    }

    #[test]
    fn native_time_limits_require_compatible_explicit_units() {
        validate_perf_unit("cycles", None, None).unwrap();
        validate_perf_unit(
            "task-clock",
            Some(&Unit::Microseconds),
            Some(&Unit::Milliseconds),
        )
        .unwrap();
        assert!(validate_perf_unit("task-clock", Some(&Unit::Microseconds), None).is_err());
        assert!(
            validate_perf_unit("task-clock", Some(&Unit::Microseconds), Some(&Unit::Bytes))
                .is_err()
        );
        assert!(validate_perf_unit("cycles", None, Some(&Unit::Milliseconds)).is_err());
    }

    #[test]
    fn only_old_parts_cannot_supply_current_measurement() {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        let run = profile.data.parts[0]
            .tool_run
            .as_ref()
            .left()
            .unwrap()
            .clone();
        profile.data.parts[0].tool_run = EitherOrBoth::Right(run);
        assert!(validate_profile(profile, &requirement(), false).is_err());
    }

    #[test]
    fn percentage_guards_require_old_values_except_during_reference_capture() {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        let requirement = ToolRegressionConfig::Callgrind(CallgrindRegressionConfig {
            soft_limits: vec![(EventKind::Ir.into(), 3.0)],
            ..CallgrindRegressionConfig::default()
        });
        validate_profile(profile, &requirement, false).unwrap();
        assert!(
            validate_profile(profile, &requirement, true)
                .unwrap_err()
                .contains("missing baseline")
        );
        let ToolMetricResults::Callgrind(metrics) = &mut profile.data.total.metrics else {
            unreachable!()
        };
        metrics.0.get_mut(&EventKind::Ir).unwrap().values =
            EitherOrBoth::Both(Metric::Int(42), Metric::Int(40));
        validate_profile(profile, &requirement, true).unwrap();
    }

    #[test]
    fn perf_requires_finite_current_values_for_every_configured_metric() {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        profile.tool = Tool::Perf;
        profile.data.total.metrics = ToolMetricResults::None;
        let requirement = ToolRegressionConfig::Perf(PerfRegressionConfig {
            hard_limits: vec![("cycles:u".into(), None, Limit::Int(100))],
            soft_limits: vec![("cache-misses".into(), 5.0)],
            ..PerfRegressionConfig::default()
        });
        let metric = |value| StatisticalMetric {
            value,
            unit: None,
            stats: PerfStats::default(),
        };
        profile.data.parts[0].metrics = ToolMetricResults::Perf(MetricResults(IndexMap::from([
            (
                PerfMetric("cycles/u".into()),
                MetricResult {
                    change: None,
                    values: EitherOrBoth::Left(metric(Metric::Int(50))),
                },
            ),
            (
                PerfMetric("cache-misses".into()),
                MetricResult {
                    change: None,
                    values: EitherOrBoth::Left(metric(Metric::Int(0))),
                },
            ),
        ])));
        validate_profile(profile, &requirement, false).unwrap();
        assert!(
            validate_profile(profile, &requirement, true)
                .unwrap_err()
                .contains("missing baseline")
        );
        let ToolMetricResults::Perf(metrics) = &mut profile.data.parts[0].metrics else {
            unreachable!()
        };
        metrics
            .0
            .get_mut(&PerfMetric("cache-misses".into()))
            .unwrap()
            .values = EitherOrBoth::Left(metric(Metric::Float(f64::NAN)));
        assert!(
            validate_profile(profile, &requirement, false)
                .unwrap_err()
                .contains("invalid current")
        );
        let ToolMetricResults::Perf(metrics) = &mut profile.data.parts[0].metrics else {
            unreachable!()
        };
        metrics.0.swap_remove(&PerfMetric("cache-misses".into()));
        assert!(
            validate_profile(profile, &requirement, false)
                .unwrap_err()
                .contains("missing required")
        );
    }

    #[test]
    fn required_metrics_cannot_be_missing_or_historical_but_can_be_zero() {
        let mut summary = summary("case");
        let profile = &mut summary.profiles.0[0];
        let requirement = ToolRegressionConfig::Callgrind(CallgrindRegressionConfig {
            hard_limits: vec![(EventKind::RamHits.into(), Limit::Int(0))],
            ..CallgrindRegressionConfig::default()
        });
        assert!(
            validate_profile(profile, &requirement, false)
                .unwrap_err()
                .contains("RamHits")
        );
        for metrics in std::iter::once(&mut profile.data.total.metrics)
            .chain(profile.data.parts.iter_mut().map(|part| &mut part.metrics))
        {
            let ToolMetricResults::Callgrind(metrics) = metrics else {
                unreachable!()
            };
            metrics.0.insert(
                EventKind::RamHits,
                MetricResult {
                    values: EitherOrBoth::Left(Metric::Int(0)),
                    change: None,
                },
            );
        }
        validate_profile(profile, &requirement, false).unwrap();
        let ToolMetricResults::Callgrind(metrics) = &mut profile.data.total.metrics else {
            unreachable!()
        };
        metrics.0.get_mut(&EventKind::RamHits).unwrap().values =
            EitherOrBoth::Right(Metric::Int(0));
        assert!(
            validate_profile(profile, &requirement, false)
                .unwrap_err()
                .contains("missing current")
        );
    }

    fn requirement() -> ToolRegressionConfig {
        ToolRegressionConfig::Callgrind(CallgrindRegressionConfig {
            hard_limits: vec![(EventKind::Ir.into(), Limit::Int(100))],
            ..CallgrindRegressionConfig::default()
        })
    }

    fn requirements(ids: &[&str]) -> BTreeMap<String, ToolRegressionConfig> {
        ids.iter().map(|id| ((*id).into(), requirement())).collect()
    }

    fn summary(id: &str) -> BenchmarkSummary {
        let mut summary = BenchmarkSummary::new(
            BenchmarkKind::BinaryBenchmark,
            "/project".into(),
            "/project".into(),
            "perf.toml".into(),
            "workload".into(),
            &ModulePath::new(&format!("{MODULE}::{GROUP_ID}::{id}")),
            id,
            GROUP_ID,
            None,
            None,
            "target/gungraun".into(),
            (None, None),
        );
        let metrics = ToolMetricResults::Callgrind(MetricResults(IndexMap::from([(
            EventKind::Ir,
            MetricResult {
                change: None,
                values: EitherOrBoth::Left(Metric::Int(42)),
            },
        )])));
        summary.profiles.0.push(Profile::new(
            Tool::Callgrind,
            ProfileData {
                parts: vec![ProfilePart {
                    metrics: metrics.clone(),
                    tool_run: EitherOrBoth::Left(ToolRun {
                        command: "workload".into(),
                        output: None,
                        parent_pid: None,
                        part: Some(1),
                        pid: 1,
                        thread: Some(1),
                    }),
                }],
                total: ProfileTotal {
                    metrics,
                    regressions: Vec::new(),
                },
            },
        ));
        summary
    }
}
