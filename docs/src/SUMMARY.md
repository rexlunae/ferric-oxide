# The Ferric Oxide Book

[Introduction](./introduction.md)

# Ferric Oxide System

- [Implemented System](./ferric-oxide.md)
  - [Architecture and Components](./ferric-architecture.md)
  - [Build and Configuration](./ferric-build.md)
  - [Memory and CPU Protection](./ferric-memory.md)
  - [Registered Buffers, IOMMUs and Rings](./ferric-io.md)
  - [Kernel Tracing](./ferric-tracing.md)
  - [Kernel Async Executor (design)](./ferric-async.md)
  - [Tickless Scheduler and Real-Time (design)](./ferric-scheduler.md)
  - [Batched Asynchronous System Calls (design)](./ferric-async-syscalls.md)
  - [Virtualization (prepared)](./ferric-virt.md)
  - [Linux Userspace Compatibility (planned)](./ferric-linux-compat.md)
  - [Package Tooling: fox](./ferric-packaging.md)
  - [WebAssembly Interfaces](./ferric-wasm.md)
  - [Validation and Debugging](./ferric-testing.md)
    - [Test Harness](./ferric-harness.md)
    - [Baseline Benchmarks](./ferric-benchmarks.md)
  - [Hardware Bring-up](./ferric-hardware.md)
- [Roadmap](./ferric-roadmap.md)

# Introduction

- [Introducing Ferric Oxide](./introducing-redox.md)
  - [Our Goals](./our-goals.md)
  - [Our Philosophy](./philosophy.md)
  - [Why Ferric Oxide?](./why-a-new-os.md)
  - [Why Rust?](./why-rust.md)
  - [Use Cases](./redox-use-cases.md)
  - [Comparing Ferric Oxide to Other OSes](./how-redox-compares.md)
  - [Influences](./influences.md)

# Architecture and Design

- [System Design](./system-design.md)
  - [Microkernels](./microkernels.md)
  - [Boot Process](./boot-process.md)
  - [The Kernel](./kernel.md)
  - [System Services in User Space](./user-space.md)
  - [Communication](./communication.md)
  - [Memory Management](./memory.md)
  - [Scheduling](./scheduling.md)
  - [Drivers](./drivers.md)
  - [RedoxFS](./redoxfs.md)
  - [Windowing and Graphics](./graphics-windowing.md)
  - [Security](./security.md)
  - [Features](./features.md)

- [Schemes and Resources](./schemes-resources.md)
  - [Scheme-rooted Paths](./scheme-rooted-paths.md)
  - [Resources](./resources.md)
  - [Schemes](./schemes.md)
  - ["Everything is a File"](./everything-is-a-file.md)
  - [Stitching It All Together](./stitching-it-all-together.md)
  - [Scheme Operation](./scheme-operation.md)
  - [Event Scheme](./event-scheme.md)
  - [An Example](./example.md)

- [Programs and Libraries](./programs-libraries.md)
  - [Components](./components.md)
  - [Shell](./shell.md)
  - [System Tools](./system-tools.md)

# Getting Started

- [Getting started](./getting-started.md)
  - [Building Ferric Oxide](./building-redox.md)

# Contributing

- [Contributing](./contributing.md)

- [Best practices and guidelines](./best-practices.md)
  - [Writing docs correctly](./writing-docs-correctly.md)
  - [Style](./style.md)
  - [Rusting properly](./rusting-properly.md)
  - [Avoiding Panics](./avoiding-panics.md)
  - [Testing](./testing-practices.md)

- [Repository Structure](./repository-structure.md)
  - [Creating Proper Bug Reports](./creating-proper-bug-reports.md)
  - [Creating Proper Pull Requests](./creating-proper-pull-requests.md)
  - [Filing Issues](./filing-issues.md)

# Building and Developing

- [The Build Process](./build-process.md)
  - [Configuration Settings](./configuration-settings.md)
  - [Build System Reference](./build-system-reference.md)
  - [Advanced Native Build](./advanced-build.md)
  - [Working with ARM64](./aarch64.md)
  - [Troubleshooting the Build](./troubleshooting.md)
  - [What the Build Does](./build-phases.md)

- [Developing for Redox](./developing-for-redox.md)
  - [Developer FAQ](./developer-faq.md)
  - [References](./references.md)
  - [Libraries and APIs](./libraries-apis.md)
  - [Coding and Building](./coding-and-building.md)
  - [Including Programs](./including-programs.md)
  - [Application Porting](./porting-applications.md)
  - [Performance](./performance.md)
  - [System Call Tracing](./syscall-debug.md)
