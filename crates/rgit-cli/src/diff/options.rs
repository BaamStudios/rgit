// SPDX-License-Identifier: MIT
//! The options all diff commands share (Documentation/diff-options.adoc),
//! parsed one argument at a time so that each command can mix in its own
//! options and arguments.

use rgit_diff::diffcore::{self, Detect, filter::DiffFilter, parse_score};

use crate::Die;
use crate::messages::diff as msg;

/// What the command line asked for.
#[derive(Debug, Clone, Default)]
pub struct DiffOpts {
    pub raw: bool,
    pub patch: bool,
    pub name_only: bool,
    pub name_status: bool,
    pub numstat: bool,
    pub stat: bool,
    pub shortstat: bool,
    pub summary: bool,
    /// `-s`: no output at all.
    pub no_output: bool,
    pub nul: bool,
    pub recursive: bool,
    pub show_trees: bool,
    pub reverse: bool,
    pub exit_code: bool,
    pub quiet: bool,
    /// `--abbrev[=<n>]`: `Some(None)` for the default length, `Some(Some(0))`
    /// for full names.
    pub abbrev: Option<Option<usize>>,
    pub full_index: bool,
    pub context: Option<usize>,
    pub interhunk: Option<usize>,
    pub indent_heuristic: Option<bool>,
    /// `--minimal` (it also selects Myers); the other algorithm options
    /// reset it.
    pub minimal: Option<bool>,
    /// `--patience`, `--histogram`, `--anchored`, `--diff-algorithm`.
    pub algorithm: Option<rgit_diff::Algorithm>,
    /// `--anchored=<text>`, in order.
    pub anchors: Vec<Vec<u8>>,
    pub src_prefix: Option<Vec<u8>>,
    pub dst_prefix: Option<Vec<u8>>,
    pub no_prefix: bool,
    pub default_prefix: bool,
    pub stat_width: Option<usize>,
    pub stat_name_width: Option<usize>,
    pub stat_graph_width: Option<usize>,
    pub stat_count: Option<usize>,
    /// `--color[=<when>]` / `--no-color`.
    pub color: Option<rgit_config::color::ColorBool>,
    /// `-M`, `-C` or `--no-renames`, when given.
    pub detect: Option<Detect>,
    /// The score of `-M<n>` / `-C<n>`.
    pub rename_score: Option<u32>,
    /// `--find-copies-harder` (or `-C` twice).
    pub copies_harder: bool,
    /// `-B[<n>][/<m>]`: break and merge score.
    pub break_rewrites: Option<(u32, u32)>,
    /// `-l<n>`.
    pub rename_limit: Option<usize>,
    /// `--[no-]rename-empty`.
    pub rename_empty: Option<bool>,
    /// `-S<string>` (`false`) or `-G<regex>` (`true`).
    pub pickaxe: Option<(bool, String)>,
    /// Both `-S` and `-G` were given (an error).
    pub pickaxe_both: bool,
    /// `log -i` / `--regexp-ignore-case`: `-S`/`-G` ignore case.
    pub pickaxe_icase: bool,
    pub pickaxe_all: bool,
    pub pickaxe_regex: bool,
    /// `--find-object=<object>`, unresolved.
    pub find_object: Vec<String>,
    /// The objects of `find_object` (see [`DiffOpts::resolve_objects`]).
    pub found_objects: Vec<rgit_hash::ObjectId>,
    /// `-D` / `--irreversible-delete`.
    pub irreversible_delete: bool,
    /// `--diff-filter=...`.
    pub diff_filter: DiffFilter,
    /// `-w`, `-b`, `--ignore-space-at-eol`, `--ignore-cr-at-eol`.
    pub whitespace: rgit_diff::Whitespace,
    pub ignore_blank_lines: bool,
    /// `-I<regex>`, compiled.
    pub ignore_regex: Vec<regex::bytes::Regex>,
    /// `--ignore-submodules[=<when>]`, unparsed.
    pub ignore_submodules: Option<String>,
    /// `--submodule[=<format>]`.
    pub submodule_format: Option<SubmoduleFormat>,
    /// `--check`.
    pub check: bool,
    /// `--ws-error-highlight=<kinds>` (`color::HIGHLIGHT_*` bits).
    pub ws_error_highlight: Option<u8>,
    /// `--word-diff[=<mode>]`, `--color-words`.
    pub word_diff: Option<super::words::Mode>,
    /// `--word-diff-regex`, `--color-words=<regex>`.
    pub word_regex: Option<rgit_diff::WordRegex>,
    /// `--color-moved[=<mode>]`: `Some(None)` without a mode.
    pub color_moved: Option<Option<super::moved::Mode>>,
    /// `--color-moved-ws=<modes>`.
    pub color_moved_ws: Option<super::moved::MovedWs>,
    /// The options are format-patch's (it reads `diff.relative`).
    pub format_patch: bool,
    /// `--compact-summary` (implies `--stat`).
    pub compact_summary: bool,
    /// `--relative[=<path>]` (`Some(Some(..))`) or `--no-relative`
    /// (`Some(None)`).
    pub relative: Option<Option<Option<String>>>,
    /// `--line-prefix=<prefix>`.
    pub line_prefix: Option<Vec<u8>>,
    /// `--output-indicator-new/old/context=<char>`.
    pub indicators: [Option<u8>; 3],
    /// `-a` / `--text`.
    pub text: bool,
    /// `--ita-invisible-in-index` (`true`) / `--ita-visible-in-index`.
    pub ita_invisible: Option<bool>,
    /// `-W` / `--function-context`.
    pub function_context: Option<bool>,
    /// `--max-depth` was given (it implies `-r`).
    pub max_depth_given: bool,
    /// `--max-depth=<n>` (`-1`: no limit).
    pub max_depth: Option<usize>,
    /// `-O<orderfile>` (`/dev/null` cancels `diff.orderFile`).
    pub orderfile: Option<String>,
    /// `--output=<file>`.
    pub output: Option<String>,
    /// `--rotate-to=<path>` (`false`) or `--skip-to=<path>` (`true`).
    pub rotate_to: Option<(bool, String)>,
    /// Commands that diff many commits (`log`, `show`, `diff-tree
    /// --stdin`): a `--rotate-to`/`--skip-to` path missing from a diff
    /// starts at the next path in sort order instead of failing.
    pub rotate_lenient: bool,
    /// `--dirstat`, `-X`, `--cumulative`, `--dirstat-by-file`: the
    /// parameters given, in order (applied over `diff.dirstat`).
    pub dirstat: Option<Vec<String>>,
    /// `--[no-]textconv` (`git diff` defaults to on).
    pub textconv: Option<bool>,
    /// `--[no-]ext-diff` (`git diff` defaults to on).
    pub ext_diff: Option<bool>,
    /// `--binary`: binary patches.
    pub binary: bool,
}

/// How submodule changes are shown (`--submodule`, `diff.submodule`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleFormat {
    /// `Subproject commit <id>` lines.
    Short,
    /// The commits in the range, like `git submodule summary`.
    Log,
    /// The diff of the submodule's contents.
    Diff,
}

impl SubmoduleFormat {
    pub fn parse(value: &str) -> Option<SubmoduleFormat> {
        match value {
            "short" => Some(SubmoduleFormat::Short),
            "log" => Some(SubmoduleFormat::Log),
            "diff" => Some(SubmoduleFormat::Diff),
            _ => None,
        }
    }
}

/// A score option's value (`-M<n>`, `--find-copies=<n>`): the whole value
/// must be a score.
fn score_value(value: &str, option: &str) -> Result<u32, Die> {
    match parse_score(value) {
        // A score of 0 (like none at all) means the default.
        (Some(s), "") => Ok(if s == 0 {
            diffcore::DEFAULT_RENAME_SCORE
        } else {
            s
        }),
        _ => Err(usage_exit(msg::invalid_score(option))),
    }
}

/// `-B` values: `[<n>][/<m>]`; 0 or nothing means the default.
fn break_value(value: &str) -> Result<(u32, u32), Die> {
    let bad = || usage_exit(msg::BREAK_FORM.to_string());
    let (n, rest) = parse_score(value);
    let (m, rest) = match rest.strip_prefix('/') {
        Some(r) => parse_score(r),
        None if rest.is_empty() => (None, ""),
        None => return Err(bad()),
    };
    if !rest.is_empty() {
        return Err(bad());
    }
    let or = |v: Option<u32>, d: u32| v.filter(|&v| v != 0).unwrap_or(d);
    Ok((
        or(n, diffcore::DEFAULT_BREAK_SCORE),
        or(m, diffcore::DEFAULT_MERGE_SCORE),
    ))
}

/// An integer with an optional `k`/`m`/`g` suffix (`-l`).
fn magnitude(value: &str) -> Option<usize> {
    let (num, factor) = match value.as_bytes().last() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1024),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1024 * 1024),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1024 * 1024 * 1024),
        _ => (value, 1),
    };
    let n: i64 = num.parse().ok()?;
    usize::try_from(n.max(0)).ok()?.checked_mul(factor)
}

/// The output formats after resolving overrides and the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Formats {
    pub raw: bool,
    pub patch: bool,
    pub name_only: bool,
    pub name_status: bool,
    pub numstat: bool,
    pub stat: bool,
    pub shortstat: bool,
    pub summary: bool,
    /// `--check`: whitespace errors instead of any other format.
    pub check: bool,
    pub dirstat: bool,
}

impl Formats {
    /// Whether any format needs file contents.
    pub fn needs_content(&self) -> bool {
        self.patch || self.numstat || self.stat || self.shortstat || self.check || self.dirstat
    }

    /// Any output at all.
    pub fn any(&self) -> bool {
        self.raw
            || self.patch
            || self.name_only
            || self.name_status
            || self.numstat
            || self.stat
            || self.shortstat
            || self.summary
            || self.check
            || self.dirstat
    }
}

/// An option error: text for stderr and the exit code.
pub fn usage_exit(text: String) -> Die {
    let _ = std::io::Write::write_all(&mut std::io::stderr(), &rgit_bstr::to_bytes(&text));
    Die::Exit(rgit_options::EXIT_USAGE)
}

/// A `--dirstat` parameter list with errors is fatal.
fn dirstat_check(value: &str) -> Result<(), Die> {
    let errors = super::dirstat::Params::default().apply(value);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Die::Fatal(msg::dirstat_option_errors(&errors.concat())))
    }
}

/// A word regex (POSIX extended syntax); an invalid one is fatal.
pub fn word_regex(pattern: &str) -> Result<rgit_diff::WordRegex, Die> {
    rgit_porcelain::diff::driver::word_regex(pattern).map_err(|e| Die::Fatal(e.to_string()))
}

/// An `-I` expression (POSIX extended syntax).
fn ignore_regex(pattern: &str) -> Option<regex::bytes::Regex> {
    let translated = rgit_revwalk::walk::grep::translate(pattern, true).ok()?;
    regex::bytes::RegexBuilder::new(&translated)
        .unicode(false)
        .multi_line(true)
        .build()
        .ok()
}

/// `-U<n>` / `--unified=<n>`.
fn context_number(value: &str) -> Result<usize, Die> {
    match value.parse::<i64>() {
        Ok(n) if n < 0 => Err(usage_exit(msg::expects_non_negative("--unified"))),
        _ => number(value, "--unified"),
    }
}

fn number(value: &str, option: &str) -> Result<usize, Die> {
    value
        .parse::<usize>()
        .map_err(|_| usage_exit(msg::expects_numerical(option)))
}

impl DiffOpts {
    fn format(&mut self) -> &mut Self {
        self.no_output = false;
        self
    }

    /// Parse one argument. Returns `Ok(false)` when it is not a diff option.
    pub fn parse_arg(&mut self, arg: &str) -> Result<bool, Die> {
        match arg {
            "-p" | "-u" | "--patch" => self.format().patch = true,
            "-s" | "--no-patch" => {
                *self = DiffOpts {
                    no_output: true,
                    raw: false,
                    patch: false,
                    name_only: false,
                    name_status: false,
                    numstat: false,
                    stat: false,
                    shortstat: false,
                    summary: false,
                    check: false,
                    dirstat: None,
                    ..std::mem::take(self)
                };
            }
            "--raw" => self.format().raw = true,
            "--patch-with-raw" => {
                self.format().raw = true;
                self.patch = true;
            }
            "--patch-with-stat" => {
                self.format().stat = true;
                self.patch = true;
            }
            "--numstat" => self.format().numstat = true,
            "--shortstat" => self.format().shortstat = true,
            "--summary" => self.format().summary = true,
            "--name-only" => self.name_only = true,
            "--name-status" => self.name_status = true,
            "--check" => self.check = true,
            "-a" | "--text" => self.text = true,
            "--no-text" => self.text = false,
            "--ita-invisible-in-index" => self.ita_invisible = Some(true),
            "--ita-visible-in-index" => self.ita_invisible = Some(false),
            "-W" | "--function-context" => self.function_context = Some(true),
            "--no-function-context" => self.function_context = Some(false),
            "--dirstat" | "-X" => {
                self.format().dirstat.get_or_insert_with(Vec::new);
            }
            "--cumulative" => self
                .format()
                .dirstat
                .get_or_insert_with(Vec::new)
                .push("cumulative".into()),
            "--dirstat-by-file" => self
                .format()
                .dirstat
                .get_or_insert_with(Vec::new)
                .push("files".into()),
            "--relative" => self.relative = Some(Some(None)),
            "--no-relative" => self.relative = Some(None),
            "--compact-summary" => {
                self.format().stat = true;
                self.compact_summary = true;
            }
            "--color-moved" => self.color_moved = Some(None),
            "--no-color-moved" => self.color_moved = Some(Some(super::moved::Mode::No)),
            "--no-color-moved-ws" => {
                self.color_moved_ws = Some(super::moved::MovedWs::default());
            }
            "--word-diff" => {
                if self.word_diff.is_none() {
                    self.word_diff = Some(super::words::Mode::Plain);
                }
            }
            "--color-words" => {
                self.word_diff = Some(super::words::Mode::Color);
                self.color = Some(rgit_config::color::ColorBool::Always);
            }
            "-z" => self.nul = true,
            "-r" => self.recursive = true,
            "-t" => self.show_trees = true,
            "-R" => self.reverse = true,
            "--exit-code" => self.exit_code = true,
            "--no-exit-code" => self.exit_code = false,
            "--quiet" => self.quiet = true,
            "--full-index" => self.full_index = true,
            "--abbrev" => self.abbrev = Some(None),
            "--no-abbrev" => self.abbrev = Some(Some(0)),
            "--minimal" => self.set_algorithm(rgit_diff::Algorithm::Myers, true),
            "--no-minimal" => self.minimal = Some(false),
            "--patience" => self.set_algorithm(rgit_diff::Algorithm::Patience, false),
            "--histogram" => self.set_algorithm(rgit_diff::Algorithm::Histogram, false),
            "--indent-heuristic" => self.indent_heuristic = Some(true),
            "--no-indent-heuristic" => self.indent_heuristic = Some(false),
            "--no-prefix" => self.no_prefix = true,
            "--default-prefix" => self.default_prefix = true,
            "--myers" | "--default" => {}
            "--binary" => {
                self.format().patch = true;
                self.binary = true;
            }
            "--textconv" => self.textconv = Some(true),
            "--no-textconv" => self.textconv = Some(false),
            "--ext-diff" => self.ext_diff = Some(true),
            "--no-ext-diff" => self.ext_diff = Some(false),
            "--no-renames" => self.detect = Some(Detect::Off),
            "-M" | "--find-renames" => {
                // Without a number the score is the default again.
                self.rename_score = Some(diffcore::DEFAULT_RENAME_SCORE);
                self.detect = Some(Detect::Renames);
            }
            "-C" | "--find-copies" => {
                self.rename_score = Some(diffcore::DEFAULT_RENAME_SCORE);
                if self.detect == Some(Detect::Copies) {
                    self.copies_harder = true;
                }
                self.detect = Some(Detect::Copies);
            }
            "--find-copies-harder" => self.copies_harder = true,
            "--ignore-submodules" => self.ignore_submodules = Some("all".to_owned()),
            "--submodule" => self.submodule_format = Some(SubmoduleFormat::Log),
            "-B" | "--break-rewrites" => {
                self.break_rewrites =
                    Some((diffcore::DEFAULT_BREAK_SCORE, diffcore::DEFAULT_MERGE_SCORE));
            }
            "--rename-empty" => self.rename_empty = Some(true),
            "--no-rename-empty" => self.rename_empty = Some(false),
            "--pickaxe-all" => self.pickaxe_all = true,
            "--pickaxe-regex" => self.pickaxe_regex = true,
            "-D" | "--irreversible-delete" => self.irreversible_delete = true,
            "-w" | "--ignore-all-space" => self.whitespace.all = true,
            "--no-ignore-all-space" => self.whitespace.all = false,
            "-b" | "--ignore-space-change" => self.whitespace.change = true,
            "--no-ignore-space-change" => self.whitespace.change = false,
            "--ignore-space-at-eol" => self.whitespace.at_eol = true,
            "--no-ignore-space-at-eol" => self.whitespace.at_eol = false,
            "--ignore-cr-at-eol" => self.whitespace.cr_at_eol = true,
            "--no-ignore-cr-at-eol" => self.whitespace.cr_at_eol = false,
            "--ignore-blank-lines" => self.ignore_blank_lines = true,
            "--no-ignore-blank-lines" => self.ignore_blank_lines = false,
            "--no-ignore-matching-lines" => self.ignore_regex.clear(),
            _ => {
                if let Some(c) = crate::color::parse_arg(arg) {
                    self.color = Some(c?);
                    return Ok(true);
                }
                return self.parse_valued(arg);
            }
        }
        Ok(true)
    }

    /// An algorithm option; it also ends earlier `--anchored` options.
    fn set_algorithm(&mut self, algorithm: rgit_diff::Algorithm, minimal: bool) {
        self.algorithm = Some(algorithm);
        self.minimal = Some(minimal);
        self.anchors.clear();
    }

    fn parse_valued(&mut self, arg: &str) -> Result<bool, Die> {
        if let Some(v) = arg.strip_prefix("--diff-algorithm=") {
            let (algorithm, minimal) = rgit_diff::Algorithm::parse(v)
                .ok_or_else(|| usage_exit(msg::BAD_DIFF_ALGORITHM.to_string()))?;
            // Unlike `--patience`, this keeps earlier anchors (they apply
            // when the algorithm is patience).
            self.algorithm = Some(algorithm);
            self.minimal = Some(minimal);
        } else if let Some(v) = arg.strip_prefix("--anchored=") {
            self.algorithm = Some(rgit_diff::Algorithm::Patience);
            self.minimal = Some(false);
            self.anchors.push(crate::argv::bytes(v));
        } else if let Some(v) = arg.strip_prefix("--abbrev=") {
            let n = v
                .parse::<i64>()
                .map_err(|_| usage_exit(msg::expects_numerical("--abbrev")))?;
            self.abbrev = Some(Some(usize::try_from(n.max(0)).unwrap_or(0)));
        } else if let Some(v) = arg.strip_prefix("--unified=") {
            self.context = Some(context_number(v)?);
            self.format().patch = true;
        } else if let Some(v) = arg.strip_prefix("-U") {
            if !v.is_empty() {
                self.context = Some(context_number(v)?);
            }
            self.format().patch = true;
        } else if arg == "--unified" {
            self.format().patch = true;
        } else if let Some(v) = arg.strip_prefix("--inter-hunk-context=") {
            self.interhunk = Some(
                magnitude(v)
                    .filter(|_| !v.starts_with('-'))
                    .ok_or_else(|| usage_exit(msg::expects_magnitude("inter-hunk-context")))?,
            );
        } else if let Some(v) = arg.strip_prefix("--src-prefix=") {
            self.src_prefix = Some(crate::argv::bytes(v));
        } else if let Some(v) = arg.strip_prefix("--dst-prefix=") {
            self.dst_prefix = Some(crate::argv::bytes(v));
        } else if arg == "--stat" {
            self.format().stat = true;
        } else if let Some(v) = arg.strip_prefix("--stat=") {
            let mut parts = v.splitn(3, ',');
            let bad = || usage_exit(msg::invalid_stat_value(v));
            let mut field = |slot: &mut Option<usize>| -> Result<(), Die> {
                if let Some(p) = parts.next() {
                    *slot = Some(p.parse::<usize>().map_err(|_| bad())?);
                }
                Ok(())
            };
            field(&mut self.stat_width)?;
            field(&mut self.stat_name_width)?;
            field(&mut self.stat_count)?;
            self.format().stat = true;
        } else if let Some(v) = arg.strip_prefix("--stat-width=") {
            // A negative width means the default.
            self.stat_width = match v.parse::<i64>() {
                Ok(n) if n < 0 => None,
                _ => Some(number(v, "--stat-width")?),
            };
            self.format().stat = true;
        } else if let Some(v) = arg.strip_prefix("--stat-name-width=") {
            self.stat_name_width = Some(number(v, "--stat-name-width")?);
            self.format().stat = true;
        } else if let Some(v) = arg.strip_prefix("--stat-graph-width=") {
            self.stat_graph_width = Some(number(v, "--stat-graph-width")?);
            self.format().stat = true;
        } else if let Some(v) = arg.strip_prefix("--stat-count=") {
            self.stat_count = Some(number(v, "--stat-count")?);
            self.format().stat = true;
        } else if let Some(v) = arg
            .strip_prefix("--find-renames=")
            .or_else(|| arg.strip_prefix("-M"))
        {
            self.rename_score = Some(score_value(v, "find-renames")?);
            self.detect = Some(Detect::Renames);
        } else if let Some(v) = arg
            .strip_prefix("--find-copies=")
            .or_else(|| arg.strip_prefix("-C"))
        {
            self.rename_score = Some(score_value(v, "find-copies")?);
            if self.detect == Some(Detect::Copies) {
                self.copies_harder = true;
            }
            self.detect = Some(Detect::Copies);
        } else if let Some(v) = arg
            .strip_prefix("--break-rewrites=")
            .or_else(|| arg.strip_prefix("-B"))
        {
            self.break_rewrites = Some(break_value(v)?);
        } else if let Some(v) = arg.strip_prefix("-l") {
            self.rename_limit =
                Some(magnitude(v).ok_or_else(|| usage_exit(msg::switch_expects_integer('l')))?);
        } else if let Some((grep, v)) = arg
            .strip_prefix("-S")
            .map(|v| (false, v))
            .or_else(|| arg.strip_prefix("-G").map(|v| (true, v)))
        {
            if v.is_empty() {
                return Err(usage_exit(msg::pickaxe_needs_argument(&arg[..2])));
            }
            self.pickaxe_both |= self.pickaxe.as_ref().is_some_and(|(g, _)| *g != grep);
            self.pickaxe = Some((grep, v.to_string()));
        } else if let Some(v) = arg
            .strip_prefix("--ignore-matching-lines=")
            .or_else(|| arg.strip_prefix("-I"))
        {
            let re = ignore_regex(v).ok_or_else(|| usage_exit(msg::invalid_ignore_regex(v)))?;
            self.ignore_regex.push(re);
        } else if let Some(v) = arg
            .strip_prefix("--dirstat=")
            .or_else(|| arg.strip_prefix("-X"))
        {
            dirstat_check(v)?;
            self.format()
                .dirstat
                .get_or_insert_with(Vec::new)
                .push(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--line-prefix=") {
            self.line_prefix = Some(crate::argv::bytes(v));
        } else if let Some((k, v)) = arg
            .strip_prefix("--output-indicator-new=")
            .map(|v| (0, v))
            .or_else(|| arg.strip_prefix("--output-indicator-old=").map(|v| (1, v)))
            .or_else(|| {
                arg.strip_prefix("--output-indicator-context=")
                    .map(|v| (2, v))
            })
        {
            self.indicators[k] = v.bytes().next();
        } else if let Some(v) = arg.strip_prefix("--max-depth=") {
            let n = v
                .parse::<i64>()
                .map_err(|_| usage_exit(msg::expects_numerical("--max-depth")))?;
            self.max_depth = usize::try_from(n).ok();
            self.max_depth_given = true;
        } else if let Some(v) = arg.strip_prefix("-O") {
            self.orderfile = Some(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--output=") {
            self.output = Some(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--rotate-to=") {
            self.rotate_to = Some((false, v.to_string()));
        } else if let Some(v) = arg.strip_prefix("--skip-to=") {
            self.rotate_to = Some((true, v.to_string()));
        } else if let Some(v) = arg.strip_prefix("--relative=") {
            self.relative = Some(Some(Some(v.to_string())));
        } else if let Some(v) = arg.strip_prefix("--dirstat-by-file=") {
            dirstat_check(v)?;
            let d = self.format().dirstat.get_or_insert_with(Vec::new);
            d.push("files".into());
            d.push(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--color-moved=") {
            let mode = super::moved::Mode::parse(v, false)
                .ok_or_else(|| usage_exit(msg::bad_color_moved(v)))?;
            self.color_moved = Some(Some(mode));
        } else if let Some(v) = arg.strip_prefix("--color-moved-ws=") {
            let ws = super::moved::MovedWs::parse(v)
                .map_err(|reason| usage_exit(msg::bad_color_moved_ws(&reason, v)))?;
            self.color_moved_ws = Some(ws);
        } else if let Some(v) = arg.strip_prefix("--word-diff=") {
            let mode =
                super::words::Mode::parse(v).map_err(|_| usage_exit(msg::bad_word_diff(v)))?;
            if mode == Some(super::words::Mode::Color) {
                self.color = Some(rgit_config::color::ColorBool::Always);
            }
            self.word_diff = mode;
        } else if let Some(v) = arg.strip_prefix("--word-diff-regex=") {
            self.word_regex = Some(word_regex(v)?);
            if self.word_diff.is_none() {
                self.word_diff = Some(super::words::Mode::Plain);
            }
        } else if let Some(v) = arg.strip_prefix("--color-words=") {
            self.word_regex = Some(word_regex(v)?);
            self.word_diff = Some(super::words::Mode::Color);
            self.color = Some(rgit_config::color::ColorBool::Always);
        } else if let Some(v) = arg.strip_prefix("--ws-error-highlight=") {
            let kinds = super::color::parse_highlight(v)
                .ok_or_else(|| usage_exit(msg::BAD_WS_ERROR_HIGHLIGHT.to_string()))?;
            self.ws_error_highlight = Some(kinds);
        } else if let Some(v) = arg.strip_prefix("--find-object=") {
            self.find_object.push(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--ignore-submodules=") {
            self.ignore_submodules = Some(v.to_owned());
        } else if let Some(v) = arg.strip_prefix("--submodule=") {
            self.submodule_format =
                Some(SubmoduleFormat::parse(v).ok_or_else(|| {
                    usage_exit(crate::messages::submodule::bad_submodule_format(v))
                })?);
        } else if let Some(v) = arg.strip_prefix("--diff-filter=") {
            self.diff_filter
                .parse_into(v)
                .map_err(|c| usage_exit(msg::unknown_change_class(c, v)))?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// The formats to produce; `default_patch` for `git diff`, raw
    /// otherwise. Fails when exclusive formats were combined.
    pub fn formats(&self, default_patch: bool) -> Result<Formats, Die> {
        let exclusive = [self.name_only, self.name_status, self.check, self.no_output]
            .iter()
            .filter(|&&b| b)
            .count();
        if exclusive > 1 {
            return Err(Die::Fatal(msg::EXCLUSIVE_FORMATS.to_string()));
        }
        if self.no_output || self.quiet {
            return Ok(Formats::default());
        }
        if self.name_only {
            return Ok(Formats {
                name_only: true,
                ..Formats::default()
            });
        }
        if self.name_status {
            return Ok(Formats {
                name_status: true,
                ..Formats::default()
            });
        }
        if self.check {
            return Ok(Formats {
                check: true,
                ..Formats::default()
            });
        }
        let mut f = Formats {
            raw: self.raw,
            patch: self.patch,
            numstat: self.numstat,
            dirstat: self.dirstat.is_some(),
            stat: self.stat,
            shortstat: self.shortstat,
            summary: self.summary,
            ..Formats::default()
        };
        if !f.any() {
            if default_patch {
                f.patch = true;
            } else {
                f.raw = true;
            }
        }
        Ok(f)
    }

    /// Resolve the `--find-object` names.
    pub fn resolve_objects(&mut self, repo: &mut crate::repository::Repo) -> Result<(), Die> {
        self.found_objects.clear();
        for name in &self.find_object {
            let id = repo
                .resolve(name)
                .ok_or_else(|| usage_exit(msg::unable_to_resolve(name)))?;
            self.found_objects.push(id);
        }
        Ok(())
    }

    /// Whether `--exit-code` semantics apply (also implied by `--quiet`).
    pub fn ignore_submodules(&self) -> Result<Option<rgit_submodule::Ignore>, Die> {
        self.ignore_submodules
            .as_deref()
            .map(crate::submodules::parse_ignore_arg)
            .transpose()
    }

    /// `git diff` runs textconv filters and external diff programs unless
    /// told otherwise.
    pub fn porcelain_drivers(&mut self) {
        self.textconv.get_or_insert(true);
        self.ext_diff.get_or_insert(true);
    }

    pub fn wants_exit_code(&self) -> bool {
        self.exit_code || self.quiet
    }
}
