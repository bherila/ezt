use super::*;
use librqbit::{CloneToOwned, torrent_from_bytes};

fn fixture() -> Result<(tempfile::TempDir, Info)> {
    let src = tempfile::tempdir()?;
    fs::write(src.path().join(".ezt-resume"), b"data")?;
    fs::write(src.path().join("payload"), b"tail")?;
    let bytes = crate::Source::scan(src.path())?.torrent("test", None)?;
    let info = torrent_from_bytes(&bytes)?
        .clone_to_owned(None)
        .info
        .data
        .validate()?;
    Ok((tempfile::tempdir()?, info))
}

#[test]
fn insufficient_space_before_writing() {
    assert!(check_space(123, 122).is_err());
    assert!(check_space(123, 123).is_ok());
}

#[test]
fn interrupted_piece_crosses_file_boundary_and_marker_name_is_payload() -> Result<()> {
    let (root, info) = fixture()?;
    let dest = root.path().join("test");
    let open = |resume| {
        Destination::open(
            dest.clone(),
            info.clone(),
            &[4; 20],
            resume,
            CancellationToken::new(),
        )
    };
    assert!(open(true).is_err());
    assert!(!dest.exists());
    let initial = open(false)?;
    assert!(open(true).is_err());
    initial.pwrite_all(0, 0, b"data")?;
    initial.0.journal.flush(&initial)?;
    drop(initial);
    let second = open(true)?;
    assert!(second.verify().is_err());
    second.pwrite_all(1, 0, b"tail")?;
    second.verify()?;
    fs::write(dest.join("payload"), b"edit")?;
    second.pwrite_all(1, 0, b"tail")?;
    assert!(second.0.journal.flush(&second).is_err());
    assert_eq!(fs::read(dest.join("payload"))?, b"edit");
    assert!(second.verify().is_err());
    fs::write(dest.join("payload"), b"tail")?;
    second.verify()?;
    second.finish()?;
    assert_eq!(fs::read(dest.join(".ezt-resume"))?, b"data");
    assert!(!dest.join(".ezt-resume-1").exists());
    Ok(())
}

#[test]
fn rejects_changed_missing_and_linked_content_without_touching_it() -> Result<()> {
    let (root, info) = fixture()?;
    let dest = root.path().join("test");
    let open = |resume| {
        Destination::open(
            dest.clone(),
            info.clone(),
            &[4; 20],
            resume,
            CancellationToken::new(),
        )
    };
    let first = open(false)?;
    first.pwrite_all(1, 0, b"tail")?;
    first.0.journal.flush(&first)?;
    drop(first);
    let p = dest.join("payload");
    for data in [b"\0\0\0\0".as_slice(), b"edited", b"us"] {
        fs::write(&p, data)?;
        assert!(open(true).is_err());
        assert_eq!(fs::read(&p)?, data);
    }
    fs::write(&p, b"tail")?;
    let copy = root.path().join("outside");
    fs::hard_link(&p, &copy)?;
    assert!(open(true).is_err());
    fs::remove_file(&p)?;
    assert!(open(true).is_err());
    assert!(!p.exists());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&copy, &p)?;
        assert!(open(true).is_err());
        fs::remove_file(&p)?;
    }
    fs::write(&p, b"tail")?;
    assert!(open(true).is_err());
    assert_eq!(fs::read(copy)?, b"tail");
    Ok(())
}

#[test]
fn cancelling_a_disk_scan_keeps_the_resume_record() -> Result<()> {
    let (root, info) = fixture()?;
    let dest = root.path().join("test");
    let cancel = CancellationToken::new();
    let files = Destination::open(dest.clone(), info.clone(), &[4; 20], false, cancel.clone())?;
    files.pwrite_all(0, 0, b"data")?;
    files.pwrite_all(1, 0, b"tail")?;
    files.0.journal.flush(&files)?;
    cancel.cancel();
    assert!(files.check(false).is_err());
    assert!(files.check(true).is_err());
    drop(files);
    let retry = Destination::open(dest, info, &[4; 20], true, CancellationToken::new())?;
    retry.verify()?;
    retry.finish()
}

#[test]
fn unchanged_blocks_leave_the_resume_record_alone() -> Result<()> {
    let (root, info) = fixture()?;
    let dest = root.path().join("test");
    let files = Destination::open(dest, info, &[4; 20], false, CancellationToken::new())?;
    let journal = &files.0.journal;
    let snapshot = || -> Result<Vec<u8>> {
        let mut bytes = vec![0; journal.file().metadata()?.len() as usize];
        journal.file().pread_exact(0, &mut bytes)?;
        Ok(bytes)
    };
    let empty = snapshot()?;
    files.pwrite_all(0, 0, &[0; 4])?;
    journal.flush(&files)?;
    assert_eq!(snapshot()?, empty);
    files.pwrite_all(0, 0, b"data")?;
    journal.flush(&files)?;
    let written = snapshot()?;
    assert_ne!(written, empty);
    files.pwrite_all(0, 0, b"data")?;
    journal.flush(&files)?;
    assert_eq!(snapshot()?, written);
    Ok(())
}

#[test]
fn piece_reads_do_not_force_a_checkpoint() -> Result<()> {
    let src = tempfile::tempdir()?;
    let block = 16 * 1024;
    let mut data = vec![0; 4 * block];
    data[block..2 * block].fill(11);
    data[3 * block..].fill(33);
    fs::write(src.path().join("payload"), &data)?;
    let bytes = crate::Source::scan(src.path())?.torrent("test", None)?;
    let info = torrent_from_bytes(&bytes)?
        .clone_to_owned(None)
        .info
        .data
        .validate()?;
    let tmp = tempfile::tempdir()?;
    let dest = tmp.path().join("test");
    let open = |resume| {
        Destination::open(
            dest.clone(),
            info.clone(),
            &[3; 20],
            resume,
            CancellationToken::new(),
        )
    };
    let files = open(false)?;
    let stage = |files: &Destination| -> Result<()> {
        for i in [3, 1] {
            files.pwrite_all(0, (i * block) as u64, &data[i * block..(i + 1) * block])?;
        }
        Ok(())
    };
    stage(&files)?;
    for range in [0..data.len(), block + 1..3 * block + 1, 1..block + 2] {
        let mut bytes = vec![0; range.len()];
        files.pread_exact(0, range.start as u64, &mut bytes)?;
        assert_eq!(bytes, data[range]);
    }
    assert!(fs::read(dest.join("payload"))?.iter().all(|&b| b == 0));
    drop(files);
    let retry = open(true)?;
    stage(&retry)?;
    retry.verify()?;
    assert_eq!(fs::read(dest.join("payload"))?, data);
    retry.finish()
}
