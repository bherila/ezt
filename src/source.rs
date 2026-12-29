use anyhow::{Context, Result, bail, ensure};
use cap_std::{ambient_authority, fs::Dir};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage},
};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};
use walkdir::WalkDir;

#[derive(Serialize)]
struct Entry {
    length: u64,
    path: Vec<String>,
    #[serde(skip)]
    relative: PathBuf,
}

#[derive(Serialize)]
struct Info<'a> {
    files: &'a [Entry],
    name: &'a str,
    #[serde(rename = "piece length")]
    piece_length: usize,
    #[serde(with = "serde_bytes")]
    pieces: Vec<u8>,
}

#[derive(Serialize)]
struct Torrent<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    announce: Option<&'a str>,
    info: Info<'a>,
}

pub fn progress(label: &str, total: u64) -> ProgressBar {
    let bar = ProgressBar::new(total);
    bar.set_style(ProgressStyle::with_template(
        "{spinner:.cyan} {prefix:>9.bold} [{wide_bar:.cyan/blue}] {percent:>3}%  {bytes}/{total_bytes}  {bytes_per_sec}  ETA {eta}"
    ).unwrap().progress_chars("=> "));
    bar.set_prefix(label.to_owned());
    bar
}

#[derive(Clone)]
pub struct Source {
    root: Arc<Dir>,
    files: Arc<Vec<Entry>>,
    pub total: u64,
}

impl Source {
    pub fn scan(root: &Path) -> Result<Self> {
        ensure!(root.is_dir(), "expected a directory");
        let mut files = Vec::new();
        let mut total = 0;
        let mut skipped = 0;
        for entry in WalkDir::new(root).sort_by_file_name() {
            let entry = entry?;
            if entry.file_type().is_dir() {
                continue;
            }
            if !entry.file_type().is_file() {
                skipped += 1;
                continue;
            }
            let relative = entry.path().strip_prefix(root)?.to_owned();
            let path = relative
                .iter()
                .map(|s| {
                    s.to_str()
                        .map(str::to_owned)
                        .with_context(|| format!("non-UTF-8 name: {relative:?}"))
                })
                .collect::<Result<_>>()?;
            let length = entry.metadata()?.len();
            total += length;
            files.push(Entry {
                length,
                path,
                relative,
            });
        }
        ensure!(total > 0, "directory contains no nonempty regular files");
        eprintln!(
            "{} files • {} • {skipped} links or special files skipped",
            files.len(),
            HumanBytes(total)
        );
        Ok(Self {
            root: Arc::new(Dir::open_ambient_dir(root, ambient_authority())?),
            files: Arc::new(files),
            total,
        })
    }

    pub fn torrent(&self, name: &str, tracker: Option<&str>) -> Result<Vec<u8>> {
        let bar = progress("Hashing", self.total);
        // Piece boundaries span files. Keep metadata small even for large directories.
        let mut piece_length = 256 * 1024;
        while self.total / piece_length > 4096 && piece_length < 16 * 1024 * 1024 {
            piece_length *= 2;
        }
        let piece_length = piece_length as usize;
        let mut buf = vec![0; 128 * 1024];
        let mut pieces = Vec::new();
        let mut hash = Sha1::new();
        let mut used = 0;
        for file in self.files.iter() {
            let mut fd = self
                .root
                .open(&file.relative)
                .with_context(|| format!("opening {:?}", file.relative))?;
            let mut read = 0;
            loop {
                let limit = buf.len().min(piece_length - used);
                let n = fd.read(&mut buf[..limit])?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
                used += n;
                read += n as u64;
                bar.inc(n as u64);
                if used == piece_length {
                    pieces.extend_from_slice(&hash.finalize_reset());
                    used = 0;
                }
            }
            ensure!(
                read == file.length,
                "file changed while hashing: {:?}",
                file.relative
            );
        }
        if used != 0 {
            pieces.extend_from_slice(&hash.finalize());
        }
        bar.finish_and_clear();
        Ok(serde_bencode::to_bytes(&Torrent {
            announce: tracker,
            info: Info {
                files: &self.files,
                name,
                piece_length,
                pieces,
            },
        })?)
    }
}

// The standard download storage can resize and overwrite files. Even if a
// piece changes after hashing, this seed can only read from the selected root.
impl StorageFactory for Source {
    type Storage = Self;
    fn create(&self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> Result<Self> {
        Ok(self.clone())
    }
    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

impl TorrentStorage for Source {
    fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> Result<()> {
        Ok(())
    }
    fn pread_exact(&self, id: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        let entry = self.files.get(id).context("unknown file")?;
        let mut file = self.root.open(&entry.relative)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)?;
        Ok(())
    }
    fn ensure_file_length(&self, id: usize, length: u64) -> Result<()> {
        ensure!(
            self.files.get(id).is_some_and(|e| e.length == length),
            "unexpected file length"
        );
        Ok(())
    }
    fn pwrite_all(&self, _: usize, _: u64, _: &[u8]) -> Result<()> {
        bail!("read-only seed")
    }
    fn remove_file(&self, _: usize, _: &Path) -> Result<()> {
        bail!("read-only seed")
    }
    fn remove_directory_if_empty(&self, _: &Path) -> Result<()> {
        bail!("read-only seed")
    }
    fn take(&self) -> Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(self.clone()))
    }
}
