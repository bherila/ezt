//! A file is pre-sized, and an interrupted piece may contain any subset of
//! its blocks. Record block fingerprints separately from torrent verification
//! so an edit (even inside an unfinished piece) isn't mistaken for a hole.
use super::{Info, identity};
use anyhow::{Result, ensure};
use librqbit::storage::filesystem::OurFileExt;
use sha1::{Digest, Sha1};
use std::fs::File;

const HEADER: u64 = 44; // "ezt1", raw info hash, digest of file identities
const RECORD: u64 = 21; // SHA-1, committed byte

pub struct Journal {
    file: File,
    piece: u64,
    block: u64,
}

impl Journal {
    pub fn size(info: &Info) -> u64 {
        // Each file boundary can split one block into two records.
        HEADER
            + RECORD
                * (u64::from(info.lengths().total_chunks())
                    + info.iter_file_lengths().count() as u64)
    }

    pub fn open(
        file: File,
        info: &Info,
        hash: &[u8; 20],
        files: &[Option<File>],
        resume: bool,
    ) -> Result<Self> {
        let mut ids = Sha1::new();
        for f in std::iter::once(&file).chain(files.iter().flatten()) {
            let (volume, index) = identity(f)?;
            ids.update(volume.to_le_bytes());
            ids.update(index.to_le_bytes());
        }
        let header = [b"ezt1".as_slice(), hash, ids.finalize().as_slice()].concat();
        let size = Self::size(info);
        if resume {
            let mut actual = [0; HEADER as usize];
            file.pread_exact(0, &mut actual)?;
            ensure!(
                actual[..24] == header[..24],
                "resume record is for a different torrent"
            );
            ensure!(
                actual == header.as_slice() && file.metadata()?.len() == size,
                "partial files or resume record replaced"
            );
        } else {
            file.set_len(size)?;
            file.pwrite_all(0, &header)?;
            file.sync_data()?;
        }
        let lengths = info.lengths();
        let first = lengths.try_validate_piece_index(0)?;
        let block = lengths.iter_chunk_infos(first).next().unwrap().size;
        Ok(Self {
            file,
            piece: lengths.default_piece_length().into(),
            block: block.into(),
        })
    }

    pub fn block_remaining(&self, pos: u64) -> u64 {
        let within = pos % self.piece;
        (self.piece - within).min(self.block - within % self.block)
    }

    fn slot(&self, id: usize, pos: u64) -> u64 {
        let index =
            (pos / self.piece) * self.piece.div_ceil(self.block) + (pos % self.piece) / self.block;
        HEADER + RECORD * (index + id as u64)
    }

    pub fn check(&self, id: usize, pos: u64, data: &[u8]) -> Result<()> {
        let mut record = [0; RECORD as usize];
        self.file.pread_exact(self.slot(id, pos), &mut record)?;
        // A kill between the intent and payload writes may leave a zero
        // range. Once committed, even a change to all zeros must be refused.
        ensure!(
            (record[20] == 0 && data.iter().all(|&b| b == 0))
                || (record[20] <= 1 && record[..20] == Sha1::digest(data)[..]),
            "partial content changed at byte {pos}"
        );
        Ok(())
    }

    pub fn write(&self, id: usize, pos: u64, file: &File, offset: u64, data: &[u8]) -> Result<()> {
        let slot = self.slot(id, pos);
        let mut record = [0; RECORD as usize];
        record[..20].copy_from_slice(&Sha1::digest(data));
        self.file.pwrite_all(slot, &record)?;
        file.pwrite_all(offset, data)?;
        self.file.pwrite_all(slot + 20, &[1])
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}
