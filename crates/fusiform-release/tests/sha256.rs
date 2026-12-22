use fusiform_release::{Hasher, sha256};
use sha2::Digest as _;
use std::time::{Duration, Instant};

#[test]
fn every_split_of_the_input_gives_the_same_hash() {
    let input: Vec<u8> = (0..2000_u32).map(|i| (i * 31 % 251) as u8).collect();
    for len in (0..=600).chain([1023, 1024, 1025, 2000]) {
        let input = &input[..len];
        let expected: [u8; 32] = sha2::Sha256::digest(input).into();
        assert_eq!(sha256(input).as_bytes(), &expected, "{len} bytes at once");
        for piece in [1, 7, 64, 255, 256, 257, 300] {
            let mut hasher = Hasher::default();
            for bytes in input.chunks(piece) {
                hasher.update(bytes);
            }
            assert_eq!(
                hasher.finish().as_bytes(),
                &expected,
                "{len} bytes in pieces of {piece}"
            );
        }
        // A large piece after a small one, so it meets bytes already waiting.
        for first in [1, 63, 255, 256].into_iter().filter(|&first| first < len) {
            let mut hasher = Hasher::default();
            hasher.update(&input[..first]);
            hasher.update(&input[first..]);
            assert_eq!(hasher.finish().as_bytes(), &expected, "{first} of {len}");
        }
    }
}

/// AWS-LC doesn't say which code it chose, so compare speeds. Without SHA
/// instructions, SHA-256 is about as fast as `sha2`'s SHA-512 or slower. With
/// them it is at least twice as fast.
#[test]
fn sha256_uses_the_processors_sha_instructions() {
    #[cfg(target_arch = "aarch64")]
    let supported = std::arch::is_aarch64_feature_detected!("sha2");
    #[cfg(target_arch = "x86_64")]
    let supported = std::arch::is_x86_feature_detected!("sha");
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let supported = false;
    if !supported {
        eprintln!("skipped: this processor has no SHA instructions");
        return;
    }

    fn time(work: impl FnOnce()) -> Duration {
        let start = Instant::now();
        work();
        start.elapsed()
    }
    let input = vec![7; 256 * 1024];
    // The shortest of many alternating runs ignores pauses on a busy computer.
    let (mut ours, mut reference) = (Duration::MAX, Duration::MAX);
    for _ in 0..50 {
        ours = ours.min(time(|| {
            std::hint::black_box(sha256(&input));
        }));
        reference = reference.min(time(|| {
            std::hint::black_box(sha2::Sha512::digest(&input));
        }));
    }
    eprintln!("SHA-256 {ours:?}, SHA-512 reference {reference:?}");
    assert!(
        ours * 3 < reference * 2,
        "SHA-256 took {ours:?} and the plain SHA-512 reference {reference:?}"
    );
}
