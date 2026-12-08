// SPDX-License-Identifier: MIT
//! rgit's own operating modes (issues #704, #590): settings git does not
//! have, all off by default.
//!
//! - `rgit.correctness = git | strict` ([`Correctness`]): `git` (the
//!   default) reproduces git, including the behaviour git's own test suite
//!   marks as a known breakage; `strict` behaves as those tests say it
//!   should (docs/modes/correctness.md lists the cases).
//! - `rgit.performance = default | fast | max` ([`Profile`]) plus one
//!   variable per knob, `rgit.performance.<knob>` ([`Performance`]): how
//!   much memory, how many threads, how much re-checking of what it
//!   reads and (only `max`) how much durability rgit trades for speed.
//!   The output for an intact repository never changes
//!   (docs/modes/performance.md).
//!
//! The environment variables `RGIT_CORRECTNESS` and `RGIT_PERFORMANCE`
//! win over the configuration (for benchmarks and test runs). An invalid
//! value is not fatal: [`Modes::resolve`] reports a warning and keeps the
//! default, so a typo can always be fixed with `rgit config`.
//!
//! The modes are resolved once, when a repository is opened (or once per
//! process by the command line), and handed to the code that needs them;
//! nothing here is process-wide state.

use bstr::ByteSlice;

use crate::env::Environment;
use crate::set::ConfigSet;

/// `rgit.correctness`: whether rgit reproduces git's known breakages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Correctness {
    /// Behave exactly like git, including the behaviour git's test suite
    /// marks with `test_expect_failure` (the default).
    #[default]
    Git,
    /// Behave as git's test suite says git *should* behave where git
    /// itself does not (yet).
    Strict,
}

impl Correctness {
    /// The value of `rgit.correctness` / `RGIT_CORRECTNESS` (`git`,
    /// `strict`), without regard to case.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Correctness> {
        match name.to_ascii_lowercase().as_str() {
            "git" => Some(Correctness::Git),
            "strict" => Some(Correctness::Strict),
            _ => None,
        }
    }

    /// The configuration value of this mode.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Correctness::Git => "git",
            Correctness::Strict => "strict",
        }
    }

    /// Whether this is [`Correctness::Strict`].
    #[must_use]
    pub fn is_strict(self) -> bool {
        self == Correctness::Strict
    }
}

/// `rgit.performance`: the preset of the performance knobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Profile {
    /// What git does (the default): git's limits for memory and threads.
    #[default]
    Default,
    /// More memory and threads, and commits read only as far as a
    /// command needs them ([`Performance::partial_commits`]); the result
    /// and durability are unchanged.
    Fast,
    /// [`Profile::Fast`] with larger budgets, and no `fsync` (unsafe: a
    /// crash or power loss can lose or damage recent writes).
    Max,
}

impl Profile {
    /// The value of `rgit.performance` / `RGIT_PERFORMANCE` (`default`,
    /// `fast`, `max`), without regard to case.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Profile> {
        match name.to_ascii_lowercase().as_str() {
            "default" => Some(Profile::Default),
            "fast" => Some(Profile::Fast),
            "max" => Some(Profile::Max),
            _ => None,
        }
    }

    /// The configuration value of this profile.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Profile::Default => "default",
            Profile::Fast => "fast",
            Profile::Max => "max",
        }
    }
}

/// The performance knobs (`rgit.performance.<knob>`). A thread count of
/// 0 means one thread per CPU.
///
/// Only knobs that measurably help are kept (docs/modes/performance.md
/// lists the measurements, also of the candidates that did not help).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Performance {
    /// The profile the knobs started from.
    pub profile: Profile,
    /// `rgit.performance.checkoutWorkers`: workers of a parallel checkout
    /// when `checkout.workers` is not set (git: 1, no parallel checkout;
    /// `fast`, `max`: 0, one per CPU).
    pub checkout_workers: usize,
    /// `rgit.performance.fsync`: whether files are flushed to disk where
    /// `core.fsync` (or `core.fsyncObjectFiles`) says so (default true;
    /// `max`: false, unsafe: a crash or power loss can lose or damage
    /// what was written last).
    pub fsync: bool,
    /// `rgit.performance.partialCommits`: whether a history walk that
    /// needs only the start of a commit (`log --oneline`, a walk limited
    /// to paths) decodes only that start of a packed commit (default
    /// false: the whole commit is inflated, which checks the end of its
    /// zlib stream and the stream's checksum, as git does; `fast`, `max`:
    /// true, so damage behind the first bytes of a commit goes unnoticed
    /// by these commands, `fsck` still finds it).
    pub partial_commits: bool,
}

impl Performance {
    /// The knobs of `profile`.
    #[must_use]
    pub fn of(profile: Profile) -> Performance {
        match profile {
            Profile::Default => Performance {
                profile,
                checkout_workers: 1,
                fsync: true,
                partial_commits: false,
            },
            Profile::Fast => Performance {
                profile,
                checkout_workers: 0,
                fsync: true,
                partial_commits: true,
            },
            Profile::Max => Performance {
                profile,
                checkout_workers: 0,
                fsync: false,
                partial_commits: true,
            },
        }
    }

    /// `threads` with 0 replaced by the number of CPUs.
    #[must_use]
    pub fn threads(threads: usize) -> usize {
        match threads {
            0 => std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            n => n,
        }
    }
}

impl Default for Performance {
    fn default() -> Self {
        Performance::of(Profile::Default)
    }
}

/// Both modes, resolved from the configuration and the environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modes {
    /// `rgit.correctness`.
    pub correctness: Correctness,
    /// `rgit.performance` and its knobs.
    pub performance: Performance,
}

/// Explicit choices that win over the environment and the configuration
/// (what a library caller sets on its open options).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ModeOverrides {
    /// The correctness mode, if chosen.
    pub correctness: Option<Correctness>,
    /// The performance profile, if chosen. The knobs are reset to the
    /// profile's values (individual `rgit.performance.<knob>` settings in
    /// the configuration still apply).
    pub profile: Option<Profile>,
}

/// The environment variable that overrides `rgit.correctness`.
pub const CORRECTNESS_ENV: &str = "RGIT_CORRECTNESS";
/// The environment variable that overrides `rgit.performance`.
pub const PERFORMANCE_ENV: &str = "RGIT_PERFORMANCE";

impl Modes {
    /// The modes from `config` and `env` (see the [module](self)):
    /// `overrides`, then the environment variables, then the
    /// configuration, then the defaults. Invalid values are skipped with a
    /// message in `warnings` (without the `warning: ` prefix).
    pub fn resolve(
        config: &ConfigSet,
        env: &dyn Environment,
        overrides: ModeOverrides,
        warnings: &mut Vec<String>,
    ) -> Modes {
        let correctness = overrides.correctness.unwrap_or_else(|| {
            choice(
                config,
                env,
                "rgit.correctness",
                CORRECTNESS_ENV,
                Correctness::from_name,
                "git, strict",
                warnings,
            )
            .unwrap_or_default()
        });
        let profile = overrides.profile.unwrap_or_else(|| {
            choice(
                config,
                env,
                "rgit.performance",
                PERFORMANCE_ENV,
                Profile::from_name,
                "default, fast, max",
                warnings,
            )
            .unwrap_or_default()
        });
        let mut performance = Performance::of(profile);
        let count = |name: &str, warnings: &mut Vec<String>| match config.ulong(name) {
            Ok(v) => v.map(|v| usize::try_from(v).unwrap_or(usize::MAX)),
            Err(e) => {
                warnings.push(e.to_string());
                None
            }
        };
        if let Some(v) = count("rgit.performance.checkoutWorkers", warnings) {
            performance.checkout_workers = v;
        }
        match config.bool("rgit.performance.fsync") {
            Ok(Some(v)) => performance.fsync = v,
            Ok(None) => {}
            Err(e) => warnings.push(e.to_string()),
        }
        match config.bool("rgit.performance.partialCommits") {
            Ok(Some(v)) => performance.partial_commits = v,
            Ok(None) => {}
            Err(e) => warnings.push(e.to_string()),
        }
        Modes {
            correctness,
            performance,
        }
    }

    /// The modes of the environment alone (no configuration at hand).
    pub fn from_env(env: &dyn Environment, warnings: &mut Vec<String>) -> Modes {
        Modes::resolve(&ConfigSet::new(), env, ModeOverrides::default(), warnings)
    }
}

/// The value of the enumerated setting `key` (overridden by the variable
/// `var` of `env`), or `None` when neither is set or the value is invalid.
fn choice<T>(
    config: &ConfigSet,
    env: &dyn Environment,
    key: &str,
    var: &str,
    parse: fn(&str) -> Option<T>,
    expected: &str,
    warnings: &mut Vec<String>,
) -> Option<T> {
    if let Some(v) = env.var(var).filter(|v| !v.is_empty()) {
        let text = v.to_string_lossy();
        if let Some(t) = parse(&text) {
            return Some(t);
        }
        warnings.push(format!(
            "ignoring invalid value '{text}' of {var} (expected one of: {expected})"
        ));
    }
    let entry = config.get(key)?;
    let text = entry.value.as_ref().map(|v| v.to_str_lossy().into_owned());
    match text.as_deref().and_then(parse) {
        Some(t) => Some(t),
        None => {
            warnings.push(format!(
                "ignoring invalid value '{}' of {key} (expected one of: {expected})",
                text.unwrap_or_default()
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MapEnv;
    use crate::origin::{Origin, Scope};

    fn config(text: &str) -> ConfigSet {
        crate::parse_bytes(text.as_bytes(), Origin::CommandLine, Scope::Command).unwrap()
    }

    fn resolve(text: &str, env: &[(&str, &str)]) -> (Modes, Vec<String>) {
        let mut warnings = Vec::new();
        let env = MapEnv::new(env.iter().copied());
        let m = Modes::resolve(&config(text), &env, ModeOverrides::default(), &mut warnings);
        (m, warnings)
    }

    #[test]
    fn defaults_are_git() {
        let (m, w) = resolve("", &[]);
        assert_eq!(m, Modes::default());
        assert_eq!(m.correctness, Correctness::Git);
        assert_eq!(m.performance, Performance::of(Profile::Default));
        assert!(w.is_empty());
    }

    #[test]
    fn config_sets_modes() {
        let (m, w) = resolve("[rgit]\ncorrectness = Strict\nperformance = fast\n", &[]);
        assert_eq!(m.correctness, Correctness::Strict);
        assert_eq!(m.performance, Performance::of(Profile::Fast));
        assert!(w.is_empty());
    }

    #[test]
    fn env_wins_over_config() {
        let (m, _) = resolve(
            "[rgit]\ncorrectness = strict\nperformance = fast\n",
            &[("RGIT_CORRECTNESS", "git"), ("RGIT_PERFORMANCE", "max")],
        );
        assert_eq!(m.correctness, Correctness::Git);
        assert_eq!(m.performance.profile, Profile::Max);
        assert!(!m.performance.fsync);
        assert!(m.performance.partial_commits);
    }

    #[test]
    fn empty_env_is_unset() {
        let (m, w) = resolve(
            "[rgit]\ncorrectness = strict\n",
            &[("RGIT_CORRECTNESS", "")],
        );
        assert_eq!(m.correctness, Correctness::Strict);
        assert!(w.is_empty());
    }

    #[test]
    fn overrides_win_over_env() {
        let mut warnings = Vec::new();
        let env = MapEnv::new([("RGIT_CORRECTNESS", "git"), ("RGIT_PERFORMANCE", "max")]);
        let m = Modes::resolve(
            &ConfigSet::new(),
            &env,
            ModeOverrides {
                correctness: Some(Correctness::Strict),
                profile: Some(Profile::Default),
            },
            &mut warnings,
        );
        assert_eq!(m.correctness, Correctness::Strict);
        assert_eq!(m.performance, Performance::default());
    }

    #[test]
    fn knobs_override_the_profile() {
        let (m, w) = resolve(
            "[rgit \"performance\"]\nfsync = false\ncheckoutWorkers = 0\npartialCommits = true\n",
            &[],
        );
        assert_eq!(m.performance.profile, Profile::Default);
        assert_eq!(m.performance.checkout_workers, 0);
        assert!(!m.performance.fsync);
        assert!(m.performance.partial_commits);
        assert!(w.is_empty());
        // The whole commit is read by default, and where the knob says so.
        assert!(!Performance::default().partial_commits);
        let (m, w) = resolve(
            "[rgit]\nperformance = fast\n[rgit \"performance\"]\npartialCommits = false\n",
            &[],
        );
        assert_eq!(m.performance.profile, Profile::Fast);
        assert!(!m.performance.partial_commits);
        assert!(w.is_empty());
    }

    #[test]
    fn invalid_values_warn_and_keep_defaults() {
        let (m, w) = resolve(
            "[rgit]\ncorrectness = sloppy\n[rgit \"performance\"]\ncheckoutWorkers = many\nfsync = maybe\n",
            &[("RGIT_PERFORMANCE", "turbo")],
        );
        assert_eq!(m, Modes::default());
        assert_eq!(w.len(), 4, "{w:?}");
        assert!(w[0].contains("'sloppy'") && w[0].contains("rgit.correctness"));
        assert!(w[1].contains("'turbo'") && w[1].contains("RGIT_PERFORMANCE"));
        assert!(w[2].contains("bad numeric config value 'many'"), "{}", w[2]);
        assert!(
            w[3].contains("bad boolean config value 'maybe'"),
            "{}",
            w[3]
        );
    }

    #[test]
    fn invalid_env_falls_back_to_config() {
        let (m, w) = resolve("[rgit]\nperformance = fast\n", &[("RGIT_PERFORMANCE", "x")]);
        assert_eq!(m.performance.profile, Profile::Fast);
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn names_round_trip() {
        for c in [Correctness::Git, Correctness::Strict] {
            assert_eq!(Correctness::from_name(c.name()), Some(c));
        }
        for p in [Profile::Default, Profile::Fast, Profile::Max] {
            assert_eq!(Profile::from_name(p.name()), Some(p));
        }
    }
}
