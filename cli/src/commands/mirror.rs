use env_defs::CloudProvider;
use http_client::{http_get_mirror_record, is_http_mode_enabled};

use super::{exit_on_err, exit_on_none};
use crate::current_region_handler;

pub async fn handle_show(digest: &str) {
    let record = if is_http_mode_enabled() {
        exit_on_err(http_get_mirror_record(digest).await)
    } else {
        exit_on_err(
            current_region_handler()
                .await
                .get_mirror_record(digest)
                .await,
        )
    };
    let record = exit_on_none(record, &format!("{digest} is not in the mirror"));

    println!("{:<12} {}", "digest", record.digest);
    println!("{:<12} {}", "kind", record.kind);
    println!("{:<12} {}", "source", record.source);
    println!("{:<12} {}", "registry", record.registry);
    println!("{:<12} {}", "repository", record.repository);
    if let Some(resolved) = &record.resolved {
        println!("{:<12} {resolved}", "resolved");
    }
    if record.layer_digest != record.digest {
        println!("{:<12} {}", "module zip", record.layer_digest);
    }
    println!("{:<12} {}", "size", record.size);
    println!("{:<12} {}", "mirrored at", record.mirrored_at);
    for referrer in &record.referrers {
        println!("{:<12} {} {}", "referrers", referrer.kind, referrer.digest);
    }
}
