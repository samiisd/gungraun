<h1 align="center">Gungraun</h1>

<div align="center">High-precision, one-shot and consistent benchmarking framework for Rust</div>

<div align="center">
    <a href="https://docs.rs/crate/gungraun/">Released API Docs</a>
    |
    <a href="https://github.com/gungraun/gungraun/blob/main/CHANGELOG.md">Changelog</a>
</div>
<br>
<div align="center">
    <a href="https://github.com/gungraun/gungraun/actions/workflows/cicd.yml">
        <img src="https://github.com/gungraun/gungraun/actions/workflows/cicd.yml/badge.svg" alt="GitHub branch checks state"/>
    </a>
    <a href="https://crates.io/crates/gungraun">
        <img src="https://img.shields.io/crates/v/gungraun.svg" alt="Crates.io"/>
    </a>
    <a href="https://docs.rs/gungraun/">
        <img src="https://docs.rs/gungraun/badge.svg" alt="docs.rs"/>
    </a>
    <a href="https://github.com/rust-lang/rust">
        <img src="https://img.shields.io/badge/MSRV-1.88.0-brightgreen" alt="MSRV"/>
    </a>
</div>

Gungraun uses Valgrind's profiling tools and Linux perf to provide precise
measurements of Rust code.

This is the benchmark binary needed by the
[Gungraun library](https://crates.io/crates/gungraun). Please see there for
further details.

## Standalone binary benchmarks

This development version also runs external executables directly from a
versioned TOML manifest, without a consumer Rust harness or Cargo project:

```shell
gungraun-runner run --config perf-guard.toml
gungraun-runner check --config perf-guard.toml
```

`run` captures measurements and identifies uncapped cases. `check` requires
reviewed limits and complete current results for every declared case. The
frontend supports Callgrind instruction/cache/branch metrics and native Linux
perf through the existing execution, parsing, regression, and summary engines.
Existing instruction-only manifests remain compatible.

Use absolute limits without a reference, or capture an explicit named reference
and compare fresh measurements with percentage limits:

```shell
gungraun-runner run --config perf-guard.toml --save-baseline reviewed
gungraun-runner check --config perf-guard.toml --baseline reviewed
```

Checks cannot save or replay baselines. Missing required metrics and references
fail rather than silently weakening a guard. Native perf measures the whole
process and needs hardware-specific references; it is separate from Callgrind's
simulated execution.

See the [standalone guide] and [C/CMake example]. The published upstream
`0.20.1` runner does not include these commands; use a build containing this
feature. Existing Rust/Cargo benchmark invocation remains unchanged.

[standalone guide]: ../../docs/src/benchmarks/binary_benchmarks/standalone.md
[C/CMake example]: ../../examples/standalone
