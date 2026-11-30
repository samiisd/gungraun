//! Read-only qualification of named references before starting standalone benchmarks.
//!
//! The native runner deliberately permits comparisons without an old dataset. Standalone guards
//! instead require every requested reference to be present and usable before any workload runs.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Result, anyhow};

use super::config::{GROUP_ID, Manifest};
use super::validate_profile;
use crate::api::{CommandKind, EntryPoint, PerfRunMode, Tool};
use crate::error::Error;
use crate::runner::callgrind::parser::parse_header;
use crate::runner::common::{BaselineKind, BaselineName, Config};
use crate::runner::format::OutputFormat;
use crate::runner::perf::records::PerfStatRecords;
use crate::runner::tool::config::{ToolConfigOptions, ToolConfigs};
use crate::runner::tool::parser::ParserOutput;
use crate::runner::tool::path::{ToolOutputPath, ToolOutputPathKind};
use crate::summary::model::{Profile, ProfileData};

/// Qualify all named references using the same parsers, aggregation and metric validation as a
/// fresh run. This function never creates, normalizes, or rewrites baseline files.
pub(super) fn validate(manifest: &Manifest, config: &Config, name: &BaselineName) -> Result<()> {
    let group_path = config.module_path.join(GROUP_ID);
    for group in &manifest.groups.groups {
        for benchmark in &group.binary_benchmarks {
            for bench in &benchmark.benches {
                let id = &bench.function_name;
                let invalid = |message: String| {
                    Error::ManifestError(
                        manifest.source.clone(),
                        format!("case '{id}', baseline '{name}': {message}"),
                    )
                };
                let CommandKind::Default(command) = &bench.command else {
                    return Err(invalid("expected a standalone command".into()).into());
                };
                let tools = ToolConfigs::new(
                    &mut OutputFormat::default(),
                    command.config.tool_specs.clone(),
                    &group_path.join(id),
                    None,
                    &config.meta,
                    manifest.tool,
                    &EntryPoint::None,
                    &command.config.valgrind_args,
                    &HashMap::default(),
                    Some(PerfRunMode::Direct),
                )
                .map_err(|error| invalid(error.to_string()))?;
                let output = ToolOutputPath::new(
                    ToolOutputPathKind::BaseOut(name.to_string()),
                    manifest.tool,
                    &BaselineKind::Name(name.clone()),
                    &config.meta.target_dir,
                    &group_path,
                    id,
                    false,
                )?;
                let analyzers = tools.analyzers(&manifest.root, &output);
                if analyzers.is_empty() {
                    return Err(invalid(
                        "the configured tool is unsupported on this target".into(),
                    )
                    .into());
                }
                let requirement = manifest
                    .requirements
                    .get(id)
                    .ok_or_else(|| invalid("missing measurement requirements".into()))?;

                for (parser, output, _, _, _) in analyzers {
                    // Unlike Parser::parse_with, propagate directory errors instead of treating
                    // them as an empty dataset. None of these path operations initializes it.
                    let paths = output.sanitized_paths().map_err(|error| {
                        invalid(format!("cannot read reference measurements: {error}"))
                    })?;
                    if paths.is_empty() {
                        return Err(invalid(
                            "missing reference measurements; capture this named baseline first"
                                .into(),
                        )
                        .into());
                    }
                    if output.tool == Tool::Perf {
                        // Perf's normal parser consumes adjustment files and rewrites raw sampled
                        // records. Saved references must already have passed that normalization.
                        validate_normalized_perf(&output, &tools)
                            .map_err(|error| invalid(error.to_string()))?;
                    }

                    let mut parsed = Vec::with_capacity(paths.len());
                    let mut identities = HashSet::new();
                    for path in paths {
                        if output.tool == Tool::Callgrind {
                            validate_callgrind_header(&path)
                                .map_err(|error| invalid(error.to_string()))?;
                        }
                        // parse_single is read-only for both supported tools. In particular, do
                        // not call perf's parse_with here: it may normalize data in place.
                        let result = parser
                            .parse_single(path)
                            .map_err(|error| invalid(error.to_string()))?;
                        let header = &result.header;
                        if !identities.insert((header.pid, header.part, header.thread)) {
                            return Err(invalid(
                                "duplicate reference process/part/thread result".into(),
                            )
                            .into());
                        }
                        parsed.push(result);
                    }
                    parsed.sort_by(ParserOutput::compare_target_ids);
                    let profile = Profile::new(output.tool, ProfileData::new(parsed, None));
                    // Treat the loaded reference as the current side for presence validation:
                    // all required metrics, including soft-limit metrics, must exist in it.
                    validate_profile(&profile, requirement, false).map_err(invalid)?;
                }
            }
        }
    }
    Ok(())
}

/// `SummaryParser` expects these mandatory execution headers after parsing. Reject malformed saved
/// files explicitly so the native parser's assumptions cannot turn a bad reference into a panic.
fn validate_callgrind_header(path: &Path) -> Result<()> {
    let properties = parse_header(&mut BufReader::new(File::open(path)?).lines())?;
    if properties.pid.is_none() || properties.cmd.as_deref().is_none_or(str::is_empty) {
        return Err(anyhow!(
            "reference '{}' requires nonempty cmd and pid headers",
            path.display()
        ));
    }
    Ok(())
}

fn validate_normalized_perf(output: &ToolOutputPath, tools: &ToolConfigs) -> Result<()> {
    let perf = tools
        .0
        .iter()
        .find_map(|tool| match &tool.options {
            ToolConfigOptions::Perf(perf) => Some(perf),
            _ => None,
        })
        .ok_or_else(|| anyhow!("missing perf configuration"))?;
    for paths in output.sanitized_paths_by_part()?.into_values() {
        for (path, modifier) in paths {
            if modifier.is_some() {
                return Err(anyhow!(
                    "reference '{}' contains unfinished perf adjustment data; recapture it",
                    path.display()
                ));
            }
            let records = PerfStatRecords::parse(&path)?;
            let (_, has_duplicates) =
                records.to_metrics(perf.min_pcnt_running, None, &perf.non_zero_metrics);
            if has_duplicates {
                return Err(anyhow!(
                    "reference '{}' contains unnormalized perf samples; recapture it",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::runner::args::CommandLineArgs;
    use crate::runner::common::ModulePath;
    use crate::runner::meta::Metadata;
    use crate::runner::standalone::config;

    fn callgrind(events: &str, counts: &str) -> String {
        format!(
            "# callgrind format\nversion: 1\npid: 1\ncmd: workload\nevents: {events}\nsummary: \
             {counts}\n"
        )
    }

    #[test]
    fn duplicate_reference_headers_fail_before_aggregation() {
        let (_dir, manifest, config, output) = fixture("");
        let contents = callgrind("Ir", "42");
        write_variant(&output, "p1", &contents);
        write_variant(&output, "p2", &contents);
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate reference"), "{error}");
    }

    #[test]
    fn existing_reference_is_read_without_changing_it() {
        let (_dir, manifest, config, output) = fixture("");
        let contents = callgrind("Ir", "42");
        write(&output, &contents);
        validate(&manifest, &config, &"main".parse().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(output.to_path()).unwrap(), contents);
    }

    fn fixture(extra: &str) -> (TempDir, Manifest, Config, ToolOutputPath) {
        fixture_for(Tool::Callgrind, extra)
    }

    fn fixture_for(tool: Tool, extra: &str) -> (TempDir, Manifest, Config, ToolOutputPath) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bench.toml");
        fs::write(
            &source,
            format!(
                "schema_version = 1\ntool = '{}'\n{extra}\n[[cases]]\nid = 'case'\nprogram = \
                 './workload'\n",
                tool.id(),
            ),
        )
        .unwrap();
        let manifest = config::load(&source, false).unwrap();
        let config = Config {
            bench_bin: source.clone(),
            bench_file: source,
            meta: Metadata::standalone(
                CommandLineArgs::standalone_defaults().unwrap(),
                manifest.root.clone(),
                manifest.output_dir.clone(),
            ),
            module_path: ModulePath::new(super::super::MODULE),
            package_dir: manifest.root.clone(),
        };
        let output = ToolOutputPath::new(
            ToolOutputPathKind::BaseOut("main".into()),
            tool,
            &BaselineKind::Name("main".parse().unwrap()),
            &config.meta.target_dir,
            &config.module_path.join(GROUP_ID),
            "case",
            false,
        )
        .unwrap();
        (dir, manifest, config, output)
    }

    #[test]
    fn missing_reference_fails_without_creating_output_directories() {
        let (_dir, manifest, config, output) = fixture("");
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("baseline 'main'"), "{error}");
        assert!(!output.dir.exists());
    }

    #[test]
    fn missing_soft_limit_metric_is_rejected_before_execution() {
        let (_dir, manifest, config, output) =
            fixture("[defaults.callgrind.soft_limits]\nEstimatedCycles = '3%'\n");
        write(&output, &callgrind("Ir", "42"));
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("EstimatedCycles"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn perf_adjustments_are_rejected_without_removing_reference_files() {
        let (_dir, manifest, config, output) = perf_fixture();
        let contents = perf_records();
        write(&output, &contents);
        write_variant(&output, "overhead", &contents);
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("unfinished perf adjustment"), "{error}");
        assert_eq!(output.sanitized_paths().unwrap().len(), 2);
    }

    #[cfg(target_os = "linux")]
    fn perf_fixture() -> (TempDir, Manifest, Config, ToolOutputPath) {
        fixture_for(
            Tool::Perf,
            "[defaults.perf]\nevents = \
             'instructions:u,cycles:u'\n[defaults.perf.soft_limits]\n'cycles:u' = '3%'\n",
        )
    }

    #[cfg(target_os = "linux")]
    fn perf_records() -> String {
        ["instructions:u", "cycles:u"]
            .map(|event| {
                serde_json::json!({
                    "event": event,
                    "counter-value": "100",
                    "unit": "",
                    "event-runtime": 1000,
                    "pcnt-running": 100.0,
                })
                .to_string()
                    + "\n"
            })
            .concat()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn perf_reference_is_read_without_rewriting_samples_or_logs() {
        let (_dir, manifest, config, output) = perf_fixture();
        let contents = perf_records();
        write(&output, &contents);
        let log = "Command: workload\nPid: 1\nPart: 1\n\n";
        write(&output.to_log_output(), log);
        validate(&manifest, &config, &"main".parse().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(output.to_path()).unwrap(), contents);
        assert_eq!(
            fs::read_to_string(output.to_log_output().to_path()).unwrap(),
            log
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn perf_reference_requires_its_execution_log() {
        let (_dir, manifest, config, output) = perf_fixture();
        let contents = perf_records();
        write(&output, &contents);
        assert!(validate(&manifest, &config, &"main".parse().unwrap()).is_err());
        assert_eq!(fs::read_to_string(output.to_path()).unwrap(), contents);
        assert!(!output.to_log_output().to_path().exists());
    }

    #[cfg(target_os = "linux")]
    #[rstest]
    #[case::absent(false)]
    #[case::unsupported(true)]
    fn perf_reference_requires_valid_soft_limit_metrics(#[case] unsupported: bool) {
        let (_dir, manifest, config, output) = perf_fixture();
        let mut records = perf_records()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if unsupported {
            let mut record: serde_json::Value = serde_json::from_str(&records[1]).unwrap();
            record["counter-value"] = "<not supported>".into();
            records[1] = record.to_string();
        } else {
            records.pop();
        }
        write(&output, &records.join("\n"));
        write(
            &output.to_log_output(),
            "Command: workload\nPid: 1\nPart: 1\n\n",
        );
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("cycles:u"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_perf_samples_are_rejected_without_normalizing_reference_files() {
        let (_dir, manifest, config, output) = perf_fixture();
        // Perf drops its first batch as warm-up, so three batches leave two samples to combine.
        let contents = perf_records().repeat(3);
        write(&output, &contents);
        write(
            &output.to_log_output(),
            "Command: workload\nPid: 1\nPart: 1\n\n",
        );
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("unnormalized perf samples"), "{error}");
        assert_eq!(fs::read_to_string(output.to_path()).unwrap(), contents);
    }

    #[rstest]
    #[case::malformed("broken reference\n", "events")]
    #[case::missing_headers("events: Ir\nsummary: 42\n", "cmd and pid")]
    #[case::no_totals("pid: 1\ncmd: workload\nevents: Ir\n", "No summary or totals")]
    #[case::zero("pid: 1\ncmd: workload\nevents: Ir\nsummary: 0\n", "Ir")]
    fn unusable_reference_fails(#[case] contents: &str, #[case] expected: &str) {
        let (_dir, manifest, config, output) = fixture("");
        write(&output, contents);
        let error = validate(&manifest, &config, &"main".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!(fs::read_to_string(output.to_path()).unwrap(), contents);
    }

    fn write(output: &ToolOutputPath, contents: &str) {
        fs::create_dir_all(&output.dir).unwrap();
        fs::write(output.to_path(), contents).unwrap();
    }

    fn write_variant(output: &ToolOutputPath, modifier: &str, contents: &str) {
        fs::create_dir_all(&output.dir).unwrap();
        fs::write(
            output.dir.join(format!(
                "{}.{modifier}.{}",
                output.prefix(),
                output.extension()
            )),
            contents,
        )
        .unwrap();
    }

    #[test]
    fn zero_cache_misses_are_valid_reference_data() {
        let (_dir, manifest, config, output) =
            fixture("[defaults.callgrind.hard_limits]\nRamHits = 0\n");
        write(
            &output,
            &callgrind(
                "Ir Dr Dw I1mr D1mr D1mw ILmr DLmr DLmw",
                "42 4 2 0 0 0 0 0 0",
            ),
        );
        validate(&manifest, &config, &"main".parse().unwrap()).unwrap();
    }
}
