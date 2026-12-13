//! Unix CI builds have no published update channel. Never fall back to the
//! Windows updater or replace a package-managed binary with an unverified file.

pub async fn run_update(_check: bool) -> Result<String, String> {
    Err("self-update is unavailable for Unix preview builds; use a verified binary for your platform".into())
}
