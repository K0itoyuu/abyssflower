//! Cloneable buffered readers with independent positions. ZIP clones share
//! central-directory metadata and an open file, while inflating independently.
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

#[derive(Clone)]
struct PositionedFile {
    file: Arc<File>,
    position: u64,
    length: u64,
}

impl Read for PositionedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let count = {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buffer, self.position)?
        };
        #[cfg(windows)]
        let count = {
            use std::os::windows::fs::FileExt;
            self.file.seek_read(buffer, self.position)?
        };
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for PositionedFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive seek"))?;
        Ok(self.position)
    }
}

pub(crate) struct ArchiveReader(BufReader<PositionedFile>);

impl ArchiveReader {
    pub(crate) fn new(file: File) -> io::Result<Self> {
        let length = file.metadata()?.len();
        Ok(Self(BufReader::new(PositionedFile {
            file: Arc::new(file),
            position: 0,
            length,
        })))
    }
}

impl Clone for ArchiveReader {
    fn clone(&self) -> Self {
        let mut file = self.0.get_ref().clone();
        file.position -= self.0.buffer().len() as u64;
        Self(BufReader::new(file))
    }
}

impl Read for ArchiveReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Seek for ArchiveReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_readers_keep_independent_buffered_positions() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let expected = std::fs::read(&path).unwrap();
        let mut first = ArchiveReader::new(File::open(path).unwrap()).unwrap();
        let mut byte = [0];
        first.read_exact(&mut byte).unwrap();
        let mut second = first.clone();
        first.seek(SeekFrom::End(-5)).unwrap();
        let mut tail = Vec::new();
        first.read_to_end(&mut tail).unwrap();
        let mut rest = Vec::new();
        second.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, expected[1..]);
        assert_eq!(tail, expected[expected.len() - 5..]);
    }
}
