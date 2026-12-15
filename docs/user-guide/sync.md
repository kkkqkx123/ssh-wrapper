# Sync

`ssh-wrapper sync` moves a project tree or build artifact set to a remote root
described by a *profile*. Profiles live in `sync.json` (override with
`--sync-config`), reference a connection by name, and never store credentials.

## Modes

| Mode | Behaviour |
|---|---|
| `bundle` | Build a tar package locally, upload it, extract it on the remote host |
| `incremental` | Transfer only changed files, using a git change set or the remote manifest |
| `artifact` | Transfer the files matched by the profile's include list |
| `status` | Print the difference between the local tree and the remote manifest; changes nothing |

`artifact` profiles accept only `artifact` and `status`. Every mode requires the
profile name.

## Options

| Option | Meaning |
|---|---|
| `--sync-config <path>` | Profile file (default `<config dir>/sync.json`) |
| `--since <ref>` | `incremental`: take commits in `<ref>..HEAD` |
| `--all` | `incremental`: sync the whole tracked tree |
| `--ref <ref>` | `bundle`: git ref to export (`HEAD`, branch, commit) |
| `--dry-run` | Print the plan; performs no remote mutation and no history update |
| `--if-changed` | `incremental`: no changes means exit 0, `changed=false`, no post commands |
| `--allow-delete` | Required for `delete: mirror` |
| `--keep-prev` | Bundle `swap`: keep the replaced tree |
| `--break-lock` | Remove an existing or stale remote lease before running |
| `--json` | Print a machine-readable summary |

`sync` rejects the cache-related global switches because it always opens a
dedicated connection.

## Profile schema

```json
{
  "version": 1,
  "profiles": {
    "name": { "connection": "box", "kind": "code", "...": "..." }
  }
}
```

| Field | Default | Notes |
|---|---|---|
| `connection` | required | Configured connection name |
| `kind` | `code` | `code` or `artifact` |
| `localRoot` | — | Required for `code` unless the mode is `status` |
| `remoteRoot` | required | Absolute or `~/` path; may not be empty or `/` |
| `stagingDir` | remote root | Where packages are uploaded before extraction |
| `include` | `[]` | Glob list; a whitelist for `artifact`, an extra include list for code profiles |
| `exclude` | `[]` | Glob list skipped from scans and bundles |
| `preserve` | `[]` | Paths copied from the old tree before a swap, and never deleted |
| `deny` | `[]` | Glob list that always wins over `include` |
| `delete` | `none` | `none`, `tracked`, or `mirror` |
| `source` | auto | `git` or `manifest`; auto-detected from the local tree |
| `verify` | `{"mode":"count+size"}` | `mode`: `none`/`count`/`count+size`; `sample`: also hash-verify N sampled files via remote `sha256sum` (skipped with a warning if unavailable) |
| `lockTtlSecs` | `1800` | Remote lease lifetime |
| `bundle` | see below | Bundle options |
| `preCommands` / `postCommands` | `[]` | Remote shell commands run around a real (non-dry-run) sync |

Glob syntax supports `*`, `**`, and `?`. Brackets and braces are rejected during
profile validation, as are empty patterns — they never degrade into a silently
skipped rule.

### Bundle options

| Field | Default | Notes |
|---|---|---|
| `format` | `tar.zst` | `tar`, `tar.gz`, or `tar.zst`; degrades `tar.zst -> tar.gz -> tar` when the local or remote compressor is missing |
| `nameTemplate` | `bundle-{sha}.tar.zst` | `{sha}` is replaced by the commit or content hash |
| `strategy` | `overlay` | `overlay` extracts into a scratch tree then merges into the live root, so a failed extraction never half-overwrites it; the merge itself is not atomic, so re-run or use `swap` after a merge failure. `swap` builds a new tree and renames it into place |
| `stripComponents` | `1` | Passed to `tar --strip-components` |
| `buildInfo` | `true` | Write `BUILD_INFO.txt` into the deployed tree |
| `gitRef` | none | Export a git ref instead of the working tree |
| `keepPackages` | `2` | Uploaded packages retained in the staging directory |

`overlay` keeps existing files such as warm build caches; `swap` replaces the
tree wholesale and is the only atomic switch. `worktree` packaging applies the
tar excludes; ref packaging uses `git archive`, so untracked build output never
enters the package. Archive entry lists are validated before extraction —
absolute paths, `..`, and `-`-prefixed entries are rejected.

### Remote environment requirements

`bundle` deploys by running commands on the remote host, so it needs tools there:

| Need | Used by | Required? |
|---|---|---|
| `tar` (+ `--strip-components` when `stripComponents > 0`) | extraction, archive listing | Required |
| `zstd` + `tar --zstd` | `tar.zst` extraction | Optional — degrades to `tar.gz`/`tar` when absent |
| `gzip` | `tar.gz` extraction/decompression | Optional — degrades to `tar` when absent |
| `find` | `delete=mirror` remote file set, count-only verify | Required for `delete=mirror`; otherwise optional |
| `ls`, `tail`, `xargs`, `mkdir`, `cp`, `mv`, `rm` | scratch cleanup, package retention, swap/rollback | Best-effort / POSIX coreutils |
| `sha256sum` | `verify.sample` hash checks | Optional — skipped with a warning when absent |

Post-deploy `verify` exists in two paths: `verify.mode=count` uses one remote
`find | wc` round-trip when `find`/`wc` exist; `count+size` and `size` verify
each manifest entry over SFTP metadata (no remote `find`/`stat`/`awk`, but one
round-trip per file). A missing required tool (`tar`, the strip support, or
`find` for `delete=mirror`) fails fast with a structured `remote-tool-missing`
error instead of a half-finished deploy or a silently empty delete set.

## Delete modes

| Mode | Deletes |
|---|---|
| `none` | Nothing (default) |
| `tracked` | Only files git records as deleted |
| `mirror` | Everything present remotely but absent from the local scan, minus `preserve` |

`mirror` reads the real remote tree, so leftovers from previous bundles are
removed too. It still requires `--allow-delete`, and it warns on a first run
against a remote root that already has files but no manifest. Files excluded
locally but not listed in `preserve` **will** be deleted. Empty parent
directories are pruned after deletions; creation failures are reported rather
than ignored. `--allow-delete` is the only explicit consent for deletion — there
is no interactive prompt.

## Manifest

`.ssh-wrapper-sync.json` at the remote root records the deployed file set (size,
mtime in milliseconds, optional hash) and drives incremental baselines as well as
`status`. It is excluded from scans and packages. Writes are atomic, a corrupted
manifest fails with a rebuild hint instead of silently becoming an empty
baseline, and git-mode baselines only claim files that actually exist remotely.
The manifest is a *deployment baseline*, not a mirror of the real remote tree:
files that exist only remotely (overlay leftovers, locally excluded files that
are not `preserve`d) are absent from it, so `status` will not show them — use
`incremental --dry-run` with `delete: mirror` to review the deletion set.

## Concurrency

Mutating modes take a per-profile local lock and a remote lease at `remoteRoot`;
`status` and `--dry-run` take neither and are safe to run at any time. A second
writer exits `4` with a structured error (`sync-lock-held`,
`sync-baseline-changed`, …). The lease is refreshed at stage boundaries and
periodically in long loops, and expires after `lockTtlSecs`. All writers must
have synchronised clocks. Incremental has no remote snapshot, so readers may
observe a mixed tree — use a bundle swap when an atomic switch matters.

Do not point two profiles at the same staging directory with the same package
prefix while `keepPackages` is non-zero: package trimming would delete the other
profile's packages.

## Repairing a failed run

Re-run `incremental`: the diff recomputes whatever is missing. Post commands run
only after all uploads and verification succeed.

## Summary output

`--json` prints a summary with the mode, profile, counts, bytes, `dryRun`,
`verified`, `changed`, plus `verification`, `package`, `diff`, and `concurrency`
details when applicable. `changed` is the machine-readable "did anything change"
flag; `--if-changed` is the CI-friendly spelling of the same intent. `verified`
is `true` only when the run actually performed the profile's verify step and it
passed; `verify.mode=none` and `--dry-run` report `false` because nothing was
verified.
