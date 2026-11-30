//! Versioned user-facing configuration for standalone binary benchmarks.
//!
//! The TOML schema deliberately does not deserialize the private harness protocol. Its small
//! configuration model is validated and then translated to the same binary benchmark types.

// spell-checker: ignore nprogramm programm

mod tool;

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use self::tool::{Backend, Callgrind, Perf};
use crate::api::{
    BinaryBenchmark, BinaryBenchmarkBench, BinaryBenchmarkConfig, BinaryBenchmarkGroup,
    BinaryBenchmarkGroups, Command, CommandKind, ExitWith, Sandbox, Tool, ToolRegressionConfig,
    ToolSpecs,
};
use crate::error::Error;

pub(super) const GROUP_ID: &str = "cases";

/// A case duplicates the settings fields to reject unknown keys at every table level. Combining
/// `serde(flatten)` and `deny_unknown_fields` would not provide that guarantee.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    args: Option<Vec<String>>,
    #[serde(default)]
    callgrind: Callgrind,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    expected_exit: Option<i32>,
    id: String,
    #[serde(default)]
    perf: Perf,
    program: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    cases: Vec<Case>,
    #[serde(default)]
    defaults: Settings,
    output_dir: Option<String>,
    schema_version: u32,
    #[serde(default)]
    tool: Backend,
}

/// Validated standalone configuration and its equivalent runner input.
#[derive(Debug)]
pub(super) struct Manifest {
    pub case_ids: Vec<String>,
    pub groups: BinaryBenchmarkGroups,
    pub output_dir: PathBuf,
    pub requirements: BTreeMap<String, ToolRegressionConfig>,
    pub root: PathBuf,
    pub source: PathBuf,
    pub tool: Tool,
    pub uncapped: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    args: Option<Vec<String>>,
    #[serde(default)]
    callgrind: Callgrind,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    expected_exit: Option<i32>,
    #[serde(default)]
    perf: Perf,
    program: Option<String>,
}

impl Case {
    fn into_settings(self) -> (String, Settings) {
        (
            self.id,
            Settings {
                args: self.args,
                callgrind: self.callgrind,
                cwd: self.cwd,
                env: self.env,
                expected_exit: self.expected_exit,
                perf: self.perf,
                program: self.program,
            },
        )
    }
}

impl Settings {
    fn inherit(mut self, defaults: &Self) -> Self {
        self.program = self.program.or_else(|| defaults.program.clone());
        self.args = self.args.or_else(|| defaults.args.clone());
        self.cwd = self.cwd.or_else(|| defaults.cwd.clone());
        self.expected_exit = self.expected_exit.or(defaults.expected_exit);

        let mut env = defaults.env.clone();
        env.extend(self.env);
        self.env = env;

        // Merge every nested field, including each metric's limit, independently.
        self.callgrind = self.callgrind.inherit(&defaults.callgrind);
        self.perf = self.perf.inherit(&defaults.perf);
        self
    }

    fn validate(&self, source: &Path, scope: &str, tool: Tool) -> Result<(), Error> {
        for (name, value) in [
            ("program", self.program.as_deref()),
            ("cwd", self.cwd.as_deref()),
        ] {
            if let Some(value) = value {
                validate_nonempty(source, &format!("{scope}.{name}"), value)?;
            }
        }
        if self
            .expected_exit
            .is_some_and(|value| !(0..=255).contains(&value))
        {
            return Err(manifest_error(
                source,
                format!("{scope}.expected_exit must be an integer between 0 and 255"),
            ));
        }
        match tool {
            Tool::Callgrind if self.perf != Perf::default() => {
                return Err(manifest_error(
                    source,
                    format!(
                        "{scope}.perf requires tool = 'perf'; inactive tool settings are not \
                         ignored"
                    ),
                ));
            }
            Tool::Perf if self.callgrind != Callgrind::default() => {
                return Err(manifest_error(
                    source,
                    format!(
                        "{scope}.callgrind requires tool = 'callgrind'; perf cannot use a \
                         Callgrind entry point"
                    ),
                ));
            }
            _ => {}
        }
        self.callgrind.validate(source, scope)?;
        self.perf.validate(source, scope)?;
        for arg in self.args.iter().flatten() {
            if arg.contains('\0') {
                return Err(manifest_error(
                    source,
                    format!("{scope}.args must not contain NUL bytes"),
                ));
            }
        }
        for (key, value) in &self.env {
            if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
                return Err(manifest_error(
                    source,
                    format!(
                        "{scope}.env has an invalid environment entry: keys must be nonempty and \
                         contain neither '=' nor NUL; values must not contain NUL"
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Read a manifest, check all declared cases, and build the existing binary benchmark model.
///
/// Explicit paths are resolved relative to the configuration file, independently of the case's
/// working directory. Bare program names use the case's declared PATH, or the invocation's PATH.
/// Relative PATH entries are resolved relative to the configuration file as well.
pub(super) fn load(path: &Path, strict: bool) -> Result<Manifest, Error> {
    let source = fs::canonicalize(path)
        .map_err(|error| manifest_error(path, format!("cannot resolve configuration: {error}")))?;
    let root = source
        .parent()
        .ok_or_else(|| manifest_error(&source, "configuration has no parent directory"))?
        .to_owned();
    let contents = fs::read_to_string(&source)
        .map_err(|error| manifest_error(&source, format!("cannot read configuration: {error}")))?;
    let document: Document =
        toml::from_str(&contents).map_err(|error| manifest_error(&source, error.to_string()))?;

    if document.schema_version != 1 {
        return Err(manifest_error(
            &source,
            format!(
                "unsupported schema_version {}; this runner supports version 1",
                document.schema_version
            ),
        ));
    }
    if document.cases.is_empty() {
        return Err(manifest_error(&source, "at least one case is required"));
    }
    let tool = Tool::from(document.tool);
    document.defaults.validate(&source, "defaults", tool)?;
    let output_dir = if let Some(output_dir) = document.output_dir {
        validate_nonempty(&source, "output_dir", &output_dir)?;
        root.join(output_dir)
    } else {
        root.join("target/gungraun")
    };

    let mut seen = HashSet::new();
    let mut case_ids = Vec::with_capacity(document.cases.len());
    let mut benches = Vec::with_capacity(document.cases.len());
    let mut uncapped = Vec::new();
    let mut requirements = BTreeMap::new();
    for case in document.cases {
        let (id, settings) = case.into_settings();
        validate_id(&source, &id)?;
        if !seen.insert(id.to_ascii_lowercase()) {
            return Err(manifest_error(
                &source,
                format!("duplicate case id '{id}': IDs must also differ ignoring ASCII case"),
            ));
        }
        let scope = format!("case '{id}'");
        settings.validate(&source, &scope, tool)?;
        let settings = settings.inherit(&document.defaults);
        let spec = match tool {
            Tool::Callgrind => settings.callgrind.tool_spec(&source, &scope)?,
            Tool::Perf => settings.perf.tool_spec(&source, &scope)?,
            _ => unreachable!("the standalone schema only permits Callgrind or perf"),
        };
        let regression = spec
            .regression_config
            .as_ref()
            .expect("a standalone tool has explicit limits");
        let capped = match regression {
            ToolRegressionConfig::Callgrind(config) => {
                !config.hard_limits.is_empty() || !config.soft_limits.is_empty()
            }
            ToolRegressionConfig::Perf(config) => {
                !config.hard_limits.is_empty() || !config.soft_limits.is_empty()
            }
            _ => unreachable!("the standalone schema only permits Callgrind or perf"),
        };
        if !capped {
            if strict {
                return Err(manifest_error(
                    &source,
                    format!(
                        "{scope} requires at least one {tool} hard or soft limit in check mode"
                    ),
                ));
            }
            uncapped.push(id.clone());
        }
        requirements.insert(id.clone(), regression.clone());
        let program = settings
            .program
            .as_deref()
            .ok_or_else(|| manifest_error(&source, format!("{scope} is missing program")))?;
        let program = resolve_program(&source, &root, &scope, program, &settings.env)?;
        let command = Command {
            args: settings
                .args
                .unwrap_or_default()
                .into_iter()
                .map(OsString::from)
                .collect(),
            config: BinaryBenchmarkConfig {
                current_dir: Some(root.join(settings.cwd.as_deref().unwrap_or("."))),
                env_clear: Some(true),
                envs: settings
                    .env
                    .into_iter()
                    .map(|(key, value)| (OsString::from(key), Some(OsString::from(value))))
                    .collect(),
                exit_with: Some(ExitWith::Code(settings.expected_exit.unwrap_or(0))),
                sandbox: Some(Sandbox {
                    enabled: Some(false),
                    ..Sandbox::default()
                }),
                tool_specs: ToolSpecs(vec![spec]),
                ..BinaryBenchmarkConfig::default()
            },
            path: program,
            ..Command::default()
        };
        benches.push(BinaryBenchmarkBench {
            args: None,
            command: CommandKind::Default(Box::new(command)),
            config: None,
            consts_display: None,
            function_name: id.clone(),
            has_setup: false,
            has_teardown: false,
            id: None,
        });
        case_ids.push(id);
    }

    Ok(Manifest {
        case_ids,
        groups: BinaryBenchmarkGroups {
            command_line_args: Vec::new(),
            config: BinaryBenchmarkConfig::default(),
            default_tool: tool,
            groups: vec![BinaryBenchmarkGroup {
                binary_benchmarks: vec![BinaryBenchmark {
                    benches,
                    config: None,
                }],
                id: GROUP_ID.to_owned(),
                max_parallel: Some(1),
                ..BinaryBenchmarkGroup::default()
            }],
            has_setup: false,
            has_teardown: false,
        },
        output_dir,
        requirements,
        root,
        source,
        tool,
        uncapped,
    })
}

fn manifest_error<T: Into<String>>(source: &Path, message: T) -> Error {
    Error::ManifestError(source.to_owned(), message.into())
}

fn resolve_program(
    source: &Path,
    root: &Path,
    scope: &str,
    program: &str,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf, Error> {
    if program.contains(std::path::MAIN_SEPARATOR) {
        // Do not check existence here: launch failures belong to the normal execution flow, which
        // retains the case's native output directory and error evidence.
        Ok(root.join(program))
    } else {
        let search_path = env
            .get("PATH")
            .map(OsString::from)
            .or_else(|| std::env::var_os("PATH"));
        which::which_in(program, search_path, root).map_err(|error| {
            manifest_error(
                source,
                format!("{scope}: cannot find program '{program}' in PATH: {error}"),
            )
        })
    }
}

fn validate_id(source: &Path, id: &str) -> Result<(), Error> {
    // ToolOutputPath sanitizes names and truncates at 200 bytes. This restricted alphabet and
    // smaller bound prevent distinct manifest IDs from colliding in that existing output layout.
    if id.len() > 100
        || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(manifest_error(
            source,
            format!(
                "invalid case id '{id}': use 1 to 100 ASCII letters, digits, '.', '_' or '-', \
                 starting with a letter or digit"
            ),
        ));
    }
    Ok(())
}

fn validate_nonempty(source: &Path, field: &str, value: &str) -> Result<(), Error> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(manifest_error(
            source,
            format!("{field} must be nonempty and must not contain NUL bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::api::{CallgrindRegressionConfig, EntryPoint, EventKind, Limit};

    #[test]
    fn bare_program_uses_declared_path_and_explicit_paths_do_not_require_existence() {
        let executable = std::env::current_exe().unwrap();
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\n[[cases]]\nid = 'from_path'\nprogram = '{}'\n[cases.env]\nPATH = \
             '{}'\n[[cases]]\nid = 'absolute'\nprogram = '/missing/program'\n",
            executable.file_name().unwrap().to_string_lossy(),
            executable.parent().unwrap().display()
        ));
        let manifest = load(&path, false).unwrap();
        assert_eq!(command(&manifest, 0).path, executable);
        assert_eq!(command(&manifest, 1).path, Path::new("/missing/program"));
    }

    #[test]
    fn capture_reports_uncapped_cases_and_check_rejects_them() {
        let (_dir, path) = write_manifest(
            "schema_version = 1\n[[cases]]\nid = 'case'\nprogram = './not-built-yet'\n",
        );
        let manifest = load(&path, false).unwrap();
        assert_eq!(manifest.uncapped, ["case"]);
        assert_eq!(manifest.output_dir, manifest.root.join("target/gungraun"));
        let config = &command(&manifest, 0).config;
        assert_eq!(config.tool_specs.0[0].entry_point, Some(EntryPoint::None));
        assert_eq!(config.sandbox.as_ref().unwrap().enabled, Some(false));
        assert_eq!(config.exit_with, Some(ExitWith::Code(0)));
        assert!(
            load(&path, true)
                .unwrap_err()
                .to_string()
                .contains("case 'case' requires at least one")
        );
    }

    fn command(manifest: &Manifest, index: usize) -> &Command {
        let CommandKind::Default(command) =
            &manifest.groups.groups[0].binary_benchmarks[0].benches[index].command
        else {
            panic!("a manifest case must map to one command");
        };
        command
    }

    #[test]
    fn defaults_merge_fields_without_losing_boundary_or_environment() {
        let (_dir, path) = write_manifest(
            r#"
schema_version = 1
output_dir = "results with spaces"
[defaults]
program = "./bin/work load"
cwd = "fixtures"
args = ["inherited"]
expected_exit = 7
[defaults.env]
LC_ALL = "C"
KEY = "default"
[defaults.callgrind]
entry_point = "named_region"
[defaults.callgrind.hard_limits]
Ir = 20

[[cases]]
id = "Quote.Single.Owner"
args = ["", "$HOME", "$(touch marker)", "two words", "*.txt"]
[cases.env]
KEY = "override"
LITERAL = "${HOME}"
[cases.callgrind.hard_limits]
Ir = 10

[[cases]]
id = "Quote.Single.Kernel"
cwd = "."
expected_exit = 0
[cases.callgrind]
entry_point = "other_region"
"#,
        );
        let manifest = load(&path, true).unwrap();
        let root = path.parent().unwrap().canonicalize().unwrap();
        assert_eq!(manifest.root, root);
        assert_eq!(manifest.source, path.canonicalize().unwrap());
        assert_eq!(manifest.output_dir, root.join("results with spaces"));
        assert_eq!(manifest.uncapped, Vec::<String>::new());
        assert_eq!(
            manifest.case_ids,
            ["Quote.Single.Owner", "Quote.Single.Kernel"]
        );
        let first = command(&manifest, 0);
        assert_eq!(first.path, root.join("bin/work load"));
        assert_eq!(first.config.current_dir, Some(root.join("fixtures")));
        assert_eq!(first.config.env_clear, Some(true));
        assert_eq!(first.config.exit_with, Some(ExitWith::Code(7)));
        assert_eq!(
            first.args,
            ["", "$HOME", "$(touch marker)", "two words", "*.txt"].map(OsString::from)
        );
        let env = first.config.resolve_envs();
        assert_eq!(env[&OsString::from("KEY")], "override");
        assert_eq!(env[&OsString::from("LC_ALL")], "C");
        assert_eq!(env[&OsString::from("LITERAL")], "${HOME}");
        let callgrind = &first.config.tool_specs.0[0];
        assert_eq!(
            callgrind.entry_point,
            Some(EntryPoint::Custom("named_region".to_owned()))
        );
        assert_eq!(
            callgrind.regression_config,
            Some(ToolRegressionConfig::Callgrind(CallgrindRegressionConfig {
                fail_fast: Some(false),
                hard_limits: vec![(EventKind::Ir.into(), Limit::Int(10))],
                soft_limits: Vec::new(),
            }))
        );
        let second = command(&manifest, 1);
        assert_eq!(second.args, [OsString::from("inherited")]);
        assert_eq!(second.config.current_dir, Some(root));
        assert_eq!(second.config.exit_with, Some(ExitWith::Code(0)));
        assert_eq!(
            second.config.tool_specs.0[0].entry_point,
            Some(EntryPoint::Custom("other_region".to_owned()))
        );
        let Some(ToolRegressionConfig::Callgrind(regression)) =
            &second.config.tool_specs.0[0].regression_config
        else {
            panic!("expected Callgrind regression configuration");
        };
        assert_eq!(
            regression.hard_limits,
            [(EventKind::Ir.into(), Limit::Int(20))]
        );
    }

    #[test]
    fn disabling_inherited_simulation_rejects_inherited_metric_limits() {
        let (_dir, path) = write_manifest(
            "schema_version = 1\n[defaults]\nprogram = \
             './binary'\n[defaults.callgrind]\nbranch_sim = \
             true\n[defaults.callgrind.hard_limits]\nBcm = 100\n[[cases]]\nid = \
             'case'\n[cases.callgrind]\nbranch_sim = false\n",
        );
        assert!(
            load(&path, true)
                .unwrap_err()
                .to_string()
                .contains("branch_sim = true")
        );
    }

    #[test]
    fn duplicate_ids_and_names_that_would_be_truncated_are_rejected() {
        let (_dir, path) = write_manifest(
            "schema_version = 1\n[defaults]\nprogram = './binary'\n[[cases]]\nid = \
             'duplicate'\n[[cases]]\nid = 'duplicate'\n",
        );
        assert!(
            load(&path, false)
                .unwrap_err()
                .to_string()
                .contains("duplicate case id 'duplicate'")
        );
        fs::write(
            &path,
            "schema_version = 1\n[defaults]\nprogram = './binary'\n[[cases]]\nid = \
             'Quote.Owner'\n[[cases]]\nid = 'quote.owner'\n",
        )
        .unwrap();
        assert!(
            load(&path, false)
                .unwrap_err()
                .to_string()
                .contains("ignoring ASCII case")
        );
        let contents = format!(
            "schema_version = 1\n[[cases]]\nid = '{}'\nprogram = './binary'\n",
            "x".repeat(101)
        );
        fs::write(&path, contents).unwrap();
        assert!(
            load(&path, false)
                .unwrap_err()
                .to_string()
                .contains("1 to 100 ASCII")
        );
    }

    #[rstest]
    #[case::callgrind("callgrind", "perf", "events = 'cycles:u'")]
    #[case::perf("perf", "callgrind", "entry_point = 'measure'")]
    fn inactive_tool_settings_fail(
        #[case] tool: &str,
        #[case] table: &str,
        #[case] settings: &str,
    ) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\ntool = '{tool}'\n[[cases]]\nid = 'case'\nprogram = \
             './binary'\n[cases.{table}]\n{settings}\n"
        ));
        assert!(
            load(&path, false)
                .unwrap_err()
                .to_string()
                .contains("requires tool")
        );
    }

    #[rstest]
    #[case::disabled_cache(
        "cache_sim = false\n[cases.callgrind.hard_limits]\nEstimatedCycles = 10",
        "cache_sim = true"
    )]
    #[case::disabled_branch("[cases.callgrind.hard_limits]\nBcm = 0", "branch_sim = true")]
    #[case::disabled_bus("[cases.callgrind.hard_limits]\nGe = 0", "collect_bus = true")]
    #[case::raw_args("args = ['--cache-sim=no']", "unknown field `args`")]
    #[case::short_geometry("d1 = '32768,8'", "size,associativity,line_size")]
    #[case::zero_associativity("d1 = '32768,0,64'", "size,associativity,line_size")]
    #[case::invalid_line("d1 = '32768,8,3'", "size,associativity,line_size")]
    #[case::fractional_sets("d1 = '32769,8,64'", "size,associativity,line_size")]
    #[case::oversized_geometry("ll = '18446744073709551615,8,64'", "size,associativity,line_size")]
    #[case::overflow_geometry(
        "ll = '32768,18446744073709551615,64'",
        "size,associativity,line_size"
    )]
    #[case::integer_rate(
        "[cases.callgrind.hard_limits]\nD1MissRate = 5",
        "requires a float rate"
    )]
    #[case::nan_hard(
        "[cases.callgrind.hard_limits]\nD1MissRate = nan",
        "finite nonnegative"
    )]
    #[case::infinite_hard(
        "[cases.callgrind.hard_limits]\nD1MissRate = inf",
        "finite nonnegative"
    )]
    #[case::percentage_hard(
        "[cases.callgrind.hard_limits]\nIr = '3%'",
        "did not match any variant"
    )]
    #[case::missing_percent("[cases.callgrind.soft_limits]\nIr = '3'", "finite percentage")]
    #[case::nan_percent("[cases.callgrind.soft_limits]\nIr = 'NaN%'", "finite percentage")]
    #[case::infinite_percent("[cases.callgrind.soft_limits]\nIr = 'inf%'", "finite percentage")]
    #[case::numeric_percent("[cases.callgrind.soft_limits]\nIr = 3", "expected a string")]
    fn invalid_callgrind_settings_fail(#[case] settings: &str, #[case] expected: &str) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\n[[cases]]\nid = 'case'\nprogram = \
             './binary'\n[cases.callgrind]\n{settings}\n"
        ));
        let error = load(&path, false).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }

    #[rstest]
    #[case::schema("schema_version = 2\ncases = []", "unsupported schema_version 2")]
    #[case::empty("schema_version = 1\ncases = []", "at least one case")]
    #[case::version_missing("cases = []", "schema_version")]
    #[case::unknown_top(
        "schema_version = 1\ncases = []\nfilter = 'case'",
        "unknown field `filter`"
    )]
    #[case::unknown_defaults(
        "schema_version = 1\ncases = []\n[defaults]\nprogramm = 'x'",
        "unknown field `programm`"
    )]
    #[case::unknown_case(
        "schema_version = 1\n[[cases]]\nid = 'case'\narguments = []",
        "unknown field `arguments`"
    )]
    #[case::unknown_callgrind(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind]\nentrypoint = 'f'",
        "unknown field `entrypoint`"
    )]
    #[case::unknown_event(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind.hard_limits]\nIr_typo = 10",
        "unknown variant `Ir_typo`"
    )]
    #[case::unsupported_event(
        "schema_version = 1\n[[cases]]\nid = 'case'\nprogram = \
         './binary'\n[cases.callgrind.hard_limits]\nSysCount = 10\n",
        "is not supported"
    )]
    #[case::float_limit(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind.hard_limits]\nIr = 1.5",
        "requires an integer count"
    )]
    #[case::negative_limit(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind.hard_limits]\nIr = -1",
        "finite nonnegative"
    )]
    #[case::zero_limit(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind.hard_limits]\nIr = 0",
        "must be greater than zero"
    )]
    #[case::missing_program("schema_version = 1\n[[cases]]\nid = 'case'", "missing program")]
    #[case::empty_program(
        "schema_version = 1\n[[cases]]\nid = 'case'\nprogram = ''",
        "program must be nonempty"
    )]
    #[case::empty_entry(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.callgrind]\nentry_point = ''",
        "entry_point must be nonempty"
    )]
    #[case::exit_range(
        "schema_version = 1\n[[cases]]\nid = 'case'\nexpected_exit = 256",
        "between 0 and 255"
    )]
    #[case::negative_exit(
        "schema_version = 1\n[[cases]]\nid = 'case'\nexpected_exit = -1",
        "between 0 and 255"
    )]
    #[case::env_key(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.env]\n'a=b' = 'literal'",
        "invalid environment entry"
    )]
    #[case::empty_env_key(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.env]\n'' = 'literal'",
        "invalid environment entry"
    )]
    #[case::nul_arg(
        "schema_version = 1\n[[cases]]\nid = 'case'\nargs = [\"\\u0000\"]",
        "args must not contain NUL"
    )]
    #[case::nul_env(
        "schema_version = 1\n[[cases]]\nid = 'case'\n[cases.env]\nKEY = \"\\u0000\"",
        "invalid environment entry"
    )]
    #[case::empty_output(
        "schema_version = 1\noutput_dir = ''\n[[cases]]\nid = 'case'",
        "output_dir must be nonempty"
    )]
    fn invalid_configuration_is_rejected(#[case] contents: &str, #[case] diagnostic: &str) {
        let (_dir, path) = write_manifest(contents);
        let error = load(&path, false).unwrap_err().to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert!(error.contains("perf guard.toml"), "{error}");
    }

    #[rstest]
    #[case::empty_events("events = ' '", "must be nonempty")]
    #[case::multiline_events("events = \"cycles\\ninstructions\"", "line breaks")]
    #[case::sampling_unsupported("sample_duration_ms = 100", "unknown field `sample_duration_ms`")]
    #[case::invalid_alpha("alpha = 1.0", "strictly between")]
    #[case::nan_alpha("alpha = nan", "strictly between")]
    #[case::invalid_running("min_pcnt_running = 101.0", "between 0 and 100")]
    #[case::nan_running("min_pcnt_running = nan", "between 0 and 100")]
    #[case::wildcard("[cases.perf.hard_limits]\n'cycles*' = 10", "exact metric")]
    #[case::character_class("[cases.perf.hard_limits]\n'cycles[:/]u' = 10", "exact metric")]
    #[case::negative_limit("[cases.perf.hard_limits]\n'cycles:u' = -1", "finite nonnegative")]
    #[case::bad_percent("[cases.perf.soft_limits]\n'cycles:u' = 'ten%'", "finite percentage")]
    #[case::unknown_unit(
        "[cases.perf.hard_limits]\n 'task-clock' = { value = 2.0, unit = 'miliseconds' }",
        "unknown unit"
    )]
    #[case::unknown_rate_unit(
        "[cases.perf.hard_limits]\n 'metric' = { value = 2.0, unit = 'GB/tick' }",
        "unknown unit"
    )]
    #[case::missing_unit(
        "[cases.perf.hard_limits]\n 'task-clock' = { value = 2.0 }",
        "did not match any variant"
    )]
    #[case::unknown_unit_field(
        "[cases.perf.hard_limits]\n 'task-clock' = { value = 2.0, unit = 'ms', typo = true }",
        "did not match any variant"
    )]
    #[case::negative_unit_value(
        "[cases.perf.hard_limits]\n 'task-clock' = { value = -2.0, unit = 'ms' }",
        "finite nonnegative"
    )]
    #[case::entry_point("entry_point = 'measure'", "unknown field `entry_point`")]
    fn invalid_perf_settings_fail(#[case] settings: &str, #[case] expected: &str) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\ntool = 'perf'\n[[cases]]\nid = 'case'\nprogram = \
             './binary'\n[cases.perf]\n{settings}\n"
        ));
        let error = load(&path, false).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }

    #[test]
    fn metric_limits_merge_without_erasing_other_contracts() {
        let (_dir, path) = write_manifest(
            r#"
schema_version = 1
[defaults]
program = "./binary"
[defaults.callgrind]
entry_point = "measure"
branch_sim = true
collect_bus = true
i1 = "32768,8,64"
d1 = "32768,8,64"
ll = "8388608,16,64"
[defaults.callgrind.hard_limits]
Ir = 1000
EstimatedCycles = 2000
Ge = 0
[defaults.callgrind.soft_limits]
EstimatedCycles = "3%"
RamHits = "5%"
[[cases]]
id = "case"
[cases.callgrind.hard_limits]
EstimatedCycles = 1500
DLmr = 0
Bcm = 10
[cases.callgrind.soft_limits]
EstimatedCycles = "2%"
"#,
        );
        let manifest = load(&path, true).unwrap();
        assert_eq!(manifest.tool, Tool::Callgrind);
        let spec = &command(&manifest, 0).config.tool_specs.0[0];
        assert_eq!(spec.entry_point, Some(EntryPoint::Custom("measure".into())));
        assert_eq!(
            spec.raw_tool_args.as_slice(),
            [
                "--branch-sim=yes",
                "--collect-bus=yes",
                "--I1=32768,8,64",
                "--D1=32768,8,64",
                "--LL=8388608,16,64"
            ]
        );
        let ToolRegressionConfig::Callgrind(regression) = &manifest.requirements["case"] else {
            panic!("expected Callgrind requirements");
        };
        assert_eq!(
            regression.hard_limits,
            [
                (EventKind::Ir.into(), Limit::Int(1000)),
                (EventKind::DLmr.into(), Limit::Int(0)),
                (EventKind::EstimatedCycles.into(), Limit::Int(1500)),
                (EventKind::Ge.into(), Limit::Int(0)),
                (EventKind::Bcm.into(), Limit::Int(10)),
            ]
        );
        assert_eq!(
            regression.soft_limits,
            [
                (EventKind::RamHits.into(), 5.0),
                (EventKind::EstimatedCycles.into(), 2.0)
            ]
        );
        assert_eq!(
            spec.regression_config.as_ref().unwrap(),
            &manifest.requirements["case"]
        );
    }

    #[test]
    fn perf_manifest_uses_one_native_direct_run_and_inherited_limits() {
        use crate::api::{PerfRunMode, ToolSpecOptions};

        let (_dir, path) = write_manifest(
            r#"
schema_version = 1
tool = "perf"
[defaults]
program = "./binary"
[defaults.perf]
events = "instructions:u,cycles:u,task-clock"
alpha = 0.01
min_pcnt_running = 95.0
[defaults.perf.hard_limits]
"cycles:u" = 50000
"task-clock" = { value = 0.5, unit = "ms" }
[defaults.perf.soft_limits]
"instructions:u" = "2%"
[[cases]]
id = "case"
[cases.perf.hard_limits]
"cycles:u" = 40000
[cases.perf.soft_limits]
"task-clock" = "5%"
"#,
        );
        let manifest = load(&path, true).unwrap();
        assert_eq!(manifest.tool, Tool::Perf);
        assert_eq!(manifest.groups.default_tool, Tool::Perf);
        assert_eq!(
            command(&manifest, 0).config.exit_with,
            Some(ExitWith::Code(0))
        );
        let spec = &command(&manifest, 0).config.tool_specs.0[0];
        assert_eq!(spec.entry_point, Some(EntryPoint::None));
        let ToolSpecOptions::Perf(options) = &spec.options else {
            panic!("expected Perf options");
        };
        assert_eq!(
            options.events,
            Some(vec!["instructions:u,cycles:u,task-clock".into()])
        );
        assert_eq!(options.run_mode, Some(PerfRunMode::Direct));
        assert_eq!(options.record, Some(false));
        assert_eq!(options.sample_duration, None);
        assert_eq!(options.alpha, Some(0.01));
        assert_eq!(options.min_pcnt_running, Some(95.0));
        let ToolRegressionConfig::Perf(regression) = &manifest.requirements["case"] else {
            panic!("expected Perf requirements");
        };
        assert_eq!(
            regression.hard_limits,
            [
                ("cycles:u".into(), None, Limit::Int(40000)),
                (
                    "task-clock".into(),
                    Some(crate::api::Unit::Milliseconds),
                    Limit::Float(0.5)
                ),
            ]
        );
        assert_eq!(
            regression.soft_limits,
            [("instructions:u".into(), 2.0), ("task-clock".into(), 5.0),]
        );
    }

    #[rstest]
    #[case::microseconds_below(500.0, crate::api::Unit::Microseconds, false)]
    #[case::milliseconds_below(1.5, crate::api::Unit::Milliseconds, false)]
    #[case::microseconds_above(2500.0, crate::api::Unit::Microseconds, true)]
    #[case::seconds_above(0.003, crate::api::Unit::Seconds, true)]
    fn perf_time_caps_keep_their_meaning_after_unit_normalization(
        #[case] value: f64,
        #[case] unit: crate::api::Unit,
        #[case] regressed: bool,
    ) {
        use either_or_both::EitherOrBoth;
        use indexmap::IndexMap;

        use crate::api::PerfMetric;
        use crate::metrics::model::{MetricResult, MetricResults, PerfStats, StatisticalMetric};
        use crate::runner::perf::regression::PerfRegressionConfig as NativePerfRegression;
        use crate::runner::tool::regression::RegressionConfig;

        let (_dir, path) = write_manifest(
            "schema_version = 1\ntool = 'perf'\n[[cases]]\nid = 'case'\nprogram = \
             './binary'\n[cases.perf.hard_limits]\n 'task-clock' = { value = 2.0, unit = 'ms' }\n",
        );
        let manifest = load(&path, true).unwrap();
        let ToolRegressionConfig::Perf(config) = &manifest.requirements["case"] else {
            panic!("expected Perf requirements");
        };
        let config = NativePerfRegression::try_from(config.clone()).unwrap();
        let metrics = MetricResults(IndexMap::from_iter([(
            PerfMetric("task-clock".into()),
            MetricResult::new(EitherOrBoth::Left(StatisticalMetric::new(
                value,
                PerfStats::default(),
                unit,
            ))),
        )]));
        assert_eq!(!config.check(&metrics).is_empty(), regressed);
    }

    #[rstest]
    #[case::default("", Some(ExitWith::Code(0)))]
    #[case::explicit_success("expected_exit = 0", Some(ExitWith::Code(0)))]
    #[case::explicit_failure("expected_exit = 7", Some(ExitWith::Code(7)))]
    fn perf_unsampled_exit_expectations_are_preserved(
        #[case] setting: &str,
        #[case] expected: Option<ExitWith>,
    ) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\ntool = 'perf'\n[[cases]]\nid = 'case'\nprogram = \
             './binary'\n{setting}\n"
        ));
        let manifest = load(&path, false).unwrap();
        assert_eq!(command(&manifest, 0).config.exit_with, expected);
    }

    #[rstest]
    #[case::misses("[cases.callgrind.hard_limits]\nDLmr = 0")]
    #[case::rate("[cases.callgrind.hard_limits]\nD1MissRate = 5.0")]
    #[case::percentage("[cases.callgrind.soft_limits]\nEstimatedCycles = '3%'")]
    #[case::lower_percentage("[cases.callgrind.soft_limits]\nL1HitRate = '-5%'")]
    fn strict_mode_accepts_non_ir_contracts(#[case] limits: &str) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\n[[cases]]\nid = 'case'\nprogram = './binary'\n{limits}\n"
        ));
        let manifest = load(&path, true).unwrap();
        assert_eq!(manifest.uncapped, Vec::<String>::new());
    }

    #[rstest]
    #[case("")]
    #[case("../escape")]
    #[case("a/b")]
    #[case("a:b")]
    #[case("a b")]
    #[case("é")]
    #[case("_leading")]
    fn unsafe_or_ambiguous_ids_are_rejected(#[case] id: &str) {
        let (_dir, path) = write_manifest(&format!(
            "schema_version = 1\n[[cases]]\nid = '{id}'\nprogram = './binary'\n"
        ));
        assert!(
            load(&path, false)
                .unwrap_err()
                .to_string()
                .contains("invalid case id")
        );
    }

    fn write_manifest(contents: &str) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("consumer with spaces");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("perf guard.toml");
        fs::write(&path, contents).unwrap();
        (dir, path)
    }
}
