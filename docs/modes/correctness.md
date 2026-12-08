# `rgit.correctness`: more correct than git

Issue: [#704](https://github.com/BaamStudios/rgit/issues/704). Overview and
precedence rules: [README.md](README.md).

git's own test suite marks behaviour that git gets wrong with
`test_expect_failure` ("known breakage"). rgit reproduces git by default,
including these breakages. With `rgit.correctness=strict` (or
`RGIT_CORRECTNESS=strict`) rgit behaves as the test says git *should*,
for the cases marked `fixed` below.

## Rules

- **Default stays git.** A known breakage that rgit happens to get right
  belongs behind `strict`; the default reproduces git's behaviour (output,
  exit code). The conformance runner reports such a case as `deviation from
  git` (strict pass, `--check`).
- **Exceptions** (`fixed (also default)`): where reproducing git's
  behaviour would be absurd (data loss, internal trace regions, copying a
  long help text of a Perl script), rgit keeps the correct behaviour in both
  modes. They are listed below with the reason and wait for an owner
  decision.
- **Upstream fixes.** When git fixes a breakage in a new release, the test
  turns into `test_expect_success`; after bumping the reference version the
  case passes in the reference pass and the behaviour moves from `strict`
  into the default (rgit-conformance `--update-baseline` drops it from the
  `correct` lines).
- **Tracking.** rgit-conformance runs a third pass, `--mode correct` (the
  strict pass with `RGIT_CORRECTNESS=strict`). Its baseline lines
  (`correct <script> <cases>`) are the cases expected to report `fixed`.

## What `strict` changes

| Command | git (default) | `strict` | Cases |
|---|---|---|---|
| `diff`, `diff-files`, `diff-index` with `--max-depth` against the index or the work tree | `fatal: max-depth is not supported for index diffs` / `... worktree diffs` | the changed files at most that many directories below the shortest matching pathspec item (no entries for directories, the index has none) | t4072 48-60, 62-74 |
| `branch -m` / `-c` from a branch whose name is not a valid reference name | `fatal: invalid branch name: '<name>'` | renames / copies it | t1430 12 |
| `shortlog --glob <pattern>` (detached value) | ``error: unknown option `--glob'`` + usage | same as `--glob=<pattern>` | t6018 94 |
| `log -z --pretty=tformat:...` with a diff (`--stat`, `-p`) | the NUL that ends an entry comes before the diff | the NUL comes after the diff | t4205 16 |
| `merge-one-file --help-all` | outside a repository `fatal: not a git repository ...`; inside the usage and exit 1 | the usage, exit 0 | t1517 207, 209 |
| `mergetool --help-all` | the usage on standard error, exit 1 | the usage, exit 0 | t1517 227, 229 |
| `submodule --help-all` | outside a repository `fatal: not a git repository ...`; inside the usage on standard error, exit 1 | the usage, exit 0 | t1517 351, 355 |

Commands that answer before they look for a repository (the `--help-all`
cases) read `rgit.correctness` from the configuration outside a repository
(system, global, `-c`) and the environment.

## Open owner questions (`fixed (also default)`)

| Case | git | rgit (both modes) | Why not reproduced |
|---|---|---|---|
| t1517 320, 322 `send-email -h` | the Perl script's own help text (no `usage:` prefix, about 90 lines), exit 1 | parse-options usage, exit 0 | would mean copying a long help text of git's Perl script |
| t1517 321, 323 `send-email --help-all` | outside: `Cannot run git format-patch from outside a repository`, exit 2; inside: format-patch's usage and `unable to open usage: ...` | usage, exit 0 | reproduces a crash-like path of the script |
| t3011 17 `ls-files -o 'untracked_*/'` | a wildcard pathspec ending in `/` does not match the files below a matching directory (only a literal prefix does) | lists them | pathspec bug; reproducible in rgit-pathspec if wanted |
| t4058 14, 16 trees with duplicate entries | checkout leaves `status` dirty; the fast-forward fails | clean status; fast-forward works | needs corrupt trees; reproducing it means emulating git's index merge with duplicates |
| t6415 14 `merge -s resolve` | deletes an untracked file in the way | keeps it | reproducing data loss is not sensible |
| t1092 89 `grep --cached --recurse-submodules` in a sparse index | expands the index (trace2 region `ensure_full_index`) | never expands | an implementation detail, not behaviour |
| t1092 102 `diff --check` with `.gitattributes` outside the sparse cone | ignores the attributes file that is only in the index | reads it from the index | reproducible (skip index attributes outside the cone) if wanted |

## All known breakages of the reference git (v2.56.1)

Generated from a run of rgit-conformance (strict pass and `--mode correct`)
of the 69 scripts with `test_expect_failure` on 2026-12-08; the foreign-system
scripts (`t91xx` svn, `t94xx` cvsserver, `t96xx` cvsimport, `t98xx` p4) were
not run and are listed from the script text. Case numbers of t0450 and t1517
follow rgit's and git's command lists and shift when commands are added.
States: `fixed` (strict only), `fixed (also default)` (see above), `open`
(rgit behaves like git in both modes), `not run`.

| State | Cases |
|---|---:|
| fixed | 35 |
| fixed (also default) | 10 |
| not run | 27 |
| open | 249 |

| Script | Case | Title | State | Note |
|---|---:|---|---|---|
| t0450-txt-doc-vs-help.sh | 8 | add -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 14 | am -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 26 | apply -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 32 | archive -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 50 | blame -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 56 | branch -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 98 | check-ref-format -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 104 | checkout -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 116 | checkout-index -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 140 | clone -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 146 | column -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 182 | credential -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 188 | credential-cache -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 200 | credential-store -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 272 | fetch-pack -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 278 | fmt-merge-msg -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 296 | format-patch -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 314 | fsck-objects -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 320 | fsmonitor--daemon -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 326 | gc -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 338 | grep -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 368 | index-pack -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 380 | init-db -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 398 | log -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 404 | ls-files -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 416 | ls-tree -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 422 | mailinfo -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 428 | mailsplit -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 434 | maintenance -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 440 | merge -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 452 | merge-file -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 458 | merge-index -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 524 | name-rev -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 530 | notes -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 584 | push -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 590 | range-diff -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 602 | rebase -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 626 | remote -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 632 | remote-ext -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 638 | remote-fd -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 674 | reset -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 680 | restore -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 692 | rev-parse -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 722 | show -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 752 | stage -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 782 | switch -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 812 | update-index -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 818 | update-ref -h output and SYNOPSIS agree | open |  |
| t0450-txt-doc-vs-help.sh | 884 | whatchanged -h output and SYNOPSIS agree | open |  |
| t1006-cat-file.sh | 108 | --batch-check with %(rest) | open |  |
| t1060-object-corruption.sh | 14 | clone --local detects misnamed objects | open |  |
| t1091-sparse-checkout-builtin.sh | 33 | sparse-checkout reapply | open |  |
| t1092-sparse-checkout-compatibility.sh | 89 | grep within submodules is not expanded | fixed (also default) | owner question: trace2 region ensure_full_index (an implementation detail of git); rgit never expands, in both modes |
| t1092-sparse-checkout-compatibility.sh | 102 | diff --check with pathspec outside sparse definition | fixed (also default) | owner question: git ignores .gitattributes outside the sparse cone for diff --check; rgit reads them from the index in both modes |
| t1309-early-config.sh | 7 | ignore .git/ with invalid repository version | open |  |
| t1309-early-config.sh | 8 | ignore .git/ with invalid config | open |  |
| t1410-reflog.sh | 23 | reflog with non-commit entries displays all entries | open |  |
| t1430-bad-ref-name.sh | 12 | branch -m can rename from a bad ref name | fixed | git: fatal "invalid branch name"; strict: renames the badly named branch |
| t1430-bad-ref-name.sh | 14 | push --mirror can delete badly named ref | open |  |
| t1512-rev-parse-disambiguation.sh | 17 | two semi-ambiguous commit-ish | open |  |
| t1512-rev-parse-disambiguation.sh | 18 | three semi-ambiguous tree-ish | open |  |
| t1512-rev-parse-disambiguation.sh | 21 | parse describe name taking advantage of generation | open |  |
| t1517-outside-repo.sh | 20 | 'git archimport -h' outside a repository | open |  |
| t1517-outside-repo.sh | 21 | 'git archimport --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 22 | 'git archimport -h' outside a repository | open |  |
| t1517-outside-repo.sh | 23 | 'git archimport --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 82 | 'git cvsexportcommit -h' outside a repository | open |  |
| t1517-outside-repo.sh | 83 | 'git cvsexportcommit --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 84 | 'git cvsexportcommit -h' outside a repository | open |  |
| t1517-outside-repo.sh | 85 | 'git cvsexportcommit --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 86 | 'git cvsimport -h' outside a repository | open |  |
| t1517-outside-repo.sh | 87 | 'git cvsimport --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 88 | 'git cvsimport -h' outside a repository | open |  |
| t1517-outside-repo.sh | 89 | 'git cvsimport --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 90 | 'git cvsserver -h' outside a repository | open |  |
| t1517-outside-repo.sh | 91 | 'git cvsserver --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 92 | 'git cvsserver -h' outside a repository | open |  |
| t1517-outside-repo.sh | 93 | 'git cvsserver --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 94 | 'git daemon -h' outside a repository | open |  |
| t1517-outside-repo.sh | 95 | 'git daemon --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 112 | 'git difftool--helper -h' outside a repository | open |  |
| t1517-outside-repo.sh | 113 | 'git difftool--helper --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 114 | 'git difftool--helper -h' outside a repository | open |  |
| t1517-outside-repo.sh | 115 | 'git difftool--helper --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 125 | 'git filter-branch --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 127 | 'git filter-branch --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 136 | 'git format-rev -h' outside a repository | open |  |
| t1517-outside-repo.sh | 137 | 'git format-rev --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 140 | 'git fsck-objects -h' outside a repository | open |  |
| t1517-outside-repo.sh | 141 | 'git fsck-objects --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 146 | 'git get-tar-commit-id -h' outside a repository | open |  |
| t1517-outside-repo.sh | 147 | 'git get-tar-commit-id --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 158 | 'git http-backend -h' outside a repository | open |  |
| t1517-outside-repo.sh | 159 | 'git http-backend --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 160 | 'git http-fetch -h' outside a repository | open |  |
| t1517-outside-repo.sh | 161 | 'git http-fetch --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 162 | 'git http-push -h' outside a repository | open |  |
| t1517-outside-repo.sh | 163 | 'git http-push --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 170 | 'git init-db -h' outside a repository | open |  |
| t1517-outside-repo.sh | 171 | 'git init-db --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 203 | 'git merge-octopus --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 205 | 'git merge-octopus --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 207 | 'git merge-one-file --help-all' outside a repository | fixed | git: not a git repository (outside), usage + exit 1 (inside); strict: usage, exit 0 |
| t1517-outside-repo.sh | 209 | 'git merge-one-file --help-all' outside a repository | fixed | as case 207 |
| t1517-outside-repo.sh | 219 | 'git merge-resolve --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 221 | 'git merge-resolve --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 227 | 'git mergetool --help-all' outside a repository | fixed | git: usage on stderr, exit 1; strict: usage on stdout, exit 0 |
| t1517-outside-repo.sh | 229 | 'git mergetool --help-all' outside a repository | fixed | as case 227 |
| t1517-outside-repo.sh | 230 | 'git mktag -h' outside a repository | open |  |
| t1517-outside-repo.sh | 231 | 'git mktag --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 242 | 'git p4 -h' outside a repository | open |  |
| t1517-outside-repo.sh | 243 | 'git p4 --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 244 | 'git p4 -h' outside a repository | open |  |
| t1517-outside-repo.sh | 245 | 'git p4 --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 254 | 'git pickaxe -h' outside a repository | open |  |
| t1517-outside-repo.sh | 255 | 'git pickaxe --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 286 | 'git remote-ftp -h' outside a repository | open |  |
| t1517-outside-repo.sh | 287 | 'git remote-ftp --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 288 | 'git remote-ftps -h' outside a repository | open |  |
| t1517-outside-repo.sh | 289 | 'git remote-ftps --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 290 | 'git remote-http -h' outside a repository | open |  |
| t1517-outside-repo.sh | 291 | 'git remote-http --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 292 | 'git remote-https -h' outside a repository | open |  |
| t1517-outside-repo.sh | 293 | 'git remote-https --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 298 | 'git replay -h' outside a repository | open |  |
| t1517-outside-repo.sh | 299 | 'git replay --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 320 | 'git send-email -h' outside a repository | fixed (also default) | owner question: git's Perl help text (other format, exit 1); rgit prints parse-options usage in both modes |
| t1517-outside-repo.sh | 321 | 'git send-email --help-all' outside a repository | fixed (also default) | owner question: git fails ("Cannot run git format-patch from outside a repository", exit 2); rgit prints usage in both modes |
| t1517-outside-repo.sh | 322 | 'git send-email -h' outside a repository | fixed (also default) | owner question: as case 320 |
| t1517-outside-repo.sh | 323 | 'git send-email --help-all' outside a repository | fixed (also default) | owner question: as case 321 |
| t1517-outside-repo.sh | 326 | 'git sh-i18n--envsubst -h' outside a repository | open |  |
| t1517-outside-repo.sh | 327 | 'git sh-i18n--envsubst --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 328 | 'git shell -h' outside a repository | open |  |
| t1517-outside-repo.sh | 329 | 'git shell --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 332 | 'git show -h' outside a repository | open |  |
| t1517-outside-repo.sh | 333 | 'git show --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 342 | 'git stage -h' outside a repository | open |  |
| t1517-outside-repo.sh | 343 | 'git stage --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 351 | 'git submodule --help-all' outside a repository | fixed | git: not a git repository (outside), usage error (inside); strict: usage, exit 0 |
| t1517-outside-repo.sh | 355 | 'git submodule --help-all' outside a repository | fixed | as case 351 |
| t1517-outside-repo.sh | 378 | 'git upload-archive--writer -h' outside a repository | open |  |
| t1517-outside-repo.sh | 379 | 'git upload-archive--writer --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 380 | 'git upload-pack -h' outside a repository | open |  |
| t1517-outside-repo.sh | 381 | 'git upload-pack --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 395 | 'git web--browse --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 397 | 'git web--browse --help-all' outside a repository | open |  |
| t1517-outside-repo.sh | 398 | 'git whatchanged -h' outside a repository | open |  |
| t1517-outside-repo.sh | 399 | 'git whatchanged --help-all' outside a repository | open |  |
| t2405-worktree-submodule.sh | 4 | submodule is checked out just after worktree add | open |  |
| t2500-untracked-overwriting.sh | 7 | git rebase --autostash and untracked files | open |  |
| t2500-untracked-overwriting.sh | 8 | git stash and untracked files | open |  |
| t3011-common-prefixes-and-directory-traversal.sh | 17 | git ls-files -o untracked_*/ recurses appropriately | fixed (also default) | owner question: git's pathspec bug (wildcard with trailing slash does not recurse); rgit lists the files in both modes |
| t3070-wildmatch.sh | 24 | wildmatch (via ls-files): match skip '' '' | open |  |
| t3070-wildmatch.sh | 26 | iwildmatch (via ls-files): match skip '' '' | open |  |
| t3070-wildmatch.sh | 28 | pathmatch (via ls-files): match skip '' '' | open |  |
| t3070-wildmatch.sh | 30 | ipathmatch (via ls-files): match skip '' '' | open |  |
| t3070-wildmatch.sh | 494 | wildmatch (via ls-files): no match skip '**/bar/*' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 496 | iwildmatch (via ls-files): no match skip '**/bar/*' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 498 | pathmatch (via ls-files): match skip '**/bar/*' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 500 | ipathmatch (via ls-files): match skip '**/bar/*' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 504 | wildmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 506 | iwildmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 508 | pathmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 510 | ipathmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/baz/' | open |  |
| t3070-wildmatch.sh | 524 | wildmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/' | open |  |
| t3070-wildmatch.sh | 526 | iwildmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/' | open |  |
| t3070-wildmatch.sh | 528 | pathmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/' | open |  |
| t3070-wildmatch.sh | 530 | ipathmatch (via ls-files): match skip '**/bar/**' 'deep/foo/bar/' | open |  |
| t3070-wildmatch.sh | 614 | wildmatch (via ls-files): no match skip '\' '' | open |  |
| t3070-wildmatch.sh | 616 | iwildmatch (via ls-files): no match skip '\' '' | open |  |
| t3070-wildmatch.sh | 618 | pathmatch (via ls-files): no match skip '\' '' | open |  |
| t3070-wildmatch.sh | 620 | ipathmatch (via ls-files): no match skip '\' '' | open |  |
| t3070-wildmatch.sh | 844 | wildmatch (via ls-files): no match skip '[[:digit:][:upper:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 846 | iwildmatch (via ls-files): no match skip '[[:digit:][:upper:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 848 | pathmatch (via ls-files): no match skip '[[:digit:][:upper:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 850 | ipathmatch (via ls-files): no match skip '[[:digit:][:upper:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 854 | wildmatch (via ls-files): match skip '[[:digit:][:punct:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 856 | iwildmatch (via ls-files): match skip '[[:digit:][:punct:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 858 | pathmatch (via ls-files): match skip '[[:digit:][:punct:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 860 | ipathmatch (via ls-files): match skip '[[:digit:][:punct:][:space:]]' '.' | open |  |
| t3070-wildmatch.sh | 904 | wildmatch (via ls-files): match skip '[^[:alnum:][:alpha:][:blank:][:cntrl:][:digit:][:lower:][:space:][:upper:][:xdigit:]]' '.' | open |  |
| t3070-wildmatch.sh | 906 | iwildmatch (via ls-files): match skip '[^[:alnum:][:alpha:][:blank:][:cntrl:][:digit:][:lower:][:space:][:upper:][:xdigit:]]' '.' | open |  |
| t3070-wildmatch.sh | 908 | pathmatch (via ls-files): match skip '[^[:alnum:][:alpha:][:blank:][:cntrl:][:digit:][:lower:][:space:][:upper:][:xdigit:]]' '.' | open |  |
| t3070-wildmatch.sh | 910 | ipathmatch (via ls-files): match skip '[^[:alnum:][:alpha:][:blank:][:cntrl:][:digit:][:lower:][:space:][:upper:][:xdigit:]]' '.' | open |  |
| t3070-wildmatch.sh | 1484 | wildmatch (via ls-files): match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/m/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1486 | iwildmatch (via ls-files): match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/m/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1488 | pathmatch (via ls-files): match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/m/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1490 | ipathmatch (via ls-files): match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/m/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1494 | wildmatch (via ls-files): no match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/X/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1496 | iwildmatch (via ls-files): no match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/X/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1498 | pathmatch (via ls-files): no match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/X/70/iso8859/1' | open |  |
| t3070-wildmatch.sh | 1500 | ipathmatch (via ls-files): no match skip 'XXX/*/*/*/*/*/*/12/*/*/*/m/*/*/*' 'XXX/adobe/courier/bold/o/normal//12/120/75/75/X/70/iso8859/1' | open |  |
| t3102-ls-tree-wildcards.sh | 4 | ls-tree does not yet support negated pathspec | open |  |
| t3401-rebase-and-am-rename.sh | 3 | rebase --apply: directory rename detected | open |  |
| t3401-rebase-and-am-rename.sh | 5 | am: directory rename detected | open |  |
| t3421-rebase-topology-linear.sh | 35 | rebase --apply keeps begin-empty commits | open |  |
| t3424-rebase-empty.sh | 2 | rebase (apply-backend) | open |  |
| t3432-rebase-fast-forward.sh | 202 | git rebase --apply --fork-point --onto B B with our and their changes is work with same HEAD | open |  |
| t3432-rebase-fast-forward.sh | 204 | git rebase --merge --fork-point --onto B B with our and their changes is work with same HEAD | open |  |
| t3432-rebase-fast-forward.sh | 206 | git rebase --merge --fork-point --onto B B (rebase.abbreviateCommands = true) with our and their changes is work with same HEAD | open |  |
| t3432-rebase-fast-forward.sh | 208 | git rebase --apply --fork-point --onto B... B with our and their changes is work with same HEAD | open |  |
| t3432-rebase-fast-forward.sh | 210 | git rebase --merge --fork-point --onto B... B with our and their changes is work with same HEAD | open |  |
| t3432-rebase-fast-forward.sh | 212 | git rebase --merge --fork-point --onto B... B (rebase.abbreviateCommands = true) with our and their changes is work with same HEAD | open |  |
| t3510-cherry-pick-sequence.sh | 46 | --signoff is automatically propagated to resolved conflict | open |  |
| t3510-cherry-pick-sequence.sh | 47 | --signoff dropped for implicit commit of resolution, multi-pick case | open |  |
| t3510-cherry-pick-sequence.sh | 48 | sign-off needs to be reaffirmed after conflict resolution, single-pick case | open |  |
| t3600-rm.sh | 73 | rm across a symlinked leading path (w/ index) | open |  |
| t3903-stash.sh | 52 | stash directory to file | open |  |
| t3903-stash.sh | 53 | stash file to directory | open |  |
| t4014-format-patch.sh | 16 | additional command line cc (rfc822) | open |  |
| t4014-format-patch.sh | 20 | command line To: header (rfc822) | open |  |
| t4014-format-patch.sh | 21 | command line To: header (rfc2047) | open |  |
| t4014-format-patch.sh | 23 | configuration To: header (rfc822) | open |  |
| t4014-format-patch.sh | 24 | configuration To: header (rfc2047) | open |  |
| t4038-diff-combined.sh | 17 | combine diff coalesce three parents | open |  |
| t4045-diff-relative.sh | 39 | diff --relative with change in subdir | open |  |
| t4058-diff-duplicates.sh | 11 | can switch to another branch when status is empty | open |  |
| t4058-diff-duplicates.sh | 14 | clean status, switch branches, status still clean | fixed (also default) | owner question: trees with duplicate entries; rgit's checkout keeps status clean in both modes |
| t4058-diff-duplicates.sh | 16 | fast-forward from duplicate entries to non-duplicate | fixed (also default) | owner question: trees with duplicate entries; rgit fast-forwards in both modes |
| t4072-diff-max-depth.sh | 48 | diff-index --cached HEAD, path=, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 49 | diff-index --cached HEAD, path=, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 50 | diff-index --cached HEAD, path=, depth=2 | fixed |  |
| t4072-diff-max-depth.sh | 51 | diff-index --cached HEAD, path=, depth=3 | fixed | git: fatal "max-depth is not supported for index diffs"; strict: --max-depth filters index/worktree diffs |
| t4072-diff-max-depth.sh | 52 | diff-index --cached HEAD, path=one, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 53 | diff-index --cached HEAD, path=one, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 54 | diff-index --cached HEAD, path=one, depth=2 | fixed |  |
| t4072-diff-max-depth.sh | 55 | diff-index --cached HEAD, path=one, depth=3 | fixed | as case 51 |
| t4072-diff-max-depth.sh | 56 | diff-index --cached HEAD, path=one/two, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 57 | diff-index --cached HEAD, path=one/two, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 58 | diff-index --cached HEAD, path=one/two, depth=2 | fixed | as case 51 |
| t4072-diff-max-depth.sh | 59 | diff-index --cached HEAD, path=one/two/three, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 60 | diff-index --cached HEAD, path=one/two/three, depth=1 | fixed | as case 51 |
| t4072-diff-max-depth.sh | 62 | diff-files , path=, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 63 | diff-files , path=, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 64 | diff-files , path=, depth=2 | fixed |  |
| t4072-diff-max-depth.sh | 65 | diff-files , path=, depth=3 | fixed | git: fatal "max-depth is not supported for worktree diffs"; strict: filtered |
| t4072-diff-max-depth.sh | 66 | diff-files , path=one, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 67 | diff-files , path=one, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 68 | diff-files , path=one, depth=2 | fixed |  |
| t4072-diff-max-depth.sh | 69 | diff-files , path=one, depth=3 | fixed | as case 65 |
| t4072-diff-max-depth.sh | 70 | diff-files , path=one/two, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 71 | diff-files , path=one/two, depth=1 | fixed |  |
| t4072-diff-max-depth.sh | 72 | diff-files , path=one/two, depth=2 | fixed | as case 65 |
| t4072-diff-max-depth.sh | 73 | diff-files , path=one/two/three, depth=0 | fixed |  |
| t4072-diff-max-depth.sh | 74 | diff-files , path=one/two/three, depth=1 | fixed | as case 65 |
| t4135-apply-weird-filenames.sh | 15 | with quote, traditional patch | open |  |
| t4204-patch-id.sh | 25 | patch-id computes same ID with different object hashes | open |  |
| t4205-log-pretty-formats.sh | 16 | NUL termination with --stat | fixed | git: the NUL that ends a tformat entry comes before the diff; strict: after it |
| t4205-log-pretty-formats.sh | 125 | wide and decomposed characters column counting | open |  |
| t5505-remote.sh | 26 | show stale with negative refspecs | open |  |
| t5528-push-default.sh | 12 | push from/to new branch fails with matching  | open |  |
| t5610-clone-detached.sh | 4 | cloned HEAD is detached | open |  |
| t5801-remote-helpers.sh | 21 | pushing without marks | open |  |
| t6018-rev-list-glob.sh | 7 | rev-parse accepts --glob as detached option | open |  |
| t6018-rev-list-glob.sh | 8 | rev-parse is not confused by option-like glob | open |  |
| t6018-rev-list-glob.sh | 94 | shortlog accepts --glob as detached option | fixed | git: error "unknown option --glob"; strict: accepts `--glob <pattern>` |
| t6018-rev-list-glob.sh | 95 | shortlog --glob is not confused by option-like argument | open |  |
| t6120-describe.sh | 102 | describe --candidates=2 HEAD | open |  |
| t6120-describe.sh | 105 | describe --candidates=2 HEAD | open |  |
| t6403-merge-file.sh | 9 | merge without conflict (missing LF at EOF) | open |  |
| t6403-merge-file.sh | 10 | merge result added missing LF | open |  |
| t6415-merge-dir-to-symlink.sh | 14 | do not lose untracked in merge (resolve) | fixed (also default) | owner question: git's resolve strategy deletes an untracked file; rgit keeps it in both modes (reproducing data loss is not sensible) |
| t6416-recursive-corner-cases.sh | 18 | merge of D2 & E4 merges a2s & reports conflict for a/file | open |  |
| t6416-recursive-corner-cases.sh | 22 | detect rename/rename/add-source for virtual merge-base | open |  |
| t6416-recursive-corner-cases.sh | 36 | check conflicting modes for regular file | open |  |
| t6422-merge-rename-corner-cases.sh | 2 | rename/modify/add-source conflict resolvable | open |  |
| t6422-merge-rename-corner-cases.sh | 3 | conflict caused if rename not detected | open |  |
| t6422-merge-rename-corner-cases.sh | 4 | missed conflict if rename not detected | open |  |
| t6422-merge-rename-corner-cases.sh | 5 | detect rename/add-source and preserve all data | open |  |
| t6422-merge-rename-corner-cases.sh | 6 | detect rename/add-source and preserve all data, merge other way | open |  |
| t6422-merge-rename-corner-cases.sh | 14 | detect conflict with rename/rename(1to2)/add-source merge | open |  |
| t6422-merge-rename-corner-cases.sh | 15 | rename/rename/add-source still tracks new a file | open |  |
| t6423-merge-rename-directories.sh | 38 | 9g: Renamed directory that only contained immediate subdirs, immediate subdirs renamed | open |  |
| t6423-merge-rename-directories.sh | 61 | 12h: renaming a file within a renamed directory | open |  |
| t6437-submodule-merge.sh | 18 | directory/submodule conflict; keep submodule clean | open |  |
| t6437-submodule-merge.sh | 20 | directory/submodule conflict; merge --abort works afterward | open |  |
| t7300-clean.sh | 36 | nested (empty) bare repositories should be cleaned even when in .git | open |  |
| t7300-clean.sh | 37 | nested (non-empty) bare repositories should be cleaned even when in .git | open |  |
| t7504-commit-msg-hook.sh | 29 | merge --continue remembers --no-verify | open |  |
| t7528-signed-commit-ssh.sh | 27 | detect fudged commit with double signature (TODO) | open |  |
| t7528-signed-commit-ssh.sh | 28 | show double signature with custom format (TODO) | open |  |
| t7528-signed-commit-ssh.sh | 29 | verify-commit verifies multiply signed commits (TODO) | open |  |
| t7814-grep-recurse-submodules.sh | 26 | grep --textconv: superproject .gitattributes does not affect submodules | open |  |
| t7814-grep-recurse-submodules.sh | 27 | grep --textconv: superproject .gitattributes (from index) does not affect submodules | open |  |
| t7814-grep-recurse-submodules.sh | 28 | grep --textconv: superproject .git/info/attributes does not affect submodules | open |  |
| t7814-grep-recurse-submodules.sh | 29 | grep --textconv correctly reads submodule .gitattributes | open |  |
| t7814-grep-recurse-submodules.sh | 30 | grep --textconv correctly reads submodule .gitattributes (from index) | open |  |
| t7814-grep-recurse-submodules.sh | 31 | grep --textconv correctly reads submodule .git/info/attributes | open |  |
| t7814-grep-recurse-submodules.sh | 32 | grep saves textconv cache in the appropriate repository | open |  |
| t7815-grep-binary.sh | 12 | git grep .fi a | open |  |
| t9001-send-email.sh | 20 | invalid smtp server port value | open |  |
| t9902-completion.sh | 236 | complete with tilde expansion | open |  |
| t9902-completion.sh | 239 | __git_complete_remote_or_refspec - push other -d | open |  |
| t9902-completion.sh | 241 | __git_complete_remote_or_refspec - push other --delete | open |  |
| t9151-svn-mergeinfo.sh | - | everything got merged in the end | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9350-fast-export.sh | - | no exact-ref revisions included | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9400-git-cvsserver-server.sh | - | cvs update w/o -d doesn't create subdir (TODO) | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9601-cvsimport-vendor-branch.sh | - | check a file that was imported twice | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test branch B_FROM_INITIALS | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test branch B_FROM_INITIALS_BUT_ONE | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test branch B_MIXED | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test tag vendortag | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test tag T_ALL_INITIAL_FILES_BUT_ONE | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9602-cvsimport-branches-tags.sh | - | test tag T_MIXED | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9603-cvsimport-patchsets.sh | - | import with criss cross times on revisions | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9801-git-p4-branch.sh | - | git p4 clone file subset branch | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9804-git-p4-label.sh | - | two labels on the same changelist | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9809-git-p4-client-view.sh | - | overlay collision 2 to 1 | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9809-git-p4-client-view.sh | - | overlay collision 1 to 2, but 2 deleted | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9809-git-p4-client-view.sh | - | overlay collision 1 to 2, but 2 deleted, then 1 updated | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9809-git-p4-client-view.sh | - | overlay sync swap: colA no content switch | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9809-git-p4-client-view.sh | - | overlay sync swap: colB no change | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9810-git-p4-rcs.sh | - | Add keywords in git which do not match the default p4 values | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9816-git-p4-locked.sh | - | edit with lock taken | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9816-git-p4-locked.sh | - | delete with lock taken | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9816-git-p4-locked.sh | - | chmod with lock taken | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9816-git-p4-locked.sh | - | move with lock taken | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9819-git-p4-case-folding.sh | - | Clone lc repo using uc name | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9819-git-p4-case-folding.sh | - | Clone UC repo with lc name | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9822-git-p4-path-encoding.sh | - | Clone auto-detects depot with iso8859-1 paths | not run | needs the foreign system (svn, p4, cvs) or was not run |
| t9825-git-p4-handle-utf16-without-bom.sh | - | clone depot with invalid UTF-16 file in non-verbose mode | not run | needs the foreign system (svn, p4, cvs) or was not run |
