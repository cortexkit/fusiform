//! Temporary files for downloads and for the releases on their way into the store.
//!
//! Both are JSON, 270 MB of it at a first start, and live for a minute. Packed, a
//! tenth of that is written to the disk.

use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};

/// A spool that is being written.
pub(super) struct Packer(BufWriter<GzEncoder<File>>);

impl Packer {
    pub(super) fn new() -> io::Result<Self> {
        let file = tempfile::tempfile()?;
        Ok(Self(BufWriter::new(GzEncoder::new(
            file,
            Compression::fast(),
        ))))
    }

    pub(super) fn finish(self) -> io::Result<Spool> {
        let file = self.0.into_inner()?.finish()?;
        Spool::start(file)
    }
}

impl Write for Packer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// A finished spool. It reads from the start, and can go back there.
pub(super) struct Spool(BufReader<GzDecoder<File>>);

impl Spool {
    fn start(mut file: File) -> io::Result<Self> {
        file.rewind()?;
        Ok(Self(BufReader::new(GzDecoder::new(file))))
    }
}

impl Read for Spool {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Seek for Spool {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if to != SeekFrom::Start(0) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        *self = Self::start(self.0.get_ref().get_ref().try_clone()?)?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spool_is_small_on_the_disk_and_reads_twice() {
        let text = r#"{"provider_id":"p","model_id":"m","value_json":"1"}"#.repeat(20_000);
        let mut packer = Packer::new().unwrap();
        packer.write_all(text.as_bytes()).unwrap();
        let mut spool = packer.finish().unwrap();
        let stored = spool.0.get_ref().get_ref().metadata().unwrap().len();
        assert!(stored < text.len() as u64 / 10, "{stored} bytes");
        // The reader can go back from any place.
        spool.read_exact(&mut [0; 100_000]).unwrap();
        for _ in 0..2 {
            spool.rewind().unwrap();
            let mut read = String::new();
            spool.read_to_string(&mut read).unwrap();
            assert!(read == text);
        }
        assert!(spool.seek(SeekFrom::Start(1)).is_err());
    }
}
