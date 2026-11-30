<!-- spell-checker: ignore DCMAKE -->

# Standalone Binary Benchmarks

Use a compiled executable and a TOML configuration to run Callgrind or native
Linux perf benchmarks without a consumer Rust harness or Cargo project:

```shell
gungraun-runner run --config perf-guard.toml
gungraun-runner check --config perf-guard.toml
```

These commands require a runner build containing this feature. The published
upstream `0.20.1` runner does not contain them. The existing Rust binary and
library benchmark APIs remain available with their existing behavior.

## Build, capture, and enforce

The runner executes an already-built program. Keep CMake, Make, Cargo, or your
other build tool responsible for compilation. The repository's
`examples/standalone` directory provides a complete C/CMake example:

```shell
cd examples/standalone
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build
gungraun-runner run --config perf-guard.toml
gungraun-runner check --config perf-guard.toml
```

`run` is capture mode. Missing caps are allowed and the uncapped case IDs are
printed. Any supplied caps are still checked, but a successful capture is
explicitly identified as a capture, not an enforced guard. Use `check` for CI:
it requires at least one limit for every declared case before any case executes.
The default backend remains Callgrind. Existing `hard_limits.Ir` manifests work
unchanged. Neither command modifies the configuration or approves current
measurements as new limits.

## Version 1 configuration

```toml
schema_version = 1
output_dir = "target/gungraun"

[defaults]
program = "build/workload"
cwd = "."
expected_exit = 0

[defaults.env]
LC_ALL = "C"

[defaults.callgrind]
entry_point = "gungraun_example_region"

[[cases]]
id = "Sum.32"
args = ["32"]
[cases.callgrind.hard_limits]
Ir = 100_000

[[cases]]
id = "Sum.1000"
args = ["1000"]
[cases.callgrind.hard_limits]
Ir = 100_000
```

These are demonstration caps for the example workload. Review measurements from
your own binary, compiler settings, and toolchain before choosing its limits.

| Field                        | Meaning and default                                                                                                                                                                        |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `schema_version`             | Required integer; version `1` is supported.                                                                                                                                                |
| `tool`                       | `"callgrind"` (default) or `"perf"`; one backend per manifest.                                                                                                                             |
| `output_dir`                 | Optional output root; defaults to `target/gungraun`.                                                                                                                                       |
| `cases`                      | Required nonempty array of cases.                                                                                                                                                          |
| `cases.id`                   | Required unique ID: 1–100 ASCII letters, digits, `.`, `_`, or `-`, starting with a letter or digit. IDs must also differ when ignoring ASCII case, to prevent output-directory collisions. |
| `program`                    | Required after applying defaults. A path to the executable, or a bare name searched in PATH.                                                                                               |
| `args`                       | Literal string array; defaults to `[]`. A case array replaces the default array, including an explicit empty array.                                                                        |
| `cwd`                        | Working directory; defaults to the configuration directory.                                                                                                                                |
| `expected_exit`              | Integer exit code from 0 to 255; defaults to `0`. Signals are always execution failures in this interface.                                                                                 |
| `env`                        | String-valued environment table. Per-case keys override defaults.                                                                                                                          |
| `callgrind.entry_point`      | Optional nonempty function name/pattern mapped to the existing custom entry point. Without it, normal whole-program collection applies.                                                    |
| `callgrind.hard_limits`      | Event-name table of absolute upper limits for the complete measured region. Count limits are integers; derived rate limits may be floats.                                                  |
| `callgrind.soft_limits`      | Event-name table of percentage limits, for example `EstimatedCycles = "3%"`. Requires an explicit named baseline when comparing.                                                           |
| `callgrind.cache_sim`        | Cache simulation; defaults to the runner's existing enabled setting.                                                                                                                       |
| `callgrind.branch_sim`       | Branch simulation; defaults to `false`. Required for `Bc`, `Bcm`, `Bi`, and `Bim` limits.                                                                                                  |
| `callgrind.collect_bus`      | Bus-event collection; defaults to `false`. Required for `Ge` limits.                                                                                                                       |
| `callgrind.i1`, `.d1`, `.ll` | Optional cache geometry strings: `size,associativity,line_size`. Existing fixed runner defaults are retained when omitted.                                                                 |

The command and tool settings can appear under either `defaults` or a case.
`schema_version`, `tool`, `output_dir`, and `cases` belong to the document; `id`
belongs to a case. Overrides merge individual fields and limit tables merge by
event: adding an `EstimatedCycles` cap preserves an inherited `Ir` cap and entry
point. Environment tables merge by key; argument arrays replace.

Unknown fields and event names, invalid schema versions, duplicate IDs, empty
configurations, invalid limits, and invalid environment entries are rejected. A
configured `Ir` cap must be positive. Zero caps for miss, branch, and bus counts
are valid. Limits for disabled metrics fail configuration validation; metrics
missing from actual output fail measurement validation. A guard cannot pass
merely because a tool did not emit a requested event. Configuration for the
inactive backend is rejected instead of being silently ignored.

### Cache and estimated-cycle guards

The new limits use the existing Callgrind metric and regression engine:

```toml
[defaults.callgrind]
entry_point = "hft_perf_guard_region"
cache_sim = true
# These match the existing runner defaults; they are not derived from the host.
i1 = "32768,8,64"
d1 = "32768,8,64"
ll = "8388608,16,64"
branch_sim = true
collect_bus = true

[defaults.callgrind.hard_limits]
Ir = 100_000_000
EstimatedCycles = 150_000_000
RamHits = 10_000
Bcm = 1_000
Ge = 0
```

The numbers are illustrative. `EstimatedCycles` is the runner's existing
weighted cache-access estimate, not measured hardware cycles. `RamHits` combines
simulated last-level instruction and data misses; use `DLmr` or `DLmw` to
constrain data read or write misses specifically. Branch simulation and bus
collection are optional and do not model real cache-coherence contention.

Fixed geometry improves reproducibility, but memory addresses, alignment,
allocator behavior, build settings, inputs, and tool versions can still affect
counts. Keep those controlled and choose metric-specific tolerances from
observed variation. Do not reuse a tight instruction-count margin blindly for
cache misses. Collecting a metric does not automatically enforce it.

### Explicit percentage baselines

Relative limits belong in `soft_limits`; `hard_limits` remain absolute. A
positive percentage guards increases; a negative percentage uses the native
engine's decrease rule, useful for a hit rate such as `L1HitRate = "-5%"`.
Rate-valued hard limits require a floating-point literal such as `5.0`.
Percentages are relative changes, not percentage-point differences:

```toml
[defaults.callgrind.soft_limits]
EstimatedCycles = "3%"
RamHits = "5%"
```

Capture a reviewed reference, then run fresh measurements against it:

```shell
gungraun-runner run --config perf-guard.toml --save-baseline reviewed
gungraun-runner check --config perf-guard.toml --baseline reviewed
```

The baseline is stored in the selected output tree. Preserve that tree between
jobs or restore a reviewed artifact before checking. Baseline names do not
identify commits or hardware automatically; manage that provenance in the
consumer's workflow. Review and recapture references when cache geometry, tool
versions, build settings, or the intended workload contract changes. There is no
automatic configuration fingerprint to prove two references are comparable.

`run --save-baseline` is explicit capture: it still checks absolute limits and
requires current data for every configured metric, but does not compare soft
limits. `check` cannot save baselines. `--baseline` always executes the program
and compares with an existing reference; a missing or malformed reference or a
missing required reference metric fails. It cannot silently create a reference
and pass the first check. A soft limit without `--baseline` or explicit baseline
capture is an error. Saving and comparing cannot be combined.

Upstream `--load-baseline` replays saved results rather than executing the
workload. It is deliberately unavailable here. Inherited baseline environment
variables remain ignored. Existing absolute-only manifests need no baseline.

### Native Linux perf

Use a separate manifest to measure native execution rather than Valgrind's
instrumented execution:

```toml
schema_version = 1
tool = "perf"
output_dir = "target/gungraun-native"

[defaults]
program = "build/native-cohort"
args = ["--scenario", "orders"]

[defaults.perf]
events = "instructions:u,cycles:u,task-clock,cache-misses,branch-misses"
min_pcnt_running = 90.0
alpha = 0.05

[[cases]]
id = "Orders.Cohort"
[cases.perf.hard_limits]
"cycles:u" = 50_000_000
"task-clock" = { value = 2.0, unit = "ms" }
[cases.perf.soft_limits]
"cycles:u" = "5%"
```

`events` is one perf event-selector string, not an array of independent runs.
Perf retains per-part metrics rather than constructing a synthetic aggregate
total. Hard and soft limit keys are exact names emitted by perf. Numeric hard
limits are for unitless counters. A physical quantity such as `task-clock`
requires an explicit unit table, for example `{ value = 2.0, unit = "ms" }`;
compatible units are converted by the native engine. Missing or incompatible
units fail instead of making a cap depend on the display scale. Unsupported,
uncounted, or filtered-out required events fail the check. `min_pcnt_running`
filters insufficiently scheduled hardware counters. `alpha` maps to the native
engine's significance setting when statistical data is available; a direct run
and percentage threshold alone do not establish statistical stability.

Standalone perf is deliberately **direct-only**: one process execution per case.
It does not expose `sample_duration_ms`, calibrated batching, arbitrary perf
flags, wildcard limit patterns, or companion `perf record` captures. Perf's
continuous repetition can produce counters while failed workload invocations are
still repeated; ending that process with a timer does not prove every invocation
succeeded. The strict frontend therefore verifies the direct child's exit status
and rejects sampling configuration before execution. Use a dedicated native
harness when repeated measurements need application-specific validity checks and
statistics.

The standalone perf backend uses **direct, whole-process measurement**,
including program startup, setup, warm-up, and teardown inside the executable.
It does not translate a Callgrind symbol entry point into a hardware counter
boundary. Use workloads whose whole-process scope is appropriate, or retain a
dedicated native harness when you need explicit cohort or per-thread boundaries.
Native measurements require suitable Linux perf permissions and
hardware-specific baselines; they do not become portable deterministic contracts
by using this frontend.

### Paths and literal values

The configuration path is resolved, including symlinks, before its parent
directory becomes the path root. An executable containing a path separator,
`cwd`, and `output_dir` are relative to that root. Absolute paths stay absolute.
The executable path is independent of `cwd`. Invocation from another directory
therefore works without editing the manifest:

```shell
gungraun-runner check --config /project/perf/perf-guard.toml
```

A bare program name such as `workload` uses the effective manifest `PATH` if one
is declared, otherwise the invocation's runtime `PATH`. Relative PATH entries
are anchored to the configuration directory. Use `./workload` for an executable
beside the configuration. A missing bare name fails configuration loading; a
missing explicit path fails through the ordinary execution flow.

Arguments and environment values stay literal. `${NAME}`, `$HOME`, `*`, and
shell syntax are not expanded. No shell, template engine, or generated script is
involved. NUL bytes are rejected; environment keys must also be nonempty and
must not contain `=`.

The normal runner environment-clearing behavior is enabled. Inherited
`LD_PRELOAD` and `LD_LIBRARY_PATH` are preserved by that existing behavior;
manifest environment entries are then applied. Other variables needed by the
workload must be declared explicitly. Standalone execution does not use a
temporary fixture sandbox: `cwd` is the actual working directory.

### Measurement boundary and total

The named entry point uses the existing Callgrind toggle mechanism, including
its supported `*` and `?` patterns. Keep the target symbol present and prevent
the boundary function from being inlined. A C++ `extern "C"` function provides a
straightforward symbol name. Put fixture preparation before the function and
correctness assertions after it. Existing Callgrind client requests remain part
of the executable; this format adds no instrumentation protocol.

The limit applies to the existing runner's **current profile total** across the
process/part/thread records Callgrind produced. It does not select one thread,
compare unrelated cases together, or divide by a workload's operation count. For
example, a fixture containing 32 operations still has one whole-region `Ir`
count. Existing multi-process/thread collection and aggregation semantics apply;
a custom entry point must actually enable collection in each intended execution
context. See [multi-threaded and multi-process measurement] for those boundary
semantics.

The existing absolute-limit rule is `measured value > cap`: **equality passes**.
A missing or zero current `Ir` is still an error, even if the only configured
limits concern cache or branch events. A misspelled or unexecuted Callgrind
entry point therefore cannot pass the guard. Legitimate zero-valued cache,
branch, and bus counts remain valid.

## CLI and failure contract

The public options are:

| Option                                       | Behavior                                                                                        |
| -------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| `--config PATH`                              | Required manifest path, relative to the invocation directory.                                   |
| `--output-dir PATH`                          | Overrides the manifest output root, relative to the resolved configuration directory.           |
| `--output-format default\|json\|pretty-json` | Selects the native terminal report format. Native per-case JSON summaries are always requested. |
| `--valgrind-bin PATH`                        | Explicit Valgrind path, relative to the invocation directory.                                   |
| `--perf-bin PATH`                            | Explicit native perf executable path, relative to the invocation directory.                     |
| `--baseline NAME`                            | Execute fresh measurements against an existing named reference.                                 |
| `--save-baseline NAME`                       | `run` only: explicitly capture a reference; cannot be combined with `--baseline`.               |
| `--allow-aslr`                               | Allows ASLR, useful in containers where disabling it is forbidden.                              |

`run --help` and `check --help` describe this interface. Filters, baseline
replay, test-only execution, arbitrary tool flags, parallelism settings, and
harness environment overrides are not part of this interface. Unsupported CLI
options fail; inherited `GUNGRAUN_FILTER`, `GUNGRAUN_TEST`, limit overrides, and
similar harness controls cannot weaken the standalone gate. Logging and color
controls remain available.

All cases in the manifest are required. A complete current result is needed for
each ID. Missing cases, duplicate results, invalid profiler output, a missing
binary, an unexpected exit, a signal, and profiler failures produce a nonzero
aggregate status. Cases run serially. Exceeded caps allow subsequent independent
cases to run; execution errors retain the runner's fail-fast behavior. An
expected nonzero `expected_exit` is accepted deliberately, so leave it at `0`
for fixtures whose assertions report failure with a nonzero exit.

| Exit code | Meaning                                                                   |
| --------- | ------------------------------------------------------------------------- |
| `0`       | Completed capture for `run`, or complete enforced guard pass for `check`. |
| `1`       | Configuration, execution, or current-measurement failure.                 |
| `2`       | Invalid command-line arguments.                                           |
| `3`       | One or more supplied absolute or relative limits were exceeded.           |

Status messages identifying capture or enforcement go to stderr, so JSON
reporting on stdout keeps its native format. Only `check` reports
`Guard passed`.

### Failure artifacts and historical output

The default output tree is `target/gungraun/standalone/cases/CASE_ID`. Native
profiles, tool logs, and `summary.json` files remain available for diagnosis. A
summary is only produced for a measurement the runner could parse; a failed
launch cannot produce a successful measurement summary. Retained partial output
is evidence of a failure, not a completed guard.

Before execution, old summaries for declared cases are removed. Previous native
profiles may remain as historical comparison data, but only typed results
returned by the current execution can satisfy the gate. A previous successful
run therefore cannot turn a failed or absent current measurement into success.
The configuration file and reviewed caps are never rewritten.

Configuration validation happens before that cleanup. If the manifest itself is
invalid, existing files are left as historical evidence; they do not change the
failing command's status.

## Installation and CI

During development, build the fork at a reviewed commit once, or use a binary
built from that commit:

```shell
GUNGRAUN_REV='replace-with-reviewed-commit'
cargo install --git https://github.com/samiisd/gungraun \
  --rev "$GUNGRAUN_REV" --locked gungraun-runner
```

This tool installation requires Rust and Cargo. Running the installed standalone
runner does not. It does not compile consumer Rust code or invoke Cargo
metadata. Target compilation and runner installation are separate costs; no
cold-CI speedup is implied by eliminating the consumer harness.

The repository's release workflow already produces runner archives and SHA-256
files. Once a release containing this feature exists, pin its tag and platform,
verify its checksum, and install the binary directly. For example, after
replacing the tag below with an actual fork release containing the feature:

```shell
GUNGRAUN_RELEASE_TAG='replace-with-pinned-fork-release-tag'
GUNGRAUN_TARGET='x86_64-unknown-linux-gnu'
GUNGRAUN_ARCHIVE="gungraun-runner-${GUNGRAUN_RELEASE_TAG}-${GUNGRAUN_TARGET}"
GUNGRAUN_RELEASE_URL="https://github.com/samiisd/gungraun/releases/download/${GUNGRAUN_RELEASE_TAG}"
curl --fail --location "$GUNGRAUN_RELEASE_URL/$GUNGRAUN_ARCHIVE.tar.gz" \
  --output "$GUNGRAUN_ARCHIVE.tar.gz"
curl --fail --location "$GUNGRAUN_RELEASE_URL/$GUNGRAUN_ARCHIVE.tar.gz.sha256" \
  --output "$GUNGRAUN_ARCHIVE.tar.gz.sha256"
sha256sum --check "$GUNGRAUN_ARCHIVE.tar.gz.sha256"
tar -xzf "$GUNGRAUN_ARCHIVE.tar.gz"
mkdir -p "$HOME/.local/bin"
install -m 755 "$GUNGRAUN_ARCHIVE/gungraun-runner" \
  "$HOME/.local/bin/gungraun-runner"
```

Add that installation directory to `PATH`. Valgrind must also be installed on a
supported platform. Installing the existing upstream `0.20.1` prebuilt binary
does not provide this feature. A no-Rust consumer using `setup-gungraun` must
not rely on automatic version detection from `Cargo.toml`; use an explicit
version containing the feature, or install the fork runner separately and set
`runner-strategy: none` when using the action only for Valgrind.

With the pinned runner and Valgrind already installed, a CI job can build the
target, enforce the manifest, and retain evidence even on failure:

```yaml
- name: Build workloads
  run: |
      cmake -S perf -B perf/build -DCMAKE_BUILD_TYPE=Release
      cmake --build perf/build
- name: Enforce reviewed performance limits
  run: gungraun-runner check --config perf/perf-guard.toml
- name: Preserve profiles and summaries
  if: always()
  uses: actions/upload-artifact@v7
  with:
      name: instruction-guard
      path: perf/target/gungraun
```

## Migrating an external four-case harness

Move command registration and reviewed caps into one manifest. The following
shape uses illustrative counts only; **these are not approved application
limits**:

```toml
schema_version = 1

[defaults]
program = "build/icount/bench/icount/hft_icount"
cwd = "."
expected_exit = 0
[defaults.env]
LC_ALL = "C"
[defaults.callgrind]
entry_point = "hft_perf_guard_region"

[[cases]]
id = "Quote.Single.Owner"
args = ["--case", "Quote.Single.Owner"]
[cases.callgrind.hard_limits]
Ir = 100_000_000

[[cases]]
id = "Quote.Single.Kernel"
args = ["--case", "Quote.Single.Kernel"]
[cases.callgrind.hard_limits]
Ir = 30_000_000

[[cases]]
id = "Pending.Quiet.Tick"
args = ["--case", "Pending.Quiet.Tick"]
[cases.callgrind.hard_limits]
Ir = 30_000

[[cases]]
id = "Quote.Transition.FourPositionsPerBalance"
args = ["--case", "Quote.Transition.FourPositionsPerBalance"]
[cases.callgrind.hard_limits]
Ir = 15_000_000
```

The dedicated Rust registration file, its Cargo manifest/lockfile, and scripts
used only to compile that harness can then be removed. Remove `just`
installation only if no other job uses it. A consumer-side completeness/cap
checker becomes unnecessary when its contract is covered by `check`; retain
checks that verify additional application-specific facts.

Keep the C++ workload executable and correctness assertions, its normal build,
layout CTest checks, reviewed reference measurements, and separate native
throughput/latency/RSS gates. Instruction counts do not replace those gates.
Adding another declared case extends the required set; a strict run with a
missing limit fails rather than accepting partial coverage.

[multi-threaded and multi-process measurement]:
    ../library_benchmarks/threads_and_subprocesses.md
