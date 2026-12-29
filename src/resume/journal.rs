//! A file is pre-sized, and an interrupted piece may contain any subset of
//! its blocks. Record block fingerprints separately from torrent verification
//! so an edit (even inside an unfinished piece) isn't mistaken for a hole.
use super::{Destination, Info, identity};
use anyhow::{Result, ensure};
use librqbit::storage::filesystem::OurFileExt;
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    sync::Mutex,
};

const HEADER: u64 = 44; // "ezt1", raw info hash, digest of file identities
const RECORD: u64 = 41; // intended hash, previous hash, committed byte
const COMMITTED: usize = 40;
const BATCH: usize = 512; // at most 8 MiB of uncheckpointed payload

struct Block {
    id: usize,
    pos: u64,
    offset: u64,
    data: Vec<u8>,
    before: Vec<u8>,
}

type Pending = BTreeMap<u64, Block>;

pub struct Journal {
    file: File,
    piece: u64,
    block: u64,
    pending: Mutex<Pending>,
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
            super::size_new_file(&file, size)?;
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
            pending: Mutex::default(),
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
        let hash = Sha1::digest(data);
        // Until the payload is durable either side of a pending write is valid.
        // An untouched sparse range has no record and must still be zero.
        ensure!(
            (record == [0; RECORD as usize] && data.iter().all(|&b| b == 0))
                || (record[COMMITTED] == 0 && record[20..COMMITTED] == hash[..])
                || (record[COMMITTED] <= 1 && record[..20] == hash[..]),
            "partial content changed at byte {pos}"
        );
        Ok(())
    }

    // A piece check or upload must see recent blocks without forcing a
    // checkpoint. Only read the ranges outside the pending batch from disk.
    pub fn read(&self, dest: &Destination, id: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        let file = dest.file(id)?;
        let pending = self.pending.lock().unwrap();
        if pending.is_empty() || buf.is_empty() {
            return file.pread_exact(offset, buf);
        }
        let pos = dest.0.offsets[id] + offset;
        let end = pos + buf.len() as u64;
        let slots = self.slot(id, pos)..=self.slot(id, end - 1);
        let mut cursor = 0;
        for block in pending.range(slots).map(|(_, block)| block) {
            let start = block.pos.saturating_sub(pos) as usize;
            let skip = pos.saturating_sub(block.pos) as usize;
            let n = (buf.len() - start).min(block.data.len() - skip);
            if start > cursor {
                file.pread_exact(offset + cursor as u64, &mut buf[cursor..start])?;
            }
            buf[start..start + n].copy_from_slice(&block.data[skip..skip + n]);
            cursor = start + n;
        }
        if cursor < buf.len() {
            file.pread_exact(offset + cursor as u64, &mut buf[cursor..])?;
        }
        Ok(())
    }

    pub fn stage(
        &self,
        dest: &Destination,
        id: usize,
        pos: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        let mut pending = self.pending.lock().unwrap();
        pending.insert(
            self.slot(id, pos),
            Block {
                id,
                pos,
                offset,
                data: data.to_vec(),
                before: Vec::new(),
            },
        );
        if pending.len() >= BATCH {
            self.persist(dest, std::mem::take(&mut *pending))?;
        }
        Ok(())
    }

    pub fn flush(&self, dest: &Destination) -> Result<()> {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_empty() {
            return Ok(());
        }
        self.persist(dest, std::mem::take(&mut *pending))
    }

    fn persist(&self, dest: &Destination, batch: Pending) -> Result<()> {
        let mut touched = BTreeSet::new();
        let mut writes = Vec::with_capacity(batch.len());
        for (slot, mut block) in batch {
            dest.check_running()?;
            let file = dest.file(block.id)?;
            block.before.resize(block.data.len(), 0);
            file.pread_exact(block.offset, &mut block.before)?;
            self.check(block.id, block.pos, &block.before)?;
            // Keep sparse zeros unallocated and avoid rewriting matching
            // blocks of a partially downloaded piece, including its journal.
            if block.before == block.data {
                continue;
            }
            let mut intent = [0; RECORD as usize];
            intent[..20].copy_from_slice(&Sha1::digest(&block.data));
            intent[20..COMMITTED].copy_from_slice(&Sha1::digest(&block.before));
            self.file.pwrite_all(slot, &intent)?;
            touched.insert(block.id);
            writes.push((slot, block));
        }
        if writes.is_empty() {
            return Ok(());
        }
        // Order the batch durably. A lost commit byte only causes us to
        // accept either hash on retry. Never commit before the data sync.
        self.file.sync_data()?;
        for (slot, block) in &writes {
            let file = dest.file(block.id)?;
            if let Err(error) = file.pwrite_all(block.offset, &block.data) {
                self.record_short_write(*slot, file, block)?;
                return Err(error);
            }
        }
        for id in touched {
            dest.file(id)?.sync_data()?;
        }
        for (slot, _) in writes {
            self.file.pwrite_all(slot + COMMITTED as u64, &[1])?;
        }
        Ok(())
    }

    // ENOSPC may leave a prefix on disk. Only recognize bytes explained by
    // our own interrupted write. The caller still returns the write error.
    fn record_short_write(&self, slot: u64, file: &File, block: &Block) -> Result<()> {
        let mut actual = vec![0; block.data.len()];
        file.pread_exact(block.offset, &mut actual)?;
        let prefix = actual
            .iter()
            .zip(&block.data)
            .take_while(|(a, b)| a == b)
            .count();
        if actual[prefix..] == block.before[prefix..] {
            self.file.pwrite_all(slot, &Sha1::digest(&actual))?;
            self.file.sync_data()?;
        }
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_after_a_prefix_keeps_the_retry_safe() -> Result<()> {
        let journal = Journal {
            file: tempfile::tempfile()?,
            pending: Mutex::default(),
            piece: 262144,
            block: 16384,
        };
        let slot = journal.slot(0, 0);
        let file = tempfile::tempfile()?;
        let block = Block {
            id: 0,
            offset: 0,
            pos: 0,
            before: b"old!".to_vec(),
            data: b"next".to_vec(),
        };
        let mut record = [0; RECORD as usize];
        record[..20].copy_from_slice(&Sha1::digest(&block.data));
        record[20..COMMITTED].copy_from_slice(&Sha1::digest(&block.before));
        journal.file.pwrite_all(slot, &record)?;
        journal.check(0, 0, b"old!")?;
        journal.check(0, 0, b"next")?;
        file.pwrite_all(0, b"ned!")?;
        journal.record_short_write(slot, &file, &block)?;
        journal.check(0, 0, b"ned!")?;
        file.pwrite_all(0, b"edit")?;
        journal.record_short_write(slot, &file, &block)?;
        assert!(journal.check(0, 0, b"edit").is_err());
        journal.file.pwrite_all(slot + COMMITTED as u64, &[1])?;
        assert!(journal.check(0, 0, b"old!").is_err());
        Ok(())
    }
}
