# Sync and Deploy

`ssh-wrapper sync` syncs a local project tree or build-artifact set to a remote root directory
according to a profile. Profiles live in `<config dir>/sync.json` (`--sync-config <path>` overrides),
reference connection names, and store no credentials. Sync always uses a dedicated connection and
rejects `--no-cache`/`--cache-ttl`.

## Modes

| Mode | Behaviour |
|---|---|
| `bundle` | Pack local files into a tar archive → upload → unpack on the remote |
| `incremental` | Transfer only changed files (git change set or remote manifest baseline) |
| `artifact` | Transfer artifacts matched by the include list |
| `status` | Print the diff between the local tree and the remote manifest; no changes made |

`artifact` profiles accept only `artifact` and `status` modes. Every mode requires a profile name:

```bash
ssh-wrapper sync <profile> --mode <mode> [options]
```

## Options

| Option | Meaning |
|---|---|
| `--sync-config <path>` | Profile file path |
| `--since <ref>` | incremental: take commits from `<ref>..HEAD` |
| `--all` | incremental: sync the whole git-tracked tree |
| `--ref <ref>` | bundle: export the specified git ref (HEAD/branch/commit) |
| `--dry-run` | Print the plan only; no remote changes, no history updates |
| `--if-changed` | incremental: exit 0 with `changed=false` when nothing changed, skip post commands (CI-friendly) |
| `--allow-delete` | Required for `delete: mirror` |
| `--yes` | Skip the confirmation prompt before deleting remote files |
| `--keep-prev` | bundle swap: keep the replaced old tree |
| `--break-lock` | Remove an existing/expired remote lease before running |
| `--json` | Machine-readable summary output |

The `--json` summary includes mode/profile/counts/bytes/`dryRun`/`verified`/`changed` plus
`verification`/`package`/`diff`/`concurrency` details; `changed` is the machine-readable flag
for "did anything change".

## Profile schema

```json
{
  "version": 1,
  "profiles": {
    "<name>": { "connection": "<connection name>", "kind": "code", "remoteRoot": "...", "...": "..." }
  }
}
```

| Field | Default | Description |
|---|---|---|
| `connection` | required | Connection name from config |
| `kind` | `code` | `code` or `artifact` |
| `localRoot` | — | Required for code (except mode=status) |
| `remoteRoot` | required | Absolute or `~/` path; must not be empty or `/` |
| `stagingDir` | remote root | Staging directory for package upload |
| `include` | `[]` | Artifact allowlist; extra includes for code |
| `exclude` | `[]` | Skipped during scan and packaging |
| `preserve` | `[]` | Paths copied from the old tree before swap; never deleted |
| `deny` | `[]` | Always overrides include |
| `delete` | `none` | `none` / `tracked` / `mirror` |
| `source` | auto | `git` or `manifest`, auto-detected from the local tree |
| `verify` | `{"mode":"count+size"}` | `none` / `count` / `count+size` |
| `lockTtlSecs` | `1800` | Remote lease lifetime |
| `preCommands` / `postCommands` | `[]` | Commands run on the remote before/after a real (non-dry-run) sync |

Glob syntax supports `*`, `**`, `?`; bracket `[...]`/brace `{...}` patterns and empty patterns
error at validation time rather than silently failing.

## Bundle options

| Field | Default | Description |
|---|---|---|
| `format` | `tar.zst` | `tar` / `tar.gz` / `tar.zst`; falls back to tar.gz automatically if the remote lacks zstd |
| `nameTemplate` | `bundle-{sha}.tar.zst` | `{sha}` replaced with the commit or content hash |
| `strategy` | `overlay` | `overlay` unpacks in place keeping warm caches; `swap` builds a new tree then atomically renames it into place |
| `stripComponents` | `1` | Passed to `tar --strip-components` |
| `buildInfo` | `true` | Writes `BUILD_INFO.txt` into the deployed tree |
| `gitRef` | none | Export a git ref instead of the working tree |
| `keepPackages` | `2` | Number of packages retained in the staging directory |

- `overlay` keeps existing files (e.g. build caches); `swap` is the only atomic-switch strategy.
- Working-tree packaging applies tar excludes; ref packaging uses `git archive`, so untracked output never ships.
- Archive entries are validated before extraction: absolute paths, `..`, and `-`-prefixed entries are rejected.
- Remote PATH needs `tar`, the matching compressor, and `find`.

## Delete modes

| Mode | What is deleted |
|---|---|
| `none` | Nothing (default) |
| `tracked` | Only files git records as deleted |
| `mirror` | Everything present remotely but absent from the local scan (minus `preserve`); can clear old bundle leftovers |

`mirror` reads the real remote tree and requires explicit `--allow-delete`; on a remote root
that has files but no manifest, the first run warns. Files excluded locally but not in `preserve`
**are** deleted. Empty parent directories are pruned after deletion.

## Manifest and concurrency

- The remote root's `.ssh-wrapper-sync.json` records the deployed file set (size/mtime in ms/
  optional hash), driving incremental baselines and `status`; excluded from scans and packages.
  Writes are atomic; a corrupt manifest errors out with a rebuild hint and **never silently
  becomes an empty baseline**.
- Mutating modes hold a local per-profile lock plus a remote lease; `status` and `--dry-run`
  hold neither and are safe to run at any time. The remote manifest fingerprint is re-checked
  before baseline writes, aborting on change.
- A second writer exits with code `4` plus a structured error (`sync-lock-held`,
  `sync-baseline-changed`, …). The lease is refreshed periodically at stage boundaries and
  during long loops, expiring after `lockTtlSecs`; all writers' clocks must be in sync.
- Do not point two profiles at the same staging directory with the same package prefix
  (with `keepPackages` non-zero, pruning deletes the other's uploaded packages).
- incremental has no remote snapshot, so readers may see a mixed tree; use bundle swap for
  atomic switching.

## Failure recovery

- Mid-sync failure: rerun `incremental`; the diff recomputes and fills in missing parts.
- postCommands run only after all uploads and verification succeed.
- Suspected timeout/stall: run read-only `status` (or `--dry-run`) first to diagnose; do not
  blindly retry or immediately `--break-lock`; use `--break-lock` only once the lease is
  confirmed expired/leftover.
