use crate::bundle::BundleReport;
use crate::manifest::ManifestDiff;
use crate::utils::format_bytes;
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSummary {
    pub mode: String,
    pub profile: String,
    pub connection: String,
    pub files_put: usize,
    pub files_deleted: usize,
    pub bytes: u64,
    pub dry_run: bool,
    pub verified: bool,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<BundleReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<ManifestDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyStatus>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcurrencyStatus {
    pub local_lock_held: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_lock_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_lease: Option<LeaseStatus>,
    pub stale_scratch: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseStatus {
    pub holder: String,
    pub host: String,
    pub pid: u32,
    pub acquired_at_ms: u64,
    pub expires_at_ms: u64,
    pub expired: bool,
}

pub(crate) fn print_summary(summary: &SyncSummary) {
    if let Some(diff) = &summary.diff {
        for path in &diff.added {
            println!("A {}", path);
        }
        for path in &diff.modified {
            println!("M {}", path);
        }
        for path in &diff.deleted {
            println!("D {}", path);
        }
    }
    println!(
        "profile={} mode={} connection={} put={} deleted={} bytes={} dry_run={} verified={} changed={}",
        summary.profile,
        summary.mode,
        summary.connection,
        summary.files_put,
        summary.files_deleted,
        format_bytes(summary.bytes),
        summary.dry_run,
        summary.verified,
        summary.changed
    );
    if let Some(verification) = &summary.verification {
        println!("verification={}", verification);
    }
    if let Some(package) = &summary.package {
        println!(
            "package={} sha={} strategy={} remote_root={}",
            package.package, package.sha, package.strategy, package.remote_root
        );
    }
    if let Some(concurrency) = &summary.concurrency {
        println!(
            "local_lock_held={} stale_scratch={}",
            concurrency.local_lock_held, concurrency.stale_scratch
        );
        if let Some(lease) = &concurrency.remote_lease {
            println!(
                "remote_lease holder={}@{} pid={} expired={} expires_at_ms={}",
                lease.holder, lease.host, lease.pid, lease.expired, lease.expires_at_ms
            );
        } else {
            println!("remote_lease=none");
        }
    }
}
