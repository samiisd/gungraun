# Standalone binary benchmark design

## Existing execution path

The frontend parses a separate, versioned TOML model and maps it to the existing
`api::BinaryBenchmarkGroups`. Metadata uses the manifest directory and explicit
output root. There is no consumer Cargo query, generated Rust harness, shell
expansion, or extra result format. Existing process execution, native parsers,
aggregation, metric calculation, regression checking, and summary output remain
the measurement implementation.

## Public configuration

Schema version 1 preserves existing absolute `Ir` manifests and extends their
Callgrind tables with typed simulation options, event-indexed hard limits, and
explicit percentage soft limits. Nested settings and limit maps merge by field
and event; unknown fields and unknown or disabled events fail. Miss and bus
counts may legitimately be zero. A configured `Ir` cap remains positive.

A manifest selects one tool: Callgrind by default or native Linux perf. Separate
Callgrind and perf manifests make their distinct measurement scopes explicit.
Perf uses direct whole-process execution and a single event-selector string,
with counter-validity settings mapped to the native `PerfSpec`. A Callgrind
entry point is not a perf measurement boundary. Inactive tool settings are
rejected rather than ignored. Arbitrary raw tool flags are not exposed because
they can bypass collection, change scope, or redirect output.

The small public CLI does not flatten the private harness CLI. Filters, test
mode, saved-result replay, and inherited harness environment overrides cannot
weaken a reviewed gate. Logging and color controls remain available. Existing
Rust APIs and the harness protocol are unchanged.

## Baselines and guard semantics

`run` captures all declared cases and identifies uncapped cases. `check`
requires at least one effective limit per case. All configured metrics must
exist in current results; Callgrind additionally requires positive current `Ir`
as evidence that the region executed. This is stricter than the general native
regression engine, which intentionally ignores missing optional metrics. Limits
use that engine; the frontend adds completeness checks, not a second comparison
algorithm.

Absolute limits require no reference. Relative limits require `--baseline NAME`
and fresh execution against an existing valid reference. Preflight rejects
missing reference data before the native runner can create a baseline
implicitly. Configured relative metrics require both current and reference
values.

Only `run --save-baseline NAME` explicitly captures a named reference. It
retains absolute checks and validates the current metrics needed for future
relative checks, without requiring old data. `check` cannot save, and saving
cannot be combined with comparison. Upstream `--load-baseline` is deliberately
absent: its saved-result replay semantics cannot establish a fresh passing
guard. No command rewrites manifest limits or automatically approves performance
changes.

## Results and failure

Callgrind limits apply to profile totals. Perf keeps the native engine's
per-part statistical metrics and does not invent an aggregate total. The
frontend adds no per-operation normalization. Typed validation verifies case
identity, completeness, profile kind, current measurements, and required
comparison data. Historical profiles cannot satisfy current-run completeness.

The Callgrind sanitizer rejects repeated process/part/thread headers before
renaming files. Sanitization failures retain original profiler output. Before
execution, current summaries for declared cases are removed, so a failed launch
cannot leave an old success summary advertised as current. Parsed current
results and native logs remain available for diagnosis. Configuration errors
occur before cleanup. Regression failures allow independent cases to complete;
execution errors retain the runner's normal fail-fast policy. Only a successful
strict `check` prints a guard pass.

## Scope and reproducibility

Callgrind keeps the runner's existing fixed cache geometry unless explicitly
overridden. Pinning geometry does not eliminate variations caused by address
layout, dependencies, allocation, compiler choices, or nondeterministic
workloads. Its estimated cycles remain a simulation cost model. Native perf
measures actual hardware and needs suitable permissions and hardware-specific
references.

`toml` remains runner-only and reuses the workspace dependency. Setup callbacks,
scripting, build orchestration, automatic baseline approval, native symbol or
thread boundary protocols, perf recording, and continuous perf sampling remain
outside this interface. Continuous repetition can hide failed workload
invocations behind a timer's termination signal; standalone checks retain direct
execution and explicit exit validation. Consumers keep application correctness
checks and workload construction in their normal executables. A dedicated native
harness remains appropriate for measurements requiring a narrower scope than an
external process.

Upstream [issue #563] proposes TOML defaults for existing CLI settings, while
[VISION.md] lists direct ad-hoc binary benchmarking. This frontend gives
external consumers a declarative case model and explicit strict guards without
exposing the private wire protocol as a public schema.

[issue #563]: https://github.com/gungraun/gungraun/issues/563
[VISION.md]: https://github.com/gungraun/gungraun/blob/main/VISION.md
