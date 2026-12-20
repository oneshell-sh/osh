use std::io::Write;
use std::os::fd::AsRawFd;

use osh_core::{Fd, NulFreeBytes};
use osh_sys::{MockWorld, OpenFlags, OsWorld, UnixWorld};

#[test]
fn unix_and_mock_seek_fd_rel_handle_files_and_pipes() {
    let mut tmp = tempfile_like();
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

fn tempfile_like() -> std::fs::File {
    let path = std::env::temp_dir().join(format!("osh_seek_test_{}", std::process::id()));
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
