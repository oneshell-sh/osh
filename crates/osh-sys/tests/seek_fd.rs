use std::io::Write;
use std::os::fd::AsRawFd;

use osh_core::{Fd, NulFreeBytes};
use osh_sys::{MockWorld, OpenFlags, OsWorld, UnixWorld};

#[test]
fn unix_and_mock_seek_fd_rel_handle_files_and_pipes() {
    let mut tmp = tempfile_like("rel");
    tmp.write_all(b"abcdef\n").unwrap();
    tmp.flush().unwrap();
    let fd = Fd::new(tmp.as_raw_fd()).unwrap();
    let mut uw = UnixWorld::new();
    // Reset to start of file using seek_fd_rel.
    let end = uw.seek_fd_rel(fd, 0).unwrap();
    assert_eq!(end, 7);
    assert_eq!(uw.seek_fd_rel(fd, -7).unwrap(), 0);
    let mut buf = [0u8; 4];
    assert_eq!(uw.read_fd(fd, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"abcd");
    assert_eq!(uw.seek_fd_rel(fd, -2).unwrap(), 2);
    assert_eq!(uw.read_fd(fd, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"cdef");
    // Pipe must reject seek with ESPIPE.
    let (pr, pw) = uw.pipe_cloexec().unwrap();
    assert_eq!(uw.seek_fd_rel(pr, 0).unwrap_err().errno(), libc::ESPIPE);
    let _ = uw.close_fd(pr);
    let _ = uw.close_fd(pw);

    let mut mw = MockWorld::new();
    mw.add_file("/f", b"0123456789".to_vec());
    let path = NulFreeBytes::try_from(b"/f".as_slice()).unwrap();
    let mfd = mw.open_fd(&path, OpenFlags::READ_ONLY, 0).unwrap();
    assert_eq!(mw.read_fd(mfd, &mut buf).unwrap(), 4);
    assert_eq!(mw.seek_fd_rel(mfd, -2).unwrap(), 2);
    assert_eq!(mw.read_fd(mfd, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"2345");
    assert!(mw.seek_fd_rel(mfd, -10).is_err());
    let (mpr, mpw) = mw.pipe_cloexec().unwrap();
    assert_eq!(mw.seek_fd_rel(mpr, 0).unwrap_err().errno(), libc::ESPIPE);
    let _ = mw.close_fd(mpr);
    let _ = mw.close_fd(mpw);
}

fn tempfile_like(tag: &str) -> std::fs::File {
    let path = std::env::temp_dir().join(format!("osh_seek_test_{tag}_{}", std::process::id()));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    let _ = std::fs::remove_file(path);
    f
}

#[test]
fn unix_buffered_read_rewinds_on_raw_ops_and_skips_pipes() {
    let mut tmp = tempfile_like("buf");
    tmp.write_all(b"first\nsec\\\nond\nthird\nfourth\n")
        .unwrap();
    tmp.flush().unwrap();
    let fd = Fd::new(tmp.as_raw_fd()).unwrap();
    let mut uw = UnixWorld::new();
    assert_eq!(uw.seek_fd_rel(fd, -28).unwrap(), 0);

    let mut line = Vec::new();
    assert_eq!(
        uw.read_until_byte_buffered(fd, b'\n', true, &mut line)
            .unwrap(),
        Some(false)
    );
    assert_eq!(line, b"first");

    line.clear();
    assert_eq!(
        uw.read_until_byte_buffered(fd, b'\n', false, &mut line)
            .unwrap(),
        Some(false)
    );
    assert_eq!(line, b"second");

    // Raw read_fd must flush unread buffered bytes and resume right at "third\n".
    let mut raw = [0u8; 6];
    assert_eq!(uw.read_fd(fd, &mut raw).unwrap(), 6);
    assert_eq!(&raw, b"third\n");

    // Next buffered read must see "fourth", then EOF.
    line.clear();
    assert_eq!(
        uw.read_until_byte_buffered(fd, b'\n', true, &mut line)
            .unwrap(),
        Some(false)
    );
    assert_eq!(line, b"fourth");
    line.clear();
    assert_eq!(
        uw.read_until_byte_buffered(fd, b'\n', true, &mut line)
            .unwrap(),
        Some(true)
    );

    // dup2 must flush unread bytes before redirecting.
    assert_eq!(uw.seek_fd_rel(fd, -28).unwrap(), 0);
    line.clear();
    assert_eq!(
        uw.read_until_byte_buffered(fd, b'\n', true, &mut line)
            .unwrap(),
        Some(false)
    );
    assert_eq!(line, b"first");
    let dup_fd = uw.dup_high_cloexec(fd, Fd::new(20).unwrap()).unwrap();
    let mut raw2 = [0u8; 3];
    assert_eq!(uw.read_fd(dup_fd, &mut raw2).unwrap(), 3);
    assert_eq!(&raw2, b"sec");
    let _ = uw.close_fd(dup_fd);

    // Non-seekable pipe returns Ok(None).
    let (pr, pw) = uw.pipe_cloexec().unwrap();
    assert_eq!(
        uw.read_until_byte_buffered(pr, b'\n', true, &mut line)
            .unwrap(),
        None
    );
    let _ = uw.close_fd(pr);
    let _ = uw.close_fd(pw);
}
