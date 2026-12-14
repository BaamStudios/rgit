# Library purity

A program that embeds rgit runs it in its own process, often on many
repositories from many threads. Library code therefore must not touch state
of that process that the caller did not hand over (ADR 0005, sections 4 and
5). `scripts/check-lib-purity.py` checks this in CI (job `lib-purity` in
`.github/workflows/ci.yml`, issue #734).

## What is checked

Every crate below `crates/` except the programs and test tools (`rgit-cli`,
`rgit-difftest`, `rgit-simcheck`, `rgit-test-tool`). New crates, such as
`rgit-porcelain`, are checked as soon as they exist.

Only code that ends up in the library is scanned: `src/**/*.rs` without
`src/main.rs` and `src/bin/`, and without test code (items under
`#[cfg(test)]`, `#[cfg(all(test, ...))]` or `#[test]`, and module files
loaded by `#[cfg(test)] mod name;`). `tests/`, `examples/` and `benches/` are
not scanned. Comments, doc comments (the rustdoc examples may print) and
string literals are skipped.

| Rule | Pattern names | Instead |
|---|---|---|
| Printing to the standard streams | `print!`, `println!`, `eprint!`, `eprintln!`, `dbg!`, `std::io::stdout`, `std::io::stderr` | return the data; warnings as `Diagnostic`; progress through the `Progress` callback |
| Ending the process | `std::process::exit`, `std::process::abort` | return an error |
| The process environment | `std::env::var`, `var_os`, `vars`, `vars_os`, `args`, `args_os`, `set_var`, `remove_var`, `temp_dir`, `home_dir`, `current_exe`; glob imports `std::env::*`, `std::process::*` | read through the `Environment` the repository was opened with |
| The current directory | `std::env::current_dir`, `std::env::set_current_dir`, `std::path::absolute` | take absolute paths, or a base directory as argument |
| Signal handlers and exit hooks | calls of `signal`, `sigaction`, `atexit`, `at_quick_exit`, `SetConsoleCtrlHandler` from `libc`, `nix`, `windows_sys`, `winapi`, `windows`; any use of `signal_hook`, `ctrlc` | leave them to the program (the command line installs them) |
| Process-wide state | `static mut NAME`; `static NAME` whose type mentions `Mutex`, `RwLock`, `OnceLock`, `OnceCell`, `LazyLock`, `Lazy`, `Once`, `Cell`, `RefCell`, `UnsafeCell`, `Condvar` or an atomic; `thread_local! NAME` | keep settings and state in a value the caller owns (the repository handle, an options struct) |

Paths are matched after resolving their first segment through the file's
`use` declarations, so `use std::env; env::var(..)`, `use std::env::var;
var(..)` and `std::env::var(..)` are all `std::env::var`, while a method
such as `Command::current_dir` or `Environment::var` is not a finding.

## Programs the library starts

A child process inherits the environment of the process unless told
otherwise, which the check cannot see. Library code therefore starts
programs through one helper: `rgit_fs::spawn::ChildEnv` describes the
environment a child gets (inherit, or empty; then variables set and
removed), `Environment::child_env` makes one from the environment a
repository was opened with, and `rgit_fs::spawn::command_with` (or
`ChildEnv::apply` right after a `Command` is made,
`rgit_transport::command::Command::child_env` for transport commands)
applies it before the caller's own variables. The handle keeps it as
`rgit_porcelain::Repo::child_env`; hooks (`Hooks::with_child_env`),
filter drivers (`Converter::child_env`), merge drivers
(`drivers::Host::child_env`), textconv (`run_textconv_with`), signature
programs (`Settings::child_env`, `run_with`), credential helpers, `ssh`,
remote helpers and local service programs take it from there or from the
`Environment` of their settings; `core.alternateRefsCommand`
(`LocalRepo::set_child_env`) and askpass programs
(`HelperCredentials::with_child_env`, `SystemPrompter::with_child_env`)
as well.

```rust
use rgit_config::{Environment, MapEnv};
use rgit_fs::spawn::command_with;

let env = MapEnv::new([("PATH", "/usr/bin:/bin")]);
// An empty environment with PATH only, then what this call adds.
let mut cmd = command_with("true", None, &env.child_env());
cmd.env("GIT_DIR", ".");
```

## The allowlist

The plumbing crates still contain such code where it is a switch only the
command line sets, a facility of the process or a cache without settings
(see [architecture](architecture.md#process-wide-state)). Known findings are
listed in `ci/lib-purity-allow.txt`, one line per occurrence:

```
crates/rgit-version/src/lib.rs:static AGENT  #724 GIT_USER_AGENT set once by the host (rgit_version::set_user_agent)
crates/rgit-lib/src/repository.rs:std::path::absolute  #734 resolves the path argument once when opening (ADR 0005 section 5)
```

- `<path>` is relative to the repository root, `<pattern>` is the pattern
  name from the table above (for statics `static NAME`, `static mut NAME` or
  `thread_local! NAME`). A file with three tolerated `eprintln!` lists the
  line three times, so a fourth one fails.
- Every entry needs an issue reference: the issue that removes it, or #734
  for an exception that stays (an immutable lazy table, a per-thread buffer
  kept for speed, the `SystemEnv` that is the process environment on
  purpose). Write the reason after the issue.
- A finding that is not listed fails the job with file, line and rule. An
  entry that matches nothing any more is reported as a notice: remove it in
  the change that removed the code.
- `scripts/check-lib-purity.py --update` rewrites the file from the current
  findings. Reasons of the entries that still match are kept; new entries get
  `#724` and the rule as reason (`--issue <n>` chooses another issue). Review
  the diff of the allowlist like code: a new line is a new exception.
- `scripts/check-lib-purity.py --list` prints every finding with its line.

## Limits

The scanner is a small tokenizer, not the compiler. It does not expand
macros, does not follow re-exports between crates and ignores `use` scoping
(an alias declared anywhere in a file applies to the whole file). A static
whose state hides behind a type alias or a wrapper struct is not recognised.
The check catches the usual forms; review still has to look at the rest.

## The serving path

`rgit::serve` and what it calls (`rgit-ingest`, `rgit_server::pack_gen`, the
library receive-pack backend) start no child process. The `spawn` rule of
the script reports `std::process::Command`, `std::process::Child`,
`rgit_fs::spawn::*` and `rgit_hook::*` in these files; it has no allowlist
(see `SPAWN_FREE` in the script and `docs/serving.md`).
