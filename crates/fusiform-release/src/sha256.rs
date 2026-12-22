use crate::Hash;
use std::io;

#[cfg(not(target_arch = "wasm32"))]
use aws_lc_rs::digest::{Context, SHA256, digest};
#[cfg(target_arch = "wasm32")]
use sha2::Digest as _;

/// Incremental SHA-256.
///
/// AWS-LC uses the processor's SHA instructions on every platform we release
/// for. `sha2` can't detect them on Windows on ARM, and on other ARM systems
/// version 0.10 needs its `asm` feature. AWS-LC is C code and can't be linked
/// into the WebAssembly publisher, so that build keeps `sha2`.
#[cfg(not(target_arch = "wasm32"))]
pub struct Hasher {
    /// Created only once the input outgrows `pending`.
    context: Option<Context>,
    /// Most writes are a few bytes and most facts are short. Collecting them
    /// here saves a C call per write and a heap allocation per fact.
    pending: [u8; PENDING],
    pending_len: usize,
}

#[cfg(not(target_arch = "wasm32"))]
const PENDING: usize = 256;

#[cfg(not(target_arch = "wasm32"))]
impl Default for Hasher {
    fn default() -> Self {
        Self {
            context: None,
            pending: [0; PENDING],
            pending_len: 0,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Hasher {
    pub(crate) fn digest(bytes: &[u8]) -> Hash {
        let mut hasher = Self::default();
        hasher.update(bytes);
        hasher.finish()
    }

    // Writers of canonical JSON in other modules call this for every few bytes.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        let end = self.pending_len + bytes.len();
        if let Some(free) = self.pending.get_mut(self.pending_len..end) {
            free.copy_from_slice(bytes);
            self.pending_len = end;
        } else {
            self.update_full(bytes);
        }
    }

    /// `bytes` don't fit behind the pending ones.
    #[cold]
    fn update_full(&mut self, bytes: &[u8]) {
        let context = self.context.get_or_insert_with(|| Context::new(&SHA256));
        context.update(&self.pending[..self.pending_len]);
        self.pending_len = 0;
        if let Some(free) = self.pending.get_mut(..bytes.len()) {
            free.copy_from_slice(bytes);
            self.pending_len = bytes.len();
        } else {
            context.update(bytes);
        }
    }

    pub fn finish(self) -> Hash {
        let pending = &self.pending[..self.pending_len];
        let digest = match self.context {
            Some(mut context) => {
                context.update(pending);
                context.finish()
            }
            None => digest(&SHA256, pending),
        };
        Hash::from_bytes(digest.as_ref().try_into().expect("SHA-256 has 32 bytes"))
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
pub struct Hasher(sha2::Sha256);

#[cfg(target_arch = "wasm32")]
impl Hasher {
    pub(crate) fn digest(bytes: &[u8]) -> Hash {
        Hash::from_bytes(sha2::Sha256::digest(bytes).into())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> Hash {
        Hash::from_bytes(self.0.finalize().into())
    }
}

impl io::Write for Hasher {
    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
