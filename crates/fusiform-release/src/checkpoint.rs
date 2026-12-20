use crate::{ArtifactRefusal, Hash};

/// A historical exception cannot authorize a signature beyond its own cutoff.
pub fn check_release_signer_bound(
    kid: &str,
    release: u64,
    end: u64,
) -> Result<(), ArtifactRefusal> {
    if release > end {
        return Err(ArtifactRefusal::new(
            "signer_closed",
            format_args!("key {kid:?} closed at release {end} and cannot sign release {release}"),
        ));
    }
    Ok(())
}

/// Check the state computed by replay even when another key signed the release.
pub fn verify_checkpoint_state(
    release: u64,
    kid: &str,
    expected: Hash,
    actual: Hash,
) -> Result<(), ArtifactRefusal> {
    if actual != expected {
        return Err(ArtifactRefusal::new(
            "checkpoint_mismatch",
            format_args!(
                "release {release} state hashes to {actual}, expected {expected} for key {kid:?}"
            ),
        ));
    }
    Ok(())
}
